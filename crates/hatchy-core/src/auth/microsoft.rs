//! 微软正版 OAuth 2.0 Device Code 完整认证链路（零 WebView 依赖）。
//!
//! 凭据换取流程：
//! 1. `request_device_code`：向 Microsoft Identity Platform 申请 8 位授权码与验证页 URL
//! 2. `poll_microsoft_token`：轮询换取 `Microsoft Access Token` + `Refresh Token`
//! 3. `refresh_microsoft_token`：使用钥匙串中的 `Refresh Token` 静默续期
//! 4. `complete_minecraft_auth`：依次换取 `XBL → XSTS → Minecraft Access Token → 所有权校验 & Profile`
//! 5. `fetch_player_avatar_png`：下载并缓存正版玩家头部头像 PNG

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::{ImageFormat, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tracing::{debug, info, warn};

use crate::auth::{Account, AccountType};
use crate::error::{CoreError, Result};

const MS_DEVICE_CODE_URL: &str =
    "https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode";
const MS_TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";
const XBL_AUTH_URL: &str = "https://user.auth.xboxlive.com/user/authenticate";
const XSTS_AUTH_URL: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";
const MC_LOGIN_XBOX_URL: &str = "https://api.minecraftservices.com/authentication/login_with_xbox";
const MC_ENTITLEMENTS_URL: &str = "https://api.minecraftservices.com/entitlements/mcstore";
const MC_PROFILE_URL: &str = "https://api.minecraftservices.com/minecraft/profile";
const MC_SKINS_URL: &str = "https://api.minecraftservices.com/minecraft/profile/skins";
const MC_ACTIVE_SKIN_URL: &str = "https://api.minecraftservices.com/minecraft/profile/skins/active";
const MC_ACTIVE_CAPE_URL: &str = "https://api.minecraftservices.com/minecraft/profile/capes/active";
const MS_OAUTH_SCOPE: &str = "XboxLive.signin offline_access";

/// Hatchy 内置微软正版登录 Azure Application (client) ID（编译期通过环境变量 `HATCHY_MS_CLIENT_ID` 注入，避免明文提交仓库）。
pub const MICROSOFT_CLIENT_ID: Option<&str> = option_env!("HATCHY_MS_CLIENT_ID");

/// 获取并校验内置的微软 Azure Application Client ID。
pub fn builtin_client_id() -> Result<&'static str> {
    let id = MICROSOFT_CLIENT_ID.map(str::trim).unwrap_or("");
    if id.is_empty() {
        return Err(CoreError::Auth(
            "尚未配置微软正版登录 Client ID（请在本地 .cargo/config.toml 或构建环境中设置 HATCHY_MS_CLIENT_ID）"
                .to_string(),
        ));
    }
    Ok(id)
}

/// 第一步：微软 Device Code 响应模型（供 UI 展示 8 位授权码与唤起浏览器）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceCodeInfo {
    /// 展示给用户的短授权码（通常为 8 位大写字母数字）
    pub user_code: String,
    /// 用于后台轮询的设备码
    pub device_code: String,
    /// 用户需在浏览器打开的验证地址（通常为 `https://www.microsoft.com/link`）
    pub verification_uri: String,
    /// 授权码有效期（秒）
    pub expires_in: u64,
    /// 建议轮询间隔（秒）
    #[serde(default = "default_poll_interval")]
    pub interval: u64,
    /// 微软返回的原始提示语
    #[serde(default)]
    pub message: Option<String>,
}

fn default_poll_interval() -> u64 {
    5
}

/// 微软 OAuth Token 响应。
#[derive(Debug, Clone, Deserialize)]
pub struct MicrosoftOAuthToken {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in: u64,
}

/// 完整微软正版认证会话（包含游戏启动账号、Refresh Token 与皮肤信息）。
#[derive(Debug, Clone)]
pub struct MicrosoftAuthSession {
    /// 可直接用于启动正版 Minecraft 的账号凭据
    pub account: Account,
    /// 新的 Refresh Token（必须存入系统钥匙串，绝不明文落盘）
    pub refresh_token: String,
    /// Minecraft Access Token 有效期（秒）
    pub mc_expires_in: u64,
    /// 玩家当前激活皮肤 URL（如存在）
    pub skin_url: Option<String>,
}

/// 1. 申请微软 OAuth 2.0 Device Code。
pub async fn request_device_code(
    client: &reqwest::Client,
    client_id: &str,
) -> Result<DeviceCodeInfo> {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        return Err(CoreError::Auth(
            "未配置微软 Azure Application Client ID".to_string(),
        ));
    }

    let resp = client
        .post(MS_DEVICE_CODE_URL)
        .form(&[("client_id", client_id), ("scope", MS_OAUTH_SCOPE)])
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "申请微软 Device Code 失败 (HTTP {status}): {body}"
        )));
    }

    let info: DeviceCodeInfo = resp.json().await?;
    info!(
        verification_uri = %info.verification_uri,
        expires_in = info.expires_in,
        "已获取微软 Device Code，等待用户在浏览器完成授权"
    );
    Ok(info)
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

/// 2. 轮询等待用户在浏览器完成微软授权并换取 Microsoft OAuth Token。
///
/// 采用更敏捷的 2 秒基础轮询间隔以提升体感响应速度；若服务端返回 `slow_down` 则自动按协议退避。
pub async fn poll_microsoft_token(
    client: &reqwest::Client,
    client_id: &str,
    device_code: &DeviceCodeInfo,
) -> Result<MicrosoftOAuthToken> {
    let deadline = Instant::now() + Duration::from_secs(device_code.expires_in.max(60));
    // 默认缩短至 2 秒（但不大于服务端声明值），兼顾响应速度与避免触发限流
    let mut interval_secs = device_code.interval.clamp(2, 3);

    loop {
        if Instant::now() >= deadline {
            return Err(CoreError::Auth(
                "微软授权码已过期，请重新点击登录获取新的授权码".to_string(),
            ));
        }

        tokio::time::sleep(Duration::from_secs(interval_secs)).await;

        let resp = client
            .post(MS_TOKEN_URL)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", client_id.trim()),
                ("device_code", device_code.device_code.as_str()),
            ])
            .send()
            .await?;

        if resp.status().is_success() {
            let token: MicrosoftOAuthToken = resp.json().await?;
            return Ok(token);
        }

        let body_text = resp.text().await.unwrap_or_default();
        if let Ok(err_body) = serde_json::from_str::<OAuthErrorBody>(&body_text) {
            match err_body.error.as_str() {
                "authorization_pending" => {
                    debug!("等待用户完成微软浏览器授权...");
                    continue;
                }
                "slow_down" => {
                    interval_secs = interval_secs.saturating_add(5);
                    continue;
                }
                "authorization_declined" => {
                    return Err(CoreError::Auth("用户已取消微软账号授权".to_string()));
                }
                "expired_token" => {
                    return Err(CoreError::Auth("微软授权码已过期，请重新获取".to_string()));
                }
                other => {
                    let detail = err_body.error_description.unwrap_or_default();
                    return Err(CoreError::Auth(format!(
                        "微软 OAuth 轮询失败 ({other}): {detail}"
                    )));
                }
            }
        }

        return Err(CoreError::Auth(format!(
            "微软 OAuth Token 接口返回异常: {body_text}"
        )));
    }
}

/// 3. 使用钥匙串中保存的 Refresh Token 静默刷新 Microsoft OAuth Token。
pub async fn refresh_microsoft_token(
    client: &reqwest::Client,
    client_id: &str,
    refresh_token: &str,
) -> Result<MicrosoftOAuthToken> {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        return Err(CoreError::Auth(
            "缺少微软 Azure Client ID，无法执行静默续期".to_string(),
        ));
    }

    let resp = client
        .post(MS_TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("scope", MS_OAUTH_SCOPE),
        ])
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "微软令牌静默续期失败 (HTTP {status})，请重新登录: {body}"
        )));
    }

    let token: MicrosoftOAuthToken = resp.json().await?;
    Ok(token)
}

/// 4. 完整执行后半段凭据换取链路：`MS Token → XBL → XSTS → MC Token → 所有权验证 & Profile`。
pub async fn complete_minecraft_auth(
    client: &reqwest::Client,
    ms_token: MicrosoftOAuthToken,
) -> Result<MicrosoftAuthSession> {
    let xbl = authenticate_xbl(client, &ms_token.access_token).await?;
    let xsts = authorize_xsts(client, &xbl.token).await?;
    let mc_token = login_minecraft_with_xbox(client, &xsts.uhs, &xsts.token).await?;
    let profile = verify_ownership_and_fetch_profile(client, &mc_token.access_token).await?;

    let formatted_uuid = format_dashed_uuid(&profile.id)?;
    let skin_url = profile
        .skins
        .iter()
        .find(|s| s.state.eq_ignore_ascii_case("ACTIVE"))
        .or_else(|| profile.skins.first())
        .map(|s| s.url.clone());

    let account = Account {
        username: profile.name,
        uuid: formatted_uuid,
        access_token: mc_token.access_token,
        account_type: AccountType::Microsoft,
    };

    Ok(MicrosoftAuthSession {
        account,
        refresh_token: ms_token.refresh_token,
        mc_expires_in: mc_token.expires_in,
        skin_url,
    })
}

#[derive(Debug, Deserialize)]
struct XblResponse {
    #[serde(rename = "Token")]
    token: String,
    #[serde(rename = "DisplayClaims")]
    display_claims: XblDisplayClaims,
}

#[derive(Debug, Deserialize)]
struct XblDisplayClaims {
    xui: Vec<XblXuiClaim>,
}

#[derive(Debug, Deserialize)]
struct XblXuiClaim {
    uhs: String,
}

struct XblSession {
    token: String,
    uhs: String,
}

async fn authenticate_xbl(client: &reqwest::Client, ms_access_token: &str) -> Result<XblSession> {
    let payload = serde_json::json!({
        "Properties": {
            "AuthMethod": "RPS",
            "SiteName": "user.auth.xboxlive.com",
            "RpsTicket": format!("d={ms_access_token}")
        },
        "RelyingParty": "http://auth.xboxlive.com",
        "TokenType": "JWT"
    });

    let resp = client
        .post(XBL_AUTH_URL)
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "Xbox Live 身份认证失败 (HTTP {status}): {body}"
        )));
    }

    let parsed: XblResponse = resp.json().await?;
    let uhs = parsed
        .display_claims
        .xui
        .into_iter()
        .next()
        .map(|x| x.uhs)
        .ok_or_else(|| CoreError::Auth("Xbox Live 响应中缺少 user hash (uhs)".to_string()))?;

    Ok(XblSession {
        token: parsed.token,
        uhs,
    })
}

#[derive(Debug, Deserialize)]
struct XstsErrorBody {
    #[serde(rename = "XErr")]
    xerr: Option<u64>,
    #[serde(rename = "Message")]
    message: Option<String>,
}

async fn authorize_xsts(client: &reqwest::Client, xbl_token: &str) -> Result<XblSession> {
    let payload = serde_json::json!({
        "Properties": {
            "SandboxId": "RETAIL",
            "UserTokens": [xbl_token]
        },
        "RelyingParty": "rp://api.minecraftservices.com/",
        "TokenType": "JWT"
    });

    let resp = client
        .post(XSTS_AUTH_URL)
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<XstsErrorBody>(&body)
            && let Some(code) = err.xerr
        {
            return Err(CoreError::Auth(explain_xsts_error(
                code,
                err.message.as_deref(),
            )));
        }
        return Err(CoreError::Auth(format!(
            "XSTS 授权失败 (HTTP {status}): {body}"
        )));
    }

    let parsed: XblResponse = resp.json().await?;
    let uhs = parsed
        .display_claims
        .xui
        .into_iter()
        .next()
        .map(|x| x.uhs)
        .ok_or_else(|| CoreError::Auth("XSTS 响应中缺少 user hash (uhs)".to_string()))?;

    Ok(XblSession {
        token: parsed.token,
        uhs,
    })
}

/// 将微软 XSTS 常见数字错误码翻译为清晰的中文用户提示。
pub fn explain_xsts_error(code: u64, raw_msg: Option<&str>) -> String {
    match code {
        2148916233 => "该微软账号尚未开通 Xbox 档案，请先前往 xbox.com 登录后再试".to_string(),
        2148916235 => "当前账号所在地区暂不支持 Xbox Live 服务".to_string(),
        2148916236 | 2148916237 => "该账号需要先完成 Xbox 成人实名验证".to_string(),
        2148916238 => "该账号为未成年人账号，需由微软家庭组管理员添加并授权".to_string(),
        _ => format!(
            "XSTS 授权被拒绝 (XErr {code}){}",
            raw_msg.map(|m| format!(": {m}")).unwrap_or_default()
        ),
    }
}

#[derive(Debug, Deserialize)]
struct McLoginResponse {
    access_token: String,
    #[serde(default)]
    expires_in: u64,
}

async fn login_minecraft_with_xbox(
    client: &reqwest::Client,
    uhs: &str,
    xsts_token: &str,
) -> Result<McLoginResponse> {
    let payload = serde_json::json!({
        "identityToken": format!("XBL3.0 x={uhs};{xsts_token}")
    });

    let resp = client.post(MC_LOGIN_XBOX_URL).json(&payload).send().await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "换取 Minecraft Access Token 失败 (HTTP {status}): {body}"
        )));
    }

    let parsed: McLoginResponse = resp.json().await?;
    Ok(parsed)
}

#[derive(Debug, Deserialize)]
struct EntitlementsResponse {
    #[serde(default)]
    items: Vec<serde_json::Value>,
}

/// Mojang 官方档案中的单个皮肤条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinecraftSkinInfo {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub state: String,
    pub url: String,
    /// `CLASSIC` 或 `SLIM`
    #[serde(default)]
    pub variant: String,
}

impl MinecraftSkinInfo {
    pub fn is_active(&self) -> bool {
        self.state.eq_ignore_ascii_case("ACTIVE")
    }
}

/// Mojang 官方档案中的单个披风条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinecraftCapeInfo {
    pub id: String,
    #[serde(default)]
    pub state: String,
    pub url: String,
    #[serde(default)]
    pub alias: String,
}

impl MinecraftCapeInfo {
    pub fn is_active(&self) -> bool {
        self.state.eq_ignore_ascii_case("ACTIVE")
    }
}

/// Mojang 官方完整玩家档案（包含当前皮肤与全部已拥有披风列表）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinecraftProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub skins: Vec<MinecraftSkinInfo>,
    #[serde(default)]
    pub capes: Vec<MinecraftCapeInfo>,
}

impl MinecraftProfile {
    pub fn active_skin(&self) -> Option<&MinecraftSkinInfo> {
        self.skins
            .iter()
            .find(|s| s.is_active())
            .or_else(|| self.skins.first())
    }

    pub fn active_cape(&self) -> Option<&MinecraftCapeInfo> {
        self.capes.iter().find(|c| c.is_active())
    }
}

#[derive(Debug, Deserialize)]
struct McProfileResponse {
    id: String,
    name: String,
    #[serde(default)]
    skins: Vec<MinecraftSkinInfo>,
    #[serde(default)]
    capes: Vec<MinecraftCapeInfo>,
}

impl From<McProfileResponse> for MinecraftProfile {
    fn from(raw: McProfileResponse) -> Self {
        let formatted_id = format_dashed_uuid(&raw.id).unwrap_or(raw.id);
        Self {
            id: formatted_id,
            name: raw.name,
            skins: raw.skins,
            capes: raw.capes,
        }
    }
}

/// 拉取微软正版玩家最新的完整 Mojang 档案（含当前皮肤模型与全部已拥有披风）。
pub async fn fetch_minecraft_profile(
    client: &reqwest::Client,
    mc_access_token: &str,
) -> Result<MinecraftProfile> {
    let resp = client
        .get(MC_PROFILE_URL)
        .bearer_auth(mc_access_token)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "获取 Mojang 玩家档案失败 (HTTP {status}): {body}"
        )));
    }
    let parsed: McProfileResponse = resp.json().await?;
    Ok(parsed.into())
}

/// 手工构造标准 RFC 7578 `multipart/form-data` 皮肤上传请求体（零额外依赖）。
pub fn build_skin_multipart_body(
    boundary: &str,
    variant: &str,
    filename: &str,
    png_bytes: &[u8],
) -> Vec<u8> {
    // RFC 7578 兼容性：仅保留纯 ASCII 安全字符，避免非 ASCII 中文文件名在部分网关上触发解析异常
    let safe_name: String = filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let safe_name = if safe_name.trim_matches('.').is_empty() || !safe_name.ends_with(".png") {
        "skin.png"
    } else {
        safe_name.as_str()
    };

    let mut body = Vec::with_capacity(png_bytes.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"variant\"\r\n\r\n");
    body.extend_from_slice(variant.as_bytes());
    body.extend_from_slice(b"\r\n");

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\n\
             Content-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(png_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// 上传本地 PNG 皮肤并立即应用至微软正版账号（`POST /minecraft/profile/skins`）。
pub async fn upload_minecraft_skin(
    client: &reqwest::Client,
    mc_access_token: &str,
    variant: &str,
    png_bytes: &[u8],
    filename: &str,
) -> Result<MinecraftProfile> {
    let (normalized_png, _) = crate::auth::skin_3d::normalize_mojang_upload_skin_png(png_bytes)?;
    let normalized_variant = if variant.trim().eq_ignore_ascii_case("slim") {
        "slim"
    } else {
        "classic"
    };
    let boundary = "----HatchySkinUploadBoundary7f3a9c";
    let body = build_skin_multipart_body(boundary, normalized_variant, filename, &normalized_png);

    let resp = client
        .post(MC_SKINS_URL)
        .bearer_auth(mc_access_token)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .timeout(Duration::from_secs(20))
        .body(body)
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let err_body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "上传皮肤到 Mojang 失败 (HTTP {status}): {err_body}"
        )));
    }
    let parsed: McProfileResponse = resp.json().await?;
    let profile: MinecraftProfile = parsed.into();
    let returned_variant = profile
        .active_skin()
        .map(|s| s.variant.as_str())
        .unwrap_or("UNKNOWN");
    info!(
        player = %profile.name,
        requested_variant = normalized_variant,
        returned_variant,
        "已上传并应用新的正版皮肤"
    );
    Ok(profile)
}

/// 重置微软正版账号为官方默认皮肤（`DELETE /minecraft/profile/skins/active`）。
pub async fn reset_minecraft_skin(
    client: &reqwest::Client,
    mc_access_token: &str,
) -> Result<MinecraftProfile> {
    let resp = client
        .delete(MC_ACTIVE_SKIN_URL)
        .bearer_auth(mc_access_token)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let err_body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "重置默认皮肤失败 (HTTP {status}): {err_body}"
        )));
    }
    fetch_minecraft_profile(client, mc_access_token).await
}

/// 为微软正版账号装备指定已拥有披风（`PUT /minecraft/profile/capes/active`）。
pub async fn set_active_minecraft_cape(
    client: &reqwest::Client,
    mc_access_token: &str,
    cape_id: &str,
) -> Result<MinecraftProfile> {
    let resp = client
        .put(MC_ACTIVE_CAPE_URL)
        .bearer_auth(mc_access_token)
        .json(&serde_json::json!({ "capeId": cape_id }))
        .timeout(Duration::from_secs(15))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let err_body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "切换披风失败 (HTTP {status}): {err_body}"
        )));
    }
    let parsed: McProfileResponse = resp.json().await?;
    info!(player = %parsed.name, cape_id, "已切换正版披风");
    Ok(parsed.into())
}

/// 隐藏/卸下微软正版账号当前佩戴的披风（`DELETE /minecraft/profile/capes/active`）。
pub async fn hide_active_minecraft_cape(
    client: &reqwest::Client,
    mc_access_token: &str,
) -> Result<MinecraftProfile> {
    let resp = client
        .delete(MC_ACTIVE_CAPE_URL)
        .bearer_auth(mc_access_token)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let err_body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "隐藏披风失败 (HTTP {status}): {err_body}"
        )));
    }
    fetch_minecraft_profile(client, mc_access_token).await
}

/// 下载 Mojang 官方纹理（皮肤或披风 PNG 字节，自动优先将 `http://` 升级为 `https://` 并保留回退）。
pub async fn download_mojang_texture_bytes(
    client: &reqwest::Client,
    raw_url: &str,
) -> Option<Vec<u8>> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut urls = Vec::new();
    if let Some(rest) = trimmed.strip_prefix("http://") {
        urls.push(format!("https://{rest}"));
    }
    urls.push(trimmed.to_string());

    for u in urls {
        if let Ok(resp) = client.get(&u).timeout(Duration::from_secs(12)).send().await
            && resp.status().is_success()
            && let Ok(bytes) = resp.bytes().await
        {
            return Some(bytes.to_vec());
        }
    }
    None
}

async fn verify_ownership_and_fetch_profile(
    client: &reqwest::Client,
    mc_access_token: &str,
) -> Result<McProfileResponse> {
    // 1. 校验游戏所有权（兼容购买版与 Xbox Game Pass）
    let ent_resp = client
        .get(MC_ENTITLEMENTS_URL)
        .bearer_auth(mc_access_token)
        .send()
        .await?;

    let has_entitlement = if ent_resp.status().is_success() {
        ent_resp
            .json::<EntitlementsResponse>()
            .await
            .map(|e| !e.items.is_empty())
            .unwrap_or(false)
    } else {
        false
    };

    // 2. 拉取玩家 Profile（含正式游戏名、UUID 与皮肤 URL）
    let prof_resp = client
        .get(MC_PROFILE_URL)
        .bearer_auth(mc_access_token)
        .send()
        .await?;

    if prof_resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(CoreError::Auth(
            "该微软账号尚未拥有 Minecraft Java 版或未创建游戏角色名称".to_string(),
        ));
    }

    if !prof_resp.status().is_success() {
        let status = prof_resp.status();
        let body = prof_resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format!(
            "拉取 Minecraft 玩家档案失败 (HTTP {status}): {body}"
        )));
    }

    let profile: McProfileResponse = prof_resp.json().await?;
    if !has_entitlement {
        debug!(
            player = %profile.name,
            "entitlements 列表为空但 Profile 有效（常见于 XGP 订阅账号），按 Profile 放行"
        );
    }

    Ok(profile)
}

/// 校验本地文件是否为合法的非空 PNG（检查 PNG 8 字节文件头魔数，拦截历史错误页或半成品文件）。
pub fn is_valid_png_file(path: &Path) -> bool {
    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 24 {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 8];
    use std::io::Read as _;
    file.read_exact(&mut header).is_ok() && &header == PNG_MAGIC
}

/// 将 Mojang 官方原始皮肤 PNG（支持 `64×64`、`64×32` 及高清倍数皮肤）在本地绘制为 `64×64` 像素头像 PNG。
///
/// 绘制规则：
/// - 自动检测第二层（帽层 `(40, 8, 8×8)`）是否包含有效非透明装饰像素（自动排除旧式皮肤全不透明单一纯色遮罩）；
/// - **存在双层时**：内层脸部 `(8, 8, 8×8)` 最邻近绘制为居中 `56×56`（偏移 `(4, 4)`），外层帽层最邻近绘制为 `64×64` 立体外扩叠合，清晰呈现刘海/帽檐/头饰的层次感；
/// - **仅单层时**：内层脸部直接最邻近铺满整个 `64×64` 画布。
pub fn render_avatar_from_skin_png(skin_bytes: &[u8]) -> Result<Vec<u8>> {
    let img = image::load_from_memory(skin_bytes)
        .map_err(|e| CoreError::Auth(format!("皮肤 PNG 解码失败: {e}")))?
        .to_rgba8();
    let (w, h) = img.dimensions();
    if w < 64 || h < 32 {
        return Err(CoreError::Auth(format!(
            "皮肤贴图尺寸异常 ({w}x{h})，无法裁剪头部头像"
        )));
    }

    // 兼容标准 64x64 / 旧版 64x32 及 128x128 等高清皮肤贴图
    let scale = (w / 64).max(1);
    let head_size = 8 * scale;
    let base_x = 8 * scale;
    let base_y = 8 * scale;
    let hat_x = 40 * scale;
    let hat_y = 8 * scale;

    if base_x + head_size > w || base_y + head_size > h {
        return Err(CoreError::Auth(format!(
            "皮肤贴图尺寸 ({w}x{h}) 不足，无法定位头部区域"
        )));
    }

    // 1. 提取内层脸部并强制不透明（避免异常皮肤底图含半透明像素导致发虚）
    let mut base_face = RgbaImage::new(head_size, head_size);
    for y in 0..head_size {
        for x in 0..head_size {
            let mut px = *img.get_pixel(base_x + x, base_y + y);
            px[3] = 255;
            base_face.put_pixel(x, y, px);
        }
    }

    // 2. 检测是否存在有效第二层（帽层）
    let mut has_valid_hat = false;
    if hat_x + head_size <= w && hat_y + head_size <= h {
        let first_hat = *img.get_pixel(hat_x, hat_y);
        let mut has_any_visible = false;
        let mut all_opaque_uniform = first_hat[3] == 255;

        for y in 0..head_size {
            for x in 0..head_size {
                let p = *img.get_pixel(hat_x + x, hat_y + y);
                if p[3] > 0 {
                    has_any_visible = true;
                }
                if all_opaque_uniform && p != first_hat {
                    all_opaque_uniform = false;
                }
            }
        }
        has_valid_hat = has_any_visible && !all_opaque_uniform;
    }

    if !has_valid_hat {
        // 单层皮肤：脸部直接铺满 64×64
        let resized = image::imageops::resize(&base_face, 64, 64, FilterType::Nearest);
        return encode_rgba_as_png(&resized);
    }

    // 3. 双层皮肤：内层脸部居中 56×56（每像素 7×7），外层帽层外扩铺满 64×64（每像素 8×8）叠加
    let mut hat_layer = RgbaImage::new(head_size, head_size);
    for y in 0..head_size {
        for x in 0..head_size {
            hat_layer.put_pixel(x, y, *img.get_pixel(hat_x + x, hat_y + y));
        }
    }
    let inner_scaled = image::imageops::resize(&base_face, 56, 56, FilterType::Nearest);
    let outer_scaled = image::imageops::resize(&hat_layer, 64, 64, FilterType::Nearest);

    let mut canvas = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
    for y in 0..56 {
        for x in 0..56 {
            canvas.put_pixel(x + 4, y + 4, *inner_scaled.get_pixel(x, y));
        }
    }
    for y in 0..64 {
        for x in 0..64 {
            let over = *outer_scaled.get_pixel(x, y);
            if over[3] == 0 {
                continue;
            }
            let dst = *canvas.get_pixel(x, y);
            canvas.put_pixel(x, y, alpha_over_rgba(dst, over));
        }
    }

    encode_rgba_as_png(&canvas)
}

fn alpha_over_rgba(dst: Rgba<u8>, src: Rgba<u8>) -> Rgba<u8> {
    let sa = f32::from(src[3]) / 255.0;
    let da = f32::from(dst[3]) / 255.0;
    let out_a = (sa + da * (1.0 - sa)).clamp(0.0, 1.0);
    if out_a <= 1e-4 {
        return Rgba([0, 0, 0, 0]);
    }
    let dst_w = da * (1.0 - sa);
    let blend = |s: u8, d: u8| -> u8 {
        ((f32::from(s) * sa + f32::from(d) * dst_w) / out_a)
            .clamp(0.0, 255.0)
            .round() as u8
    };
    Rgba([
        blend(src[0], dst[0]),
        blend(src[1], dst[1]),
        blend(src[2], dst[2]),
        (out_a * 255.0).round() as u8,
    ])
}

fn encode_rgba_as_png(img: &RgbaImage) -> Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img.clone())
        .write_to(&mut buf, ImageFormat::Png)
        .map_err(|e| CoreError::Auth(format!("头像 PNG 编码失败: {e}")))?;
    Ok(buf.into_inner())
}

/// 解析 Mojang 官方 `sessionserver.mojang.com` 返回的 Base64 `textures` 属性并提取皮肤直链 URL。
fn parse_session_textures_skin_url(base64_value: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct TexturesPayload {
        textures: Option<TexturesMap>,
    }
    #[derive(Deserialize)]
    struct TexturesMap {
        #[serde(rename = "SKIN")]
        skin: Option<TextureUrlEntry>,
    }
    #[derive(Deserialize)]
    struct TextureUrlEntry {
        url: String,
    }

    let decoded = decode_base64_standard(base64_value)?;
    let parsed: TexturesPayload = serde_json::from_slice(&decoded).ok()?;
    let url = parsed.textures?.skin?.url.trim().to_string();
    (!url.is_empty()).then_some(url)
}

/// 零外部依赖的标准 RFC 4648 Base64 解码器（供解码 Mojang 官方 Session `textures` JSON）。
fn decode_base64_standard(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val: u32 = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

/// 从 Mojang 官方公开 Session 接口（`sessionserver.mojang.com`）查询玩家的官方皮肤直链 URL（不依赖第三方 API）。
async fn fetch_official_skin_url_from_session_server(
    client: &reqwest::Client,
    clean_uuid: &str,
) -> Result<String> {
    #[derive(Deserialize)]
    struct SessionProfileResp {
        #[serde(default)]
        properties: Vec<SessionProperty>,
    }
    #[derive(Deserialize)]
    struct SessionProperty {
        name: String,
        value: String,
    }

    let url = format!("https://sessionserver.mojang.com/session/minecraft/profile/{clean_uuid}");
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(12))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(CoreError::Auth(format!(
            "查询 Mojang 官方皮肤档案失败 (HTTP {})",
            resp.status()
        )));
    }
    let parsed: SessionProfileResp = resp.json().await?;
    let tex_prop = parsed
        .properties
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case("textures"))
        .ok_or_else(|| CoreError::Auth("Mojang 官方档案未返回皮肤材质属性".to_string()))?;

    parse_session_textures_skin_url(&tex_prop.value)
        .ok_or_else(|| CoreError::Auth("该正版账号尚未设置自定义官方皮肤".to_string()))
}

/// 直接基于已有皮肤 PNG 字节在本地绘制头像（支持自动双层帽层）并原子写入 `<avatars_dir>/<uuid>_<hash8>.png`。
pub async fn save_avatar_from_skin_bytes(
    uuid: &str,
    skin_bytes: &[u8],
    avatars_dir: &Path,
) -> Result<PathBuf> {
    let avatar_png = render_avatar_from_skin_png(skin_bytes)?;
    save_avatar_png_bytes(uuid, &avatar_png, avatars_dir).await
}

async fn save_avatar_png_bytes(
    uuid: &str,
    png_bytes: &[u8],
    avatars_dir: &Path,
) -> Result<PathBuf> {
    tokio::fs::create_dir_all(avatars_dir).await?;
    let clean_uuid = uuid.trim().replace('-', "").to_ascii_lowercase();

    // 使用内容 SHA1 前 8 位命名并原子写入，换肤或修复损坏头像后立即刷新 GPUI 纹理缓存
    let mut hasher = Sha1::new();
    hasher.update(png_bytes);
    let digest = hasher.finalize();
    let hash8: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    let filename = format!("{clean_uuid}_{hash8}.png");
    let dest = avatars_dir.join(&filename);

    if !is_valid_png_file(&dest) {
        let tmp = avatars_dir.join(format!("{clean_uuid}_{hash8}.png.tmp"));
        tokio::fs::write(&tmp, png_bytes).await?;
        if let Err(err) = tokio::fs::rename(&tmp, &dest).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            if !is_valid_png_file(&dest) {
                return Err(CoreError::Io(err));
            }
        }
    }

    // 清理同一 UUID 的旧头像缓存文件（兼容历史 `<uuid>.png` 与旧哈希文件）
    if let Ok(mut rd) = tokio::fs::read_dir(avatars_dir).await {
        let legacy_name = format!("{clean_uuid}.png");
        let prefix = format!("{clean_uuid}_");
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str != filename
                && (name_str == legacy_name
                    || (name_str.starts_with(&prefix) && name_str.ends_with(".png")))
            {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }

    info!(uuid = %clean_uuid, path = %dest.display(), "正版玩家头像已通过官方皮肤本地绘制就绪");
    Ok(dest)
}

/// 从 Mojang 官方直取玩家皮肤文件并在本地绘制单/双层头像缓存至 `<avatars_dir>/<uuid>_<hash8>.png`（零第三方头像 API）。
///
/// 流程：
/// 1. 优先使用已知的 Mojang 官方皮肤直链 `skin_url`；若未提供则查询 Mojang 官方 `sessionserver.mojang.com` 提取官方皮肤 URL；
/// 2. 下载 Mojang 官方原始皮肤 PNG（自动优先 HTTPS 并保留 HTTP 回退）；
/// 3. 本地调用 [`render_avatar_from_skin_png`] 自动识别并绘制单层或立体双层头像，内容哈希命名原子落盘。
pub async fn fetch_player_avatar_png(
    client: &reqwest::Client,
    uuid: &str,
    skin_url: Option<&str>,
    avatars_dir: &Path,
) -> Result<PathBuf> {
    let clean_uuid = uuid.trim().replace('-', "").to_ascii_lowercase();

    let resolved_skin_url = match skin_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => url.to_string(),
        None => fetch_official_skin_url_from_session_server(client, &clean_uuid).await?,
    };

    let skin_bytes = download_mojang_texture_bytes(client, &resolved_skin_url)
        .await
        .ok_or_else(|| {
            warn!(uuid = %clean_uuid, skin_url = %resolved_skin_url, "下载 Mojang 官方皮肤文件失败");
            CoreError::Auth("下载 Mojang 官方皮肤文件失败".to_string())
        })?;

    debug!(uuid = %clean_uuid, skin_url = %resolved_skin_url, "已获取 Mojang 官方皮肤，正在本地绘制头像");
    save_avatar_from_skin_bytes(&clean_uuid, &skin_bytes, avatars_dir).await
}

/// 将 32 位无连字符 Mojang UUID 格式化为标准带连字符形式。
pub fn format_dashed_uuid(raw: &str) -> Result<String> {
    let clean = raw.trim().replace('-', "");
    if clean.len() != 32 || !clean.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(CoreError::Auth(format!("无效的 Minecraft UUID: {raw}")));
    }
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &clean[0..8],
        &clean[8..12],
        &clean[12..16],
        &clean[16..20],
        &clean[20..32]
    )
    .to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashed_uuid_formatting_works() {
        assert_eq!(
            format_dashed_uuid("069a79f444e94726a5befca90e38aaf5").unwrap(),
            "069a79f4-44e9-4726-a5be-fca90e38aaf5"
        );
        assert!(format_dashed_uuid("not-a-valid-uuid").is_err());
    }

    #[test]
    fn xsts_error_codes_return_friendly_zh_messages() {
        assert!(explain_xsts_error(2148916233, None).contains("Xbox 档案"));
        assert!(explain_xsts_error(2148916238, None).contains("未成年人"));
    }

    #[test]
    fn render_avatar_from_skin_png_crops_head_and_composites_hat_layer() {
        // 1. 单层皮肤（无帽层）：脸部应铺满整个 64x64 画布
        let mut single_skin = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
        for y in 8..16 {
            for x in 8..16 {
                single_skin.put_pixel(x, y, Rgba([20, 80, 200, 255]));
            }
        }
        let single_png = encode_rgba_as_png(&single_skin).expect("单层皮肤编码成功");
        let single_avatar =
            render_avatar_from_skin_png(&single_png).expect("应成功绘制单层 64x64 头像");
        let single_img = image::load_from_memory(&single_avatar).unwrap().to_rgba8();
        assert_eq!(single_img.dimensions(), (64, 64));
        assert_eq!(*single_img.get_pixel(0, 0), Rgba([20, 80, 200, 255]));
        assert_eq!(*single_img.get_pixel(63, 63), Rgba([20, 80, 200, 255]));

        // 2. 双层皮肤（带帽层）：内层脸部居中 56x56 (4..60)，外层帽层外扩铺满 64x64 (0..64)
        let mut layered_skin = single_skin;
        layered_skin.put_pixel(40, 8, Rgba([240, 40, 40, 255]));
        let layered_png = encode_rgba_as_png(&layered_skin).expect("双层皮肤编码成功");
        let layered_avatar =
            render_avatar_from_skin_png(&layered_png).expect("应成功绘制双层 64x64 头像");
        let layered_img = image::load_from_memory(&layered_avatar).unwrap().to_rgba8();
        assert_eq!(layered_img.dimensions(), (64, 64));
        // 左上角 (0,0) 外扩区应显示红色帽层像素
        assert_eq!(*layered_img.get_pixel(0, 0), Rgba([240, 40, 40, 255]));
        // 中央脸部区域 (32,32) 应为蓝色内层
        assert_eq!(*layered_img.get_pixel(32, 32), Rgba([20, 80, 200, 255]));
        // 右下角 (63,63) 无帽层外扩区应保持透明背景，呈现立体层级
        assert_eq!(layered_img.get_pixel(63, 63)[3], 0);
        // 内层右下角 (59,59) 仍为不透明蓝色脸部
        assert_eq!(*layered_img.get_pixel(59, 59), Rgba([20, 80, 200, 255]));
    }

    #[test]
    fn parse_session_textures_skin_url_decodes_official_payload() {
        let json =
            r#"{"textures":{"SKIN":{"url":"http://textures.minecraft.net/texture/abc123"}}}"#;
        let b64 = crate::auth::yggdrasil::encode_base64(json.as_bytes());
        assert_eq!(
            parse_session_textures_skin_url(&b64).as_deref(),
            Some("http://textures.minecraft.net/texture/abc123")
        );
    }

    #[test]
    fn skin_multipart_body_and_profile_json_parsing_work() {
        let body = build_skin_multipart_body("BND123", "slim", "my_skin.png", b"\x89PNGdata");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(
            "--BND123\r\nContent-Disposition: form-data; name=\"variant\"\r\n\r\nslim\r\n"
        ));
        assert!(text.contains(
            "name=\"file\"; filename=\"my_skin.png\"\r\nContent-Type: image/png\r\n\r\n"
        ));
        assert!(text.ends_with("--BND123--\r\n"));

        let raw = r#"{
            "id": "0123456789abcdef0123456789abcdef",
            "name": "Alex",
            "skins": [{"id":"s1","state":"ACTIVE","url":"https://textures.minecraft.net/texture/abc","variant":"SLIM"}],
            "capes": [{"id":"c1","state":"ACTIVE","url":"https://textures.minecraft.net/texture/cape","alias":"Migrator"}]
        }"#;
        let parsed: McProfileResponse = serde_json::from_str(raw).unwrap();
        let profile: MinecraftProfile = parsed.into();
        assert_eq!(profile.id, "01234567-89ab-cdef-0123-456789abcdef");
        assert_eq!(profile.active_skin().unwrap().variant, "SLIM");
        assert_eq!(profile.active_cape().unwrap().alias, "Migrator");
    }
}
