//! 从当前用户的 Kiro IDE 缓存导入凭据；不改写 IDE 缓存。

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::model::credentials::KiroCredentials;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenCache {
    access_token: Option<String>,
    refresh_token: String,
    expires_at: Option<String>,
    auth_method: String,
    provider: Option<String>,
    region: Option<String>,
    profile_arn: Option<String>,
    start_url: Option<String>,
    client_id_hash: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientCache {
    client_id: String,
    client_secret: String,
}

pub fn cache_dir() -> Option<PathBuf> {
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(home)
        .filter(|value| !value.is_empty())
        .map(|value| PathBuf::from(value).join(".aws/sso/cache"))
}

pub fn load(cache_dir: &Path) -> anyhow::Result<Option<KiroCredentials>> {
    let token_path = cache_dir.join("kiro-auth-token.json");
    let content = match std::fs::read_to_string(&token_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("读取本机 Kiro IDE 登录缓存失败"),
    };
    let token: TokenCache =
        serde_json::from_str(&content).context("解析本机 Kiro IDE 登录缓存失败")?;
    if token.refresh_token.trim().is_empty() {
        bail!("本机 Kiro IDE 登录缓存缺少 refreshToken");
    }

    let method = token.auth_method.to_ascii_lowercase();
    let mut credential = KiroCredentials {
        local_ide: true,
        local_ide_refresh_token_hash: Some(hex::encode(Sha256::digest(
            token.refresh_token.as_bytes(),
        ))),
        access_token: token.access_token,
        refresh_token: Some(token.refresh_token),
        expires_at: token.expires_at,
        auth_method: Some(method.clone()),
        provider: token.provider,
        auth_region: token.region,
        profile_arn: token.profile_arn,
        start_url: token.start_url,
        endpoint: Some("ide".to_string()),
        ..Default::default()
    };

    match method.as_str() {
        "social" => {}
        "idc" | "builder-id" | "iam" => {
            let hash = token
                .client_id_hash
                .context("本机 IdC 登录缓存缺少 clientIdHash")?;
            // clientIdHash 来自缓存，只允许散列文件名，不能用作任意路径。
            if hash.is_empty() || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!("本机 IdC 登录缓存的 clientIdHash 格式无效");
            }
            let content = std::fs::read_to_string(cache_dir.join(format!("{hash}.json")))
                .context("读取本机 Kiro IDE OIDC 客户端缓存失败")?;
            let client: ClientCache =
                serde_json::from_str(&content).context("解析本机 OIDC 客户端缓存失败")?;
            if client.client_id.trim().is_empty() || client.client_secret.trim().is_empty() {
                bail!("本机 OIDC 客户端缓存缺少 clientId 或 clientSecret");
            }
            if credential
                .auth_region
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
            {
                bail!("本机 IdC 登录缓存缺少认证区域 region");
            }
            credential.auth_method = Some("idc".to_string());
            credential.client_id = Some(client.client_id);
            credential.client_secret = Some(client.client_secret);
        }
        _ => bail!("本机 Kiro IDE 登录方式不支持自动导入: {}", method),
    }
    Ok(Some(credential))
}

/// 保留已导入凭据的刷新结果、优先级及禁用状态。
pub fn merge(credentials: &mut Vec<KiroCredentials>, local: KiroCredentials) -> bool {
    if let Some(existing) = credentials.iter_mut().find(|credential| {
        (credential.local_ide
            && credential.local_ide_refresh_token_hash == local.local_ide_refresh_token_hash)
            || credential.refresh_token == local.refresh_token
    }) {
        let changed = !existing.local_ide
            || existing.local_ide_refresh_token_hash != local.local_ide_refresh_token_hash;
        existing.local_ide = true;
        existing.local_ide_refresh_token_hash = local.local_ide_refresh_token_hash;
        return changed;
    }
    credentials.push(local);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Cache(PathBuf);

    impl Cache {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("kiro-local-ide-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, content: &str) {
            std::fs::write(self.0.join(name), content).unwrap();
        }
    }

    impl Drop for Cache {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_cache_is_optional() {
        let cache = Cache::new();
        assert!(load(&cache.0).unwrap().is_none());
    }

    #[test]
    fn imports_idc_with_separate_auth_region() {
        let cache = Cache::new();
        cache.write("kiro-auth-token.json", r#"{"refreshToken":"refresh","authMethod":"IdC","provider":"Enterprise","region":"ap-southeast-1","clientIdHash":"abc123"}"#);
        cache.write(
            "abc123.json",
            r#"{"clientId":"client","clientSecret":"secret"}"#,
        );
        let credential = load(&cache.0).unwrap().unwrap();
        assert_eq!(credential.auth_method.as_deref(), Some("idc"));
        assert_eq!(credential.auth_region.as_deref(), Some("ap-southeast-1"));
        assert!(credential.region.is_none());
        assert_eq!(credential.client_secret.as_deref(), Some("secret"));
        assert_eq!(credential.endpoint.as_deref(), Some("ide"));
        assert!(credential.local_ide);
    }

    #[test]
    fn imports_social_and_deduplicates_after_service_refresh() {
        let cache = Cache::new();
        cache.write(
            "kiro-auth-token.json",
            r#"{"refreshToken":"original","authMethod":"Social"}"#,
        );
        let local = load(&cache.0).unwrap().unwrap();
        let mut credentials = vec![];
        assert!(merge(&mut credentials, local.clone()));
        credentials[0].refresh_token = Some("rotated".to_string());
        credentials[0].disabled = true;
        credentials[0].priority = 9;
        assert!(!merge(&mut credentials, local));
        assert_eq!(credentials.len(), 1);
        assert_eq!(credentials[0].refresh_token.as_deref(), Some("rotated"));
        assert!(credentials[0].disabled);
        assert_eq!(credentials[0].priority, 9);
    }

    #[test]
    fn marks_existing_manual_credential_without_duplicating() {
        let cache = Cache::new();
        cache.write(
            "kiro-auth-token.json",
            r#"{"refreshToken":"same","authMethod":"social"}"#,
        );
        let local = load(&cache.0).unwrap().unwrap();
        let mut credentials = vec![KiroCredentials {
            id: Some(7),
            refresh_token: Some("same".to_string()),
            ..Default::default()
        }];
        assert!(merge(&mut credentials, local));
        assert_eq!(credentials.len(), 1);
        assert_eq!(credentials[0].id, Some(7));
        let json = serde_json::to_string(&credentials).unwrap();
        let mut restored: Vec<KiroCredentials> = serde_json::from_str(&json).unwrap();
        assert!(restored[0].local_ide);
        assert!(!merge(&mut restored, load(&cache.0).unwrap().unwrap()));
    }

    #[test]
    fn rejects_missing_client_and_path_traversal() {
        let cache = Cache::new();
        cache.write("kiro-auth-token.json", r#"{"refreshToken":"refresh","authMethod":"IdC","region":"us-east-1","clientIdHash":"abc"}"#);
        assert!(load(&cache.0).is_err());
        cache.write("kiro-auth-token.json", r#"{"refreshToken":"refresh","authMethod":"IdC","region":"us-east-1","clientIdHash":"../secret"}"#);
        assert!(load(&cache.0).unwrap_err().to_string().contains("格式无效"));
    }

    #[test]
    fn rejects_malformed_empty_and_unsupported_cache() {
        let cache = Cache::new();
        for content in [
            "{",
            r#"{"refreshToken":"","authMethod":"social"}"#,
            r#"{"refreshToken":"refresh","authMethod":"external_idp"}"#,
        ] {
            cache.write("kiro-auth-token.json", content);
            assert!(load(&cache.0).is_err());
        }
    }
}
