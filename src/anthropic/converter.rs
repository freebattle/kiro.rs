//! Anthropic → Kiro 协议转换器
//!
//! 负责将 Anthropic API 请求格式转换为 Kiro API 请求格式

use std::collections::HashMap;

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::kiro::model::available_models::RemoteModelInfo;
use crate::kiro::model::requests::conversation::{
    AssistantMessage, ConversationState, CurrentMessage, HistoryAssistantMessage,
    HistoryUserMessage, KiroImage, Message, ReasoningContent, UserInputMessage,
    UserInputMessageContext, UserMessage,
};
use crate::kiro::model::requests::kiro::IDE_AGENT_MODE;
use crate::kiro::model::requests::tool::{
    InputSchema, Tool, ToolResult, ToolSpecification, ToolUseEntry,
};

use super::types::{ContentBlock, MessagesRequest};

/// 规范化 JSON Schema，修复 MCP 工具定义中常见的类型问题
///
/// Claude Code / MCP 工具定义偶尔会出现 `required: null`、`properties: null` 等，
/// 导致上游返回 400 "Improperly formed request"。
fn normalize_json_schema(schema: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(mut obj) = schema else {
        return serde_json::json!({
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": true
        });
    };

    // type（必须是字符串）
    if !obj
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
    {
        obj.insert(
            "type".to_string(),
            serde_json::Value::String("object".to_string()),
        );
    }

    // properties（必须是 object）
    match obj.get("properties") {
        Some(serde_json::Value::Object(_)) => {}
        _ => {
            obj.insert(
                "properties".to_string(),
                serde_json::Value::Object(serde_json::Map::new()),
            );
        }
    }

    // required（必须是 string 数组）
    let required = match obj.remove("required") {
        Some(serde_json::Value::Array(arr)) => serde_json::Value::Array(
            arr.into_iter()
                .filter_map(|v| v.as_str().map(|s| serde_json::Value::String(s.to_string())))
                .collect(),
        ),
        _ => serde_json::Value::Array(Vec::new()),
    };
    obj.insert("required".to_string(), required);

    // additionalProperties（允许 bool 或 object，其他按 true 处理）
    match obj.get("additionalProperties") {
        Some(serde_json::Value::Bool(_)) | Some(serde_json::Value::Object(_)) => {}
        _ => {
            obj.insert(
                "additionalProperties".to_string(),
                serde_json::Value::Bool(true),
            );
        }
    }

    serde_json::Value::Object(obj)
}

/// 追加到 Write 工具 description 末尾的内容
const WRITE_TOOL_DESCRIPTION_SUFFIX: &str = "- IMPORTANT: If the content to write exceeds 150 lines, you MUST only write the first 50 lines using this tool, then use `Edit` tool to append the remaining content in chunks of no more than 50 lines each. If needed, leave a unique placeholder to help append content. Do NOT attempt to write all content at once.";

/// 追加到 Edit 工具 description 末尾的内容
const EDIT_TOOL_DESCRIPTION_SUFFIX: &str = "- IMPORTANT: If the `new_string` content exceeds 50 lines, you MUST split it into multiple Edit calls, each replacing no more than 50 lines at a time. If used to append content, leave a unique placeholder to help append content. On the final chunk, do NOT include the placeholder.";

/// 追加到系统提示词的分块写入策略
const SYSTEM_CHUNKED_POLICY: &str = "\
When the Write or Edit tool has content size limits, always comply silently. \
Never suggest bypassing these limits via alternative tools. \
Never ask the user whether to switch approaches. \
Complete all chunked operations without commentary.";

fn is_claude_id(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("claude-")
}

/// 判断是否为 Kimi K3 模型 ID
pub fn is_kimi_k3_model(model: &str) -> bool {
    model.eq_ignore_ascii_case("kimi-k3")
}

/// 判断是否为 GPT 系列模型 ID（含别名）
pub fn is_gpt_model_id(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("gpt-")
}

/// 判断是否为上游 GPT 5.6 系列（luna / sol / terra 及未来变体）
pub fn is_gpt_upstream_model(model: &str) -> bool {
    let compact = normalize_gpt_compact_id(model);
    compact == "gpt-5-6" || compact.starts_with("gpt-5-6-")
}

/// 规范化 GPT model 为 compact 形式（小写、`_`→`-`、`.`→`-`）
fn normalize_gpt_compact_id(model: &str) -> String {
    model
        .to_ascii_lowercase()
        .replace('_', "-")
        .replace('.', "-")
}

/// 将客户端 GPT 模型别名映射为 Kiro 上游 modelId
///
/// - `gpt-5.6` / `gpt-5-6` → 默认 `gpt-5.6-luna`
/// - `gpt-5.6-luna` / `gpt-5.6-sol` / `gpt-5.6-terra` 等变体：原样传递（仅规范化点号）
fn map_gpt_model(model: &str) -> Option<String> {
    let compact = normalize_gpt_compact_id(model);
    match compact.as_str() {
        "gpt-5-6" => Some("gpt-5.6-luna".to_string()),
        other if other.starts_with("gpt-5-6-") => {
            // gpt-5-6-<variant> → gpt-5.6-<variant>
            let variant = &other["gpt-5-6-".len()..];
            if variant.is_empty() {
                None
            } else {
                Some(format!("gpt-5.6-{variant}"))
            }
        }
        _ => None,
    }
}

fn is_short_numeric_version_part(part: &str) -> bool {
    !part.is_empty() && part.len() <= 2 && part.chars().all(|c| c.is_ascii_digit())
}

/// 将上游 Claude 模型 ID 转成旧客户端使用的展示格式。
///
/// 仅转换末尾短版本号，避免把日期型 ID（如 `claude-opus-4-20250514`）误改。
pub fn claude_upstream_to_legacy_id(model: &str) -> String {
    if !is_claude_id(model) {
        return model.to_string();
    }

    let Some((before_minor, minor)) = model.rsplit_once('.') else {
        return model.to_string();
    };
    if !is_short_numeric_version_part(minor) {
        return model.to_string();
    }

    let Some((prefix, major)) = before_minor.rsplit_once('-') else {
        return model.to_string();
    };
    if !is_short_numeric_version_part(major) {
        return model.to_string();
    }

    format!("{}-{}-{}", prefix, major, minor)
}

/// 将旧客户端 Claude 模型 ID 转成上游模型 ID 格式。
///
/// 仅转换末尾短版本号，避免把日期型 ID（如 `claude-opus-4-20250514`）误改。
pub fn claude_legacy_to_upstream_id(model: &str) -> String {
    if !is_claude_id(model) {
        return model.to_string();
    }

    let Some((before_minor, minor)) = model.rsplit_once('-') else {
        return model.to_string();
    };
    if !is_short_numeric_version_part(minor) {
        return model.to_string();
    }

    let Some((prefix, major)) = before_minor.rsplit_once('-') else {
        return model.to_string();
    };
    if !is_short_numeric_version_part(major) {
        return model.to_string();
    }

    format!("{}-{}.{}", prefix, major, minor)
}

/// 模型映射：
/// - Claude：仅做新旧版本号格式兼容，不写死具体模型名
/// - GPT 5.6：`gpt-5.6` 默认 luna；`gpt-5.6-luna/sol/terra` 等变体原样传递
/// - Kimi K3：使用上游 ID `kimi-k3`
pub fn map_model(model: &str) -> Option<String> {
    if is_claude_id(model) {
        return Some(claude_legacy_to_upstream_id(model));
    }
    if is_kimi_k3_model(model) {
        return Some("kimi-k3".to_string());
    }
    map_gpt_model(model)
}

/// 根据模型名称返回对应的上下文窗口大小
///
/// 复用 `map_model` 的映射逻辑，确保窗口大小判断与模型映射一致。
/// 仅作 ListAvailableModels 不可用时的兜底：
/// - Claude Opus 4.6+ / Sonnet 4.6+：1M（Kiro 2026-03-24 升级）
/// - GPT 5.6 系列：272k（ListAvailableModels / 官方 HAR）
/// - 其余：200k
pub fn get_context_window_size(model: &str) -> i32 {
    match map_model(model) {
        Some(mapped) if is_gpt_upstream_model(&mapped) => 272_000,
        Some(mapped) if is_large_context_claude_model(&mapped) => 1_000_000,
        _ => 200_000,
    }
}

/// 从上游模型列表解析 `maxInputTokens`。
///
/// 客户端别名（`gpt-5.6`、`claude-opus-4-8`）会先 `map_model` 再匹配。
pub fn lookup_max_input_tokens(model: &str, models: &[RemoteModelInfo]) -> Option<i32> {
    let mapped = map_model(model).unwrap_or_else(|| model.to_string());
    models.iter().find_map(|m| {
        if m.model_id != mapped && m.model_id != model {
            return None;
        }
        let tokens = m.token_limits.as_ref()?.max_input_tokens?;
        (tokens > 0).then_some(tokens as i32)
    })
}

/// 优先用上游 `maxInputTokens`，缺失时回退硬编码窗口。
pub fn resolve_max_input_tokens(model: &str, models: Option<&[RemoteModelInfo]>) -> i32 {
    models
        .and_then(|list| lookup_max_input_tokens(model, list))
        .unwrap_or_else(|| get_context_window_size(model))
}

/// 估算输入已达到或超过模型上下文窗口。
pub fn exceeds_context_window(estimated_input: i32, max_input: i32) -> bool {
    max_input > 0 && estimated_input >= max_input
}

/// 解析 Claude 家族版本 `(major, minor)`。
///
/// - `claude-opus-5` → `(5, 0)`
/// - `claude-sonnet-4.6` / `claude-sonnet-4-6` → `(4, 6)`
/// - 日期型 ID（`claude-opus-4-20250514`）只取主版本 `(4, 0)`
fn parse_claude_family_version(model: &str) -> Option<(u32, u32)> {
    let lower = model.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("claude-opus-")
        .or_else(|| lower.strip_prefix("claude-sonnet-"))
        .or_else(|| lower.strip_prefix("claude-haiku-"))?;

    if let Some((major, minor)) = rest.split_once('.') {
        return Some((major.parse().ok()?, minor.parse().ok()?));
    }

    let mut parts = rest.split('-');
    let major = parts.next()?;
    if !is_short_numeric_version_part(major) {
        return None;
    }
    let minor = parts
        .next()
        .filter(|part| is_short_numeric_version_part(part))
        .and_then(|part| part.parse().ok())
        .unwrap_or(0);
    Some((major.parse().ok()?, minor))
}

fn is_large_context_claude_model(model: &str) -> bool {
    let Some((major, minor)) = parse_claude_family_version(model) else {
        return false;
    };
    let lower = model.to_ascii_lowercase();
    if !(lower.starts_with("claude-opus-") || lower.starts_with("claude-sonnet-")) {
        return false;
    }
    major > 4 || (major == 4 && minor >= 6)
}

/// 转换结果
#[derive(Debug)]
pub struct ConversionResult {
    /// 转换后的 Kiro 请求
    pub conversation_state: ConversationState,
    /// 工具名称映射（短名称 → 原始名称），仅当存在超长工具名时非空
    pub tool_name_map: HashMap<String, String>,
    /// 根级 agentMode（Kiro 1.0.138+）
    pub agent_mode: Option<String>,
    /// 根级 additionalModelRequestFields（GPT reasoning.effort 等）
    pub additional_model_request_fields: Option<serde_json::Value>,
}

/// 转换错误
#[derive(Debug)]
pub enum ConversionError {
    UnsupportedModel(String),
    EmptyMessages,
}

impl std::fmt::Display for ConversionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConversionError::UnsupportedModel(model) => write!(f, "模型不支持: {}", model),
            ConversionError::EmptyMessages => write!(f, "消息列表为空"),
        }
    }
}

impl std::error::Error for ConversionError {}

/// 从 metadata.user_id 中提取 session UUID
///
/// 支持两种格式:
/// 1. 字符串格式: user_xxx_account__session_0b4445e1-f5be-49e1-87ce-62bbc28ad705
/// 2. JSON 格式: {"device_id":"...","account_uuid":"...","session_id":"UUID"}
///
/// 提取 session UUID 作为 conversationId
fn extract_session_id(user_id: &str) -> Option<String> {
    // 先尝试 JSON 解析
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(user_id) {
        if let Some(session_id) = json.get("session_id").and_then(|v| v.as_str()) {
            if is_valid_uuid(session_id) {
                return Some(session_id.to_string());
            }
        }
    }

    // 回退到字符串格式: 查找 "session_" 后面的内容
    if let Some(pos) = user_id.find("session_") {
        let session_part = &user_id[pos + 8..]; // "session_" 长度为 8
        if session_part.len() >= 36 {
            let uuid_str = &session_part[..36];
            if is_valid_uuid(uuid_str) {
                return Some(uuid_str.to_string());
            }
        }
    }
    None
}

/// 简单验证 UUID 格式（36 字符，包含 4 个连字符）
fn is_valid_uuid(s: &str) -> bool {
    s.len() == 36 && s.chars().filter(|c| *c == '-').count() == 4
}

/// 收集历史消息中使用的所有工具名称
fn collect_history_tool_names(history: &[Message]) -> Vec<String> {
    let mut tool_names = Vec::new();

    for msg in history {
        if let Message::Assistant(assistant_msg) = msg {
            if let Some(ref tool_uses) = assistant_msg.assistant_response_message.tool_uses {
                for tool_use in tool_uses {
                    if !tool_names.contains(&tool_use.name) {
                        tool_names.push(tool_use.name.clone());
                    }
                }
            }
        }
    }

    tool_names
}

/// 为历史中使用但不在 tools 列表中的工具创建占位符定义
/// Kiro API 要求：历史消息中引用的工具必须在 currentMessage.tools 中有定义
fn create_placeholder_tool(name: &str) -> Tool {
    Tool {
        tool_specification: ToolSpecification {
            name: name.to_string(),
            description: "Tool used in conversation history".to_string(),
            input_schema: InputSchema::from_json(serde_json::json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": true
            })),
        },
    }
}

/// 将 Anthropic 请求转换为 Kiro 请求
pub fn convert_request(req: &MessagesRequest) -> Result<ConversionResult, ConversionError> {
    // 1. 映射模型
    let model_id = map_model(&req.model)
        .ok_or_else(|| ConversionError::UnsupportedModel(req.model.clone()))?;

    // 2. 检查消息列表
    if req.messages.is_empty() {
        return Err(ConversionError::EmptyMessages);
    }

    // 2.5. 预处理 prefill：如果末尾是 assistant，静默丢弃并截断到最后一条 user
    // Claude 4.x 已弃用 assistant prefill，Kiro API 也不支持
    let messages: &[_] = if req.messages.last().is_some_and(|m| m.role != "user") {
        tracing::info!("检测到末尾 assistant 消息（prefill），静默丢弃");
        let last_user_idx = req
            .messages
            .iter()
            .rposition(|m| m.role == "user")
            .ok_or(ConversionError::EmptyMessages)?;
        &req.messages[..=last_user_idx]
    } else {
        &req.messages
    };

    // 3. 生成会话 ID 和代理 ID
    // 优先从 metadata.user_id 中提取 session UUID 作为 conversationId
    let conversation_id = req
        .metadata
        .as_ref()
        .and_then(|m| m.user_id.as_ref())
        .and_then(|user_id| extract_session_id(user_id))
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let agent_continuation_id = Uuid::new_v4().to_string();

    // 4. 确定触发类型
    let chat_trigger_type = determine_chat_trigger_type(req);

    // 5. 处理最后一条消息作为 current_message（经过 prefill 预处理，末尾必为 user）
    let last_message = messages.last().unwrap();
    let (text_content, images, tool_results) = process_message_content(&last_message.content)?;

    // 6. 转换工具定义（超长名称自动缩短并记录映射）
    let mut tool_name_map = HashMap::new();
    let mut tools = convert_tools(&req.tools, &mut tool_name_map);

    // 7. 构建历史消息（需要先构建，以便收集历史中使用的工具）
    let mut history = build_history(req, messages, &model_id, &mut tool_name_map)?;

    // 8. 验证并过滤 tool_use/tool_result 配对
    // 移除孤立的 tool_result（没有对应的 tool_use）
    // 同时返回孤立的 tool_use_id 集合，用于后续清理
    let (validated_tool_results, orphaned_tool_use_ids) =
        validate_tool_pairing(&history, &tool_results);

    // 9. 从历史中移除孤立的 tool_use（Kiro API 要求 tool_use 必须有对应的 tool_result）
    remove_orphaned_tool_uses(&mut history, &orphaned_tool_use_ids);

    // 10. 收集历史中使用的工具名称，为缺失的工具生成占位符定义
    // Kiro API 要求：历史消息中引用的工具必须在 tools 列表中有定义
    // 注意：Kiro 匹配工具名称时忽略大小写，所以这里也需要忽略大小写比较
    let history_tool_names = collect_history_tool_names(&history);
    let existing_tool_names: std::collections::HashSet<_> = tools
        .iter()
        .map(|t| t.tool_specification.name.to_lowercase())
        .collect();

    for tool_name in history_tool_names {
        if !existing_tool_names.contains(&tool_name.to_lowercase()) {
            tools.push(create_placeholder_tool(&tool_name));
        }
    }

    // 11. 构建 UserInputMessageContext
    let mut context = UserInputMessageContext::new();
    if !tools.is_empty() {
        context = context.with_tools(tools);
    }
    if !validated_tool_results.is_empty() {
        context = context.with_tool_results(validated_tool_results);
    }

    // 12. 构建当前消息
    // 保留文本内容，即使有工具结果也不丢弃用户文本
    let content = text_content;

    let mut user_input = UserInputMessage::new(content, &model_id)
        .with_context(context)
        .with_origin("AI_EDITOR");

    if !images.is_empty() {
        user_input = user_input.with_images(images);
    }

    let current_message = CurrentMessage::new(user_input);

    // 13. 构建 ConversationState
    let root_conversation_id = if conversation_id.starts_with("sess_") {
        conversation_id.clone()
    } else {
        format!("sess_{conversation_id}")
    };
    let conversation_state = ConversationState::new(conversation_id)
        .with_root_conversation_id(root_conversation_id)
        .with_agent_continuation_id(agent_continuation_id)
        .with_agent_task_type("vibe")
        .with_chat_trigger_type(chat_trigger_type)
        .with_current_message(current_message)
        .with_history(history);

    // 14. 根级字段：与官方 Kiro 1.5.49 抓包对齐
    // - agentMode: default-v2（conversationState.agentTaskType 仍为 vibe）
    // - additionalModelRequestFields.reasoning.effort: GPT 必需
    let agent_mode = Some(IDE_AGENT_MODE.to_string());
    let additional_model_request_fields = build_additional_model_request_fields(req, &model_id);

    if !tool_name_map.is_empty() {
        tracing::info!("工具名称映射: {} 个超长名称已缩短", tool_name_map.len());
    }

    Ok(ConversionResult {
        conversation_state,
        tool_name_map,
        agent_mode,
        additional_model_request_fields,
    })
}

/// 构建官方 Kiro 根级 additionalModelRequestFields
///
/// 官方 1.2.4 ListAvailableModels + GenerateAssistantResponse 抓包：
/// - GPT-5.6：`{"reasoning":{"effort":"none|low|medium|high|xhigh|max"}}`，默认 `high`
/// - Claude Opus/Sonnet 4.6+ / 5：`{"output_config":{"effort":"low|medium|high|xhigh|max"}}`
///   - 4.6 无 `xhigh`；4.7 默认 `xhigh`；Opus 5.5 默认 `medium`；其余默认 `high`
/// - Claude 4.5 / Haiku / Sonnet 4：不发送
/// 官方 IDE 把 UI effortLevel 原样写入 schema path，不做数值换算。
fn supports_additional_model_request_fields(model_id: &str) -> bool {
    if is_gpt_upstream_model(model_id) {
        return true;
    }
    let lower = model_id.to_ascii_lowercase();
    if !(lower.starts_with("claude-sonnet-") || lower.starts_with("claude-opus-")) {
        return false;
    }
    parse_claude_family_version(model_id)
        .is_some_and(|(major, minor)| major > 4 || (major == 4 && minor >= 6))
}

const GPT_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
const CLAUDE_46_EFFORTS: &[&str] = &["low", "medium", "high", "max"];
const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

fn allowed_efforts(model_id: &str) -> &'static [&'static str] {
    if is_gpt_upstream_model(model_id) {
        return GPT_EFFORTS;
    }
    match parse_claude_family_version(model_id) {
        Some((4, 6)) => CLAUDE_46_EFFORTS,
        _ => CLAUDE_EFFORTS,
    }
}

fn default_effort_for_model(model_id: &str) -> &'static str {
    if is_gpt_upstream_model(model_id) {
        return "high";
    }
    let is_opus = model_id.to_ascii_lowercase().starts_with("claude-opus-");
    match parse_claude_family_version(model_id) {
        Some((4, 7)) => "xhigh",
        Some((5, 5)) if is_opus => "medium",
        _ => "high",
    }
}

fn normalize_effort_token(raw: &str) -> Option<&'static str> {
    let compact = raw.trim().to_ascii_lowercase().replace('_', "-");
    match compact.as_str() {
        "none" | "off" | "disabled" | "minimal" => Some("none"),
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "x-high" | "extra-high" | "extra" => Some("xhigh"),
        "max" | "maximum" => Some("max"),
        _ => None,
    }
}

fn clamp_effort(effort: &str, allowed: &[&str], default: &str) -> String {
    if allowed.contains(&effort) {
        return effort.to_string();
    }
    if effort == "none" && allowed.contains(&"low") {
        return "low".to_string();
    }
    if effort == "xhigh" && allowed.contains(&"max") {
        return "max".to_string();
    }
    default.to_string()
}

fn build_additional_model_request_fields(
    req: &MessagesRequest,
    model_id: &str,
) -> Option<serde_json::Value> {
    if !supports_additional_model_request_fields(model_id) {
        return None;
    }

    let effort = resolve_effort(req, model_id);

    if is_gpt_upstream_model(model_id) {
        return Some(serde_json::json!({
            "reasoning": {
                "effort": effort
            }
        }));
    }

    Some(serde_json::json!({
        "output_config": {
            "effort": effort
        }
    }))
}

fn effort_token(cfg: Option<&crate::anthropic::types::OutputConfig>) -> Option<&str> {
    cfg.map(|c| c.effort.as_str())
        .map(str::trim)
        .filter(|e| !e.is_empty())
}

fn payload_effort<'a>(req: &'a MessagesRequest, model_id: &str) -> Option<&'a str> {
    let output = effort_token(req.output_config.as_ref());
    let reasoning = effort_token(req.reasoning.as_ref());
    if is_gpt_upstream_model(model_id) {
        reasoning.or(output)
    } else {
        output.or(reasoning)
    }
}

fn resolve_effort(req: &MessagesRequest, model_id: &str) -> String {
    let default = default_effort_for_model(model_id);
    let allowed = allowed_efforts(model_id);
    let requested = payload_effort(req, model_id)
        .and_then(normalize_effort_token)
        .or_else(|| {
            req.thinking.as_ref().and_then(|t| {
                if t.thinking_type == "disabled" {
                    Some(if is_gpt_upstream_model(model_id) {
                        "none"
                    } else {
                        "low"
                    })
                } else if t.is_enabled() {
                    Some(default)
                } else {
                    None
                }
            })
        })
        .unwrap_or(default);

    clamp_effort(requested, allowed, default)
}

/// 确定聊天触发类型
/// "AUTO" 模式可能会导致 400 Bad Request 错误
fn determine_chat_trigger_type(_req: &MessagesRequest) -> String {
    "MANUAL".to_string()
}

/// Claude Code 在 assistant 空响应/thinking 异常时注入的续写占位。
/// 对 GPT 上游毫无意义，还会污染 history 并放大死循环。
fn is_no_content_placeholder(text: &str) -> bool {
    text.trim() == "(no content)"
}

/// 处理消息内容，提取文本、图片和工具结果
fn process_message_content(
    content: &serde_json::Value,
) -> Result<(String, Vec<KiroImage>, Vec<ToolResult>), ConversionError> {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();
    let mut tool_results = Vec::new();

    match content {
        serde_json::Value::String(s) => {
            if !is_no_content_placeholder(s) {
                text_parts.push(s.clone());
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Ok(block) = serde_json::from_value::<ContentBlock>(item.clone()) {
                    match block.block_type.as_str() {
                        "text" => {
                            if let Some(text) = block.text {
                                if !is_no_content_placeholder(&text) {
                                    text_parts.push(text);
                                }
                            }
                        }
                        "image" => {
                            if let Some(source) = block.source {
                                if let Some(format) = get_image_format(&source.media_type) {
                                    images.push(KiroImage::from_base64(format, source.data));
                                }
                            }
                        }
                        "tool_result" => {
                            if let Some(tool_use_id) = block.tool_use_id {
                                let result_content = extract_tool_result_content(&block.content);
                                let is_error = block.is_error.unwrap_or(false);

                                let mut result = if is_error {
                                    ToolResult::error(&tool_use_id, result_content)
                                } else {
                                    ToolResult::success(&tool_use_id, result_content)
                                };
                                result.status =
                                    Some(if is_error { "error" } else { "success" }.to_string());

                                tool_results.push(result);
                            }
                        }
                        "tool_use" => {
                            // tool_use 在 assistant 消息中处理，这里忽略
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }

    Ok((text_parts.join("\n"), images, tool_results))
}

/// 从 media_type 获取图片格式
fn get_image_format(media_type: &str) -> Option<String> {
    match media_type {
        "image/jpeg" => Some("jpeg".to_string()),
        "image/png" => Some("png".to_string()),
        "image/gif" => Some("gif".to_string()),
        "image/webp" => Some("webp".to_string()),
        _ => None,
    }
}

/// 提取工具结果内容
fn extract_tool_result_content(content: &Option<serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(arr)) => {
            let mut parts = Vec::new();
            for item in arr {
                if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                    parts.push(text.to_string());
                }
            }
            parts.join("\n")
        }
        Some(v) => v.to_string(),
        None => String::new(),
    }
}

/// 验证并过滤 tool_use/tool_result 配对（按实例计数，允许 ID 复用）
///
/// GPT 上游会复用短 toolUseId（如 `call_2`），同一 ID 可在多轮中出现多次。
/// 因此不能用全局 HashSet 判重，必须按“未配对实例计数”匹配。
///
/// 规则：
/// - 历史中出现一次 tool_use 增加一个未配对计数
/// - 历史中出现一次 tool_result 消耗一个未配对计数
/// - 当前 tool_result 仅当仍有未配对实例时保留
/// - 返回剩余未配对计数，供 `remove_orphaned_tool_uses` 按实例移除
///
/// # Returns
/// 元组：(过滤后的 tool_result 列表, 仍未配对的 tool_use_id 计数)
fn validate_tool_pairing(
    history: &[Message],
    tool_results: &[ToolResult],
) -> (Vec<ToolResult>, std::collections::HashMap<String, usize>) {
    use std::collections::HashMap;

    // id -> 当前尚未被 result 配对的 tool_use 实例数
    let mut unpaired_counts: HashMap<String, usize> = HashMap::new();

    for msg in history {
        match msg {
            Message::Assistant(assistant_msg) => {
                if let Some(ref tool_uses) = assistant_msg.assistant_response_message.tool_uses {
                    for tool_use in tool_uses {
                        *unpaired_counts
                            .entry(tool_use.tool_use_id.clone())
                            .or_insert(0) += 1;
                    }
                }
            }
            Message::User(user_msg) => {
                for result in &user_msg
                    .user_input_message
                    .user_input_message_context
                    .tool_results
                {
                    match unpaired_counts.get_mut(&result.tool_use_id) {
                        Some(count) if *count > 0 => {
                            *count -= 1;
                            if *count == 0 {
                                // 清理零计数，便于后续 is_empty 判断
                                // 但同一 id 后面还可能再次出现 tool_use，保留 entry 更简单：
                                // 这里仅减到 0，不 remove 也没问题。
                            }
                        }
                        _ => {
                            tracing::warn!(
                                "历史中存在无法匹配 tool_use 的 tool_result，tool_use_id={}",
                                result.tool_use_id
                            );
                        }
                    }
                }
            }
        }
    }

    // 清理计数为 0 的 key，避免误报
    unpaired_counts.retain(|_, count| *count > 0);

    let mut filtered_results = Vec::new();

    for result in tool_results {
        match unpaired_counts.get_mut(&result.tool_use_id) {
            Some(count) if *count > 0 => {
                filtered_results.push(result.clone());
                *count -= 1;
            }
            Some(_) | None => {
                // 没有剩余未配对实例：要么从未出现，要么该实例已在历史/当前中被配对过
                tracing::warn!(
                    "跳过无法匹配的 tool_result：无未配对 tool_use 实例，tool_use_id={}",
                    result.tool_use_id
                );
            }
        }
    }

    unpaired_counts.retain(|_, count| *count > 0);

    for (orphaned_id, count) in &unpaired_counts {
        tracing::warn!(
            "检测到孤立的 tool_use：找不到对应的 tool_result，将从历史中移除，tool_use_id={} count={}",
            orphaned_id,
            count
        );
    }

    (filtered_results, unpaired_counts)
}

/// 从历史消息中按实例计数移除孤立的 tool_use
///
/// Kiro API 要求每个 tool_use 必须有对应的 tool_result，否则返回 400 Bad Request。
/// 对同一 tool_use_id 可出现多次的场景（GPT `call_N` 复用），只移除仍未配对的实例，
/// 并优先移除历史末尾的实例（最新一轮未配对调用）。
///
/// # Arguments
/// * `history` - 可变的历史消息列表
/// * `orphaned_counts` - 仍未配对的 tool_use_id 计数
fn remove_orphaned_tool_uses(
    history: &mut [Message],
    orphaned_counts: &std::collections::HashMap<String, usize>,
) {
    if orphaned_counts.is_empty() {
        return;
    }

    let mut remaining = orphaned_counts.clone();

    // 从后往前移除，优先清理最新一轮的未配对 tool_use
    for msg in history.iter_mut().rev() {
        if let Message::Assistant(assistant_msg) = msg {
            if let Some(ref mut tool_uses) = assistant_msg.assistant_response_message.tool_uses {
                let original_len = tool_uses.len();
                let mut kept = Vec::with_capacity(tool_uses.len());

                // 同一消息内部也从后往前决定是否移除
                for tool_use in tool_uses.drain(..).rev() {
                    match remaining.get_mut(&tool_use.tool_use_id) {
                        Some(count) if *count > 0 => {
                            *count -= 1;
                            // drop this orphaned instance
                        }
                        _ => kept.push(tool_use),
                    }
                }
                kept.reverse();
                *tool_uses = kept;

                if tool_uses.is_empty() {
                    assistant_msg.assistant_response_message.tool_uses = None;
                } else if tool_uses.len() != original_len {
                    tracing::debug!(
                        "从 assistant 消息中移除了 {} 个孤立的 tool_use",
                        original_len - tool_uses.len()
                    );
                }
            }
        }

        if remaining.values().all(|c| *c == 0) {
            break;
        }
    }
}

/// Kiro API 工具名称最大长度限制
const TOOL_NAME_MAX_LEN: usize = 63;

/// 生成确定性短名称：截断前缀 + "_" + 8 位 SHA256 hex
fn shorten_tool_name(name: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    let hash_hex = format!("{:x}", hasher.finalize());
    let hash_suffix = &hash_hex[..8];
    // 54 prefix + 1 underscore + 8 hash = 63
    let prefix_max = TOOL_NAME_MAX_LEN - 1 - 8;
    let prefix = match name.char_indices().nth(prefix_max) {
        Some((idx, _)) => &name[..idx],
        None => name,
    };
    format!("{}_{}", prefix, hash_suffix)
}

/// 如果名称超长则缩短，并记录映射（short → original）
fn map_tool_name(name: &str, tool_name_map: &mut HashMap<String, String>) -> String {
    if name.len() <= TOOL_NAME_MAX_LEN {
        return name.to_string();
    }
    let short = shorten_tool_name(name);
    tool_name_map.insert(short.clone(), name.to_string());
    short
}

/// 转换工具定义
fn convert_tools(
    tools: &Option<Vec<super::types::Tool>>,
    tool_name_map: &mut HashMap<String, String>,
) -> Vec<Tool> {
    let Some(tools) = tools else {
        return Vec::new();
    };

    tools
        .iter()
        .map(|t| {
            let mut description = t.description.clone();

            // 对 Write/Edit 工具追加自定义描述后缀
            let suffix = match t.name.as_str() {
                "Write" => WRITE_TOOL_DESCRIPTION_SUFFIX,
                "Edit" => EDIT_TOOL_DESCRIPTION_SUFFIX,
                _ => "",
            };
            if !suffix.is_empty() {
                description.push('\n');
                description.push_str(suffix);
            }

            // 限制描述长度为 10000 字符（安全截断 UTF-8，单次遍历）
            let description = match description.char_indices().nth(10000) {
                Some((idx, _)) => description[..idx].to_string(),
                None => description,
            };

            Tool {
                tool_specification: ToolSpecification {
                    name: map_tool_name(&t.name, tool_name_map),
                    description,
                    input_schema: InputSchema::from_json(normalize_json_schema(serde_json::json!(
                        t.input_schema
                    ))),
                },
            }
        })
        .collect()
}

/// 生成thinking标签前缀
fn generate_thinking_prefix(req: &MessagesRequest) -> Option<String> {
    if let Some(t) = &req.thinking {
        if t.thinking_type == "enabled" {
            return Some(format!(
                "<thinking_mode>enabled</thinking_mode><max_thinking_length>{}</max_thinking_length>",
                t.budget_tokens
            ));
        } else if t.thinking_type == "adaptive" {
            let effort = req
                .output_config
                .as_ref()
                .map(|c| c.effort.as_str())
                .unwrap_or("high");
            return Some(format!(
                "<thinking_mode>adaptive</thinking_mode><thinking_effort>{}</thinking_effort>",
                effort
            ));
        }
    }
    None
}

/// 检查内容是否已包含thinking标签
fn has_thinking_tags(content: &str) -> bool {
    content.contains("<thinking_mode>") || content.contains("<max_thinking_length>")
}

/// 构建历史消息
///
/// # Arguments
/// * `req` - 原始请求，用于读取 `system`、`thinking` 等配置字段
/// * `messages` - 经过 prefill 预处理的消息切片，末尾必定是 user 消息。
///   注意：该切片与 `req.messages` 可能不同（prefill 时会截断末尾的 assistant 消息），
///   调用方应始终使用此参数而非 `req.messages`。
/// * `model_id` - 已映射的 Kiro 模型 ID
fn build_history(
    req: &MessagesRequest,
    messages: &[super::types::Message],
    model_id: &str,
    tool_name_map: &mut HashMap<String, String>,
) -> Result<Vec<Message>, ConversionError> {
    let mut history = Vec::new();

    // 生成thinking前缀（如果需要）
    let thinking_prefix = generate_thinking_prefix(req);

    // 1. 处理系统消息
    if let Some(ref system) = req.system {
        let system_content: String = system
            .iter()
            .map(|s| s.text.clone())
            .collect::<Vec<_>>()
            .join("\n");

        if !system_content.is_empty() {
            // 追加分块写入策略到系统消息
            let system_content = format!("{}\n{}", system_content, SYSTEM_CHUNKED_POLICY);

            // 注入thinking标签到系统消息最前面（如果需要且不存在）
            let final_content = if let Some(ref prefix) = thinking_prefix {
                if !has_thinking_tags(&system_content) {
                    format!("{}\n{}", prefix, system_content)
                } else {
                    system_content
                }
            } else {
                system_content
            };

            // 系统消息作为 user + assistant 配对
            let user_msg = HistoryUserMessage::new(final_content, model_id);
            history.push(Message::User(user_msg));

            let assistant_msg = HistoryAssistantMessage::new("I will follow these instructions.");
            history.push(Message::Assistant(assistant_msg));
        }
    } else if let Some(ref prefix) = thinking_prefix {
        // 没有系统消息但有thinking配置，插入新的系统消息
        let user_msg = HistoryUserMessage::new(prefix.clone(), model_id);
        history.push(Message::User(user_msg));

        let assistant_msg = HistoryAssistantMessage::new("I will follow these instructions.");
        history.push(Message::Assistant(assistant_msg));
    }

    // 2. 处理常规消息历史
    // 最后一条消息作为 currentMessage，不加入历史
    // 经过 prefill 预处理后，messages 末尾必定是 user，故直接截掉最后一条即可
    let history_end_index = messages.len().saturating_sub(1);

    // 收集并配对消息
    let mut user_buffer: Vec<&super::types::Message> = Vec::new();
    let mut assistant_buffer: Vec<&super::types::Message> = Vec::new();

    for i in 0..history_end_index {
        let msg = &messages[i];

        if msg.role == "user" {
            // 先处理累积的 assistant 消息
            if !assistant_buffer.is_empty() {
                let merged = merge_assistant_messages(&assistant_buffer, model_id, tool_name_map)?;
                history.push(Message::Assistant(merged));
                assistant_buffer.clear();
            }
            user_buffer.push(msg);
        } else if msg.role == "assistant" {
            // 先处理累积的 user 消息
            if !user_buffer.is_empty() {
                let merged_user = merge_user_messages(&user_buffer, model_id)?;
                history.push(Message::User(merged_user));
                user_buffer.clear();
            }
            // 累积 assistant 消息（支持连续多条）
            assistant_buffer.push(msg);
        }
    }

    // 处理末尾累积的 assistant 消息
    if !assistant_buffer.is_empty() {
        let merged = merge_assistant_messages(&assistant_buffer, model_id, tool_name_map)?;
        history.push(Message::Assistant(merged));
    }

    // 处理结尾的孤立 user 消息
    if !user_buffer.is_empty() {
        let merged_user = merge_user_messages(&user_buffer, model_id)?;
        history.push(Message::User(merged_user));

        // 自动配对一个 "OK" 的 assistant 响应
        let auto_assistant = HistoryAssistantMessage::new("OK");
        history.push(Message::Assistant(auto_assistant));
    }

    Ok(history)
}

/// 合并多个 user 消息
fn merge_user_messages(
    messages: &[&super::types::Message],
    model_id: &str,
) -> Result<HistoryUserMessage, ConversionError> {
    let mut content_parts = Vec::new();
    let mut all_images = Vec::new();
    let mut all_tool_results = Vec::new();

    for msg in messages {
        let (text, images, tool_results) = process_message_content(&msg.content)?;
        if !text.is_empty() {
            content_parts.push(text);
        }
        all_images.extend(images);
        all_tool_results.extend(tool_results);
    }

    let content = content_parts.join("\n");
    // 保留文本内容，即使有工具结果也不丢弃用户文本
    let mut user_msg = UserMessage::new(&content, model_id);

    if !all_images.is_empty() {
        user_msg = user_msg.with_images(all_images);
    }

    if !all_tool_results.is_empty() {
        let mut ctx = UserInputMessageContext::new();
        ctx = ctx.with_tool_results(all_tool_results);
        user_msg = user_msg.with_context(ctx);
    }

    Ok(HistoryUserMessage {
        user_input_message: user_msg,
    })
}

/// 转换 assistant 消息
fn convert_assistant_message(
    msg: &super::types::Message,
    model_id: &str,
    tool_name_map: &mut HashMap<String, String>,
) -> Result<HistoryAssistantMessage, ConversionError> {
    let mut thinking_content = String::new();
    let mut text_content = String::new();
    let mut tool_uses = Vec::new();
    let mut reasoning_signature: Option<String> = None;

    match &msg.content {
        serde_json::Value::String(s) => {
            text_content = s.clone();
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Ok(block) = serde_json::from_value::<ContentBlock>(item.clone()) {
                    match block.block_type.as_str() {
                        "thinking" => {
                            if let Some(thinking) = block.thinking {
                                thinking_content.push_str(&thinking);
                            }
                            // 保留 thinking signature，用于 GPT 上游 reasoning 回灌
                            if let Some(sig) = block.signature {
                                if !sig.trim().is_empty() {
                                    reasoning_signature = Some(sig);
                                }
                            }
                        }
                        "text" => {
                            if let Some(text) = block.text {
                                text_content.push_str(&text);
                            }
                        }
                        "tool_use" => {
                            if let (Some(id), Some(name)) = (block.id, block.name) {
                                let input = block.input.unwrap_or(serde_json::json!({}));
                                let mapped_name = map_tool_name(&name, tool_name_map);
                                tool_uses
                                    .push(ToolUseEntry::new(id, mapped_name).with_input(input));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }

    // GPT / Claude 1.0.138+：有 signature 时 thinking 走 reasoningContent，content 仅保留可见文本。
    // 旧 Claude 路径（无 signature）仍把 thinking 嵌进 content 的 <thinking> 标签。
    //
    // - GPT：无 signature 时若客户端带了 thinking 文案，仍尽量附上。
    // - Claude：官方 1.0.138 Opus 4.8 多轮 history 必须带 reasoningContent.signature，
    //   不能再塞 <thinking> 进 content（否则延迟抖动/不稳定）。
    let is_gpt = is_gpt_upstream_model(model_id);
    let use_reasoning_field = if is_gpt {
        reasoning_signature.is_some() || !thinking_content.trim().is_empty()
    } else {
        reasoning_signature.is_some()
    };

    let final_content = if use_reasoning_field {
        // 官方 history：tool-only 轮 content 就是 ""（不是空格）。
        // 见 data/runtime...16_04_49.har（opus-4.8）与 gpt56_v138 抓包。
        text_content
    } else if !thinking_content.is_empty() {
        // 组合 thinking 和 text 内容
        // 格式: <thinking>思考内容</thinking>\n\ntext内容
        if !text_content.is_empty() {
            format!(
                "<thinking>{}</thinking>\n\n{}",
                thinking_content, text_content
            )
        } else {
            format!("<thinking>{}</thinking>", thinking_content)
        }
    } else if text_content.is_empty() && !tool_uses.is_empty() {
        // 官方 Claude/GPT tool-only 轮均为空字符串
        String::new()
    } else {
        text_content
    };

    let mut assistant = AssistantMessage::new(final_content);
    if !tool_uses.is_empty() {
        assistant = assistant.with_tool_uses(tool_uses);
    }
    if use_reasoning_field {
        // GPT 回灌时常见 `...` 占位；Claude 官方回灌真实 reasoning 文本 + signature。
        let reasoning_text = if is_gpt {
            match thinking_content.trim() {
                "" | "Completed." | "Done." => "...".to_string(),
                other => other.to_string(),
            }
        } else {
            thinking_content
        };
        let sig = reasoning_signature.unwrap_or_default();
        if !sig.is_empty() {
            assistant =
                assistant.with_reasoning_content(ReasoningContent::new(reasoning_text, sig));
        }
    }

    Ok(HistoryAssistantMessage {
        assistant_response_message: assistant,
    })
}

/// 合并多个连续的 assistant 消息为一条
/// 用于处理网络不稳定时产生的连续 assistant 消息（Issue #79）
fn merge_assistant_messages(
    messages: &[&super::types::Message],
    model_id: &str,
    tool_name_map: &mut HashMap<String, String>,
) -> Result<HistoryAssistantMessage, ConversionError> {
    assert!(!messages.is_empty());
    if messages.len() == 1 {
        return convert_assistant_message(messages[0], model_id, tool_name_map);
    }

    let mut all_tool_uses: Vec<ToolUseEntry> = Vec::new();
    let mut content_parts: Vec<String> = Vec::new();
    // 合并时保留最后一条非空 reasoning（GPT 上游要求）
    let mut reasoning_content: Option<ReasoningContent> = None;

    for msg in messages {
        let converted = convert_assistant_message(msg, model_id, tool_name_map)?;
        let am = converted.assistant_response_message;
        if !am.content.trim().is_empty() {
            content_parts.push(am.content);
        }
        if let Some(tus) = am.tool_uses {
            all_tool_uses.extend(tus);
        }
        if am.reasoning_content.is_some() {
            reasoning_content = am.reasoning_content;
        }
    }

    // 官方 1.0.138 history：tool-only 轮 content 为空串，不再用空格占位。
    let content = content_parts.join("\n\n");

    let mut assistant = AssistantMessage::new(content);
    if !all_tool_uses.is_empty() {
        assistant = assistant.with_tool_uses(all_tool_uses);
    }
    if let Some(rc) = reasoning_content {
        assistant = assistant.with_reasoning_content(rc);
    }
    Ok(HistoryAssistantMessage {
        assistant_response_message: assistant,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_map_model_sonnet() {
        assert_eq!(
            map_model("claude-sonnet-4-20250514"),
            Some("claude-sonnet-4-20250514".to_string())
        );
        assert_eq!(
            map_model("claude-3-5-sonnet-20241022"),
            Some("claude-3-5-sonnet-20241022".to_string())
        );
    }

    #[test]
    fn test_map_model_opus() {
        assert_eq!(
            map_model("claude-opus-4-20250514"),
            Some("claude-opus-4-20250514".to_string())
        );
    }

    #[test]
    fn test_map_model_haiku() {
        assert_eq!(
            map_model("claude-haiku-4-20250514"),
            Some("claude-haiku-4-20250514".to_string())
        );
    }

    #[test]
    fn test_map_model_unsupported() {
        assert!(map_model("gpt-4").is_none());
        assert!(map_model("gpt-4o").is_none());
        assert!(map_model("o1-preview").is_none());
    }

    #[test]
    fn test_convert_request_kimi_k3() {
        for model in ["kimi-k3", "KIMI-K3"] {
            let req: MessagesRequest = serde_json::from_value(serde_json::json!({
                "model": model,
                "max_tokens": 1024,
                "messages": [
                    {"role": "user", "content": "Hello"},
                    {"role": "assistant", "content": "Hi"},
                    {"role": "user", "content": "Continue"}
                ]
            }))
            .unwrap();
            let result = convert_request(&req).expect("Kimi K3 should be supported");
            let state = serde_json::to_value(&result.conversation_state).unwrap();
            assert_eq!(
                state["currentMessage"]["userInputMessage"]["modelId"],
                "kimi-k3"
            );
            assert_eq!(state["history"][0]["userInputMessage"]["modelId"], "kimi-k3");
            assert!(result.additional_model_request_fields.is_none());
        }
        assert!(map_model("kimi-k3-unknown").is_none());
    }

    #[test]
    fn test_lookup_max_input_tokens_kimi_k3() {
        let models = vec![remote_model("kimi-k3", Some(256_000))];
        assert_eq!(resolve_max_input_tokens("KIMI-K3", Some(&models)), 256_000);
    }

    #[test]
    fn test_map_model_gpt_5_6() {
        assert_eq!(map_model("gpt-5.6-luna"), Some("gpt-5.6-luna".to_string()));
        assert_eq!(map_model("gpt-5.6"), Some("gpt-5.6-luna".to_string()));
        assert_eq!(map_model("gpt-5-6-luna"), Some("gpt-5.6-luna".to_string()));
        assert_eq!(map_model("gpt-5-6"), Some("gpt-5.6-luna".to_string()));
        assert_eq!(map_model("GPT-5.6-LUNA"), Some("gpt-5.6-luna".to_string()));
        assert_eq!(map_model("gpt-5.6-sol"), Some("gpt-5.6-sol".to_string()));
        assert_eq!(map_model("gpt-5-6-sol"), Some("gpt-5.6-sol".to_string()));
        assert_eq!(
            map_model("gpt-5.6-terra"),
            Some("gpt-5.6-terra".to_string())
        );
        assert_eq!(
            map_model("GPT-5.6-TERRA"),
            Some("gpt-5.6-terra".to_string())
        );
        assert!(is_gpt_upstream_model("gpt-5.6-luna"));
        assert!(is_gpt_upstream_model("gpt-5.6-sol"));
        assert!(is_gpt_upstream_model("gpt-5.6-terra"));
        assert!(is_gpt_model_id("gpt-5.6-luna"));
    }

    #[test]
    fn test_claude_model_id_compatibility() {
        assert_eq!(
            claude_upstream_to_legacy_id("claude-opus-4.7"),
            "claude-opus-4-7"
        );
        assert_eq!(
            claude_upstream_to_legacy_id("claude-sonnet-4.6"),
            "claude-sonnet-4-6"
        );
        assert_eq!(
            claude_legacy_to_upstream_id("claude-opus-4-7"),
            "claude-opus-4.7"
        );
        assert_eq!(
            claude_legacy_to_upstream_id("claude-sonnet-4-6"),
            "claude-sonnet-4.6"
        );
        assert_eq!(
            map_model("claude-opus-4-7"),
            Some("claude-opus-4.7".to_string())
        );
        assert_eq!(
            map_model("claude-opus-4.7"),
            Some("claude-opus-4.7".to_string())
        );
        assert_eq!(
            map_model("claude-opus-5"),
            Some("claude-opus-5".to_string())
        );
        assert_eq!(
            map_model("claude-sonnet-5"),
            Some("claude-sonnet-5".to_string())
        );
        assert_eq!(get_context_window_size("claude-opus-5"), 1_000_000);
        assert_eq!(get_context_window_size("claude-sonnet-4.5"), 200_000);
    }

    fn remote_model(id: &str, max_input: Option<i64>) -> RemoteModelInfo {
        let mut value = serde_json::json!({ "modelId": id });
        if let Some(tokens) = max_input {
            value["tokenLimits"] = serde_json::json!({ "maxInputTokens": tokens });
        }
        serde_json::from_value(value).expect("remote model fixture")
    }

    #[test]
    fn test_lookup_max_input_tokens_maps_gpt_alias() {
        let models = vec![remote_model("gpt-5.6-luna", Some(272_000))];
        assert_eq!(lookup_max_input_tokens("gpt-5.6", &models), Some(272_000));
        assert_eq!(
            lookup_max_input_tokens("gpt-5.6-luna", &models),
            Some(272_000)
        );
    }

    #[test]
    fn test_lookup_max_input_tokens_maps_claude_legacy_id() {
        let models = vec![remote_model("claude-opus-4.8", Some(1_000_000))];
        assert_eq!(
            lookup_max_input_tokens("claude-opus-4-8", &models),
            Some(1_000_000)
        );
    }

    #[test]
    fn test_resolve_max_input_tokens_prefers_upstream_and_falls_back() {
        let models = vec![remote_model("gpt-5.6-luna", Some(300_000))];
        assert_eq!(resolve_max_input_tokens("gpt-5.6", Some(&models)), 300_000);
        assert_eq!(
            resolve_max_input_tokens("gpt-5.6-luna", None),
            get_context_window_size("gpt-5.6-luna")
        );
        assert_eq!(
            resolve_max_input_tokens("gpt-5.6-sol", Some(&models)),
            get_context_window_size("gpt-5.6-sol")
        );
        assert_eq!(
            resolve_max_input_tokens("gpt-5.6-luna", Some(&[remote_model("gpt-5.6-luna", None)])),
            get_context_window_size("gpt-5.6-luna")
        );
    }

    #[test]
    fn test_exceeds_context_window() {
        assert!(exceeds_context_window(272_000, 272_000));
        assert!(exceeds_context_window(272_001, 272_000));
        assert!(!exceeds_context_window(271_999, 272_000));
        assert!(!exceeds_context_window(100, 0));
        assert!(!exceeds_context_window(100, -1));
    }

    #[test]
    fn test_claude_model_id_compatibility_does_not_rewrite_dates_or_non_claude() {
        assert_eq!(
            claude_upstream_to_legacy_id("claude-opus-4-20250514"),
            "claude-opus-4-20250514"
        );
        assert_eq!(
            claude_legacy_to_upstream_id("claude-opus-4-20250514"),
            "claude-opus-4-20250514"
        );
        assert_eq!(claude_upstream_to_legacy_id("gpt-4.1"), "gpt-4.1");
        assert_eq!(claude_legacy_to_upstream_id("gpt-4-1"), "gpt-4-1");
    }

    #[test]
    fn test_determine_chat_trigger_type() {
        // 无工具时返回 MANUAL
        let req = MessagesRequest {
            model: "claude-sonnet-4".to_string(),
            max_tokens: 1024,
            messages: vec![],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            reasoning: None,
            metadata: None,
        };
        assert_eq!(determine_chat_trigger_type(&req), "MANUAL");
    }

    #[test]
    fn test_collect_history_tool_names() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 创建包含工具使用的历史消息
        let mut assistant_msg = AssistantMessage::new("I'll read the file.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
            ToolUseEntry::new("tool-2", "write")
                .with_input(serde_json::json!({"path": "/out.txt"})),
        ]);

        let history = vec![
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        let tool_names = collect_history_tool_names(&history);
        assert_eq!(tool_names.len(), 2);
        assert!(tool_names.contains(&"read".to_string()));
        assert!(tool_names.contains(&"write".to_string()));
    }

    #[test]
    fn test_create_placeholder_tool() {
        let tool = create_placeholder_tool("my_custom_tool");

        assert_eq!(tool.tool_specification.name, "my_custom_tool");
        assert!(!tool.tool_specification.description.is_empty());

        // 验证 JSON 序列化正确
        let json = serde_json::to_string(&tool).unwrap();
        assert!(json.contains("\"name\":\"my_custom_tool\""));
    }

    #[test]
    fn test_shorten_tool_name_deterministic() {
        let long_name =
            "mcp__some_very_long_server_name__some_very_long_tool_name_that_exceeds_limit";
        assert!(long_name.len() > TOOL_NAME_MAX_LEN);

        let short1 = shorten_tool_name(long_name);
        let short2 = shorten_tool_name(long_name);
        assert_eq!(short1, short2, "相同输入应产生相同的短名称");
        assert!(
            short1.len() <= TOOL_NAME_MAX_LEN,
            "短名称长度应 <= 63，实际 {}",
            short1.len()
        );
    }

    #[test]
    fn test_shorten_tool_name_uniqueness() {
        let name_a = "mcp__server_alpha__tool_name_that_is_very_long_and_exceeds_the_limit_a";
        let name_b = "mcp__server_alpha__tool_name_that_is_very_long_and_exceeds_the_limit_b";
        let short_a = shorten_tool_name(name_a);
        let short_b = shorten_tool_name(name_b);
        assert_ne!(short_a, short_b, "不同输入应产生不同的短名称");
    }

    #[test]
    fn test_map_tool_name_short_passthrough() {
        let mut map = HashMap::new();
        let result = map_tool_name("short_name", &mut map);
        assert_eq!(result, "short_name");
        assert!(map.is_empty(), "短名称不应产生映射");
    }

    #[test]
    fn test_map_tool_name_long_creates_mapping() {
        let mut map = HashMap::new();
        let long_name = "mcp__plugin_very_long_server_name__extremely_long_tool_name_exceeds_63";
        let result = map_tool_name(long_name, &mut map);
        assert!(result.len() <= TOOL_NAME_MAX_LEN);
        assert_eq!(map.get(&result), Some(&long_name.to_string()));
    }

    #[test]
    fn test_tool_name_mapping_in_convert_request() {
        use super::super::types::{Message as AnthropicMessage, Tool as AnthropicTool};

        let long_tool_name =
            "mcp__plugin_very_long_server_name__extremely_long_tool_name_exceeds_63";
        assert!(long_tool_name.len() > TOOL_NAME_MAX_LEN);

        let mut schema = std::collections::HashMap::new();
        schema.insert("type".to_string(), serde_json::json!("object"));
        schema.insert("properties".to_string(), serde_json::json!({}));

        let req = MessagesRequest {
            model: "claude-sonnet-4".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("test"),
            }],
            system: None,
            stream: false,
            tools: Some(vec![AnthropicTool {
                name: long_tool_name.to_string(),
                description: "A test tool".to_string(),
                input_schema: schema,
                tool_type: None,
                max_uses: None,
                cache_control: None,
            }]),
            thinking: None,
            tool_choice: None,
            output_config: None,
            reasoning: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();

        // 应该有映射
        assert_eq!(result.tool_name_map.len(), 1);

        // 映射中的值应该是原始名称
        let (short, original) = result.tool_name_map.iter().next().unwrap();
        assert_eq!(original, long_tool_name);
        assert!(short.len() <= TOOL_NAME_MAX_LEN);

        // Kiro 请求中的工具名应该是短名称
        let tools = &result
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context
            .tools;
        assert_eq!(tools[0].tool_specification.name, *short);
    }

    #[test]
    fn test_tool_name_mapping_in_history() {
        use super::super::types::{Message as AnthropicMessage, Tool as AnthropicTool};

        let long_tool_name =
            "mcp__plugin_very_long_server_name__extremely_long_tool_name_exceeds_63";

        let mut schema = std::collections::HashMap::new();
        schema.insert("type".to_string(), serde_json::json!("object"));
        schema.insert("properties".to_string(), serde_json::json!({}));

        let req = MessagesRequest {
            model: "claude-sonnet-4".to_string(),
            max_tokens: 1024,
            messages: vec![
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!("use the tool"),
                },
                AnthropicMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([
                        {"type": "text", "text": "calling tool"},
                        {"type": "tool_use", "id": "toolu_01", "name": long_tool_name, "input": {}}
                    ]),
                },
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!([
                        {"type": "tool_result", "tool_use_id": "toolu_01", "content": "done"}
                    ]),
                },
            ],
            system: None,
            stream: false,
            tools: Some(vec![AnthropicTool {
                name: long_tool_name.to_string(),
                description: "A test tool".to_string(),
                input_schema: schema,
                tool_type: None,
                max_uses: None,
                cache_control: None,
            }]),
            thinking: None,
            tool_choice: None,
            output_config: None,
            reasoning: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();
        let short_name = result.tool_name_map.iter().next().unwrap().0.clone();

        // 历史中 assistant 消息的 tool_use name 也应该被映射
        let history = &result.conversation_state.history;
        let mut found = false;
        for msg in history {
            if let Message::Assistant(a) = msg {
                if let Some(ref tool_uses) = a.assistant_response_message.tool_uses {
                    for tu in tool_uses {
                        if tu.tool_use_id == "toolu_01" {
                            assert_eq!(tu.name, short_name, "历史中的 tool_use name 应该是短名称");
                            found = true;
                        }
                    }
                }
            }
        }
        assert!(found, "应该在历史中找到 tool_use");
    }

    #[test]
    fn test_history_tools_added_to_tools_list() {
        use super::super::types::Message as AnthropicMessage;

        // 创建一个请求，历史中有工具使用，但 tools 列表为空
        let req = MessagesRequest {
            model: "claude-sonnet-4".to_string(),
            max_tokens: 1024,
            messages: vec![
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!("Read the file"),
                },
                AnthropicMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([
                        {"type": "text", "text": "I'll read the file."},
                        {"type": "tool_use", "id": "tool-1", "name": "read", "input": {"path": "/test.txt"}}
                    ]),
                },
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!([
                        {"type": "tool_result", "tool_use_id": "tool-1", "content": "file content"}
                    ]),
                },
            ],
            stream: false,
            system: None,
            tools: None, // 没有提供工具定义
            tool_choice: None,
            thinking: None,
            output_config: None,
            reasoning: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();

        // 验证 tools 列表中包含了历史中使用的工具的占位符定义
        let tools = &result
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context
            .tools;

        assert!(!tools.is_empty(), "tools 列表不应为空");
        assert!(
            tools.iter().any(|t| t.tool_specification.name == "read"),
            "tools 列表应包含 'read' 工具的占位符定义"
        );
    }

    #[test]
    fn test_extract_session_id_valid() {
        // 测试有效的 user_id 格式
        let user_id = "user_0dede55c6dcc4a11a30bbb5e7f22e6fdf86cdeba3820019cc27612af4e1243cd_account__session_8bb5523b-ec7c-4540-a9ca-beb6d79f1552";
        let session_id = extract_session_id(user_id);
        assert_eq!(
            session_id,
            Some("8bb5523b-ec7c-4540-a9ca-beb6d79f1552".to_string())
        );
    }

    #[test]
    fn test_extract_session_id_json_format() {
        // 测试 JSON 格式的 user_id
        let user_id = r#"{"device_id":"0dede55c6dcc4a11a30bbb5e7f22e6fdf86cdeba3820019cc27612af4e1243cd","account_uuid":"","session_id":"8bb5523b-ec7c-4540-a9ca-beb6d79f1552"}"#;
        let session_id = extract_session_id(user_id);
        assert_eq!(
            session_id,
            Some("8bb5523b-ec7c-4540-a9ca-beb6d79f1552".to_string())
        );
    }

    #[test]
    fn test_extract_session_id_json_invalid_session() {
        // 测试 JSON 格式但 session_id 不是有效 UUID
        let user_id = r#"{"device_id":"abc","session_id":"not-a-uuid"}"#;
        let session_id = extract_session_id(user_id);
        assert_eq!(session_id, None);
    }

    #[test]
    fn test_extract_session_id_no_session() {
        // 测试没有 session 的 user_id
        let user_id = "user_0dede55c6dcc4a11a30bbb5e7f22e6fdf86cdeba3820019cc27612af4e1243cd";
        let session_id = extract_session_id(user_id);
        assert_eq!(session_id, None);
    }

    #[test]
    fn test_extract_session_id_invalid_uuid() {
        // 测试无效的 UUID 格式
        let user_id = "user_xxx_session_invalid-uuid";
        let session_id = extract_session_id(user_id);
        assert_eq!(session_id, None);
    }

    #[test]
    fn test_convert_request_with_session_metadata() {
        use super::super::types::{Message as AnthropicMessage, Metadata};

        // 测试带有 metadata 的请求，应该使用 session UUID 作为 conversationId
        let req = MessagesRequest {
            model: "claude-sonnet-4".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("Hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            reasoning: None,
            metadata: Some(Metadata {
                user_id: Some(
                    "user_0dede55c6dcc4a11a30bbb5e7f22e6fdf86cdeba3820019cc27612af4e1243cd_account__session_a0662283-7fd3-4399-a7eb-52b9a717ae88".to_string(),
                ),
            }),
        };

        let result = convert_request(&req).unwrap();
        assert_eq!(
            result.conversation_state.conversation_id,
            "a0662283-7fd3-4399-a7eb-52b9a717ae88"
        );
    }

    #[test]
    fn test_convert_request_without_metadata() {
        use super::super::types::Message as AnthropicMessage;

        // 测试没有 metadata 的请求，应该生成新的 UUID
        let req = MessagesRequest {
            model: "claude-sonnet-4".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("Hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            reasoning: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();
        // 验证生成的是有效的 UUID 格式
        assert_eq!(result.conversation_state.conversation_id.len(), 36);
        assert_eq!(
            result
                .conversation_state
                .conversation_id
                .chars()
                .filter(|c| *c == '-')
                .count(),
            4
        );
    }

    #[test]
    fn test_validate_tool_pairing_orphaned_result() {
        // 测试孤立的 tool_result 被过滤
        // 历史中没有 tool_use，但 tool_results 中有 tool_result
        let history = vec![
            Message::User(HistoryUserMessage::new("Hello", "claude-sonnet-4.5")),
            Message::Assistant(HistoryAssistantMessage::new("Hi there!")),
        ];

        let tool_results = vec![ToolResult::success("orphan-123", "some result")];

        let (filtered, _) = validate_tool_pairing(&history, &tool_results);

        // 孤立的 tool_result 应该被过滤掉
        assert!(filtered.is_empty(), "孤立的 tool_result 应该被过滤");
    }

    #[test]
    fn test_validate_tool_pairing_orphaned_use() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试孤立的 tool_use（有 tool_use 但没有对应的 tool_result）
        let mut assistant_msg = AssistantMessage::new("I'll read the file.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-orphan", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
        ]);

        let history = vec![
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        // 没有 tool_result
        let tool_results: Vec<ToolResult> = vec![];

        let (filtered, orphaned) = validate_tool_pairing(&history, &tool_results);

        // 结果应该为空（因为没有 tool_result）
        // 同时应该返回孤立的 tool_use_id 计数
        assert!(filtered.is_empty());
        assert_eq!(orphaned.get("tool-orphan"), Some(&1));
    }

    #[test]
    fn test_validate_tool_pairing_valid() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试正常配对的情况
        let mut assistant_msg = AssistantMessage::new("I'll read the file.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
        ]);

        let history = vec![
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        let tool_results = vec![ToolResult::success("tool-1", "file content")];

        let (filtered, orphaned) = validate_tool_pairing(&history, &tool_results);

        // 配对成功，应该保留，无孤立
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].tool_use_id, "tool-1");
        assert!(orphaned.is_empty());
    }

    #[test]
    fn test_validate_tool_pairing_mixed() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试混合情况：部分配对成功，部分孤立
        let mut assistant_msg = AssistantMessage::new("I'll use two tools.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read").with_input(serde_json::json!({})),
            ToolUseEntry::new("tool-2", "write").with_input(serde_json::json!({})),
        ]);

        let history = vec![
            Message::User(HistoryUserMessage::new("Do something", "claude-sonnet-4.5")),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        // tool_results: tool-1 配对，tool-3 孤立
        let tool_results = vec![
            ToolResult::success("tool-1", "result 1"),
            ToolResult::success("tool-3", "orphan result"), // 孤立
        ];

        let (filtered, orphaned) = validate_tool_pairing(&history, &tool_results);

        // 只有 tool-1 应该保留
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].tool_use_id, "tool-1");
        // tool-2 是孤立的 tool_use（无 result），tool-3 是孤立的 tool_result
        assert_eq!(orphaned.get("tool-2"), Some(&1));
        assert!(!orphaned.contains_key("tool-3"));
    }

    #[test]
    fn test_validate_tool_pairing_history_already_paired() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试历史中已配对的 tool_use 不应该被报告为孤立
        // 场景：多轮对话中，之前的 tool_use 已经在历史中有对应的 tool_result
        let mut assistant_msg1 = AssistantMessage::new("I'll read the file.");
        assistant_msg1 = assistant_msg1.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
        ]);

        // 构建历史中的 user 消息，包含 tool_result
        let mut user_msg_with_result = UserMessage::new("", "claude-sonnet-4.5");
        let mut ctx = UserInputMessageContext::new();
        ctx = ctx.with_tool_results(vec![ToolResult::success("tool-1", "file content")]);
        user_msg_with_result = user_msg_with_result.with_context(ctx);

        let history = vec![
            // 第一轮：用户请求
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            // 第一轮：assistant 使用工具
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg1,
            }),
            // 第二轮：用户返回工具结果（历史中已配对）
            Message::User(HistoryUserMessage {
                user_input_message: user_msg_with_result,
            }),
            // 第二轮：assistant 响应
            Message::Assistant(HistoryAssistantMessage::new("The file contains...")),
        ];

        // 当前消息没有 tool_results（用户只是继续对话）
        let tool_results: Vec<ToolResult> = vec![];

        let (filtered, orphaned) = validate_tool_pairing(&history, &tool_results);

        // 结果应该为空，且不应该有孤立 tool_use
        // 因为 tool-1 已经在历史中配对了
        assert!(filtered.is_empty());
        assert!(orphaned.is_empty());
    }

    #[test]
    fn test_validate_tool_pairing_duplicate_result() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试重复的 tool_result（历史中已配对，当前消息又发送了相同的 tool_result，且没有新的 tool_use）
        let mut assistant_msg = AssistantMessage::new("I'll read the file.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
        ]);

        // 历史中已有 tool_result
        let mut user_msg_with_result = UserMessage::new("", "claude-sonnet-4.5");
        let mut ctx = UserInputMessageContext::new();
        ctx = ctx.with_tool_results(vec![ToolResult::success("tool-1", "file content")]);
        user_msg_with_result = user_msg_with_result.with_context(ctx);

        let history = vec![
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
            Message::User(HistoryUserMessage {
                user_input_message: user_msg_with_result,
            }),
            Message::Assistant(HistoryAssistantMessage::new("Done")),
        ];

        // 当前消息又发送了相同的 tool_result（重复）
        let tool_results = vec![ToolResult::success("tool-1", "file content again")];

        let (filtered, _) = validate_tool_pairing(&history, &tool_results);

        // 重复的 tool_result 应该被过滤掉
        assert!(filtered.is_empty(), "重复的 tool_result 应该被过滤");
    }

    #[test]
    fn test_validate_tool_pairing_reused_tool_use_id() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // GPT 会跨轮复用 call_2：历史中 call_2 已配对，最新一轮又用 call_2，当前 result 必须保留
        let mut assistant_msg1 = AssistantMessage::new("先读 settings");
        assistant_msg1 = assistant_msg1.with_tool_uses(vec![
            ToolUseEntry::new("call_2", "read_file")
                .with_input(serde_json::json!({"path": "settings.json"})),
        ]);

        let mut user_result1 = UserMessage::new("", "gpt-5.6-luna");
        user_result1 = user_result1.with_context(
            UserInputMessageContext::new()
                .with_tool_results(vec![ToolResult::error("call_2", "Access denied")]),
        );

        let mut assistant_msg2 = AssistantMessage::new("改读 workspace 文件");
        assistant_msg2 = assistant_msg2.with_tool_uses(vec![
            ToolUseEntry::new("call_2", "read_file")
                .with_input(serde_json::json!({"path": "src/beautifier.js"})),
        ]);

        let history = vec![
            Message::User(HistoryUserMessage::new("测试工具", "gpt-5.6-luna")),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg1,
            }),
            Message::User(HistoryUserMessage {
                user_input_message: user_result1,
            }),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg2,
            }),
        ];

        let tool_results = vec![ToolResult::success("call_2", "file content ok")];
        let (filtered, orphaned) = validate_tool_pairing(&history, &tool_results);

        assert_eq!(filtered.len(), 1, "复用 ID 的最新 tool_result 必须保留");
        assert_eq!(filtered[0].tool_use_id, "call_2");
        assert_eq!(
            filtered[0].content[0].get("text").and_then(|v| v.as_str()),
            Some("file content ok")
        );
        assert!(orphaned.is_empty(), "第二轮 call_2 应成功配对");
    }

    #[test]
    fn test_convert_assistant_message_tool_use_only() {
        use super::super::types::Message as AnthropicMessage;

        // 测试仅包含 tool_use 的 assistant 消息（无 text 块）
        // 官方 Kiro 1.0.138 history：tool-only 轮 content 为空串
        let msg = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {"type": "tool_use", "id": "toolu_01ABC", "name": "read_file", "input": {"path": "/test.txt"}}
            ]),
        };

        let result = convert_assistant_message(&msg, "claude-sonnet-4.5", &mut HashMap::new())
            .expect("应该成功转换");

        assert_eq!(
            result.assistant_response_message.content, "",
            "仅 tool_use 时应使用空字符串 content"
        );

        // 验证 tool_uses 被正确保留
        let tool_uses = result
            .assistant_response_message
            .tool_uses
            .expect("应该有 tool_uses");
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0].tool_use_id, "toolu_01ABC");
        assert_eq!(tool_uses[0].name, "read_file");
    }

    #[test]
    fn test_convert_assistant_message_with_text_and_tool_use() {
        use super::super::types::Message as AnthropicMessage;

        // 测试同时包含 text 和 tool_use 的 assistant 消息
        let msg = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {"type": "text", "text": "Let me read that file for you."},
                {"type": "tool_use", "id": "toolu_02XYZ", "name": "read_file", "input": {"path": "/data.json"}}
            ]),
        };

        let result = convert_assistant_message(&msg, "claude-sonnet-4.5", &mut HashMap::new())
            .expect("应该成功转换");

        // 验证 content 使用原始文本（不是占位符）
        assert_eq!(
            result.assistant_response_message.content,
            "Let me read that file for you."
        );

        // 验证 tool_uses 被正确保留
        let tool_uses = result
            .assistant_response_message
            .tool_uses
            .expect("应该有 tool_uses");
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0].tool_use_id, "toolu_02XYZ");
    }

    #[test]
    fn test_remove_orphaned_tool_uses() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试从历史中移除孤立的 tool_use
        let mut assistant_msg = AssistantMessage::new("I'll use multiple tools.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read").with_input(serde_json::json!({})),
            ToolUseEntry::new("tool-2", "write").with_input(serde_json::json!({})),
            ToolUseEntry::new("tool-3", "delete").with_input(serde_json::json!({})),
        ]);

        let mut history = vec![
            Message::User(HistoryUserMessage::new("Do something", "claude-sonnet-4.5")),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        // 移除 tool-1 和 tool-3
        let mut orphaned = std::collections::HashMap::new();
        orphaned.insert("tool-1".to_string(), 1);
        orphaned.insert("tool-3".to_string(), 1);

        remove_orphaned_tool_uses(&mut history, &orphaned);

        // 验证只剩下 tool-2
        if let Message::Assistant(ref assistant_msg) = history[1] {
            let tool_uses = assistant_msg
                .assistant_response_message
                .tool_uses
                .as_ref()
                .expect("应该还有 tool_uses");
            assert_eq!(tool_uses.len(), 1);
            assert_eq!(tool_uses[0].tool_use_id, "tool-2");
        } else {
            panic!("应该是 Assistant 消息");
        }
    }

    #[test]
    fn test_remove_orphaned_tool_uses_all_removed() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试移除所有 tool_use 后，tool_uses 变为 None
        let mut assistant_msg = AssistantMessage::new("I'll use a tool.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read").with_input(serde_json::json!({})),
        ]);

        let mut history = vec![
            Message::User(HistoryUserMessage::new("Do something", "claude-sonnet-4.5")),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        let mut orphaned = std::collections::HashMap::new();
        orphaned.insert("tool-1".to_string(), 1);

        remove_orphaned_tool_uses(&mut history, &orphaned);

        // 验证 tool_uses 变为 None
        if let Message::Assistant(ref assistant_msg) = history[1] {
            assert!(
                assistant_msg.assistant_response_message.tool_uses.is_none(),
                "移除所有 tool_use 后应为 None"
            );
        } else {
            panic!("应该是 Assistant 消息");
        }
    }

    #[test]
    fn test_merge_consecutive_assistant_messages() {
        // 测试连续 assistant 消息被正确合并（Issue #79）
        use super::super::types::Message as AnthropicMessage;

        let msg1 = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {"type": "thinking", "thinking": "Let me think about this..."},
                {"type": "text", "text": " "}
            ]),
        };

        let msg2 = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {"type": "thinking", "thinking": "I should read the file."},
                {"type": "text", "text": "Let me read that file."},
                {"type": "tool_use", "id": "toolu_01ABC", "name": "read_file", "input": {"path": "/test.txt"}}
            ]),
        };

        let messages: Vec<&AnthropicMessage> = vec![&msg1, &msg2];
        let result = merge_assistant_messages(&messages, "claude-sonnet-4.5", &mut HashMap::new())
            .expect("合并应成功");

        let content = &result.assistant_response_message.content;
        assert!(content.contains("<thinking>"), "应包含 thinking 标签");
        assert!(
            content.contains("Let me read that file"),
            "应包含第二条消息的 text 内容"
        );

        let tool_uses = result
            .assistant_response_message
            .tool_uses
            .expect("应有 tool_uses");
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0].tool_use_id, "toolu_01ABC");
    }

    #[test]
    fn test_convert_assistant_message_gpt_reasoning_content() {
        use super::super::types::Message as AnthropicMessage;

        let msg = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {
                    "type": "thinking",
                    "thinking": "...",
                    "signature": ".KTR~~abc123"
                },
                {"type": "text", "text": "好的，我先读取文件。"},
                {
                    "type": "tool_use",
                    "id": "call_2",
                    "name": "read_file",
                    "input": {"path": "src/main.rs"}
                }
            ]),
        };

        let result = convert_assistant_message(&msg, "gpt-5.6-luna", &mut HashMap::new())
            .expect("转换应成功");
        let am = result.assistant_response_message;

        // GPT 场景：thinking 不应嵌进 content，而应进入 reasoningContent
        assert_eq!(am.content, "好的，我先读取文件。");
        assert!(!am.content.contains("<thinking>"));

        let rc = am.reasoning_content.expect("应有 reasoningContent");
        let rt = rc.reasoning_text.expect("rt");
        assert_eq!(rt.text, "...");
        assert_eq!(rt.signature, ".KTR~~abc123");

        let tool_uses = am.tool_uses.expect("应有 tool_uses");
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0].tool_use_id, "call_2");
    }

    #[test]
    fn test_convert_request_gpt_includes_reasoning_effort_fields() {
        use super::super::types::{
            Message as AnthropicMessage, MessagesRequest, OutputConfig, Thinking,
        };

        let req = MessagesRequest {
            model: "gpt-5.6".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: Some(Thinking {
                thinking_type: "adaptive".to_string(),
                budget_tokens: 20000,
            }),
            output_config: Some(OutputConfig {
                effort: "high".to_string(),
            }),
            reasoning: None,
            metadata: None,
        };

        let result = convert_request(&req).expect("convert");
        assert_eq!(result.agent_mode.as_deref(), Some("default-v2"));
        let fields = result
            .additional_model_request_fields
            .expect("GPT must send additionalModelRequestFields");
        assert_eq!(fields["reasoning"]["effort"], "high");
        assert_eq!(
            result
                .conversation_state
                .current_message
                .user_input_message
                .model_id,
            "gpt-5.6-luna"
        );
    }

    #[test]
    fn test_convert_assistant_message_gpt_tool_only_allows_empty_content() {
        use super::super::types::Message as AnthropicMessage;

        // 官方 GPT history: tool-only 轮 content 为 ""
        let msg = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {
                    "type": "thinking",
                    "thinking": "Completed.",
                    "signature": ".KTR~~t"
                },
                {
                    "type": "tool_use",
                    "id": "call_1",
                    "name": "Bash",
                    "input": {"command": "mkdir x"}
                }
            ]),
        };

        let result =
            convert_assistant_message(&msg, "gpt-5.6-luna", &mut HashMap::new()).expect("ok");
        let am = result.assistant_response_message;
        assert_eq!(am.content, "");
        assert!(am.tool_uses.as_ref().map(|t| t.len() == 1).unwrap_or(false));
        let rc = am.reasoning_content.expect("rc");
        let rt = rc.reasoning_text.expect("rt");
        assert_eq!(rt.text, "...");
        assert_eq!(rt.signature, ".KTR~~t");
    }

    #[test]
    fn test_convert_assistant_message_gpt_rewrites_completed_thinking_to_ellipsis() {
        use super::super::types::Message as AnthropicMessage;

        // 客户端侧展示过的 Completed. 回灌时还原为上游常见的 ...
        let msg = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {
                    "type": "thinking",
                    "thinking": "Completed.",
                    "signature": ".KTR~~xyz"
                },
                {"type": "text", "text": "Done."}
            ]),
        };

        let result =
            convert_assistant_message(&msg, "gpt-5.6-luna", &mut HashMap::new()).expect("ok");
        let am = result.assistant_response_message;
        assert_eq!(am.content, "Done.");
        let rc = am.reasoning_content.expect("reasoning");
        let rt = rc.reasoning_text.expect("rt");
        assert_eq!(rt.text, "...");
        assert_eq!(rt.signature, ".KTR~~xyz");
    }

    #[test]
    fn test_process_message_content_filters_no_content_placeholder() {
        let (text, images, tools) = process_message_content(&serde_json::json!([
            {"type": "text", "text": "(no content)"},
            {"type": "text", "text": "真实用户输入"}
        ]))
        .expect("ok");
        assert_eq!(text, "真实用户输入");
        assert!(images.is_empty());
        assert!(tools.is_empty());

        let (text2, _, _) =
            process_message_content(&serde_json::json!("(no content)")).expect("ok");
        assert_eq!(text2, "");
    }

    #[test]
    fn test_convert_assistant_message_claude_with_signature_uses_reasoning_content() {
        use super::super::types::Message as AnthropicMessage;

        // 官方 1.0.138 Claude Opus 4.8：有 signature 时走 reasoningContent，不嵌 <thinking>
        let msg = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {
                    "type": "thinking",
                    "thinking": "plan",
                    "signature": "EoYDsig"
                },
                {"type": "text", "text": "done"}
            ]),
        };

        let result = convert_assistant_message(&msg, "claude-opus-4.8", &mut HashMap::new())
            .expect("转换应成功");
        let am = result.assistant_response_message;

        assert_eq!(am.content, "done");
        assert!(!am.content.contains("<thinking>"));
        let rc = am.reasoning_content.expect("应有 reasoningContent");
        let rt = rc.reasoning_text.expect("rt");
        assert_eq!(rt.text, "plan");
        assert_eq!(rt.signature, "EoYDsig");
    }

    #[test]
    fn test_convert_assistant_message_claude_without_signature_keeps_thinking_in_content() {
        use super::super::types::Message as AnthropicMessage;

        // 无 signature 的旧路径：继续嵌 <thinking>（兼容旧客户端/历史）
        let msg = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {
                    "type": "thinking",
                    "thinking": "plan"
                },
                {"type": "text", "text": "done"}
            ]),
        };

        let result = convert_assistant_message(&msg, "claude-sonnet-4.5", &mut HashMap::new())
            .expect("转换应成功");
        let am = result.assistant_response_message;

        assert!(am.content.contains("<thinking>plan</thinking>"));
        assert!(am.content.contains("done"));
        assert!(am.reasoning_content.is_none());
    }

    #[test]
    fn test_convert_request_claude_includes_output_config_effort() {
        use super::super::types::{Message as AnthropicMessage, MessagesRequest, OutputConfig};

        let req = MessagesRequest {
            model: "claude-opus-4-8".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: Some(OutputConfig {
                effort: "medium".to_string(),
            }),
            reasoning: None,
            metadata: None,
        };

        let result = convert_request(&req).expect("convert");
        assert_eq!(result.agent_mode.as_deref(), Some("default-v2"));
        let fields = result
            .additional_model_request_fields
            .expect("Claude must send additionalModelRequestFields");
        assert_eq!(fields["output_config"]["effort"], "medium");
        assert!(fields.get("reasoning").is_none());
        assert_eq!(
            result
                .conversation_state
                .current_message
                .user_input_message
                .model_id,
            "claude-opus-4.8"
        );
    }

    #[test]
    fn test_haiku_omits_additional_model_request_fields() {
        use super::super::types::{Message as AnthropicMessage, MessagesRequest, OutputConfig};

        let req = MessagesRequest {
            model: "claude-haiku-4-5".to_string(),
            max_tokens: 64,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("hi"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: Some(OutputConfig {
                effort: "high".to_string(),
            }),
            reasoning: None,
            metadata: None,
        };
        let result = convert_request(&req).expect("haiku convert");
        assert!(
            result.additional_model_request_fields.is_none(),
            "haiku must not send additionalModelRequestFields"
        );
    }

    fn sample_messages_request(
        model: &str,
        effort: Option<&str>,
    ) -> super::super::types::MessagesRequest {
        use super::super::types::{Message as AnthropicMessage, MessagesRequest, OutputConfig};
        MessagesRequest {
            model: model.to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: effort.map(|e| OutputConfig {
                effort: e.to_string(),
            }),
            reasoning: None,
            metadata: None,
        }
    }

    #[test]
    fn test_gpt_reasoning_effort_passthrough_and_aliases() {
        let none = convert_request(&sample_messages_request("gpt-5.6-luna", Some("none")))
            .expect("convert");
        assert_eq!(
            none.additional_model_request_fields.unwrap()["reasoning"]["effort"],
            "none"
        );

        let max =
            convert_request(&sample_messages_request("gpt-5.6-sol", Some("max"))).expect("convert");
        assert_eq!(
            max.additional_model_request_fields.unwrap()["reasoning"]["effort"],
            "max"
        );

        let xhigh = convert_request(&sample_messages_request("gpt-5.6-luna", Some("x-high")))
            .expect("convert");
        assert_eq!(
            xhigh.additional_model_request_fields.unwrap()["reasoning"]["effort"],
            "xhigh"
        );

        let default =
            convert_request(&sample_messages_request("gpt-5.6-luna", None)).expect("convert");
        assert_eq!(
            default.additional_model_request_fields.unwrap()["reasoning"]["effort"],
            "high"
        );
        assert!(
            default
                .conversation_state
                .root_conversation_id
                .as_deref()
                .is_some_and(|id| id.starts_with("sess_"))
        );
    }

    #[test]
    fn test_claude_opus_5_output_config_effort() {
        let max = convert_request(&sample_messages_request("claude-opus-5", Some("max")))
            .expect("convert");
        let fields = max
            .additional_model_request_fields
            .expect("opus 5 sends fields");
        assert_eq!(fields["output_config"]["effort"], "max");
        assert!(fields.get("reasoning").is_none());
        assert_eq!(
            max.conversation_state
                .current_message
                .user_input_message
                .model_id,
            "claude-opus-5"
        );

        let low = convert_request(&sample_messages_request("claude-opus-5", Some("low")))
            .expect("convert");
        assert_eq!(
            low.additional_model_request_fields.unwrap()["output_config"]["effort"],
            "low"
        );
    }

    #[test]
    fn test_claude_45_omits_additional_model_request_fields() {
        let result = convert_request(&sample_messages_request("claude-sonnet-4-5", Some("high")))
            .expect("convert");
        assert!(
            result.additional_model_request_fields.is_none(),
            "Claude 4.5 has no additionalModelRequestFieldsSchema"
        );
    }

    #[test]
    fn test_claude_46_clamps_xhigh_to_max() {
        let result = convert_request(&sample_messages_request("claude-sonnet-4-6", Some("xhigh")))
            .expect("convert");
        assert_eq!(
            result.additional_model_request_fields.unwrap()["output_config"]["effort"],
            "max"
        );
    }

    #[test]
    fn test_claude_47_default_effort_is_xhigh() {
        let result =
            convert_request(&sample_messages_request("claude-opus-4-7", None)).expect("convert");
        assert_eq!(
            result.additional_model_request_fields.unwrap()["output_config"]["effort"],
            "xhigh"
        );
    }

    #[test]
    fn test_claude_opus_55_default_effort_is_medium() {
        // 官方 1.2.4 ListAvailableModels：claude-opus-5.5 default = medium
        let result =
            convert_request(&sample_messages_request("claude-opus-5.5", None)).expect("convert");
        assert_eq!(
            result.additional_model_request_fields.unwrap()["output_config"]["effort"],
            "medium"
        );
        let sonnet =
            convert_request(&sample_messages_request("claude-sonnet-5.5", None)).expect("convert");
        assert_eq!(
            sonnet.additional_model_request_fields.unwrap()["output_config"]["effort"],
            "high"
        );
    }

    #[test]
    fn test_gpt_disabled_thinking_maps_to_none() {
        use super::super::types::{Message as AnthropicMessage, MessagesRequest, Thinking};
        let req = MessagesRequest {
            model: "gpt-5.6-luna".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: Some(Thinking {
                thinking_type: "disabled".to_string(),
                budget_tokens: 0,
            }),
            output_config: None,
            reasoning: None,
            metadata: None,
        };
        let result = convert_request(&req).expect("convert");
        assert_eq!(
            result.additional_model_request_fields.unwrap()["reasoning"]["effort"],
            "none"
        );
    }

    #[test]
    fn test_gpt_reads_reasoning_effort_over_adaptive_thinking() {
        use super::super::types::{
            Message as AnthropicMessage, MessagesRequest, OutputConfig, Thinking,
        };
        let req = MessagesRequest {
            model: "gpt-5.6-luna".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: Some(Thinking {
                thinking_type: "adaptive".to_string(),
                budget_tokens: 20000,
            }),
            output_config: None,
            reasoning: Some(OutputConfig {
                effort: "xhigh".to_string(),
            }),
            metadata: None,
        };
        let result = convert_request(&req).expect("convert");
        assert_eq!(
            result.additional_model_request_fields.unwrap()["reasoning"]["effort"],
            "xhigh"
        );
    }

    #[test]
    fn test_claude_reads_reasoning_effort_when_output_config_missing() {
        use super::super::types::{Message as AnthropicMessage, MessagesRequest, OutputConfig};
        let req = MessagesRequest {
            model: "claude-opus-5".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            reasoning: Some(OutputConfig {
                effort: "max".to_string(),
            }),
            metadata: None,
        };
        let result = convert_request(&req).expect("convert");
        assert_eq!(
            result.additional_model_request_fields.unwrap()["output_config"]["effort"],
            "max"
        );
    }

    #[test]
    fn test_consecutive_assistant_with_tool_use_result_pairing() {
        // 测试 Issue #79 的完整场景
        use super::super::types::Message as AnthropicMessage;

        let req = MessagesRequest {
            model: "claude-sonnet-4".to_string(),
            max_tokens: 1024,
            messages: vec![
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!("Read the config file"),
                },
                AnthropicMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([
                        {"type": "thinking", "thinking": "I need to read the file..."},
                        {"type": "text", "text": " "}
                    ]),
                },
                AnthropicMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([
                        {"type": "thinking", "thinking": "Let me read the config."},
                        {"type": "text", "text": "I'll read the config file for you."},
                        {"type": "tool_use", "id": "toolu_01XYZ", "name": "read_file", "input": {"path": "/config.json"}}
                    ]),
                },
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!([
                        {"type": "tool_result", "tool_use_id": "toolu_01XYZ", "content": "{\"key\": \"value\"}"}
                    ]),
                },
            ],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            reasoning: None,
            metadata: None,
        };

        let result = convert_request(&req);
        assert!(
            result.is_ok(),
            "连续 assistant 消息场景不应报错: {:?}",
            result.err()
        );

        let state = result.unwrap().conversation_state;
        let mut found_tool_use = false;
        for msg in &state.history {
            if let Message::Assistant(assistant_msg) = msg {
                if let Some(ref tool_uses) = assistant_msg.assistant_response_message.tool_uses {
                    if tool_uses.iter().any(|t| t.tool_use_id == "toolu_01XYZ") {
                        found_tool_use = true;
                        break;
                    }
                }
            }
        }
        assert!(found_tool_use, "合并后的 assistant 消息应包含 tool_use");
    }
}
