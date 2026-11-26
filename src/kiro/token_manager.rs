//! Token 管理模块
//!
//! 负责 Token 过期检测和刷新，支持 Social 和 IdC 认证方式
//! 支持多凭据 (MultiTokenManager) 管理

use anyhow::bail;
use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use parking_lot::Mutex;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as TokioMutex;

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration as StdDuration, Instant};

use crate::http_client::{ProxyConfig, build_client};
use crate::kiro::machine_id;
use crate::kiro::model::available_models::AvailableModelsResponse;
use crate::kiro::model::credentials::KiroCredentials;
use crate::kiro::model::token_refresh::{
    ExternalIdpRefreshResponse, IdcRefreshRequest, IdcRefreshResponse, RefreshRequest,
    RefreshResponse,
};
use crate::kiro::model::usage_limits::UsageLimitsResponse;
use crate::kiro::user_agent;
use crate::model::config::Config;

/// 检查 Token 是否在指定时间内过期
pub(crate) fn is_token_expiring_within(
    credentials: &KiroCredentials,
    minutes: i64,
) -> Option<bool> {
    credentials
        .expires_at
        .as_ref()
        .and_then(|expires_at| DateTime::parse_from_rfc3339(expires_at).ok())
        .map(|expires| expires <= Utc::now() + Duration::minutes(minutes))
}

/// 检查 Token 是否已过期（提前 5 分钟判断）
pub(crate) fn is_token_expired(credentials: &KiroCredentials) -> bool {
    is_token_expiring_within(credentials, 5).unwrap_or(true)
}

/// 检查 Token 是否即将过期（10分钟内）
pub(crate) fn is_token_expiring_soon(credentials: &KiroCredentials) -> bool {
    is_token_expiring_within(credentials, 10).unwrap_or(false)
}

/// 月度额度恢复时刻：每月 1 日 00:30 UTC（北京时间 08:30）
///
/// 上游在 00:00 UTC 刷新额度，推迟 30 分钟再查，避开同步延迟。
pub(crate) fn monthly_quota_reset_at(year: i32, month: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, 1, 0, 30, 0)
        .single()
        .expect("valid UTC datetime")
}

/// 最近一次已经到达的月度恢复点（now 早于本月 1 日 00:30 时回退到上月）
pub(crate) fn last_completed_quota_reset(now: DateTime<Utc>) -> DateTime<Utc> {
    let this_reset = monthly_quota_reset_at(now.year(), now.month());
    if now >= this_reset {
        this_reset
    } else if now.month() == 1 {
        monthly_quota_reset_at(now.year() - 1, 12)
    } else {
        monthly_quota_reset_at(now.year(), now.month() - 1)
    }
}

#[cfg(test)]
pub(crate) fn next_monthly_quota_reset(now: DateTime<Utc>) -> DateTime<Utc> {
    let this_reset = monthly_quota_reset_at(now.year(), now.month());
    if now < this_reset {
        return this_reset;
    }
    if now.month() == 12 {
        monthly_quota_reset_at(now.year() + 1, 1)
    } else {
        monthly_quota_reset_at(now.year(), now.month() + 1)
    }
}

fn quota_exhausted_before_reset(credentials: &KiroCredentials, reset_at: DateTime<Utc>) -> bool {
    credentials
        .quota_exhausted_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc) < reset_at)
        .unwrap_or(false)
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let result = hasher.finalize();
    format!("{:x}", result)
}

/// 生成 API Key 脱敏展示(前 4 + ... + 后 4,长度不足或非 ASCII 回退 ***)
fn mask_api_key(key: &str) -> String {
    if key.is_ascii() && key.len() > 16 {
        format!("{}...{}", &key[..4], &key[key.len() - 4..])
    } else {
        "***".to_string()
    }
}

/// 验证 refreshToken 的基本有效性
pub(crate) fn validate_refresh_token(credentials: &KiroCredentials) -> anyhow::Result<()> {
    let refresh_token = credentials
        .refresh_token
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("缺少 refreshToken"))?;

    if refresh_token.is_empty() {
        bail!("refreshToken 为空");
    }

    if refresh_token.len() < 100 || refresh_token.ends_with("...") || refresh_token.contains("...")
    {
        bail!(
            "refreshToken 已被截断（长度: {} 字符）。\n\
             这通常是 Kiro IDE 为了防止凭证被第三方工具使用而故意截断的。",
            refresh_token.len()
        );
    }

    Ok(())
}

/// Refresh Token 永久失效错误
///
/// 当服务端返回 400 + `invalid_grant` 时，表示 refreshToken 已被撤销或过期，
/// 不应重试，需立即禁用对应凭据。
#[derive(Debug)]
pub(crate) struct RefreshTokenInvalidError {
    pub message: String,
}

impl fmt::Display for RefreshTokenInvalidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RefreshTokenInvalidError {}

/// 刷新 Token
pub(crate) async fn refresh_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    // API Key 凭据不支持 Token 刷新：底层契约级拦截
    // 其他调用点（try_ensure_token / 活跃路径 / add_credential）在调用前已显式分流 API Key；
    // 仅 force_refresh_token_for 未分流，此处 bail 让错误自然传播为 400 BAD_REQUEST。
    if credentials.is_api_key_credential() {
        bail!("API Key 凭据不支持刷新 Token");
    }

    validate_refresh_token(credentials)?;

    // 企业 SSO 优先分流：有 clientId 但无 clientSecret，不能误判为 social/idc
    if credentials.is_external_idp_credential() {
        return refresh_external_idp_token(credentials, config, proxy).await;
    }

    // 根据 auth_method 选择刷新方式
    // 如果未指定 auth_method，根据是否有 clientId/clientSecret 自动判断
    let auth_method = credentials.auth_method.as_deref().unwrap_or_else(|| {
        if credentials.client_id.is_some() && credentials.client_secret.is_some() {
            "idc"
        } else {
            "social"
        }
    });

    if auth_method.eq_ignore_ascii_case("idc")
        || auth_method.eq_ignore_ascii_case("builder-id")
        || auth_method.eq_ignore_ascii_case("iam")
    {
        refresh_idc_token(credentials, config, proxy).await
    } else if auth_method.eq_ignore_ascii_case("external_idp") {
        refresh_external_idp_token(credentials, config, proxy).await
    } else {
        refresh_social_token(credentials, config, proxy).await
    }
}

/// 刷新 Social Token
async fn refresh_social_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 Social Token...");

    let refresh_token = credentials.refresh_token.as_ref().unwrap();
    // 优先级：凭据.auth_region > 凭据.region > config.auth_region > config.region
    let region = credentials.effective_auth_region();

    let refresh_url = format!("https://prod.{}.auth.desktop.kiro.dev/refreshToken", region);
    let refresh_domain = format!("prod.{}.auth.desktop.kiro.dev", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config);
    
    let client = build_client(proxy, 60)?;
    let body = RefreshRequest {
        refresh_token: refresh_token.to_string(),
    };

    let response = client
        .post(&refresh_url)
        .header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json")
        .header(
            "User-Agent",
            format!("KiroIDE-{}-{}", crate::model::config::KIRO_VERSION, machine_id),
        )
        .header("Accept-Encoding", "gzip, compress, deflate, br")
        .header("host", &refresh_domain)
        .header("Connection", "close")
        .json(&body)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();

        // 400 + invalid_grant + Invalid refresh token provided → refreshToken 永久失效
        if status.as_u16() == 400
            && body_text.contains("\"invalid_grant\"")
            && body_text.contains("Invalid refresh token provided")
        {
            return Err(RefreshTokenInvalidError {
                message: format!("Social refreshToken 已失效 (invalid_grant): {}", body_text),
            }
            .into());
        }

        let error_msg = match status.as_u16() {
            401 => "OAuth 凭证已过期或无效，需要重新认证",
            403 => "权限不足，无法刷新 Token",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS OAuth 服务暂时不可用",
            _ => "Token 刷新失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: RefreshResponse = response.json().await?;

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(data.access_token);

    if let Some(new_refresh_token) = data.refresh_token {
        new_credentials.refresh_token = Some(new_refresh_token);
    }

    if let Some(profile_arn) = data.profile_arn {
        new_credentials.profile_arn = Some(profile_arn);
    }

    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    Ok(new_credentials)
}

/// 刷新 IdC Token (AWS SSO OIDC)
async fn refresh_idc_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 IdC Token...");

    let refresh_token = credentials.refresh_token.as_ref().unwrap();
    let client_id = credentials
        .client_id
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("IdC 刷新需要 clientId"))?;
    let client_secret = credentials
        .client_secret
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("IdC 刷新需要 clientSecret"))?;

    // 优先级：凭据.auth_region > 凭据.region > config.auth_region > config.region
    let region = credentials.effective_auth_region();
    let refresh_url = format!("https://oidc.{}.amazonaws.com/token", region);
    let os_name = crate::model::config::SYSTEM_VERSION;
    let node_version = crate::model::config::NODE_VERSION;

    let x_amz_user_agent = "aws-sdk-js/3.980.0 KiroIDE";
    let user_agent = format!(
        "aws-sdk-js/3.980.0 ua/2.1 os/{} lang/js md/nodejs#{} api/sso-oidc#3.980.0 m/E KiroIDE",
        os_name, node_version
    );

    let client = build_client(proxy, 60)?;
    let body = IdcRefreshRequest {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        refresh_token: refresh_token.to_string(),
        grant_type: "refresh_token".to_string(),
    };

    let response = client
        .post(&refresh_url)
        .header("content-type", "application/json")
        .header("x-amz-user-agent", x_amz_user_agent)
        .header("user-agent", &user_agent)
        .header("host", format!("oidc.{}.amazonaws.com", region))
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=4")
        .header("Connection", "close")
        .json(&body)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();

        // 400 + invalid_grant + Invalid refresh token provided → refreshToken 永久失效
        if status.as_u16() == 400
            && body_text.contains("\"invalid_grant\"")
            && body_text.contains("Invalid refresh token provided")
        {
            return Err(RefreshTokenInvalidError {
                message: format!("IdC refreshToken 已失效 (invalid_grant): {}", body_text),
            }
            .into());
        }

        let error_msg = match status.as_u16() {
            401 => "IdC 凭证已过期或无效，需要重新认证",
            403 => "权限不足，无法刷新 Token",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS OIDC 服务暂时不可用",
            _ => "IdC Token 刷新失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: IdcRefreshResponse = response.json().await?;

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(data.access_token);

    if let Some(new_refresh_token) = data.refresh_token {
        new_credentials.refresh_token = Some(new_refresh_token);
    }

    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    // 同步更新 profile_arn（如果 IdC 响应中包含）
    if let Some(profile_arn) = data.profile_arn {
        new_credentials.profile_arn = Some(profile_arn);
    }

    Ok(new_credentials)
}

/// 刷新企业 SSO (external_idp) Token
async fn refresh_external_idp_token(
    credentials: &KiroCredentials,
    _config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 External IdP (企业 SSO) Token...");

    let refresh_token = credentials
        .refresh_token
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("External IdP 缺少 refreshToken"))?;
    let client_id = credentials
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("External IdP 刷新需要 clientId"))?;
    let token_endpoint = credentials
        .token_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("External IdP 刷新需要 tokenEndpoint"))?;

    crate::kiro::model::credentials::validate_external_idp_endpoint(token_endpoint)
        .map_err(|e| anyhow::anyhow!("External IdP tokenEndpoint 被拒绝: {}", e))?;

    let mut form: Vec<(&str, &str)> = vec![
        ("client_id", client_id),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.as_str()),
    ];
    if let Some(scopes) = credentials
        .scopes
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        form.push(("scope", scopes));
    }

    let client = build_client(proxy, 60)?;
    let response = client
        .post(token_endpoint)
        .header("Accept", "application/json")
        .form(&form)
        .send()
        .await?;

    let status = response.status();
    let body_text = response.text().await.unwrap_or_default();
    let data: ExternalIdpRefreshResponse = serde_json::from_str(&body_text).unwrap_or_default();

    let access_token = match data.access_token {
        Some(token) if status.is_success() && !token.trim().is_empty() => token,
        _ => {
            let is_invalid_grant = data
                .error
                .as_deref()
                .map(|e| e.eq_ignore_ascii_case("invalid_grant"))
                .unwrap_or(false)
                || (status.as_u16() == 400 && body_text.contains("invalid_grant"));
            if is_invalid_grant {
                return Err(RefreshTokenInvalidError {
                    message: format!(
                        "External IdP refreshToken 已失效 (invalid_grant): {}",
                        data.error_description.as_deref().unwrap_or(&body_text)
                    ),
                }
                .into());
            }
            bail!(
                "External IdP Token 刷新失败 {}: {}",
                status,
                data.error_description.unwrap_or(body_text)
            );
        }
    };

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(access_token);
    if let Some(new_refresh_token) = data.refresh_token.filter(|s| !s.trim().is_empty()) {
        new_credentials.refresh_token = Some(new_refresh_token);
    }
    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    Ok(new_credentials)
}

/// 获取使用额度信息
pub(crate) async fn get_usage_limits(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<UsageLimitsResponse> {
    tracing::debug!("正在获取使用额度信息...");

    // 优先级：凭据.api_region > config.api_region > config.region
    let region = credentials.effective_api_region();
    let host = format!("management.{}.kiro.dev", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config);

    // 构建 URL
    // isEmailRequired=true：让响应的 userInfo.email 返回真实邮箱（不带该参数时固定为 null）
    let mut url = format!(
        "https://{}/getUsageLimits?origin=AI_EDITOR&resourceType=AGENTIC_REQUEST&isEmailRequired=true",
        host
    );

    // profileArn 是可选的
    if let Some(profile_arn) = &credentials.profile_arn {
        url.push_str(&format!("&profileArn={}", urlencoding::encode(profile_arn)));
    }

    // 构建 User-Agent headers
    let user_agent = user_agent::management_runtime_user_agent(&machine_id);
    let amz_user_agent = user_agent::management_runtime_x_amz_user_agent(&machine_id);

    let client = build_client(proxy, 60)?;

    let mut request = client
        .get(&url)
        .header("x-amz-user-agent", &amz_user_agent)
        .header("user-agent", &user_agent)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=3")
        .header("Authorization", format!("Bearer {}", token))
        .header("Connection", "close");

    if let Some(token_type) = credentials.explicit_token_type() {
        request = request.header("tokentype", token_type);
    }

    let response = request.send().await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let error_msg = match status.as_u16() {
            401 => "认证失败，Token 无效或已过期",
            403 => "权限不足，无法获取使用额度",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS 服务暂时不可用",
            _ => "获取使用额度失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: UsageLimitsResponse = response.json().await?;
    Ok(data)
}

/// 获取远程可用模型列表
///
/// 调用 `https://management.{region}.kiro.dev` 控制面接口，
/// 通过 `x-amz-target: KiroControlPlaneBearerService.ListAvailableModels`
/// 获取远程可用模型列表。
pub(crate) async fn list_available_models(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<AvailableModelsResponse> {
    let region = credentials.effective_api_region();
    let host = format!("management.{}.kiro.dev", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config);

    let url = format!("https://{}", host);

    let user_agent = user_agent::management_control_plane_user_agent(&machine_id);
    let amz_user_agent = user_agent::management_control_plane_x_amz_user_agent(&machine_id);

    let mut body = serde_json::json!({
        "origin": "AI_EDITOR",
    });

    if let Some(profile_arn) = &credentials.profile_arn {
        body["profileArn"] = serde_json::Value::String(profile_arn.clone());
    }

    let client = build_client(proxy, 30)?;

    let mut request = client
        .post(&url)
        .header("content-type", "application/x-amz-json-1.0")
        .header(
            "x-amz-target",
            "KiroControlPlaneBearerService.ListAvailableModels",
        )
        .header("x-amz-user-agent", &amz_user_agent)
        .header("user-agent", &user_agent)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=3")
        .header("Authorization", format!("Bearer {}", token))
        .header("Connection", "close")
        .json(&body);

    if let Some(token_type) = credentials.explicit_token_type() {
        request = request.header("tokentype", token_type);
    }

    let response = request.send().await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        bail!("ListAvailableModels 失败: {} {}", status, body_text);
    }

    let data: AvailableModelsResponse = response.json().await?;
    Ok(data)
}

fn normalize_profile_arn(profile_arn: Option<&str>) -> Option<String> {
    profile_arn
        .map(str::trim)
        .filter(|arn| !arn.is_empty())
        .map(ToOwned::to_owned)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListAvailableProfilesResponse {
    #[serde(default)]
    profiles: Vec<ListAvailableProfileItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListAvailableProfileItem {
    #[serde(default)]
    arn: Option<String>,
}

async fn list_available_profiles_once(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> Result<String, (bool, anyhow::Error)> {
    // profileArn 发现必须走 management 默认区域，不能用 SSO/auth region
    // （如 ap-southeast-1 没有 management.*.kiro.dev 端点）。
    let region = crate::model::config::DEFAULT_REGION;
    let host = format!("management.{}.kiro.dev", region);
    let url = format!("https://{}/ListAvailableProfiles", host);
    let machine_id = machine_id::generate_from_credentials(credentials, config);
    let user_agent = user_agent::management_runtime_user_agent(&machine_id);
    let amz_user_agent = user_agent::management_runtime_x_amz_user_agent(&machine_id);

    let client = build_client(proxy, 30).map_err(|e| (true, e))?;

    let mut request = client
        .post(&url)
        .header("content-type", "application/json")
        .header("x-amz-user-agent", &amz_user_agent)
        .header("user-agent", &user_agent)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=3")
        .header("Authorization", format!("Bearer {}", token))
        .header("Connection", "close")
        .json(&serde_json::json!({}));

    if let Some(token_type) = credentials.explicit_token_type() {
        request = request.header("tokentype", token_type);
    }

    let response = request.send().await.map_err(|e| (true, e.into()))?;
    let status = response.status();

    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let retryable = matches!(status, StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS)
            || status.is_server_error();
        return Err((
            retryable,
            anyhow::anyhow!("ListAvailableProfiles 失败: {} {}", status, body_text),
        ));
    }

    let data: ListAvailableProfilesResponse = response.json().await.map_err(|e| (false, e.into()))?;

    for profile in data.profiles {
        if let Some(profile_arn) = normalize_profile_arn(profile.arn.as_deref()) {
            return Ok(profile_arn);
        }
    }

    Err((
        false,
        anyhow::anyhow!("ListAvailableProfiles 返回空 profile 列表"),
    ))
}

async fn list_available_profiles_with_retry(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<String> {
    const MAX_ATTEMPTS: usize = 3;
    let mut backoff_ms = 200u64;

    for attempt in 1..=MAX_ATTEMPTS {
        match list_available_profiles_once(credentials, config, token, proxy).await {
            Ok(profile_arn) => return Ok(profile_arn),
            Err((retryable, err)) => {
                if !retryable || attempt == MAX_ATTEMPTS {
                    return Err(err);
                }
                tracing::warn!(
                    "ListAvailableProfiles 失败（尝试 {}/{}），准备重试: {}",
                    attempt,
                    MAX_ATTEMPTS,
                    err
                );
                tokio::time::sleep(StdDuration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(2000);
            }
        }
    }

    unreachable!("ListAvailableProfiles 重试循环应当总是返回")
}

async fn resolve_profile_arn(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
    allow_refresh_fallback: bool,
) -> anyhow::Result<(KiroCredentials, bool)> {
    let mut resolved = credentials.clone();

    if let Some(profile_arn) = normalize_profile_arn(resolved.profile_arn.as_deref()) {
        let changed = resolved.profile_arn.as_deref() != Some(profile_arn.as_str());
        resolved.profile_arn = Some(profile_arn);
        return Ok((resolved, changed));
    }

    match list_available_profiles_with_retry(credentials, config, token, proxy).await {
        Ok(profile_arn) => {
            resolved.profile_arn = Some(profile_arn);
            Ok((resolved, true))
        }
        Err(list_err) => {
            if !allow_refresh_fallback {
                return Err(anyhow::anyhow!("无法解析 profileArn: {}", list_err));
            }

            tracing::warn!(
                "ListAvailableProfiles 未返回 profileArn，尝试通过刷新 Token 获取: {}",
                list_err
            );

            let mut refreshed = refresh_token(credentials, config, proxy).await?;
            let Some(profile_arn) = normalize_profile_arn(refreshed.profile_arn.as_deref()) else {
                anyhow::bail!(
                    "无法解析 profileArn：ListAvailableProfiles 失败，且 Token 刷新响应未返回 profileArn"
                );
            };
            refreshed.profile_arn = Some(profile_arn);
            Ok((refreshed, true))
        }
    }
}

// ============================================================================
// 多凭据 Token 管理器
// ============================================================================

/// 单个凭据条目的状态
struct CredentialEntry {
    /// 凭据唯一 ID
    id: u64,
    /// 凭据信息
    credentials: KiroCredentials,
    /// API 调用连续失败次数
    failure_count: u32,
    /// Token 刷新连续失败次数
    refresh_failure_count: u32,
    /// 是否已禁用
    disabled: bool,
    /// 禁用原因（用于区分手动禁用 vs 自动禁用，便于自愈）
    disabled_reason: Option<DisabledReason>,
    /// API 调用成功次数
    success_count: u64,
    /// 最后一次 API 调用时间（RFC3339 格式）
    last_used_at: Option<String>,
    /// 最近一次凭据相关错误（刷新失败 / 401 / 403），调用成功或重新启用后清空；仅内存
    last_error: Option<String>,
    /// 最近一次错误时间（RFC3339 格式）
    last_error_at: Option<String>,
}

/// 禁用原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisabledReason {
    /// Admin API 手动禁用
    Manual,
    /// 连续失败达到阈值后自动禁用
    TooManyFailures,
    /// Token 刷新连续失败达到阈值后自动禁用
    TooManyRefreshFailures,
    /// 额度已用尽（如 MONTHLY_REQUEST_COUNT）
    QuotaExceeded,
    /// Refresh Token 永久失效（服务端返回 invalid_grant）
    InvalidRefreshToken,
    /// 凭据配置无效（如 authMethod=api_key 但缺少 kiroApiKey）
    InvalidConfig,
}

impl DisabledReason {
    fn as_str(self) -> &'static str {
        match self {
            DisabledReason::Manual => "Manual",
            DisabledReason::TooManyFailures => "TooManyFailures",
            DisabledReason::TooManyRefreshFailures => "TooManyRefreshFailures",
            DisabledReason::QuotaExceeded => "QuotaExceeded",
            DisabledReason::InvalidRefreshToken => "InvalidRefreshToken",
            DisabledReason::InvalidConfig => "InvalidConfig",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "Manual" => Some(DisabledReason::Manual),
            "TooManyFailures" => Some(DisabledReason::TooManyFailures),
            "TooManyRefreshFailures" => Some(DisabledReason::TooManyRefreshFailures),
            "QuotaExceeded" => Some(DisabledReason::QuotaExceeded),
            "InvalidRefreshToken" => Some(DisabledReason::InvalidRefreshToken),
            "InvalidConfig" => Some(DisabledReason::InvalidConfig),
            _ => None,
        }
    }
}

/// 最近错误信息的最大长度（上游错误体可能很长，只保留开头用于展示）
const MAX_LAST_ERROR_LEN: usize = 300;

/// 统计数据持久化条目
#[derive(Serialize, Deserialize)]
struct StatsEntry {
    success_count: u64,
    last_used_at: Option<String>,
}

// ============================================================================
// Admin API 公开结构
// ============================================================================

/// 凭据条目快照（用于 Admin API 读取）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialEntrySnapshot {
    /// 凭据唯一 ID
    pub id: u64,
    /// 是否来自本机 Kiro IDE
    pub local_ide: bool,
    /// 优先级
    pub priority: u32,
    /// 是否被禁用
    pub disabled: bool,
    /// 连续失败次数
    pub failure_count: u32,
    /// 认证方式
    pub auth_method: Option<String>,
    /// 是否有 Profile ARN
    pub has_profile_arn: bool,
    /// Token 过期时间
    pub expires_at: Option<String>,
    /// refreshToken 的 SHA-256 哈希（仅 OAuth 凭据，用于前端去重）
    pub refresh_token_hash: Option<String>,
    /// kiroApiKey 的 SHA-256 哈希（仅 API Key 凭据，用于前端去重）
    pub api_key_hash: Option<String>,
    /// kiroApiKey 的脱敏展示（仅 API Key 凭据，用于前端显示）
    pub masked_api_key: Option<String>,
    /// 用户邮箱（用于前端显示）
    pub email: Option<String>,
    /// API 调用成功次数
    pub success_count: u64,
    /// 最后一次 API 调用时间（RFC3339 格式）
    pub last_used_at: Option<String>,
    /// 是否配置了凭据级代理
    pub has_proxy: bool,
    /// 代理 URL（用于前端展示）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// Token 刷新连续失败次数
    pub refresh_failure_count: u32,
    /// 禁用原因
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// 端点名称（未显式配置时返回 None，由 Admin 层回退到默认值）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// 身份提供商（BuilderId / Enterprise / AzureAD 等）
    pub provider: Option<String>,
    /// IdC Start URL（重新登录时预填）
    pub start_url: Option<String>,
    /// OIDC/SSO 区域（重新登录时预填）
    pub auth_region: Option<String>,
    /// 订阅等级
    pub subscription_title: Option<String>,
    /// 额度用尽时间
    pub quota_exhausted_at: Option<String>,
    /// 最近一次凭据相关错误
    pub last_error: Option<String>,
    /// 最近一次错误时间
    pub last_error_at: Option<String>,
}

/// 企业 SSO（external_idp）登录用的 IdP 配置
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalIdpConfig {
    pub issuer_url: String,
    pub client_id: String,
    pub scopes: String,
}

/// 凭据管理器状态快照
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagerSnapshot {
    /// 凭据条目列表
    pub entries: Vec<CredentialEntrySnapshot>,
    /// 当前活跃凭据 ID
    pub current_id: u64,
    /// 总凭据数量
    pub total: usize,
    /// 可用凭据数量
    pub available: usize,
}

/// 多凭据 Token 管理器
///
/// 支持多个凭据的管理，实现固定优先级 + 故障转移策略
/// 故障统计基于 API 调用结果，而非 Token 刷新结果
pub struct MultiTokenManager {
    config: Config,
    proxy: Option<ProxyConfig>,
    /// 凭据条目列表
    entries: Mutex<Vec<CredentialEntry>>,
    /// 当前活动凭据 ID
    current_id: Mutex<u64>,
    /// Token 刷新锁，确保同一时间只有一个刷新操作
    refresh_lock: TokioMutex<()>,
    /// 凭据文件路径（用于回写）
    credentials_path: Option<PathBuf>,
    /// 是否为多凭据格式（数组格式才回写）
    is_multiple_format: bool,
    /// 负载均衡模式（运行时可修改）
    load_balancing_mode: Mutex<String>,
    /// 最近一次统计持久化时间（用于 debounce）
    last_stats_save_at: Mutex<Option<Instant>>,
    /// 统计数据是否有未落盘更新
    stats_dirty: AtomicBool,
}

/// 每个凭据最大 API 调用失败次数
const MAX_FAILURES_PER_CREDENTIAL: u32 = 3;
/// 统计数据持久化防抖间隔
const STATS_SAVE_DEBOUNCE: StdDuration = StdDuration::from_secs(30);

/// API 调用上下文
///
/// 绑定特定凭据的调用上下文，确保 token、credentials 和 id 的一致性
/// 用于解决并发调用时 current_id 竞态问题
#[derive(Clone)]
pub struct CallContext {
    /// 凭据 ID（用于 report_success/report_failure）
    pub id: u64,
    /// 凭据信息（用于构建请求头）
    pub credentials: KiroCredentials,
    /// 访问 Token
    pub token: String,
}

impl MultiTokenManager {
    /// 创建多凭据 Token 管理器
    ///
    /// # Arguments
    /// * `config` - 应用配置
    /// * `credentials` - 凭据列表
    /// * `proxy` - 可选的代理配置
    /// * `credentials_path` - 凭据文件路径（用于回写）
    /// * `is_multiple_format` - 是否为多凭据格式（数组格式才回写）
    pub fn new(
        config: Config,
        credentials: Vec<KiroCredentials>,
        proxy: Option<ProxyConfig>,
        credentials_path: Option<PathBuf>,
        is_multiple_format: bool,
    ) -> anyhow::Result<Self> {
        // 计算当前最大 ID，为没有 ID 的凭据分配新 ID
        let max_existing_id = credentials.iter().filter_map(|c| c.id).max().unwrap_or(0);
        let mut next_id = max_existing_id + 1;
        let mut has_new_ids = false;
        let mut has_new_machine_ids = false;
        let config_ref = &config;

        let entries: Vec<CredentialEntry> = credentials
            .into_iter()
            .map(|mut cred| {
                cred.canonicalize_auth_method();
                let id = cred.id.unwrap_or_else(|| {
                    let id = next_id;
                    next_id += 1;
                    cred.id = Some(id);
                    has_new_ids = true;
                    id
                });
                if cred.machine_id.is_none() {
                    cred.machine_id =
                        Some(machine_id::generate_from_credentials(&cred, config_ref));
                    has_new_machine_ids = true;
                }
                CredentialEntry {
                    id,
                    credentials: cred.clone(),
                    failure_count: 0,
                    refresh_failure_count: 0,
                    disabled: cred.disabled, // 从配置文件读取 disabled 状态
                    disabled_reason: if !cred.disabled {
                        None
                    } else if cred.quota_exhausted_at.is_some() {
                        Some(DisabledReason::QuotaExceeded)
                    } else {
                        Some(
                            cred.disabled_reason
                                .as_deref()
                                .and_then(DisabledReason::parse)
                                .unwrap_or(DisabledReason::Manual),
                        )
                    },
                    success_count: 0,
                    last_used_at: None,
                    last_error: None,
                    last_error_at: None,
                }
            })
            .collect();

        // 校验 API Key 凭据配置完整性：authMethod=api_key 时必须提供 kiroApiKey
        let mut entries = entries;
        for entry in &mut entries {
            if entry.credentials.kiro_api_key.is_none()
                && entry
                    .credentials
                    .auth_method
                    .as_deref()
                    .map(|m| m.eq_ignore_ascii_case("api_key") || m.eq_ignore_ascii_case("apikey"))
                    .unwrap_or(false)
            {
                tracing::warn!(
                    "凭据 #{} 配置了 authMethod=api_key 但缺少 kiroApiKey 字段，已自动禁用",
                    entry.id
                );
                entry.disabled = true;
                entry.disabled_reason = Some(DisabledReason::InvalidConfig);
            }
        }

        // 检测重复 ID
        let mut seen_ids = std::collections::HashSet::new();
        let mut duplicate_ids = Vec::new();
        for entry in &entries {
            if !seen_ids.insert(entry.id) {
                duplicate_ids.push(entry.id);
            }
        }
        if !duplicate_ids.is_empty() {
            anyhow::bail!("检测到重复的凭据 ID: {:?}", duplicate_ids);
        }

        // 选择初始凭据：优先级最高（priority 最小）的可用凭据，无可用凭据时为 0
        let initial_id = entries
            .iter()
            .filter(|e| !e.disabled)
            .min_by_key(|e| e.credentials.priority)
            .map(|e| e.id)
            .unwrap_or(0);

        let load_balancing_mode = config.load_balancing_mode.clone();
        let manager = Self {
            config,
            proxy,
            entries: Mutex::new(entries),
            current_id: Mutex::new(initial_id),
            refresh_lock: TokioMutex::new(()),
            credentials_path,
            is_multiple_format,
            load_balancing_mode: Mutex::new(load_balancing_mode),
            last_stats_save_at: Mutex::new(None),
            stats_dirty: AtomicBool::new(false),
        };

        // 如果有新分配的 ID 或新生成的 machineId，立即持久化到配置文件
        if has_new_ids || has_new_machine_ids {
            if let Err(e) = manager.persist_credentials() {
                tracing::warn!("补全凭据 ID/machineId 后持久化失败: {}", e);
            } else {
                tracing::info!("已补全凭据 ID/machineId 并写回配置文件");
            }
        }

        // 加载持久化的统计数据（success_count, last_used_at）
        manager.load_stats();

        Ok(manager)
    }

    /// 获取配置的引用
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 获取凭据总数
    pub fn total_count(&self) -> usize {
        self.entries.lock().len()
    }

    /// 获取可用凭据数量
    pub fn available_count(&self) -> usize {
        self.entries.lock().iter().filter(|e| !e.disabled).count()
    }

    /// 根据负载均衡模式选择下一个凭据
    ///
    /// - priority 模式：选择优先级最高（priority 最小）的可用凭据
    /// - balanced 模式：均衡选择可用凭据
    ///
    /// # 参数
    /// - `model`: 可选的模型名称，用于过滤支持该模型的凭据（如 opus 模型需要付费订阅）
    fn select_next_credential(&self, model: Option<&str>) -> Option<(u64, KiroCredentials)> {
        let entries = self.entries.lock();

        // 检查是否是 opus 模型
        let is_opus = model
            .map(|m| m.to_lowercase().contains("opus"))
            .unwrap_or(false);

        // 过滤可用凭据
        let available: Vec<_> = entries
            .iter()
            .filter(|e| {
                if e.disabled {
                    return false;
                }
                // 如果是 opus 模型，需要检查订阅等级
                if is_opus && !e.credentials.supports_opus() {
                    return false;
                }
                true
            })
            .collect();

        if available.is_empty() {
            return None;
        }

        let mode = self.load_balancing_mode.lock().clone();
        let mode = mode.as_str();

        match mode {
            "balanced" => {
                // 分层 Least-Used：只在优先级最高（数字最小）的一层里均衡，
                // 层内选成功次数最少的凭据。把某个凭据单独设为更高优先级即可集中消耗它，
                // 所有凭据优先级相同时等价于全局均衡。
                let top_priority = available.iter().map(|e| e.credentials.priority).min()?;
                let entry = available
                    .iter()
                    .filter(|e| e.credentials.priority == top_priority)
                    .min_by_key(|e| e.success_count)?;

                Some((entry.id, entry.credentials.clone()))
            }
            _ => {
                // priority 模式（默认）：选择优先级最高的
                let entry = available.iter().min_by_key(|e| e.credentials.priority)?;
                Some((entry.id, entry.credentials.clone()))
            }
        }
    }

    /// 获取 API 调用上下文
    ///
    /// 返回绑定了 id、credentials 和 token 的调用上下文
    /// 确保整个 API 调用过程中使用一致的凭据信息
    ///
    /// 如果 Token 过期或即将过期，会自动刷新
    /// Token 刷新失败会累计到当前凭据，达到阈值后禁用并切换
    ///
    /// # 参数
    /// - `model`: 可选的模型名称，用于过滤支持该模型的凭据（如 opus 模型需要付费订阅）
    pub async fn acquire_context(&self, model: Option<&str>) -> anyhow::Result<CallContext> {
        let total = self.total_count();
        let max_attempts = (total * MAX_FAILURES_PER_CREDENTIAL as usize).max(1);
        let mut attempt_count = 0;

        loop {
            if attempt_count >= max_attempts {
                anyhow::bail!(
                    "所有凭据均无法获取有效 Token（可用: {}/{}）",
                    self.available_count(),
                    total
                );
            }

            let (id, credentials) = {
                let is_balanced = self.load_balancing_mode.lock().as_str() == "balanced";

                // balanced 模式：每次请求都重新均衡选择，不固定 current_id
                // priority 模式：优先使用 current_id 指向的凭据
                let current_hit = if is_balanced {
                    None
                } else {
                    let needs_opus = model
                        .map(|m| m.to_lowercase().contains("opus"))
                        .unwrap_or(false);
                    let entries = self.entries.lock();
                    let current_id = *self.current_id.lock();
                    entries
                        .iter()
                        .find(|e| {
                            e.id == current_id
                                && !e.disabled
                                && (!needs_opus || e.credentials.supports_opus())
                        })
                        .map(|e| (e.id, e.credentials.clone()))
                };

                if let Some(hit) = current_hit {
                    hit
                } else {
                    // 当前凭据不可用或 balanced 模式，根据负载均衡策略选择
                    let mut best = self.select_next_credential(model);

                    // 没有可用凭据：如果是"自动禁用导致全灭"，做一次类似重启的自愈
                    if best.is_none() {
                        let mut entries = self.entries.lock();
                        if entries.iter().any(|e| {
                            e.disabled && e.disabled_reason == Some(DisabledReason::TooManyFailures)
                        }) {
                            tracing::warn!(
                                "所有凭据均已被自动禁用，执行自愈：重置失败计数并重新启用（等价于重启）"
                            );
                            for e in entries.iter_mut() {
                                if e.disabled_reason == Some(DisabledReason::TooManyFailures) {
                                    e.disabled = false;
                                    e.disabled_reason = None;
                                    e.failure_count = 0;
                                }
                            }
                            drop(entries);
                            best = self.select_next_credential(model);
                        }
                    }

                    if let Some((new_id, new_creds)) = best {
                        // 更新 current_id
                        let mut current_id = self.current_id.lock();
                        *current_id = new_id;
                        (new_id, new_creds)
                    } else {
                        let entries = self.entries.lock();
                        // 注意：必须在 bail! 之前计算 available_count，
                        // 因为 available_count() 会尝试获取 entries 锁，
                        // 而此时我们已经持有该锁，会导致死锁
                        let available = entries.iter().filter(|e| !e.disabled).count();
                        anyhow::bail!("所有凭据均已禁用（{}/{}）", available, total);
                    }
                }
            };

            // 尝试获取/刷新 Token
            match self.try_ensure_token(id, &credentials).await {
                Ok(ctx) => {
                    return Ok(ctx);
                }
                Err(e) => {
                    // refreshToken 永久失效 → 立即禁用，不累计重试
                    self.record_error(id, format!("Token 刷新失败: {}", e));
                    let has_available = if e.downcast_ref::<RefreshTokenInvalidError>().is_some() {
                        tracing::warn!("凭据 #{} refreshToken 永久失效: {}", id, e);
                        self.report_refresh_token_invalid(id)
                    } else {
                        tracing::warn!("凭据 #{} Token 刷新失败: {}", id, e);
                        self.report_refresh_failure(id)
                    };
                    attempt_count += 1;
                    if !has_available {
                        anyhow::bail!("所有凭据均已禁用（0/{}）", total);
                    }
                }
            }
        }
    }

    /// 选择优先级最高的未禁用凭据作为当前凭据（内部方法）
    ///
    /// 纯粹按优先级选择，不排除当前凭据，用于优先级变更后立即生效
    fn select_highest_priority(&self) {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（不排除当前凭据）
        if let Some(best) = entries
            .iter()
            .filter(|e| !e.disabled)
            .min_by_key(|e| e.credentials.priority)
        {
            if best.id != *current_id {
                tracing::info!(
                    "优先级变更后切换凭据: #{} -> #{}（优先级 {}）",
                    *current_id,
                    best.id,
                    best.credentials.priority
                );
                *current_id = best.id;
            }
        }
    }

    /// 尝试使用指定凭据获取有效 Token
    ///
    /// 使用双重检查锁定模式，确保同一时间只有一个刷新操作
    ///
    /// # Arguments
    /// * `id` - 凭据 ID，用于更新正确的条目
    /// * `credentials` - 凭据信息
    async fn try_ensure_token(
        &self,
        id: u64,
        credentials: &KiroCredentials,
    ) -> anyhow::Result<CallContext> {
        // API Key 凭据直接使用 kiro_api_key 作为 Bearer Token，无需刷新
        if credentials.is_api_key_credential() {
            let token = credentials
                .kiro_api_key
                .clone()
                .ok_or_else(|| anyhow::anyhow!("API Key 凭据缺少 kiroApiKey"))?;

            let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
            let (resolved_credentials, changed) = resolve_profile_arn(
                credentials,
                &self.config,
                &token,
                effective_proxy.as_ref(),
                false,
            )
            .await?;

            if changed {
                {
                    let mut entries = self.entries.lock();
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                        entry.credentials = resolved_credentials.clone();
                    }
                }
                if let Err(e) = self.persist_credentials() {
                    tracing::warn!("profileArn 更新后持久化失败（不影响本次请求）: {}", e);
                }
            }

            return Ok(CallContext {
                id,
                credentials: resolved_credentials,
                token,
            });
        }

        // 第一次检查（无锁）：快速判断是否需要刷新
        let needs_refresh = is_token_expired(credentials) || is_token_expiring_soon(credentials);

        let creds = if needs_refresh {
            // 获取刷新锁，确保同一时间只有一个刷新操作
            let _guard = self.refresh_lock.lock().await;

            // 第二次检查：获取锁后重新读取凭据，因为其他请求可能已经完成刷新
            let current_creds = {
                let entries = self.entries.lock();
                entries
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.credentials.clone())
                    .ok_or_else(|| anyhow::anyhow!("凭据 #{} 不存在", id))?
            };

            if is_token_expired(&current_creds) || is_token_expiring_soon(&current_creds) {
                // 确实需要刷新
                let effective_proxy = current_creds.effective_proxy(self.proxy.as_ref());
                let mut new_creds =
                    refresh_token(&current_creds, &self.config, effective_proxy.as_ref()).await?;

                let (resolved_creds, changed) = resolve_profile_arn(
                    &new_creds,
                    &self.config,
                    new_creds
                        .access_token
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("刷新后无 accessToken"))?,
                    effective_proxy.as_ref(),
                    false,
                )
                .await?;
                new_creds = resolved_creds;

                if is_token_expired(&new_creds) {
                    anyhow::bail!("刷新后的 Token 仍然无效或已过期");
                }

                // 更新凭据
                {
                    let mut entries = self.entries.lock();
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                        entry.credentials = new_creds.clone();
                    }
                }

                // 回写凭据到文件（仅多凭据格式），失败只记录警告
                if changed {
                    tracing::info!("凭据 #{} 已自动解析并缓存 profileArn", id);
                }
                if let Err(e) = self.persist_credentials() {
                    tracing::warn!("Token/profileArn 更新后持久化失败（不影响本次请求）: {}", e);
                }

                new_creds
            } else {
                // 其他请求已经完成刷新，直接使用新凭据
                tracing::debug!("Token 已被其他请求刷新，跳过刷新");
                current_creds
            }
        } else {
            credentials.clone()
        };

        let token = creds
            .access_token
            .clone()
            .ok_or_else(|| anyhow::anyhow!("没有可用的 accessToken"))?;

        let effective_proxy = creds.effective_proxy(self.proxy.as_ref());
        let (resolved_creds, changed) = resolve_profile_arn(
            &creds,
            &self.config,
            &token,
            effective_proxy.as_ref(),
            true,
        )
        .await?;

        if changed {
            {
                let mut entries = self.entries.lock();
                if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                    entry.credentials = resolved_creds.clone();
                }
            }
            tracing::info!("凭据 #{} 已自动解析并缓存 profileArn", id);
            if let Err(e) = self.persist_credentials() {
                tracing::warn!("profileArn 更新后持久化失败（不影响本次请求）: {}", e);
            }
        }

        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.refresh_failure_count = 0;
            }
        }

        Ok(CallContext {
            id,
            credentials: resolved_creds,
            token,
        })
    }

    /// 将凭据列表回写到源文件
    ///
    /// 仅在以下条件满足时回写：
    /// - 源文件是多凭据格式（数组）
    /// - credentials_path 已设置
    ///
    /// # Returns
    /// - `Ok(true)` - 成功写入文件
    /// - `Ok(false)` - 跳过写入（非多凭据格式或无路径配置）
    /// - `Err(_)` - 写入失败
    pub(crate) fn persist_credentials(&self) -> anyhow::Result<bool> {
        use anyhow::Context;

        // 仅多凭据格式才回写
        if !self.is_multiple_format {
            return Ok(false);
        }

        let path = match &self.credentials_path {
            Some(p) => p,
            None => return Ok(false),
        };

        // 收集所有凭据
        let credentials: Vec<KiroCredentials> = {
            let entries = self.entries.lock();
            entries
                .iter()
                .map(|e| {
                    let mut cred = e.credentials.clone();
                    cred.canonicalize_auth_method();
                    // 同步 disabled 状态到凭据对象
                    cred.disabled = e.disabled;
                    if e.disabled_reason != Some(DisabledReason::QuotaExceeded) {
                        cred.quota_exhausted_at = None;
                    }
                    // InvalidConfig 每次启动都会重新校验，不落盘
                    cred.disabled_reason = match e.disabled_reason {
                        Some(r) if e.disabled && r != DisabledReason::InvalidConfig => {
                            Some(r.as_str().to_string())
                        }
                        _ => None,
                    };
                    cred
                })
                .collect()
        };

        // 序列化为 pretty JSON
        let json = serde_json::to_string_pretty(&credentials).context("序列化凭据失败")?;

        // 写入文件（在 Tokio runtime 内使用 block_in_place 避免阻塞 worker）
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| std::fs::write(path, &json))
                .with_context(|| format!("回写凭据文件失败: {:?}", path))?;
        } else {
            std::fs::write(path, &json).with_context(|| format!("回写凭据文件失败: {:?}", path))?;
        }

        tracing::debug!("已回写凭据到文件: {:?}", path);
        Ok(true)
    }

    /// 获取缓存目录（凭据文件所在目录）
    pub fn cache_dir(&self) -> Option<PathBuf> {
        self.credentials_path
            .as_ref()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    }

    /// 统计数据文件路径
    fn stats_path(&self) -> Option<PathBuf> {
        self.cache_dir().map(|d| d.join("kiro_stats.json"))
    }

    /// 从磁盘加载统计数据并应用到当前条目
    fn load_stats(&self) {
        let path = match self.stats_path() {
            Some(p) => p,
            None => return,
        };

        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => return, // 首次运行时文件不存在
        };

        let stats: HashMap<String, StatsEntry> = match serde_json::from_str(&content) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("解析统计缓存失败，将忽略: {}", e);
                return;
            }
        };

        let mut entries = self.entries.lock();
        for entry in entries.iter_mut() {
            if let Some(s) = stats.get(&entry.id.to_string()) {
                entry.success_count = s.success_count;
                entry.last_used_at = s.last_used_at.clone();
            }
        }
        *self.last_stats_save_at.lock() = Some(Instant::now());
        self.stats_dirty.store(false, Ordering::Relaxed);
        tracing::info!("已从缓存加载 {} 条统计数据", stats.len());
    }

    /// 将当前统计数据持久化到磁盘
    fn save_stats(&self) {
        let path = match self.stats_path() {
            Some(p) => p,
            None => return,
        };

        let stats: HashMap<String, StatsEntry> = {
            let entries = self.entries.lock();
            entries
                .iter()
                .map(|e| {
                    (
                        e.id.to_string(),
                        StatsEntry {
                            success_count: e.success_count,
                            last_used_at: e.last_used_at.clone(),
                        },
                    )
                })
                .collect()
        };

        match serde_json::to_string_pretty(&stats) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&path, json) {
                    tracing::warn!("保存统计缓存失败: {}", e);
                } else {
                    *self.last_stats_save_at.lock() = Some(Instant::now());
                    self.stats_dirty.store(false, Ordering::Relaxed);
                }
            }
            Err(e) => tracing::warn!("序列化统计数据失败: {}", e),
        }
    }

    /// 标记统计数据已更新，并按 debounce 策略决定是否立即落盘
    fn save_stats_debounced(&self) {
        self.stats_dirty.store(true, Ordering::Relaxed);

        let should_flush = {
            let last = *self.last_stats_save_at.lock();
            match last {
                Some(last_saved_at) => last_saved_at.elapsed() >= STATS_SAVE_DEBOUNCE,
                None => true,
            }
        };

        if should_flush {
            self.save_stats();
        }
    }

    /// 报告指定凭据 API 调用成功
    ///
    /// 重置该凭据的失败计数
    ///
    /// # Arguments
    /// * `id` - 凭据 ID（来自 CallContext）
    pub fn report_success(&self, id: u64) {
        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.failure_count = 0;
                entry.refresh_failure_count = 0;
                entry.success_count += 1;
                entry.last_used_at = Some(Utc::now().to_rfc3339());
                entry.last_error = None;
                entry.last_error_at = None;
                tracing::debug!(
                    "凭据 #{} API 调用成功（累计 {} 次）",
                    id,
                    entry.success_count
                );
            }
        }
        self.save_stats_debounced();
    }

    /// 记录凭据最近一次错误（用于 Admin 面板展示登录态问题）
    pub fn record_error(&self, id: u64, message: impl AsRef<str>) {
        let message = message.as_ref().trim();
        let message: String = if message.chars().count() > MAX_LAST_ERROR_LEN {
            let truncated: String = message.chars().take(MAX_LAST_ERROR_LEN).collect();
            format!("{}…", truncated)
        } else {
            message.to_string()
        };
        let mut entries = self.entries.lock();
        if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
            entry.last_error = Some(message);
            entry.last_error_at = Some(Utc::now().to_rfc3339());
        }
    }

    /// 报告指定凭据 API 调用失败
    ///
    /// 增加失败计数，达到阈值时禁用凭据并切换到优先级最高的可用凭据
    /// 返回是否还有可用凭据可以重试
    ///
    /// # Arguments
    /// * `id` - 凭据 ID（来自 CallContext）
    pub fn report_failure(&self, id: u64) -> bool {
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            if entry.disabled {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.failure_count += 1;
            entry.last_used_at = Some(Utc::now().to_rfc3339());
            let failure_count = entry.failure_count;

            tracing::warn!(
                "凭据 #{} API 调用失败（{}/{}）",
                id,
                failure_count,
                MAX_FAILURES_PER_CREDENTIAL
            );

            if failure_count >= MAX_FAILURES_PER_CREDENTIAL {
                entry.disabled = true;
                entry.disabled_reason = Some(DisabledReason::TooManyFailures);
                tracing::error!("凭据 #{} 已连续失败 {} 次，已被禁用", id, failure_count);

                // 切换到优先级最高的可用凭据
                if let Some(next) = entries
                    .iter()
                    .filter(|e| !e.disabled)
                    .min_by_key(|e| e.credentials.priority)
                {
                    *current_id = next.id;
                    tracing::info!(
                        "已切换到凭据 #{}（优先级 {}）",
                        next.id,
                        next.credentials.priority
                    );
                } else {
                    tracing::error!("所有凭据均已禁用！");
                }
            }

            entries.iter().any(|e| !e.disabled)
        };
        self.save_stats_debounced();
        result
    }

    /// 报告指定凭据额度已用尽
    ///
    /// 用于处理 `MONTHLY_REQUEST_COUNT` / `ServiceQuotaExceededException`：
    /// - 立即禁用该凭据（不等待连续失败阈值）
    /// - 切换到下一个可用凭据继续重试
    /// - 持久化 disabled，避免重启后再次打到已用尽的凭据
    /// - 返回是否还有可用凭据
    pub fn report_quota_exhausted(&self, id: u64) -> bool {
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            if entry.disabled {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.disabled = true;
            entry.disabled_reason = Some(DisabledReason::QuotaExceeded);
            entry.credentials.quota_exhausted_at = Some(Utc::now().to_rfc3339());
            entry.last_used_at = Some(Utc::now().to_rfc3339());
            // 设为阈值，便于在管理面板中直观看到该凭据已不可用
            entry.failure_count = MAX_FAILURES_PER_CREDENTIAL;

            tracing::error!("凭据 #{} 额度已用尽（MONTHLY_REQUEST_COUNT），已被禁用", id);

            // 切换到优先级最高的可用凭据
            if let Some(next) = entries
                .iter()
                .filter(|e| !e.disabled)
                .min_by_key(|e| e.credentials.priority)
            {
                *current_id = next.id;
                tracing::info!(
                    "已切换到凭据 #{}（优先级 {}）",
                    next.id,
                    next.credentials.priority
                );
                true
            } else {
                tracing::error!("所有凭据均已禁用！");
                false
            }
        };
        self.save_stats_debounced();
        if let Err(e) = self.persist_credentials() {
            tracing::warn!("额度用尽后持久化禁用状态失败: {}", e);
        }
        result
    }

    /// 找出本月额度重置后应恢复的凭据（额度用尽时间早于最近一次已到达的 1 日 00:30 UTC）
    fn quota_recovery_candidates(&self, now: DateTime<Utc>) -> Vec<u64> {
        let reset_at = last_completed_quota_reset(now);
        self.entries
            .lock()
            .iter()
            .filter(|e| {
                e.disabled_reason == Some(DisabledReason::QuotaExceeded)
                    && quota_exhausted_before_reset(&e.credentials, reset_at)
            })
            .map(|e| e.id)
            .collect()
    }

    /// 重新启用指定的额度用尽凭据，并按优先级切回可用凭据
    fn reenable_quota_exhausted(&self, ids: &[u64]) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let mut enabled_ids = Vec::new();
        {
            let mut entries = self.entries.lock();
            for entry in entries.iter_mut() {
                if !ids.contains(&entry.id) {
                    continue;
                }
                if entry.disabled_reason != Some(DisabledReason::QuotaExceeded) {
                    continue;
                }
                entry.disabled = false;
                entry.disabled_reason = None;
                entry.failure_count = 0;
                entry.refresh_failure_count = 0;
                entry.credentials.quota_exhausted_at = None;
                enabled_ids.push(entry.id);
            }
        }
        if enabled_ids.is_empty() {
            return 0;
        }
        tracing::info!(
            "月度额度重置后已重新启用 {} 个凭据: {:?}",
            enabled_ids.len(),
            enabled_ids
        );
        self.select_highest_priority();
        if let Err(e) = self.persist_credentials() {
            tracing::warn!("额度恢复后持久化失败: {}", e);
        }
        enabled_ids.len()
    }

    /// 月度额度重置后刷新因额度用尽禁用的凭据余额，有剩余则重新启用。
    ///
    /// 查询失败时仍启用（重置时刻固定，若实际仍无额度会在下次请求再次禁用）。
    pub async fn recover_quota_exhausted_after_reset(&self) -> usize {
        self.recover_quota_exhausted_as_of(Utc::now()).await
    }

    async fn recover_quota_exhausted_as_of(&self, now: DateTime<Utc>) -> usize {
        let reset_at = last_completed_quota_reset(now);
        let ids = self.quota_recovery_candidates(now);
        if ids.is_empty() {
            return 0;
        }

        tracing::info!(
            "月度额度重置（{} UTC），刷新 {} 个因额度用尽禁用的凭据余额",
            reset_at,
            ids.len()
        );

        let mut to_enable = Vec::new();
        let mut still_exhausted = Vec::new();
        for id in ids {
            match self.get_usage_limits_for(id).await {
                Ok(usage) => {
                    let remaining = (usage.usage_limit() - usage.current_usage()).max(0.0);
                    if remaining > 0.0 {
                        tracing::info!(
                            "凭据 #{} 余额已刷新，剩余 {:.1}，将重新启用",
                            id,
                            remaining
                        );
                        to_enable.push(id);
                    } else {
                        tracing::info!("凭据 #{} 月度重置后仍无剩余额度，保持禁用", id);
                        still_exhausted.push(id);
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "凭据 #{} 刷新余额失败（{}），按月度重置直接启用",
                        id,
                        e
                    );
                    to_enable.push(id);
                }
            }
        }

        self.mark_quota_still_exhausted(&still_exhausted, now);
        self.reenable_quota_exhausted(&to_enable)
    }

    /// 本月已确认无额度：把用尽时间推到现在，避免每小时轮询重复查询
    fn mark_quota_still_exhausted(&self, ids: &[u64], now: DateTime<Utc>) {
        if ids.is_empty() {
            return;
        }
        let stamp = now.to_rfc3339();
        {
            let mut entries = self.entries.lock();
            for entry in entries.iter_mut() {
                if ids.contains(&entry.id)
                    && entry.disabled_reason == Some(DisabledReason::QuotaExceeded)
                {
                    entry.credentials.quota_exhausted_at = Some(stamp.clone());
                }
            }
        }
        if let Err(e) = self.persist_credentials() {
            tracing::warn!("更新额度用尽时间失败: {}", e);
        }
    }

    /// 报告指定凭据刷新 Token 失败。
    ///
    /// 连续刷新失败达到阈值后禁用凭据并切换，阈值内保持当前凭据不切换，
    /// 与 API 401/403 的累计失败策略保持一致。
    pub fn report_refresh_failure(&self, id: u64) -> bool {
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            if entry.disabled {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.last_used_at = Some(Utc::now().to_rfc3339());
            entry.refresh_failure_count += 1;
            let refresh_failure_count = entry.refresh_failure_count;

            tracing::warn!(
                "凭据 #{} Token 刷新失败（{}/{}）",
                id,
                refresh_failure_count,
                MAX_FAILURES_PER_CREDENTIAL
            );

            if refresh_failure_count < MAX_FAILURES_PER_CREDENTIAL {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.disabled = true;
            entry.disabled_reason = Some(DisabledReason::TooManyRefreshFailures);

            tracing::error!(
                "凭据 #{} Token 已连续刷新失败 {} 次，已被禁用",
                id,
                refresh_failure_count
            );

            if let Some(next) = entries
                .iter()
                .filter(|e| !e.disabled)
                .min_by_key(|e| e.credentials.priority)
            {
                *current_id = next.id;
                tracing::info!(
                    "已切换到凭据 #{}（优先级 {}）",
                    next.id,
                    next.credentials.priority
                );
                true
            } else {
                tracing::error!("所有凭据均已禁用！");
                false
            }
        };
        self.save_stats_debounced();
        result
    }

    /// 报告指定凭据的 refreshToken 永久失效（invalid_grant）。
    ///
    /// 立即禁用凭据，不累计、不重试。
    /// 返回是否还有可用凭据。
    pub fn report_refresh_token_invalid(&self, id: u64) -> bool {
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            if entry.disabled {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.last_used_at = Some(Utc::now().to_rfc3339());
            entry.disabled = true;
            entry.disabled_reason = Some(DisabledReason::InvalidRefreshToken);

            tracing::error!(
                "凭据 #{} refreshToken 已失效 (invalid_grant)，已立即禁用",
                id
            );

            if let Some(next) = entries
                .iter()
                .filter(|e| !e.disabled)
                .min_by_key(|e| e.credentials.priority)
            {
                *current_id = next.id;
                tracing::info!(
                    "已切换到凭据 #{}（优先级 {}）",
                    next.id,
                    next.credentials.priority
                );
                true
            } else {
                tracing::error!("所有凭据均已禁用！");
                false
            }
        };
        self.save_stats_debounced();
        result
    }

    /// 切换到优先级最高的可用凭据
    ///
    /// 返回是否成功切换
    pub fn switch_to_next(&self) -> bool {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（排除当前凭据）
        if let Some(next) = entries
            .iter()
            .filter(|e| !e.disabled && e.id != *current_id)
            .min_by_key(|e| e.credentials.priority)
        {
            *current_id = next.id;
            tracing::info!(
                "已切换到凭据 #{}（优先级 {}）",
                next.id,
                next.credentials.priority
            );
            true
        } else {
            // 没有其他可用凭据，检查当前凭据是否可用
            entries.iter().any(|e| e.id == *current_id && !e.disabled)
        }
    }

    // ========================================================================
    // Admin API 方法
    // ========================================================================

    /// 获取管理器状态快照（用于 Admin API）
    pub fn snapshot(&self) -> ManagerSnapshot {
        let entries = self.entries.lock();
        let current_id = *self.current_id.lock();
        let available = entries.iter().filter(|e| !e.disabled).count();

        ManagerSnapshot {
            entries: entries
                .iter()
                .map(|e| CredentialEntrySnapshot {
                    id: e.id,
                    local_ide: e.credentials.local_ide,
                    priority: e.credentials.priority,
                    disabled: e.disabled,
                    failure_count: e.failure_count,
                    auth_method: if e.credentials.is_api_key_credential() {
                        Some("api_key".to_string())
                    } else {
                        e.credentials.auth_method.as_deref().map(|m| {
                            if m.eq_ignore_ascii_case("builder-id") || m.eq_ignore_ascii_case("iam")
                            {
                                "idc".to_string()
                            } else {
                                m.to_string()
                            }
                        })
                    },
                    has_profile_arn: e.credentials.profile_arn.is_some(),
                    expires_at: if e.credentials.is_api_key_credential() {
                        None // API Key 凭据本地不维护过期时间（服务端策略未知）
                    } else {
                        e.credentials.expires_at.clone()
                    },
                    refresh_token_hash: if e.credentials.is_api_key_credential() {
                        None
                    } else {
                        e.credentials.refresh_token.as_deref().map(sha256_hex)
                    },
                    api_key_hash: if e.credentials.is_api_key_credential() {
                        e.credentials.kiro_api_key.as_deref().map(sha256_hex)
                    } else {
                        None
                    },
                    masked_api_key: if e.credentials.is_api_key_credential() {
                        e.credentials.kiro_api_key.as_deref().map(mask_api_key)
                    } else {
                        None
                    },
                    email: e.credentials.email.clone(),
                    success_count: e.success_count,
                    last_used_at: e.last_used_at.clone(),
                    has_proxy: e.credentials.proxy_url.is_some(),
                    proxy_url: e.credentials.proxy_url.clone(),
                    refresh_failure_count: e.refresh_failure_count,
                    disabled_reason: e.disabled_reason.map(|r| r.as_str().to_string()),
                    endpoint: e.credentials.endpoint.clone(),
                    provider: e.credentials.provider.clone(),
                    start_url: e.credentials.start_url.clone(),
                    auth_region: e.credentials.auth_region.clone(),
                    subscription_title: e.credentials.subscription_title.clone(),
                    quota_exhausted_at: e.credentials.quota_exhausted_at.clone(),
                    last_error: e.last_error.clone(),
                    last_error_at: e.last_error_at.clone(),
                })
                .collect(),
            current_id,
            total: entries.len(),
            available,
        }
    }

    /// 设置凭据禁用状态（Admin API）
    pub fn set_disabled(&self, id: u64, disabled: bool) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.disabled = disabled;
            if !disabled {
                // 启用时重置失败计数
                entry.failure_count = 0;
                entry.refresh_failure_count = 0;
                entry.disabled_reason = None;
                entry.last_error = None;
                entry.last_error_at = None;
                entry.credentials.quota_exhausted_at = None;
            } else {
                entry.disabled_reason = Some(DisabledReason::Manual);
                entry.credentials.quota_exhausted_at = None;
            }
        }
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 设置凭据优先级（Admin API）
    ///
    /// 修改优先级后会立即按新优先级重新选择当前凭据。
    /// 即使持久化失败，内存中的优先级和当前凭据选择也会生效。
    pub fn set_priority(&self, id: u64, priority: u32) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.credentials.priority = priority;
        }
        // 立即按新优先级重新选择当前凭据（无论持久化是否成功）
        self.select_highest_priority();
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 批量设置优先级（Admin API），全部校验通过后才修改，一次落盘
    pub fn set_priorities(&self, updates: &[(u64, u32)]) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            if let Some((missing, _)) = updates
                .iter()
                .find(|(id, _)| !entries.iter().any(|e| e.id == *id))
            {
                anyhow::bail!("凭据不存在: {}", missing);
            }
            for (id, priority) in updates {
                if let Some(entry) = entries.iter_mut().find(|e| e.id == *id) {
                    entry.credentials.priority = *priority;
                }
            }
        }
        self.select_highest_priority();
        self.persist_credentials()?;
        Ok(())
    }

    /// 重置凭据失败计数并重新启用（Admin API）
    pub fn reset_and_enable(&self, id: u64) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            if entry.disabled_reason == Some(DisabledReason::InvalidConfig) {
                anyhow::bail!("凭据 #{} 因配置无效被禁用，请修正配置后重启服务", id);
            }
            entry.failure_count = 0;
            entry.refresh_failure_count = 0;
            entry.disabled = false;
            entry.disabled_reason = None;
            entry.credentials.quota_exhausted_at = None;
            entry.last_error = None;
            entry.last_error_at = None;
        }
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 更新已禁用凭据的 refreshToken（登录/重新登录使用）
    ///
    /// 前置条件：凭据必须已禁用。
    pub fn update_refresh_token(
        &self,
        id: u64,
        new_refresh_token: String,
        new_access_token: Option<String>,
        new_expires_at: Option<String>,
    ) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let idx = entries
                .iter()
                .position(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;

            if !entries[idx].disabled {
                anyhow::bail!(
                    "只能为已禁用的凭据更新 refreshToken（请先禁用凭据 #{}）",
                    id
                );
            }

            let tmp_creds = KiroCredentials {
                refresh_token: Some(new_refresh_token.clone()),
                ..entries[idx].credentials.clone()
            };
            validate_refresh_token(&tmp_creds)?;

            let new_hash = sha256_hex(&new_refresh_token);
            let duplicate = entries.iter().enumerate().any(|(i, e)| {
                i != idx
                    && e.credentials
                        .refresh_token
                        .as_ref()
                        .map(|t| sha256_hex(t) == new_hash)
                        .unwrap_or(false)
            });
            if duplicate {
                anyhow::bail!("refreshToken 与其他凭据重复");
            }

            let entry = &mut entries[idx];
            entry.credentials.refresh_token = Some(new_refresh_token);
            entry.credentials.access_token = new_access_token;
            entry.credentials.expires_at = new_expires_at;
            entry.refresh_failure_count = 0;
        }
        self.persist_credentials()?;
        tracing::info!("凭据 #{} refreshToken 已更新", id);
        Ok(())
    }

    /// 企业 SSO 直连登录所需的 IdP 配置：优先取 `prefer_id` 凭据，
    /// 否则取 ID 最大（最近添加）的企业 SSO 凭据。
    pub fn find_external_idp_config(&self, prefer_id: Option<u64>) -> Option<ExternalIdpConfig> {
        let entries = self.entries.lock();
        let config_of = |c: &KiroCredentials| {
            if !c.is_external_idp_credential() {
                return None;
            }
            let issuer_url = c.issuer_url.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
            let client_id = c.client_id.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
            Some(ExternalIdpConfig {
                issuer_url: issuer_url.to_string(),
                client_id: client_id.to_string(),
                scopes: c.scopes.as_deref().unwrap_or("").trim().to_string(),
            })
        };
        if let Some(found) = prefer_id
            .and_then(|id| entries.iter().find(|e| e.id == id))
            .and_then(|e| config_of(&e.credentials))
        {
            return Some(found);
        }
        entries
            .iter()
            .filter_map(|e| config_of(&e.credentials).map(|c| (e.id, c)))
            .max_by_key(|(id, _)| *id)
            .map(|(_, c)| c)
    }

    /// 更新 external_idp 重新登录拿到的 token 和刷新元数据。
    ///
    /// 原凭据若来自其他登录方式（如企业 IdC 迁移到 Entra）或换了 IdP，
    /// 旧的 profileArn / startUrl / authRegion 属于原账号体系，一并清掉，profileArn 在下次请求时重新解析。
    pub fn update_external_idp_relogin(
        &self,
        id: u64,
        new_refresh_token: String,
        new_access_token: Option<String>,
        new_expires_at: Option<String>,
        client_id: String,
        token_endpoint: String,
        issuer_url: String,
        scopes: String,
    ) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let idx = entries
                .iter()
                .position(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;

            if !entries[idx].disabled {
                anyhow::bail!(
                    "只能为已禁用的凭据更新 external_idp Token（请先禁用凭据 #{}）",
                    id
                );
            }

            let tmp_creds = KiroCredentials {
                refresh_token: Some(new_refresh_token.clone()),
                auth_method: Some("external_idp".to_string()),
                provider: Some("AzureAD".to_string()),
                client_id: Some(client_id.clone()),
                client_secret: None,
                token_endpoint: Some(token_endpoint.clone()),
                issuer_url: Some(issuer_url.clone()),
                scopes: Some(scopes.clone()),
                ..entries[idx].credentials.clone()
            };
            validate_refresh_token(&tmp_creds)?;

            let new_hash = sha256_hex(&new_refresh_token);
            let duplicate = entries.iter().enumerate().any(|(i, e)| {
                i != idx
                    && e.credentials
                        .refresh_token
                        .as_ref()
                        .map(|t| sha256_hex(t) == new_hash)
                        .unwrap_or(false)
            });
            if duplicate {
                anyhow::bail!("refreshToken 与其他凭据重复");
            }

            let entry = &mut entries[idx];
            let same_idp = entry.credentials.is_external_idp_credential()
                && entry.credentials.issuer_url.as_deref() == Some(issuer_url.as_str());
            if !same_idp {
                entry.credentials.profile_arn = None;
                entry.credentials.start_url = None;
                entry.credentials.auth_region = None;
                entry.credentials.subscription_title = None;
            }
            entry.credentials.refresh_token = Some(new_refresh_token);
            entry.credentials.access_token = new_access_token;
            entry.credentials.expires_at = new_expires_at;
            entry.credentials.auth_method = Some("external_idp".to_string());
            entry.credentials.provider = Some("AzureAD".to_string());
            entry.credentials.client_id = Some(client_id);
            entry.credentials.client_secret = None;
            entry.credentials.token_endpoint = Some(token_endpoint);
            entry.credentials.issuer_url = Some(issuer_url);
            entry.credentials.scopes = Some(scopes);
            entry.refresh_failure_count = 0;
        }
        self.persist_credentials()?;
        tracing::info!("凭据 #{} external_idp Token 已更新", id);
        Ok(())
    }

    /// 更新 IdC 重新登录拿到的 token 和 OIDC 客户端信息。
    ///
    /// 重新登录会注册新的 OIDC 客户端，新 refreshToken 只能用新的 clientId/clientSecret 刷新，
    /// 所以必须连同客户端信息、startUrl、authRegion 一起替换。
    #[allow(clippy::too_many_arguments)]
    pub fn update_idc_relogin(
        &self,
        id: u64,
        new_refresh_token: String,
        new_access_token: Option<String>,
        new_expires_at: Option<String>,
        client_id: String,
        client_secret: String,
        start_url: String,
        auth_region: String,
        provider: String,
    ) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let idx = entries
                .iter()
                .position(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;

            if !entries[idx].disabled {
                anyhow::bail!(
                    "只能为已禁用的凭据更新 IdC Token（请先禁用凭据 #{}）",
                    id
                );
            }

            let tmp_creds = KiroCredentials {
                refresh_token: Some(new_refresh_token.clone()),
                auth_method: Some("idc".to_string()),
                client_id: Some(client_id.clone()),
                client_secret: Some(client_secret.clone()),
                ..entries[idx].credentials.clone()
            };
            validate_refresh_token(&tmp_creds)?;

            let new_hash = sha256_hex(&new_refresh_token);
            let duplicate = entries.iter().enumerate().any(|(i, e)| {
                i != idx
                    && e.credentials
                        .refresh_token
                        .as_ref()
                        .map(|t| sha256_hex(t) == new_hash)
                        .unwrap_or(false)
            });
            if duplicate {
                anyhow::bail!("refreshToken 与其他凭据重复");
            }

            let entry = &mut entries[idx];
            entry.credentials.refresh_token = Some(new_refresh_token);
            entry.credentials.access_token = new_access_token;
            entry.credentials.expires_at = new_expires_at;
            entry.credentials.auth_method = Some("idc".to_string());
            entry.credentials.provider = Some(provider);
            entry.credentials.client_id = Some(client_id);
            entry.credentials.client_secret = Some(client_secret);
            entry.credentials.start_url = Some(start_url);
            entry.credentials.auth_region = Some(auth_region);
            entry.refresh_failure_count = 0;
        }
        self.persist_credentials()?;
        tracing::info!("凭据 #{} IdC Token 已更新", id);
        Ok(())
    }

    /// 获取指定凭据的使用额度（Admin API）
    pub async fn get_usage_limits_for(&self, id: u64) -> anyhow::Result<UsageLimitsResponse> {
        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        // API Key 凭据直接使用 kiro_api_key，无需刷新
        let token = if credentials.is_api_key_credential() {
            credentials
                .kiro_api_key
                .clone()
                .ok_or_else(|| anyhow::anyhow!("API Key 凭据缺少 kiroApiKey"))?
        } else {
            // 检查是否需要刷新 token
            let needs_refresh =
                is_token_expired(&credentials) || is_token_expiring_soon(&credentials);

            if needs_refresh {
                let _guard = self.refresh_lock.lock().await;
                let current_creds = {
                    let entries = self.entries.lock();
                    entries
                        .iter()
                        .find(|e| e.id == id)
                        .map(|e| e.credentials.clone())
                        .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
                };

                if is_token_expired(&current_creds) || is_token_expiring_soon(&current_creds) {
                    let effective_proxy = current_creds.effective_proxy(self.proxy.as_ref());
                    let new_creds =
                        refresh_token(&current_creds, &self.config, effective_proxy.as_ref())
                            .await?;
                    {
                        let mut entries = self.entries.lock();
                        if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                            entry.credentials = new_creds.clone();
                        }
                    }
                    // 持久化失败只记录警告，不影响本次请求
                    if let Err(e) = self.persist_credentials() {
                        tracing::warn!("Token 刷新后持久化失败（不影响本次请求）: {}", e);
                    }
                    new_creds
                        .access_token
                        .ok_or_else(|| anyhow::anyhow!("刷新后无 access_token"))?
                } else {
                    current_creds
                        .access_token
                        .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
                }
            } else {
                credentials
                    .access_token
                    .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
            }
        };

        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        let (credentials, profile_changed) = resolve_profile_arn(
            &credentials,
            &self.config,
            &token,
            effective_proxy.as_ref(),
            true,
        )
        .await?;

        if profile_changed {
            {
                let mut entries = self.entries.lock();
                if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                    entry.credentials = credentials.clone();
                }
            }
            tracing::info!("凭据 #{} 已自动解析并缓存 profileArn", id);
            if let Err(e) = self.persist_credentials() {
                tracing::warn!("profileArn 更新后持久化失败（不影响本次请求）: {}", e);
            }
        }

        let usage_limits =
            get_usage_limits(&credentials, &self.config, &token, effective_proxy.as_ref()).await?;

        // 回填订阅等级与账户邮箱到凭据（仅在发生变化时持久化）
        let mut changed = false;
        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                if let Some(subscription_title) = usage_limits.subscription_title() {
                    let old_title = entry.credentials.subscription_title.clone();
                    if old_title.as_deref() != Some(subscription_title) {
                        entry.credentials.subscription_title = Some(subscription_title.to_string());
                        tracing::info!(
                            "凭据 #{} 订阅等级已更新: {:?} -> {}",
                            id,
                            old_title,
                            subscription_title
                        );
                        changed = true;
                    }
                }

                if let Some(email) = usage_limits.email() {
                    let old_email = entry.credentials.email.clone();
                    if old_email.as_deref() != Some(email) {
                        entry.credentials.email = Some(email.to_string());
                        tracing::info!("凭据 #{} 邮箱已更新: {:?} -> {}", id, old_email, email);
                        changed = true;
                    }
                }
            }
        }

        if changed {
            if let Err(e) = self.persist_credentials() {
                tracing::warn!("凭据信息更新后持久化失败（不影响本次请求）: {}", e);
            }
        }

        Ok(usage_limits)
    }

    /// 获取远程可用模型列表（使用第一个可用凭据）
    pub async fn fetch_available_models(&self) -> anyhow::Result<AvailableModelsResponse> {
        let ctx = self.acquire_context(None).await?;
        let effective_proxy = ctx.credentials.effective_proxy(self.proxy.as_ref());
        list_available_models(
            &ctx.credentials,
            &self.config,
            &ctx.token,
            effective_proxy.as_ref(),
        )
        .await
    }

    /// 添加新凭据（Admin API）
    ///
    /// # 流程
    /// 1. 验证凭据基本字段（API Key: kiroApiKey 不为空; OAuth: refreshToken 不为空）
    /// 2. 基于 kiroApiKey 或 refreshToken 的 SHA-256 哈希检测重复
    /// 3. OAuth: 尝试刷新 Token 验证凭据有效性; API Key: 跳过
    /// 4. 分配新 ID（当前最大 ID + 1）
    /// 5. 添加到 entries 列表
    /// 6. 持久化到配置文件
    ///
    /// # 返回
    /// - `Ok(u64)` - 新凭据 ID
    /// - `Err(_)` - 验证失败或添加失败
    pub async fn add_credential(&self, new_cred: KiroCredentials) -> anyhow::Result<u64> {
        // 1. 基本验证
        if new_cred.is_api_key_credential() {
            let api_key = new_cred
                .kiro_api_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("API Key 凭据缺少 kiroApiKey"))?;
            if api_key.is_empty() {
                anyhow::bail!("kiroApiKey 为空");
            }
        } else {
            validate_refresh_token(&new_cred)?;
        }

        // 2. 基于哈希检测重复
        if new_cred.is_api_key_credential() {
            let new_api_key = new_cred
                .kiro_api_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("缺少 kiroApiKey"))?;
            let new_api_key_hash = sha256_hex(new_api_key);
            let duplicate_exists = {
                let entries = self.entries.lock();
                entries.iter().any(|entry| {
                    entry
                        .credentials
                        .kiro_api_key
                        .as_deref()
                        .map(sha256_hex)
                        .as_deref()
                        == Some(new_api_key_hash.as_str())
                })
            };
            if duplicate_exists {
                anyhow::bail!("凭据已存在（kiroApiKey 重复）");
            }
        } else {
            let new_refresh_token = new_cred
                .refresh_token
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("缺少 refreshToken"))?;
            let new_refresh_token_hash = sha256_hex(new_refresh_token);
            let duplicate_exists = {
                let entries = self.entries.lock();
                entries.iter().any(|entry| {
                    entry
                        .credentials
                        .refresh_token
                        .as_deref()
                        .map(sha256_hex)
                        .as_deref()
                        == Some(new_refresh_token_hash.as_str())
                })
            };
            if duplicate_exists {
                anyhow::bail!("凭据已存在（refreshToken 重复）");
            }
        }

        // 3. 验证凭据有效性（API Key 无需网络刷新）
        let mut validated_cred = if new_cred.is_api_key_credential() {
            new_cred.clone()
        } else {
            let effective_proxy = new_cred.effective_proxy(self.proxy.as_ref());
            refresh_token(&new_cred, &self.config, effective_proxy.as_ref()).await?
        };

        // 4. 分配新 ID
        let new_id = {
            let entries = self.entries.lock();
            entries.iter().map(|e| e.id).max().unwrap_or(0) + 1
        };

        // 5. 设置 ID 并保留用户输入的元数据
        validated_cred.id = Some(new_id);
        validated_cred.priority = new_cred.priority;
        validated_cred.auth_method = new_cred.auth_method.map(|m| {
            if m.eq_ignore_ascii_case("builder-id") || m.eq_ignore_ascii_case("iam") {
                "idc".to_string()
            } else {
                m
            }
        });
        validated_cred.client_id = new_cred.client_id;
        validated_cred.client_secret = new_cred.client_secret;
        validated_cred.region = new_cred.region;
        validated_cred.auth_region = new_cred.auth_region;
        validated_cred.api_region = new_cred.api_region;
        validated_cred.machine_id = new_cred.machine_id;
        validated_cred.email = new_cred.email;
        validated_cred.proxy_url = new_cred.proxy_url;
        validated_cred.proxy_username = new_cred.proxy_username;
        validated_cred.proxy_password = new_cred.proxy_password;
        validated_cred.kiro_api_key = new_cred.kiro_api_key;
        validated_cred.provider = new_cred.provider;
        validated_cred.start_url = new_cred.start_url;
        validated_cred.token_endpoint = new_cred.token_endpoint;
        validated_cred.issuer_url = new_cred.issuer_url;
        validated_cred.scopes = new_cred.scopes;
        validated_cred.endpoint = new_cred.endpoint;
        // 登录/导入时若已带 profileArn（如 Social 响应），先保留
        if validated_cred.profile_arn.is_none() {
            validated_cred.profile_arn = new_cred.profile_arn;
        }

        // 6. 登录完成后立即解析 profileArn 并写入凭据
        // 后续 API 请求通过 effective_api_region() 从 profileArn 取真实区域
        let effective_proxy = validated_cred.effective_proxy(self.proxy.as_ref());
        let access_token = if validated_cred.is_api_key_credential() {
            validated_cred.kiro_api_key.clone()
        } else {
            validated_cred.access_token.clone()
        }
        .ok_or_else(|| anyhow::anyhow!("缺少 accessToken，无法解析 profileArn"))?;

        let (resolved_cred, profile_resolved) = resolve_profile_arn(
            &validated_cred,
            &self.config,
            &access_token,
            effective_proxy.as_ref(),
            false,
        )
        .await?;
        validated_cred = resolved_cred;
        validated_cred.id = Some(new_id);

        {
            let mut entries = self.entries.lock();
            entries.push(CredentialEntry {
                id: new_id,
                credentials: validated_cred,
                failure_count: 0,
                refresh_failure_count: 0,
                disabled: false,
                disabled_reason: None,
                success_count: 0,
                last_used_at: None,
                last_error: None,
                last_error_at: None,
            });
        }

        // 7. 持久化（含 profileArn）
        self.persist_credentials()?;

        if profile_resolved {
            tracing::info!("成功添加凭据 #{}，已解析并缓存 profileArn", new_id);
        } else {
            tracing::info!("成功添加凭据 #{}", new_id);
        }
        Ok(new_id)
    }

    /// 删除凭据（Admin API）
    ///
    /// # 前置条件
    /// - 凭据必须已禁用（disabled = true）
    ///
    /// # 行为
    /// 1. 验证凭据存在
    /// 2. 验证凭据已禁用
    /// 3. 从 entries 移除
    /// 4. 如果删除的是当前凭据，切换到优先级最高的可用凭据
    /// 5. 如果删除后没有凭据，将 current_id 重置为 0
    /// 6. 持久化到文件
    ///
    /// # 返回
    /// - `Ok(())` - 删除成功
    /// - `Err(_)` - 凭据不存在、未禁用或持久化失败
    pub fn delete_credential(&self, id: u64) -> anyhow::Result<()> {
        let was_current = {
            let mut entries = self.entries.lock();

            // 查找凭据
            let entry = entries
                .iter()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;

            // 检查是否已禁用
            if !entry.disabled {
                anyhow::bail!("只能删除已禁用的凭据（请先禁用凭据 #{}）", id);
            }

            // 记录是否是当前凭据
            let current_id = *self.current_id.lock();
            let was_current = current_id == id;

            // 删除凭据
            entries.retain(|e| e.id != id);

            was_current
        };

        // 如果删除的是当前凭据，切换到优先级最高的可用凭据
        if was_current {
            self.select_highest_priority();
        }

        // 如果删除后没有任何凭据，将 current_id 重置为 0（与初始化行为保持一致）
        {
            let entries = self.entries.lock();
            if entries.is_empty() {
                let mut current_id = self.current_id.lock();
                *current_id = 0;
                tracing::info!("所有凭据已删除，current_id 已重置为 0");
            }
        }

        // 持久化更改
        self.persist_credentials()?;

        // 立即回写统计数据，清除已删除凭据的残留条目
        self.save_stats();

        tracing::info!("已删除凭据 #{}", id);
        Ok(())
    }

    /// 强制刷新指定凭据的 Token（Admin API）
    ///
    /// 无条件调用上游 API 重新获取 access token，不检查是否过期。
    /// 适用于排查问题、Token 异常但未过期、主动更新凭据状态等场景。
    pub async fn force_refresh_token_for(&self, id: u64) -> anyhow::Result<()> {
        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        // 获取刷新锁防止并发刷新
        let _guard = self.refresh_lock.lock().await;

        // 无条件调用 refresh_token
        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        let new_creds = refresh_token(&credentials, &self.config, effective_proxy.as_ref()).await?;

        let access_token = new_creds
            .access_token
            .clone()
            .ok_or_else(|| anyhow::anyhow!("刷新后无 accessToken"))?;
        let (new_creds, profile_changed) = resolve_profile_arn(
            &new_creds,
            &self.config,
            &access_token,
            effective_proxy.as_ref(),
            false,
        )
        .await?;

        // 更新 entries 中对应凭据
        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.credentials = new_creds;
                entry.refresh_failure_count = 0;
            }
        }

        // 持久化
        if let Err(e) = self.persist_credentials() {
            tracing::warn!("强制刷新 Token/profileArn 后持久化失败: {}", e);
        }

        if profile_changed {
            tracing::info!("凭据 #{} 强制刷新后已自动解析并缓存 profileArn", id);
        }
        tracing::info!("凭据 #{} Token 已强制刷新", id);
        Ok(())
    }

    /// 获取负载均衡模式（Admin API）
    pub fn get_load_balancing_mode(&self) -> String {
        self.load_balancing_mode.lock().clone()
    }

    fn persist_load_balancing_mode(&self, mode: &str) -> anyhow::Result<()> {
        use anyhow::Context;

        let config_path = match self.config.config_path() {
            Some(path) => path.to_path_buf(),
            None => {
                tracing::warn!("配置文件路径未知，负载均衡模式仅在当前进程生效: {}", mode);
                return Ok(());
            }
        };

        let mut config = Config::load(&config_path)
            .with_context(|| format!("重新加载配置失败: {}", config_path.display()))?;
        config.load_balancing_mode = mode.to_string();
        config
            .save()
            .with_context(|| format!("持久化负载均衡模式失败: {}", config_path.display()))?;

        Ok(())
    }

    /// 设置负载均衡模式（Admin API）
    pub fn set_load_balancing_mode(&self, mode: String) -> anyhow::Result<()> {
        // 验证模式值
        if mode != "priority" && mode != "balanced" {
            anyhow::bail!("无效的负载均衡模式: {}", mode);
        }

        let previous_mode = self.get_load_balancing_mode();
        if previous_mode == mode {
            return Ok(());
        }

        *self.load_balancing_mode.lock() = mode.clone();

        if let Err(err) = self.persist_load_balancing_mode(&mode) {
            *self.load_balancing_mode.lock() = previous_mode;
            return Err(err);
        }

        tracing::info!("负载均衡模式已设置为: {}", mode);
        Ok(())
    }
}

impl Drop for MultiTokenManager {
    fn drop(&mut self) {
        if self.stats_dirty.load(Ordering::Relaxed) {
            self.save_stats();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_token_expired_with_expired_token() {
        let mut credentials = KiroCredentials::default();
        credentials.expires_at = Some("2020-01-01T00:00:00Z".to_string());
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_with_valid_token() {
        let mut credentials = KiroCredentials::default();
        let future = Utc::now() + Duration::hours(1);
        credentials.expires_at = Some(future.to_rfc3339());
        assert!(!is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_within_5_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(3);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_no_expires_at() {
        let credentials = KiroCredentials::default();
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expiring_soon_within_10_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(8);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(is_token_expiring_soon(&credentials));
    }

    #[test]
    fn test_is_token_expiring_soon_beyond_10_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(15);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(!is_token_expiring_soon(&credentials));
    }

    #[test]
    fn test_validate_refresh_token_missing() {
        let credentials = KiroCredentials::default();
        let result = validate_refresh_token(&credentials);
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_refresh_token_valid() {
        let mut credentials = KiroCredentials::default();
        credentials.refresh_token = Some("a".repeat(150));
        let result = validate_refresh_token(&credentials);
        assert!(result.is_ok());
    }

    #[test]
    fn test_sha256_hex() {
        let result = sha256_hex("test");
        assert_eq!(
            result,
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        );
    }

    #[tokio::test]
    async fn test_refresh_token_rejects_api_key_credential() {
        let config = Config::default();
        let mut credentials = KiroCredentials::default();
        credentials.kiro_api_key = Some("ksk_test_key_123".to_string());
        credentials.auth_method = Some("api_key".to_string());

        let result = refresh_token(&credentials, &config, None).await;

        assert!(result.is_err(), "API Key 凭据应被 refresh_token 拒绝");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("API Key 凭据不支持刷新"),
            "期望错误消息包含 'API Key 凭据不支持刷新'，实际: {}",
            err_msg
        );
    }

    #[test]
    fn test_normalize_profile_arn() {
        assert_eq!(normalize_profile_arn(None), None);
        assert_eq!(normalize_profile_arn(Some("")), None);
        assert_eq!(normalize_profile_arn(Some("   ")), None);
        assert_eq!(
            normalize_profile_arn(Some(" arn:aws:codewhisperer:profile/test ")),
            Some("arn:aws:codewhisperer:profile/test".to_string())
        );
    }

    #[tokio::test]
    async fn test_add_credential_reject_duplicate_refresh_token() {
        let config = Config::default();

        let mut existing = KiroCredentials::default();
        existing.refresh_token = Some("a".repeat(150));

        let manager = MultiTokenManager::new(config, vec![existing], None, None, false).unwrap();

        let mut duplicate = KiroCredentials::default();
        duplicate.refresh_token = Some("a".repeat(150));

        let result = manager.add_credential(duplicate).await;
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("凭据已存在"));
    }

    #[tokio::test]
    async fn test_add_credential_api_key_success() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, false).unwrap();

        let mut api_key_cred = KiroCredentials::default();
        api_key_cred.kiro_api_key = Some("ksk_test_key_123".to_string());
        api_key_cred.auth_method = Some("api_key".to_string());
        // 已有 profileArn 时跳过网络解析，避免单测依赖外网
        api_key_cred.profile_arn = Some(
            "arn:aws:codewhisperer:us-east-1:123456789012:profile/TEST".to_string(),
        );

        let result = manager.add_credential(api_key_cred).await;
        assert!(result.is_ok());
        let id = result.unwrap();
        assert!(id > 0);
        assert_eq!(manager.total_count(), 1);
        assert_eq!(manager.available_count(), 1);
    }

    #[tokio::test]
    async fn test_add_credential_reject_duplicate_api_key() {
        let config = Config::default();

        let mut existing = KiroCredentials::default();
        existing.kiro_api_key = Some("ksk_existing_key".to_string());
        existing.auth_method = Some("api_key".to_string());

        let manager = MultiTokenManager::new(config, vec![existing], None, None, false).unwrap();

        let mut duplicate = KiroCredentials::default();
        duplicate.kiro_api_key = Some("ksk_existing_key".to_string());
        duplicate.auth_method = Some("api_key".to_string());

        let result = manager.add_credential(duplicate).await;
        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("kiroApiKey 重复")
        );
    }

    #[tokio::test]
    async fn test_add_credential_api_key_empty_rejected() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, false).unwrap();

        let mut cred = KiroCredentials::default();
        cred.kiro_api_key = Some(String::new());
        cred.auth_method = Some("api_key".to_string());

        let result = manager.add_credential(cred).await;
        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("kiroApiKey 为空")
        );
    }

    #[tokio::test]
    async fn test_add_credential_api_key_missing_key_rejected() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, false).unwrap();

        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        // kiro_api_key is None

        let result = manager.add_credential(cred).await;
        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("缺少 kiroApiKey")
        );
    }

    #[tokio::test]
    async fn test_add_credential_api_key_and_oauth_coexist() {
        let config = Config::default();

        let mut oauth_cred = KiroCredentials::default();
        oauth_cred.refresh_token = Some("a".repeat(150));

        let manager = MultiTokenManager::new(config, vec![oauth_cred], None, None, false).unwrap();

        let mut api_key_cred = KiroCredentials::default();
        api_key_cred.kiro_api_key = Some("ksk_new_key".to_string());
        api_key_cred.auth_method = Some("api_key".to_string());
        api_key_cred.profile_arn = Some(
            "arn:aws:codewhisperer:us-east-1:123456789012:profile/TEST".to_string(),
        );

        let result = manager.add_credential(api_key_cred).await;
        assert!(result.is_ok());
        assert_eq!(manager.total_count(), 2);
        assert_eq!(manager.available_count(), 2);
    }

    // MultiTokenManager 测试

    #[test]
    fn test_multi_token_manager_new() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.priority = 0;
        let mut cred2 = KiroCredentials::default();
        cred2.priority = 1;

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();
        assert_eq!(manager.total_count(), 2);
        assert_eq!(manager.available_count(), 2);
    }

    #[test]
    fn test_multi_token_manager_empty_credentials() {
        let config = Config::default();
        let result = MultiTokenManager::new(config, vec![], None, None, false);
        // 支持 0 个凭据启动（可通过管理面板添加）
        assert!(result.is_ok());
        let manager = result.unwrap();
        assert_eq!(manager.total_count(), 0);
        assert_eq!(manager.available_count(), 0);
    }

    #[test]
    fn test_multi_token_manager_duplicate_ids() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.id = Some(1);
        let mut cred2 = KiroCredentials::default();
        cred2.id = Some(1); // 重复 ID

        let result = MultiTokenManager::new(config, vec![cred1, cred2], None, None, false);
        assert!(result.is_err());
        let err_msg = result.err().unwrap().to_string();
        assert!(
            err_msg.contains("重复的凭据 ID"),
            "错误消息应包含 '重复的凭据 ID'，实际: {}",
            err_msg
        );
    }

    #[test]
    fn test_multi_token_manager_api_key_missing_kiro_api_key_auto_disabled() {
        let config = Config::default();

        // auth_method=api_key 但缺少 kiro_api_key → 应被自动禁用
        let mut bad_cred = KiroCredentials::default();
        bad_cred.auth_method = Some("api_key".to_string());
        // kiro_api_key 保持 None

        let mut good_cred = KiroCredentials::default();
        good_cred.refresh_token = Some("valid_token".to_string());

        let manager =
            MultiTokenManager::new(config, vec![bad_cred, good_cred], None, None, false).unwrap();
        assert_eq!(manager.total_count(), 2);
        assert_eq!(manager.available_count(), 1); // bad_cred 被禁用，只剩 1 个可用
    }

    #[test]
    fn test_multi_token_manager_api_key_with_kiro_api_key_not_disabled() {
        let config = Config::default();

        // auth_method=api_key 且有 kiro_api_key → 不应被禁用
        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.kiro_api_key = Some("ksk_test123".to_string());

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();
        assert_eq!(manager.total_count(), 1);
        assert_eq!(manager.available_count(), 1);
    }

    #[test]
    fn test_multi_token_manager_report_failure() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        // 前两次失败不会禁用（使用 ID 1）
        assert!(manager.report_failure(1));
        assert!(manager.report_failure(1));
        assert_eq!(manager.available_count(), 2);

        // 第三次失败会禁用第一个凭据
        assert!(manager.report_failure(1));
        assert_eq!(manager.available_count(), 1);

        // 继续失败第二个凭据（使用 ID 2）
        assert!(manager.report_failure(2));
        assert!(manager.report_failure(2));
        assert!(!manager.report_failure(2)); // 所有凭据都禁用了
        assert_eq!(manager.available_count(), 0);
    }

    #[test]
    fn test_multi_token_manager_report_success() {
        let config = Config::default();
        let cred = KiroCredentials::default();

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();

        // 失败两次（使用 ID 1）
        manager.report_failure(1);
        manager.report_failure(1);

        // 成功后重置计数（使用 ID 1）
        manager.report_success(1);

        // 再失败两次不会禁用
        manager.report_failure(1);
        manager.report_failure(1);
        assert_eq!(manager.available_count(), 1);
    }

    #[test]
    fn test_multi_token_manager_switch_to_next() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.refresh_token = Some("token1".to_string());
        let mut cred2 = KiroCredentials::default();
        cred2.refresh_token = Some("token2".to_string());

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        let initial_id = manager.snapshot().current_id;

        // 切换到下一个
        assert!(manager.switch_to_next());
        assert_ne!(manager.snapshot().current_id, initial_id);
    }

    #[test]
    fn test_set_load_balancing_mode_persists_to_config_file() {
        let config_path =
            std::env::temp_dir().join(format!("kiro-load-balancing-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&config_path, r#"{"loadBalancingMode":"priority"}"#).unwrap();

        let config = Config::load(&config_path).unwrap();
        let manager =
            MultiTokenManager::new(config, vec![KiroCredentials::default()], None, None, false)
                .unwrap();

        manager
            .set_load_balancing_mode("balanced".to_string())
            .unwrap();

        let persisted = Config::load(&config_path).unwrap();
        assert_eq!(persisted.load_balancing_mode, "balanced");
        assert_eq!(manager.get_load_balancing_mode(), "balanced");

        std::fs::remove_file(&config_path).unwrap();
    }

    #[tokio::test]
    async fn test_multi_token_manager_acquire_context_auto_recovers_all_disabled() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.access_token = Some("t1".to_string());
        cred1.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
        cred1.profile_arn = Some("arn:aws:codewhisperer:profile/test-1".to_string());
        let mut cred2 = KiroCredentials::default();
        cred2.access_token = Some("t2".to_string());
        cred2.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
        cred2.profile_arn = Some("arn:aws:codewhisperer:profile/test-2".to_string());

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(1);
        }
        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(2);
        }

        assert_eq!(manager.available_count(), 0);

        // 应触发自愈：重置失败计数并重新启用，避免必须重启进程
        let ctx = manager.acquire_context(None).await.unwrap();
        assert!(ctx.token == "t1" || ctx.token == "t2");
        assert_eq!(manager.available_count(), 2);
    }

    #[tokio::test]
    async fn test_multi_token_manager_acquire_context_balanced_retries_until_bad_credential_disabled()
     {
        let mut config = Config::default();
        config.load_balancing_mode = "balanced".to_string();

        let mut bad_cred = KiroCredentials::default();
        bad_cred.priority = 0;
        bad_cred.refresh_token = Some("bad".to_string());

        let mut good_cred = KiroCredentials::default();
        good_cred.priority = 1;
        good_cred.access_token = Some("good-token".to_string());
        good_cred.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
        good_cred.profile_arn = Some("arn:aws:codewhisperer:profile/good".to_string());

        let manager =
            MultiTokenManager::new(config, vec![bad_cred, good_cred], None, None, false).unwrap();

        let ctx = manager.acquire_context(None).await.unwrap();
        assert_eq!(ctx.id, 2);
        assert_eq!(ctx.token, "good-token");
    }

    #[test]
    fn test_multi_token_manager_report_refresh_failure() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        assert_eq!(manager.available_count(), 2);
        for _ in 0..(MAX_FAILURES_PER_CREDENTIAL - 1) {
            assert!(manager.report_refresh_failure(1));
        }
        assert_eq!(manager.available_count(), 2);

        assert!(manager.report_refresh_failure(1));
        assert_eq!(manager.available_count(), 1);

        let snapshot = manager.snapshot();
        let first = snapshot.entries.iter().find(|e| e.id == 1).unwrap();
        assert!(first.disabled);
        assert_eq!(first.refresh_failure_count, MAX_FAILURES_PER_CREDENTIAL);
        assert_eq!(snapshot.current_id, 2);
    }

    fn ready_cred(token: &str, priority: u32) -> KiroCredentials {
        let mut cred = KiroCredentials::default();
        cred.priority = priority;
        cred.access_token = Some(token.to_string());
        cred.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
        cred.profile_arn = Some(format!("arn:aws:codewhisperer:profile/{}", token));
        cred
    }

    #[tokio::test]
    async fn test_balanced_mode_only_balances_within_top_priority_tier() {
        let mut config = Config::default();
        config.load_balancing_mode = "balanced".to_string();
        let manager = MultiTokenManager::new(
            config,
            vec![ready_cred("a", 0), ready_cred("b", 0), ready_cred("c", 1)],
            None,
            None,
            false,
        )
        .unwrap();

        let mut used = std::collections::HashSet::new();
        for _ in 0..6 {
            let ctx = manager.acquire_context(None).await.unwrap();
            manager.report_success(ctx.id);
            used.insert(ctx.id);
        }
        // c 优先级更低，有更高优先级可用凭据时不参与均衡
        assert_eq!(used, [1, 2].into_iter().collect());

        // 把 c 单独提到最高优先级后，流量集中到 c
        manager.set_priorities(&[(3, 0), (1, 1), (2, 1)]).unwrap();
        for _ in 0..3 {
            let ctx = manager.acquire_context(None).await.unwrap();
            assert_eq!(ctx.id, 3);
            manager.report_success(ctx.id);
        }
    }

    #[tokio::test]
    async fn test_priority_mode_current_credential_respects_opus_filter() {
        let config = Config::default();
        let mut free = ready_cred("free", 0);
        free.subscription_title = Some("KIRO FREE".to_string());
        let pro = ready_cred("pro", 1);
        let manager = MultiTokenManager::new(config, vec![free, pro], None, None, false).unwrap();

        assert_eq!(manager.acquire_context(None).await.unwrap().id, 1);
        assert_eq!(manager.acquire_context(Some("claude-opus-5-5")).await.unwrap().id, 2);
    }

    #[test]
    fn test_set_priorities_rejects_unknown_id_without_partial_update() {
        let manager = MultiTokenManager::new(
            Config::default(),
            vec![ready_cred("a", 0), ready_cred("b", 0)],
            None,
            None,
            false,
        )
        .unwrap();

        assert!(manager.set_priorities(&[(1, 5), (99, 0)]).is_err());
        let snapshot = manager.snapshot();
        assert!(snapshot.entries.iter().all(|e| e.priority == 0));
    }

    #[test]
    fn test_disabled_reason_survives_restart() {
        let path = std::env::temp_dir().join(format!("kiro-creds-{}.json", uuid::Uuid::new_v4()));
        let manager = MultiTokenManager::new(
            Config::default(),
            vec![ready_cred("a", 0), ready_cred("b", 0)],
            None,
            Some(path.clone()),
            true,
        )
        .unwrap();
        manager.report_refresh_token_invalid(1);
        manager.set_disabled(2, true).unwrap();

        let saved: Vec<KiroCredentials> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let restarted =
            MultiTokenManager::new(Config::default(), saved, None, Some(path.clone()), true)
                .unwrap();
        let snapshot = restarted.snapshot();
        let reason = |id: u64| {
            snapshot
                .entries
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .disabled_reason
                .clone()
        };
        assert_eq!(reason(1).as_deref(), Some("InvalidRefreshToken"));
        assert_eq!(reason(2).as_deref(), Some("Manual"));

        // 重新启用后不再落盘禁用原因
        restarted.set_disabled(1, false).unwrap();
        let saved: Vec<KiroCredentials> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.iter().find(|c| c.id == Some(1)).unwrap().disabled_reason.is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_record_error_is_cleared_by_success_and_truncated() {
        let manager =
            MultiTokenManager::new(Config::default(), vec![ready_cred("a", 0)], None, None, false)
                .unwrap();
        manager.record_error(1, "x".repeat(MAX_LAST_ERROR_LEN + 50));
        let err = manager.snapshot().entries[0].last_error.clone().unwrap();
        assert_eq!(err.chars().count(), MAX_LAST_ERROR_LEN + 1);
        assert!(manager.snapshot().entries[0].last_error_at.is_some());

        manager.report_success(1);
        assert!(manager.snapshot().entries[0].last_error.is_none());
    }

    #[test]
    fn test_update_idc_relogin_replaces_oidc_client() {
        let mut cred = ready_cred("a", 0);
        cred.auth_method = Some("idc".to_string());
        cred.refresh_token = Some("old-refresh".repeat(20));
        cred.client_id = Some("old-client".to_string());
        cred.client_secret = Some("old-secret".to_string());
        cred.start_url = Some("https://view.awsapps.com/start".to_string());
        cred.auth_region = Some("us-east-1".to_string());
        let manager =
            MultiTokenManager::new(Config::default(), vec![cred], None, None, false).unwrap();

        // 未禁用时拒绝更新
        let new_refresh = "new-refresh".repeat(20);
        let args = |m: &MultiTokenManager| {
            m.update_idc_relogin(
                1,
                new_refresh.clone(),
                Some("new-access".to_string()),
                None,
                "new-client".to_string(),
                "new-secret".to_string(),
                "https://example.awsapps.com/start".to_string(),
                "ap-southeast-1".to_string(),
                "Enterprise".to_string(),
            )
        };
        assert!(args(&manager).is_err());

        manager.set_disabled(1, true).unwrap();
        args(&manager).unwrap();
        let entries = manager.entries.lock();
        let c = &entries[0].credentials;
        assert_eq!(c.refresh_token.as_deref(), Some(new_refresh.as_str()));
        assert_eq!(c.access_token.as_deref(), Some("new-access"));
        assert_eq!(c.client_id.as_deref(), Some("new-client"));
        assert_eq!(c.client_secret.as_deref(), Some("new-secret"));
        assert_eq!(c.start_url.as_deref(), Some("https://example.awsapps.com/start"));
        assert_eq!(c.auth_region.as_deref(), Some("ap-southeast-1"));
        assert_eq!(c.provider.as_deref(), Some("Enterprise"));
    }

    const ENTRA_ISSUER: &str = "https://login.microsoftonline.com/tenant/v2.0";
    const ENTRA_TOKEN: &str = "https://login.microsoftonline.com/tenant/oauth2/v2.0/token";

    fn external_idp_cred(name: &str, client_id: &str) -> KiroCredentials {
        let mut cred = ready_cred(name, 0);
        cred.auth_method = Some("external_idp".to_string());
        cred.client_id = Some(client_id.to_string());
        cred.token_endpoint = Some(ENTRA_TOKEN.to_string());
        cred.issuer_url = Some(ENTRA_ISSUER.to_string());
        cred.scopes = Some("api://x/codewhisperer:conversations offline_access".to_string());
        cred
    }

    fn relogin_to_entra(manager: &MultiTokenManager, id: u64) {
        manager.set_disabled(id, true).unwrap();
        manager
            .update_external_idp_relogin(
                id,
                "entra-refresh".repeat(20),
                Some("entra-access".to_string()),
                None,
                "entra-client".to_string(),
                ENTRA_TOKEN.to_string(),
                ENTRA_ISSUER.to_string(),
                "api://entra-client/codewhisperer:conversations offline_access".to_string(),
            )
            .unwrap();
    }

    /// 企业 IdC 凭据重新登录成 Entra：旧账号体系的 profileArn / startUrl / authRegion 不能沿用
    #[test]
    fn test_external_idp_relogin_migrates_idc_credential() {
        let mut cred = ready_cred("a", 0);
        cred.auth_method = Some("idc".to_string());
        cred.provider = Some("Enterprise".to_string());
        cred.client_secret = Some("idc-secret".to_string());
        cred.start_url = Some("https://example.awsapps.com/start".to_string());
        cred.auth_region = Some("ap-southeast-1".to_string());
        cred.profile_arn = Some("arn:aws:codewhisperer:us-east-1:111:profile/OLD".to_string());
        cred.subscription_title = Some("KIRO PRO+".to_string());
        cred.email = Some("user@example.com".to_string());
        cred.machine_id = Some("a".repeat(64));
        let manager =
            MultiTokenManager::new(Config::default(), vec![cred], None, None, false).unwrap();

        relogin_to_entra(&manager, 1);

        let entries = manager.entries.lock();
        let c = &entries[0].credentials;
        assert_eq!(c.auth_method.as_deref(), Some("external_idp"));
        assert_eq!(c.provider.as_deref(), Some("AzureAD"));
        assert!(c.client_secret.is_none());
        assert!(c.profile_arn.is_none());
        assert!(c.start_url.is_none());
        assert!(c.auth_region.is_none());
        assert!(c.subscription_title.is_none());
        assert_eq!(c.email.as_deref(), Some("user@example.com"));
        assert_eq!(c.machine_id.as_deref(), Some("a".repeat(64).as_str()));
    }

    /// 同一 IdP 重新登录保留已解析的 profileArn
    #[test]
    fn test_external_idp_relogin_same_idp_keeps_profile_arn() {
        let mut cred = external_idp_cred("a", "entra-client");
        cred.profile_arn = Some("arn:aws:codewhisperer:us-east-1:222:profile/KEEP".to_string());
        let manager =
            MultiTokenManager::new(Config::default(), vec![cred], None, None, false).unwrap();

        relogin_to_entra(&manager, 1);

        let entries = manager.entries.lock();
        assert_eq!(
            entries[0].credentials.profile_arn.as_deref(),
            Some("arn:aws:codewhisperer:us-east-1:222:profile/KEEP")
        );
    }

    #[test]
    fn test_find_external_idp_config_prefers_target_then_latest() {
        let mut idc = ready_cred("idc", 0);
        idc.auth_method = Some("idc".to_string());
        let manager = MultiTokenManager::new(
            Config::default(),
            vec![
                external_idp_cred("a", "client-a"),
                idc,
                external_idp_cred("c", "client-c"),
            ],
            None,
            None,
            false,
        )
        .unwrap();

        let client = |prefer| manager.find_external_idp_config(prefer).map(|c| c.client_id);
        assert_eq!(client(Some(1)).as_deref(), Some("client-a"));
        // 目标不是企业 SSO 凭据时回落到最近添加的那个
        assert_eq!(client(Some(2)).as_deref(), Some("client-c"));
        assert_eq!(client(None).as_deref(), Some("client-c"));

        let none = MultiTokenManager::new(
            Config::default(),
            vec![ready_cred("x", 0)],
            None,
            None,
            false,
        )
        .unwrap();
        assert!(none.find_external_idp_config(None).is_none());
    }

    #[tokio::test]
    async fn test_multi_token_manager_refresh_failure_disabled_is_not_auto_recovered() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_refresh_failure(1);
            manager.report_refresh_failure(2);
        }
        assert_eq!(manager.available_count(), 0);

        let err = manager
            .acquire_context(None)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("所有凭据均已禁用"),
            "错误应提示所有凭据禁用，实际: {}",
            err
        );
    }

    #[test]
    fn test_multi_token_manager_report_quota_exhausted() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        assert_eq!(manager.available_count(), 2);
        assert_eq!(manager.snapshot().current_id, 1);
        assert!(manager.report_quota_exhausted(1));
        assert_eq!(manager.available_count(), 1);
        assert_eq!(manager.snapshot().current_id, 2);

        // 再禁用第二个后，无可用凭据
        assert!(!manager.report_quota_exhausted(2));
        assert_eq!(manager.available_count(), 0);
    }

    #[tokio::test]
    async fn test_multi_token_manager_quota_disabled_is_not_auto_recovered() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        manager.report_quota_exhausted(1);
        manager.report_quota_exhausted(2);
        assert_eq!(manager.available_count(), 0);

        let err = manager
            .acquire_context(None)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("所有凭据均已禁用"),
            "错误应提示所有凭据禁用，实际: {}",
            err
        );
        assert_eq!(manager.available_count(), 0);
    }

    fn utc_ymdhms(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, min, sec)
            .single()
            .unwrap()
    }

    #[test]
    fn test_next_monthly_quota_reset() {
        assert_eq!(
            next_monthly_quota_reset(utc_ymdhms(2026, 1, 15, 12, 0, 0)),
            utc_ymdhms(2026, 2, 1, 0, 30, 0)
        );
        assert_eq!(
            next_monthly_quota_reset(utc_ymdhms(2026, 1, 1, 0, 0, 0)),
            utc_ymdhms(2026, 1, 1, 0, 30, 0)
        );
        assert_eq!(
            next_monthly_quota_reset(utc_ymdhms(2026, 1, 1, 0, 30, 0)),
            utc_ymdhms(2026, 2, 1, 0, 30, 0)
        );
        assert_eq!(
            next_monthly_quota_reset(utc_ymdhms(2026, 12, 31, 23, 59, 59)),
            utc_ymdhms(2027, 1, 1, 0, 30, 0)
        );
        assert_eq!(
            last_completed_quota_reset(utc_ymdhms(2026, 3, 8, 8, 0, 0)),
            utc_ymdhms(2026, 3, 1, 0, 30, 0)
        );
        assert_eq!(
            last_completed_quota_reset(utc_ymdhms(2026, 3, 1, 0, 10, 0)),
            utc_ymdhms(2026, 2, 1, 0, 30, 0)
        );
    }

    #[test]
    fn test_quota_recovery_candidates_skips_current_month_and_manual() {
        let mut last_month = KiroCredentials::default();
        last_month.disabled = true;
        last_month.quota_exhausted_at = Some("2026-01-20T12:00:00Z".to_string());

        let mut this_month = KiroCredentials::default();
        this_month.disabled = true;
        this_month.quota_exhausted_at = Some("2026-02-10T12:00:00Z".to_string());

        let mut manual = KiroCredentials::default();
        manual.disabled = true;

        let manager = MultiTokenManager::new(
            Config::default(),
            vec![last_month, this_month, manual],
            None,
            None,
            false,
        )
        .unwrap();

        let now = utc_ymdhms(2026, 2, 15, 0, 0, 0);
        let candidates = manager.quota_recovery_candidates(now);
        assert_eq!(candidates, vec![1]);

        // 1 日 00:30 之前仍属上月账期，不提前恢复
        let before_delay = utc_ymdhms(2026, 2, 1, 0, 10, 0);
        assert!(manager.quota_recovery_candidates(before_delay).is_empty());

        // 本月已确认无额度后，小时轮询不应再把它当候选
        manager.mark_quota_still_exhausted(&[1], utc_ymdhms(2026, 2, 1, 1, 0, 0));
        assert!(
            manager
                .quota_recovery_candidates(utc_ymdhms(2026, 2, 15, 0, 0, 0))
                .is_empty()
        );
    }

    #[test]
    fn test_reenable_quota_exhausted_only_quota_reason() {
        let mut last_month = KiroCredentials::default();
        last_month.disabled = true;
        last_month.quota_exhausted_at = Some("2026-01-20T12:00:00Z".to_string());

        let mut manual = KiroCredentials::default();
        manual.disabled = true;

        let manager = MultiTokenManager::new(
            Config::default(),
            vec![last_month, manual],
            None,
            None,
            false,
        )
        .unwrap();

        assert_eq!(manager.available_count(), 0);
        let enabled = manager.reenable_quota_exhausted(&[1, 2]);
        assert_eq!(enabled, 1);
        let snapshot = manager.snapshot();
        let first = snapshot.entries.iter().find(|e| e.id == 1).unwrap();
        let second = snapshot.entries.iter().find(|e| e.id == 2).unwrap();
        assert!(!first.disabled);
        assert_eq!(first.disabled_reason, None);
        assert!(second.disabled);
        assert_eq!(second.disabled_reason.as_deref(), Some("Manual"));
        assert_eq!(snapshot.current_id, 1);
    }

    #[test]
    fn test_quota_exhausted_reason_restored_and_persisted() {
        let cred_path =
            std::env::temp_dir().join(format!("kiro-quota-{}.json", uuid::Uuid::new_v4()));

        let manager = MultiTokenManager::new(
            Config::default(),
            vec![KiroCredentials::default()],
            None,
            Some(cred_path.clone()),
            true,
        )
        .unwrap();
        manager.report_quota_exhausted(1);

        let json = std::fs::read_to_string(&cred_path).unwrap();
        let loaded: Vec<KiroCredentials> = serde_json::from_str(&json).unwrap();
        assert!(loaded[0].disabled);
        assert!(loaded[0].quota_exhausted_at.is_some());

        let manager2 = MultiTokenManager::new(
            Config::default(),
            loaded,
            None,
            Some(cred_path.clone()),
            true,
        )
        .unwrap();
        let snapshot = manager2.snapshot();
        assert!(snapshot.entries[0].disabled);
        assert_eq!(
            snapshot.entries[0].disabled_reason.as_deref(),
            Some("QuotaExceeded")
        );

        let now = Utc::now() + Duration::days(40);
        let candidates = manager2.quota_recovery_candidates(now);
        assert_eq!(candidates, vec![1]);
        manager2.reenable_quota_exhausted(&candidates);
        assert_eq!(manager2.available_count(), 1);

        let json = std::fs::read_to_string(&cred_path).unwrap();
        let reloaded: Vec<KiroCredentials> = serde_json::from_str(&json).unwrap();
        assert!(!reloaded[0].disabled);
        assert!(reloaded[0].quota_exhausted_at.is_none());

        let _ = std::fs::remove_file(&cred_path);
    }

    // ============ 凭据级 Region 优先级测试 ============

    #[test]
    fn test_credential_region_priority_uses_credential_auth_region() {
        // 凭据配置了 auth_region 时，应使用凭据的 auth_region
        let mut config = Config::default();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("eu-west-1".to_string());

        let region = credentials.effective_auth_region();
        assert_eq!(region, "eu-west-1");
    }

    #[test]
    fn test_credential_region_priority_fallback_to_credential_region() {
        // 凭据未配置 auth_region 但配置了 region 时，应回退到凭据.region
        let mut config = Config::default();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("eu-central-1".to_string());

        let region = credentials.effective_auth_region();
        assert_eq!(region, "eu-central-1");
    }

    #[test]
    fn test_credential_region_priority_fallback_to_default() {
        // 凭据未配置 auth_region 和 region 时，回退到程序默认 us-east-1
        let credentials = KiroCredentials::default();
        assert!(credentials.auth_region.is_none());
        assert!(credentials.region.is_none());

        let region = credentials.effective_auth_region();
        assert_eq!(region, crate::model::config::DEFAULT_REGION);
    }

    #[test]
    fn test_multiple_credentials_use_respective_regions() {
        // 多凭据场景下，不同凭据使用各自的 auth_region
        let mut config = Config::default();

        let mut cred1 = KiroCredentials::default();
        cred1.auth_region = Some("us-east-1".to_string());

        let mut cred2 = KiroCredentials::default();
        cred2.region = Some("eu-west-1".to_string());

        let cred3 = KiroCredentials::default(); // 无 region，使用 config

        assert_eq!(cred1.effective_auth_region(), "us-east-1");
        assert_eq!(cred2.effective_auth_region(), "eu-west-1");
        assert_eq!(cred3.effective_auth_region(), crate::model::config::DEFAULT_REGION);
    }

    #[test]
    fn test_idc_oidc_endpoint_uses_credential_auth_region() {
        // 验证 IdC OIDC endpoint URL 使用凭据 auth_region
        let mut config = Config::default();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("eu-central-1".to_string());

        let region = credentials.effective_auth_region();
        let refresh_url = format!("https://oidc.{}.amazonaws.com/token", region);

        assert_eq!(refresh_url, "https://oidc.eu-central-1.amazonaws.com/token");
    }

    #[test]
    fn test_social_refresh_endpoint_uses_credential_auth_region() {
        // 验证 Social refresh endpoint URL 使用凭据 auth_region
        let mut config = Config::default();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("ap-southeast-1".to_string());

        let region = credentials.effective_auth_region();
        let refresh_url = format!("https://prod.{}.auth.desktop.kiro.dev/refreshToken", region);

        assert_eq!(
            refresh_url,
            "https://prod.ap-southeast-1.auth.desktop.kiro.dev/refreshToken"
        );
    }

    #[test]
    fn test_api_call_uses_effective_api_region() {
        // 验证 API 调用使用 effective_api_region（含凭据.region 回退）
        let mut credentials = KiroCredentials::default();
        credentials.region = Some("eu-west-1".to_string());

        let api_region = credentials.effective_api_region();
        let api_host = format!("runtime.{}.kiro.dev", api_region);

        assert_eq!(api_host, "runtime.eu-west-1.kiro.dev");
    }

    #[test]
    fn test_api_call_uses_credential_api_region() {
        // 凭据配置了 api_region 时，API 调用应使用凭据的 api_region
        let mut config = Config::default();

        let mut credentials = KiroCredentials::default();
        credentials.api_region = Some("eu-central-1".to_string());

        let api_region = credentials.effective_api_region();
        let api_host = format!("runtime.{}.kiro.dev", api_region);

        assert_eq!(api_host, "runtime.eu-central-1.kiro.dev");
    }

    #[test]
    fn test_credential_region_empty_string_treated_as_set() {
        // 空字符串 auth_region 被视为已设置（虽然不推荐，但行为应一致）
        let mut config = Config::default();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("".to_string());

        let region = credentials.effective_auth_region();
        // 空字符串被视为已设置，不会回退到 config
        assert_eq!(region, "");
    }

    #[test]
    fn test_auth_and_api_region_independent() {
        // auth_region 和 api_region 互不影响
        let mut config = Config::default();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("auth-only".to_string());
        credentials.api_region = Some("api-only".to_string());

        assert_eq!(credentials.effective_auth_region(), "auth-only");
        assert_eq!(credentials.effective_api_region(), "api-only");
    }
}
