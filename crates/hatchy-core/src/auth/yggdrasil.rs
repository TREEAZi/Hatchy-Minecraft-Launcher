//! Authlib-Injector（Yggdrasil 外置皮肤站）认证客户端与 `-javaagent` 启动支持。
//!
//! 完整实现 Authlib-Injector 规范：
//! 1. ALI（API Location Indication）探测：自动补全 `https://`、识别 `X-Authlib-Injector-API-Location` 响应头；
//! 2. 预取皮肤站元数据并计算标准 Base64（用于 `-Dauthlibinjector.yggdrasil.prefetched` 免二次网络探测）；
//! 3. `POST /authserver/authenticate` 登录、`POST /authserver/validate` 校验与 `POST /authserver/refresh` 刷新；
//! 4. 自动从 BMCLAPI / 官方镜像下载并缓存最新版 `authlib-injector.jar`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::info;

use crate::auth::microsoft::format_dashed_uuid;
use crate::auth::{Account, AccountType};
use crate::download::{
    BytesDownloadRequest, Checksum, DownloadEngine, FileDownloadRequest, MirrorSource,
    SourceStrategy,
};
use crate::error::{CoreError, Result};

const BMCLAPI_AUTHLIB_LATEST_URL: &str =
    "https://bmclapi2.bangbang93.com/mirrors/authlib-injector/artifact/latest.json";
const OFFICIAL_AUTHLIB_LATEST_URL: &str = "https://authlib-injector.yushi.moe/artifact/latest.json";

/// 解析后的皮肤站 Yggdrasil 元信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YggdrasilServerMeta {
    /// 规范化的 API Root（不含末尾斜杠，例如 `https://littleskin.cn/api/yggdrasil`）
    pub api_root: String,
    /// 皮肤站展示名称（例如 `LittleSkin`）
    pub server_name: String,
    /// 原始元数据 JSON 的标准 Base64 编码（用于启动参数预取注入）
    pub prefetched_base64: String,
}

/// 外置登录账号下的单个游戏角色。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YggdrasilProfile {
    /// 无连字符或标准 UUID
    pub id: String,
    /// 角色名称
    pub name: String,
}

impl YggdrasilProfile {
    /// 返回标准带连字符的 UUID。
    pub fn dashed_uuid(&self) -> String {
        format_dashed_uuid(&self.id).unwrap_or_else(|_| self.id.clone())
    }
}

/// 外置登录认证结果会话（支持单角色直接登录与多角色供用户挑选）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YggdrasilAuthSession {
    pub api_root: String,
    pub server_name: String,
    pub access_token: String,
    pub client_token: String,
    pub selected_profile: Option<YggdrasilProfile>,
    pub available_profiles: Vec<YggdrasilProfile>,
    pub prefetched_base64: String,
}

/// 存入系统钥匙串的外置登录令牌载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredYggdrasilSecret {
    pub access_token: String,
    pub client_token: String,
    pub api_root: String,
}

impl StoredYggdrasilSecret {
    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    pub fn from_json(raw: &str) -> Result<Self> {
        Ok(serde_json::from_str(raw)?)
    }
}

impl YggdrasilAuthSession {
    /// 将选定角色转换为可启动游戏的统一 `Account` 对象。
    pub fn to_account(&self, profile: &YggdrasilProfile) -> Account {
        Account {
            username: profile.name.clone(),
            uuid: profile.dashed_uuid(),
            access_token: self.access_token.clone(),
            account_type: AccountType::AuthlibInjector,
        }
    }
}

#[derive(Debug, Deserialize)]
struct AuthenticateResp {
    #[serde(rename = "accessToken")]
    access_token: String,
    #[serde(rename = "clientToken")]
    client_token: String,
    #[serde(rename = "selectedProfile")]
    selected_profile: Option<YggdrasilProfile>,
    #[serde(rename = "availableProfiles", default)]
    available_profiles: Vec<YggdrasilProfile>,
}

#[derive(Debug, Deserialize)]
struct YggdrasilErrorResp {
    #[serde(default)]
    error: String,
    #[serde(rename = "errorMessage", default)]
    error_message: String,
}

#[derive(Debug, Deserialize)]
struct AuthlibArtifactMeta {
    download_url: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    checksums: HashMap<String, String>,
}

/// 规范化用户输入的皮肤站 URL（自动补全 `https://` 并去除末尾多余斜杠）。
pub fn normalize_yggdrasil_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Auth("皮肤站服务器地址不能为空".into()));
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    Ok(with_scheme.trim_end_matches('/').to_string())
}

/// 根据 Authlib-Injector ALI 规范探测并获取最终的 Yggdrasil API Root 与元数据。
pub async fn resolve_yggdrasil_api_root(
    client: &reqwest::Client,
    input_url: &str,
) -> Result<YggdrasilServerMeta> {
    let initial_url = normalize_yggdrasil_url(input_url)?;
    let resp = client.get(&initial_url).send().await?;

    // 检查 `X-Authlib-Injector-API-Location` 响应头（允许相对路径重定向）
    let final_url = if let Some(loc_val) = resp
        .headers()
        .get("x-authlib-injector-api-location")
        .and_then(|v| v.to_str().ok())
    {
        let resolved = resp
            .url()
            .join(loc_val.trim())
            .map(|u| u.to_string())
            .unwrap_or_else(|_| loc_val.trim().to_string());
        resolved.trim_end_matches('/').to_string()
    } else {
        resp.url().as_str().trim_end_matches('/').to_string()
    };

    let meta_raw = if final_url.eq_ignore_ascii_case(resp.url().as_str().trim_end_matches('/')) {
        resp.error_for_status()?.text().await?
    } else {
        client
            .get(&final_url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?
    };

    let parsed: serde_json::Value = serde_json::from_str(&meta_raw).map_err(|e| {
        CoreError::Auth(format!(
            "该地址不是有效的 Yggdrasil API 入口（无法解析元数据 JSON）：{e}"
        ))
    })?;

    let server_name = parsed
        .get("meta")
        .and_then(|m| m.get("serverName"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            final_url
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .split('/')
                .next()
                .unwrap_or("外置皮肤站")
                .to_string()
        });

    Ok(YggdrasilServerMeta {
        api_root: final_url,
        server_name,
        prefetched_base64: encode_base64(meta_raw.as_bytes()),
    })
}

/// 使用账号密码在 Yggdrasil 外置皮肤站执行登录认证。
pub async fn authenticate_yggdrasil(
    client: &reqwest::Client,
    input_url: &str,
    username: &str,
    password: &str,
) -> Result<YggdrasilAuthSession> {
    if username.trim().is_empty() || password.is_empty() {
        return Err(CoreError::Auth("请输入皮肤站账号（邮箱）与密码".into()));
    }

    let meta = resolve_yggdrasil_api_root(client, input_url).await?;
    let auth_url = format!("{}/authserver/authenticate", meta.api_root);

    let resp = client
        .post(&auth_url)
        .json(&serde_json::json!({
            "agent": {
                "name": "Minecraft",
                "version": 1
            },
            "username": username.trim(),
            "password": password,
            "requestUser": false
        }))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<YggdrasilErrorResp>(&body)
            && !err.error_message.is_empty()
        {
            return Err(CoreError::Auth(format!(
                "{}（{}）",
                err.error_message, err.error
            )));
        }
        return Err(CoreError::Auth(format!(
            "外置皮肤站拒绝登录（HTTP {status}）"
        )));
    }

    let parsed: AuthenticateResp = resp.json().await?;
    if parsed.available_profiles.is_empty() && parsed.selected_profile.is_none() {
        return Err(CoreError::Auth(
            "该皮肤站账号下尚未创建任何游戏角色，请先前往皮肤站网页创建角色".into(),
        ));
    }

    Ok(YggdrasilAuthSession {
        api_root: meta.api_root,
        server_name: meta.server_name,
        access_token: parsed.access_token,
        client_token: parsed.client_token,
        selected_profile: parsed.selected_profile,
        available_profiles: parsed.available_profiles,
        prefetched_base64: meta.prefetched_base64,
    })
}

/// 校验或刷新已保存的 Yggdrasil 令牌，并在需要时绑定目标角色。
pub async fn validate_or_refresh_yggdrasil(
    client: &reqwest::Client,
    api_root: &str,
    access_token: &str,
    client_token: &str,
    selected_profile: Option<&YggdrasilProfile>,
) -> Result<(String, String, Option<YggdrasilProfile>)> {
    let root = api_root.trim_end_matches('/');

    // 1. 若未要求切换角色，先尝试 `/authserver/validate`
    if selected_profile.is_none() {
        let validate_url = format!("{root}/authserver/validate");
        if let Ok(resp) = client
            .post(&validate_url)
            .json(&serde_json::json!({
                "accessToken": access_token,
                "clientToken": client_token,
            }))
            .send()
            .await
            && resp.status().is_success()
        {
            return Ok((access_token.to_string(), client_token.to_string(), None));
        }
    }

    // 2. 执行 `/authserver/refresh` 换取新令牌或绑定目标角色
    let refresh_url = format!("{root}/authserver/refresh");
    let mut body = serde_json::json!({
        "accessToken": access_token,
        "clientToken": client_token,
        "requestUser": false,
    });
    if let Some(prof) = selected_profile {
        body["selectedProfile"] = serde_json::json!({
            "id": prof.id.replace('-', ""),
            "name": prof.name,
        });
    }

    let resp = client.post(&refresh_url).json(&body).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<YggdrasilErrorResp>(&text)
            && !err.error_message.is_empty()
        {
            return Err(CoreError::Auth(format!(
                "外置令牌已失效，请重新登录：{}",
                err.error_message
            )));
        }
        return Err(CoreError::Auth(format!(
            "外置令牌刷新失败（HTTP {status}），请重新登录"
        )));
    }

    let parsed: AuthenticateResp = resp.json().await?;
    Ok((
        parsed.access_token,
        parsed.client_token,
        parsed.selected_profile,
    ))
}

/// 确保本地已缓存最新版 `authlib-injector.jar`（默认优先 BMCLAPI 镜像，失败自动回退官方源）。
pub async fn ensure_authlib_injector_jar(
    client: &reqwest::Client,
    cache_dir: &Path,
) -> Result<PathBuf> {
    ensure_authlib_injector_jar_with_mirror(client, cache_dir, MirrorSource::Bmclapi).await
}

/// 按全局 `MirrorSource` 策略确保本地已缓存最新版 `authlib-injector.jar`（尊重官方源直连设置，开启 SHA-256 校验与镜像回退）。
pub async fn ensure_authlib_injector_jar_with_mirror(
    client: &reqwest::Client,
    cache_dir: &Path,
    mirror: MirrorSource,
) -> Result<PathBuf> {
    tokio::fs::create_dir_all(cache_dir).await?;
    let jar_path = cache_dir.join("authlib-injector.jar");
    if jar_path.is_file()
        && std::fs::metadata(&jar_path)
            .map(|m| m.len() > 64 * 1024)
            .unwrap_or(false)
    {
        return Ok(jar_path);
    }

    let engine = DownloadEngine::with_client(client.clone());
    let meta_urls = match mirror {
        MirrorSource::Bmclapi => vec![
            BMCLAPI_AUTHLIB_LATEST_URL.to_string(),
            OFFICIAL_AUTHLIB_LATEST_URL.to_string(),
        ],
        MirrorSource::Official => vec![OFFICIAL_AUTHLIB_LATEST_URL.to_string()],
    };
    let meta_req = BytesDownloadRequest::new(
        "authlib-injector/latest.json",
        SourceStrategy::sequential(meta_urls, 1),
        1024 * 1024,
    );
    let meta_bytes = engine.download_bytes(&meta_req, None).await?;
    let meta: AuthlibArtifactMeta = serde_json::from_slice(&meta_bytes)?;

    // 若命中 BMCLAPI 下载地址，自动构造官方源作为失败兜底
    let fallback_url = meta
        .download_url
        .strip_prefix("https://bmclapi2.bangbang93.com/mirrors/authlib-injector")
        .map(|rest| format!("https://authlib-injector.yushi.moe{rest}"));
    let mut dl_req = FileDownloadRequest::new(
        format!("authlib-injector-{}.jar", meta.version),
        SourceStrategy::with_optional_fallback(meta.download_url, fallback_url, 3),
        jar_path.clone(),
    );
    if let Some(sha256) = meta
        .checksums
        .get("sha256")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        dl_req = dl_req.with_checksum(Checksum::Sha256(sha256.to_string()));
    }

    engine.download_file(&dl_req, None, None).await?;

    info!(
        version = %meta.version,
        path = %jar_path.display(),
        "authlib-injector.jar 下载缓存完成"
    );
    Ok(jar_path)
}

/// 组装 Authlib-Injector 所需的 `-javaagent` 与可选元数据预取 JVM 启动参数。
pub fn build_authlib_jvm_args(
    jar_path: &Path,
    api_root: &str,
    prefetched_base64: Option<&str>,
) -> Vec<String> {
    let mut args = vec![format!(
        "-javaagent:{}={}",
        jar_path.display(),
        api_root.trim_end_matches('/')
    )];
    if let Some(b64) = prefetched_base64.filter(|s| !s.is_empty()) {
        args.push(format!("-Dauthlibinjector.yggdrasil.prefetched={b64}"));
    }
    args
}

/// 零外部依赖的标准 RFC 4648 Base64 编码器（用于编码皮肤站预取元数据）。
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn normalize_url_and_javaagent_args_work() {
        assert_eq!(
            normalize_yggdrasil_url("littleskin.cn/api/yggdrasil/").unwrap(),
            "https://littleskin.cn/api/yggdrasil"
        );
        let args = build_authlib_jvm_args(
            Path::new(r"C:\hatchy\authlib-injector.jar"),
            "https://littleskin.cn/api/yggdrasil/",
            Some("e30="),
        );
        assert_eq!(args.len(), 2);
        assert_eq!(
            args[0],
            r"-javaagent:C:\hatchy\authlib-injector.jar=https://littleskin.cn/api/yggdrasil"
        );
        assert_eq!(args[1], "-Dauthlibinjector.yggdrasil.prefetched=e30=");
    }
}
