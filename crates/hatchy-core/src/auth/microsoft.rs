//! 微软正版 OAuth 2.0 授权码 + PKCE 完整认证链路（自建 Cloudflare Worker 中转，零 WebView 依赖）。
//!
//! 凭据换取流程：
//! 1. `begin_microsoft_oauth`：绑定本地回环端口、生成随机 `state` 与 PKCE 密钥对，并构造 Worker 授权 URL
//! 2. `MicrosoftLocalAuthSession::wait_for_callback`：监听 `GET /callback`，严格校验 `state`，响应中文 HTML 后立即关闭监听
//! 3. `exchange_microsoft_code`：调用 Worker `POST /token` 换取 `Microsoft Access Token` + `Refresh Token`
//! 4. `refresh_microsoft_token`：调用 Worker `POST /refresh` 静默续期，并在返回新 `refresh_token` 时更新本地凭据
//! 5. `complete_minecraft_auth`：由客户端本机直连完成 `XBL → XSTS → Minecraft Access Token → 所有权校验 & Profile`
//! 6. `fetch_player_avatar_png`：本机直连 Mojang 官方下载并缓存正版玩家头部头像 PNG

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use image::imageops::FilterType;
use image::{ImageFormat, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::auth::{Account, AccountType};
use crate::error::{CoreError, Result};

/// 自建 Cloudflare Worker 无状态 OAuth 中转服务基址。
pub const AUTH_WORKER_BASE_URL: &str = "https://auth.hatchy.top";
/// 本地 OAuth 回调监听默认超时时间（5 分钟）。
pub const AUTH_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

const XBL_AUTH_URL: &str = "https://user.auth.xboxlive.com/user/authenticate";
const XSTS_AUTH_URL: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";
const MC_LOGIN_XBOX_URL: &str = "https://api.minecraftservices.com/authentication/login_with_xbox";
const MC_ENTITLEMENTS_URL: &str = "https://api.minecraftservices.com/entitlements/mcstore";
const MC_PROFILE_URL: &str = "https://api.minecraftservices.com/minecraft/profile";
const MC_SKINS_URL: &str = "https://api.minecraftservices.com/minecraft/profile/skins";
const MC_ACTIVE_SKIN_URL: &str = "https://api.minecraftservices.com/minecraft/profile/skins/active";
const MC_ACTIVE_CAPE_URL: &str = "https://api.minecraftservices.com/minecraft/profile/capes/active";

/// 发起微软浏览器授权后交由 UI 展示与唤起浏览器的只读信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicrosoftOAuthStartInfo {
    /// 需在系统默认浏览器中打开的 Worker 授权入口 URL
    pub authorize_url: String,
    /// 本机回环回调监听端口（1024–65535）
    pub callback_port: u16,
}

/// 已启动本地回调监听的微软 OAuth 临时会话。
#[derive(Debug)]
pub struct MicrosoftLocalAuthSession {
    listener: TcpListener,
    callback_port: u16,
    state: String,
    code_verifier: String,
    authorize_url: String,
}

impl MicrosoftLocalAuthSession {
    /// 获取供 UI 唤起浏览器与“重新打开浏览器”按钮使用的启动信息。
    pub fn start_info(&self) -> MicrosoftOAuthStartInfo {
        MicrosoftOAuthStartInfo {
            authorize_url: self.authorize_url.clone(),
            callback_port: self.callback_port,
        }
    }

    /// 等待浏览器完成微软授权并跳回 `http://127.0.0.1:<port>/callback`。
    ///
    /// - 严格使用常量时间比对校验 `state`，不匹配立即拒绝；
    /// - 无论成功或失败均向浏览器返回简洁中文 HTML 页面并立即释放本地监听端口；
    /// - 内置超时保护（`timeout`）与外部取消通道（`cancel_rx`），避免端口泄漏或任务挂起。
    pub async fn wait_for_callback(
        self,
        timeout: Duration,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<(String, String)> {
        let Self {
            listener,
            callback_port,
            state: expected_state,
            code_verifier,
            ..
        } = self;

        if *cancel_rx.borrow() {
            return Err(CoreError::Cancelled);
        }

        let deadline = tokio::time::Instant::now() + timeout;
        info!(
            port = callback_port,
            timeout_secs = timeout.as_secs(),
            "本地微软 OAuth 回调监听已启动，等待浏览器授权回跳"
        );

        loop {
            let accept_res = tokio::select! {
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        info!(port = callback_port, "用户已取消微软登录，关闭本地回调监听");
                        return Err(CoreError::Cancelled);
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    warn!(port = callback_port, "等待微软浏览器授权回调超时，关闭本地回调监听");
                    return Err(CoreError::Auth(
                        "微软浏览器授权超时，请重新发起登录".to_string(),
                    ));
                }
                res = listener.accept() => res,
            };

            let (mut stream, peer_addr) = match accept_res {
                Ok(pair) => pair,
                Err(err) => {
                    warn!(port = callback_port, error = %err, "本地回调监听接收连接失败");
                    return Err(CoreError::Io(err));
                }
            };

            debug!(port = callback_port, peer = %peer_addr, "收到本地回调端口 HTTP 连接");

            let Some(request_line) = read_http_request_line(&mut stream).await else {
                // 忽略浏览器空预连接或读取超时连接，继续等待真正的回调请求
                continue;
            };

            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("");
            let (path, query) = match target.split_once('?') {
                Some((p, q)) => (p, q),
                None => (target, ""),
            };

            // 忽略浏览器自动发起的 /favicon.ico 等非回调路径请求
            if !method.eq_ignore_ascii_case("GET") || path != "/callback" {
                let _ = write_http_response(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    "Not Found",
                )
                .await;
                continue;
            }

            let params = parse_query_params(query);
            let returned_state = params.get("state").map(String::as_str).unwrap_or("");

            // 严格校验 state，防止 CSRF / 会话混淆攻击
            if returned_state.is_empty()
                || !constant_time_eq(returned_state.as_bytes(), expected_state.as_bytes())
            {
                let html = build_callback_html(
                    false,
                    "授权校验失败",
                    "安全校验（state）未通过，本次登录已被拒绝。您可以关闭此标签页并返回启动器重试。",
                );
                let _ = write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/html; charset=utf-8",
                    &html,
                )
                .await;
                warn!(
                    port = callback_port,
                    "微软授权回调 state 不匹配，已拒绝本次登录"
                );
                return Err(CoreError::Auth(
                    "微软授权回调 state 校验失败，已拒绝本次登录".to_string(),
                ));
            }

            // 回调携带 OAuth error 时，返回友好中文页面并结束监听
            if let Some(error_code) = params
                .get("error")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                let error_desc = params
                    .get("error_description")
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());

                let (page_title, page_desc, core_err) =
                    if error_code == "access_denied" || error_code == "authorization_declined" {
                        (
                            "已取消授权",
                            "您已取消微软账号授权，可关闭此标签页并返回启动器。".to_string(),
                            "用户已取消微软账号授权".to_string(),
                        )
                    } else {
                        let detail = error_desc
                            .map(|d| format!("（{error_code}: {d}）"))
                            .unwrap_or_else(|| format!("（{error_code}）"));
                        (
                            "授权未完成",
                            format!(
                                "微软授权未能完成，可关闭此标签页并返回启动器重试。错误详情：{}",
                                escape_html(error_desc.unwrap_or(error_code))
                            ),
                            format!("微软授权失败{detail}"),
                        )
                    };

                let html = build_callback_html(false, page_title, &page_desc);
                let _ =
                    write_http_response(&mut stream, "200 OK", "text/html; charset=utf-8", &html)
                        .await;
                warn!(
                    port = callback_port,
                    error = error_code,
                    "微软授权回调返回错误"
                );
                return Err(CoreError::Auth(core_err));
            }

            let Some(code) = params
                .get("code")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
            else {
                let html = build_callback_html(
                    false,
                    "授权参数缺失",
                    "未收到有效的授权码，请关闭此标签页并返回启动器重试。",
                );
                let _ = write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/html; charset=utf-8",
                    &html,
                )
                .await;
                return Err(CoreError::Auth(
                    "微软授权回调缺少有效的 code 参数".to_string(),
                ));
            };

            let html = build_callback_html(
                true,
                "授权已完成",
                "授权已完成，可关闭此标签页并返回启动器。",
            );
            let _ =
                write_http_response(&mut stream, "200 OK", "text/html; charset=utf-8", &html).await;

            info!(
                port = callback_port,
                "已成功接收微软 OAuth 回调并关闭本地监听"
            );
            return Ok((code, code_verifier));
        }
    }
}

/// 微软 OAuth Token 响应（对接 Worker `/token` 与 `/refresh`）。
#[derive(Debug, Clone, Deserialize)]
pub struct MicrosoftOAuthToken {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: u64,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

/// 完整微软正版认证会话（包含游戏启动账号、Refresh Token、完整档案与皮肤信息）。
#[derive(Debug, Clone)]
pub struct MicrosoftAuthSession {
    /// 可直接用于启动正版 Minecraft 的账号凭据
    pub account: Account,
    /// 新的 Refresh Token（响应返回新令牌时覆盖存入系统钥匙串，绝不明文落盘）
    pub refresh_token: Option<String>,
    /// Minecraft Access Token 有效期（秒）
    pub mc_expires_in: u64,
    /// 玩家当前激活皮肤 URL（如存在）
    pub skin_url: Option<String>,
    /// 本次认证同步拿到的完整 Mojang 档案（含 skins 与 capes，供衣柜页直接复用，避免重复请求）
    pub profile: MinecraftProfile,
}

const TRANSIENT_RETRY_DELAYS_MS: [u64; 2] = [400, 1200];

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::TOO_MANY_REQUESTS
            | reqwest::StatusCode::INTERNAL_SERVER_ERROR
            | reqwest::StatusCode::BAD_GATEWAY
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::GATEWAY_TIMEOUT
    )
}

fn parse_retry_after_cap(resp: &reqwest::Response) -> Option<Duration> {
    let raw = resp.headers().get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs = raw.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.clamp(1, 4)))
}

/// 面向瞬态网络错误、超时与 HTTP 429/5xx 的轻量指数退避重试执行器。
///
/// 对 `400/401/403/404` 等明确客户端或鉴权错误立即返回，绝不空转重试。
async fn send_with_transient_retry<F>(
    label: &str,
    max_retries: usize,
    mut build_req: F,
) -> std::result::Result<reqwest::Response, reqwest::Error>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let mut attempt = 0usize;
    loop {
        match build_req().send().await {
            Ok(resp) => {
                let status = resp.status();
                if is_retryable_status(status) && attempt < max_retries {
                    let delay = parse_retry_after_cap(&resp).unwrap_or_else(|| {
                        let ms = TRANSIENT_RETRY_DELAYS_MS
                            .get(attempt)
                            .copied()
                            .unwrap_or(1200);
                        Duration::from_millis(ms)
                    });
                    warn!(
                        action = label,
                        status = %status,
                        attempt = attempt + 1,
                        delay_ms = delay.as_millis() as u64,
                        "接口返回临时状态码，退避后自动重试"
                    );
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Ok(resp);
            }
            Err(err) => {
                if attempt < max_retries {
                    let ms = TRANSIENT_RETRY_DELAYS_MS
                        .get(attempt)
                        .copied()
                        .unwrap_or(1200);
                    let delay = Duration::from_millis(ms);
                    warn!(
                        action = label,
                        error = %err,
                        attempt = attempt + 1,
                        delay_ms = ms,
                        "网络请求瞬态失败，退避后自动重试"
                    );
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

/// 判断错误文本是否属于 HTTP 401 未授权/令牌提前失效（供上层触发单次自动静默续期恢复）。
pub fn is_http_unauthorized_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("http 401") || lower.contains("401 unauthorized")
}

/// 根据纹理 URL 生成稳定的 16 位十六进制缓存键（规范化 `http://` 与 `https://` 差异，避免同一贴图重复缓存）。
pub fn texture_url_cache_key(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    let canonical = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let digest = Sha1::digest(canonical.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// 原子写入磁盘文件（写入带随机后缀的 `.tmp` 临时文件后再 `rename`，避免中断留下半截损坏缓存）。
pub async fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut rand_buf = [0u8; 4];
    let _ = getrandom::fill(&mut rand_buf);
    let suffix: String = rand_buf.iter().map(|b| format!("{b:02x}")).collect();
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cache");
    let tmp = path.with_file_name(format!("{file_name}.{suffix}.tmp"));
    tokio::fs::write(&tmp, bytes).await?;
    if let Err(err) = tokio::fs::rename(&tmp, path).await {
        // Windows 下目标文件偶发瞬时占用时先尝试删除旧目标再 rename
        let _ = tokio::fs::remove_file(path).await;
        if let Err(err2) = tokio::fs::rename(&tmp, path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(CoreError::Io(if err2.kind() == std::io::ErrorKind::NotFound {
                err
            } else {
                err2
            }));
        }
    }
    Ok(())
}

/// 1. 绑定本地回环监听并生成 PKCE + state 参数，准备微软正版浏览器登录会话。
pub async fn begin_microsoft_oauth() -> Result<MicrosoftLocalAuthSession> {
    begin_microsoft_oauth_with_base_url(AUTH_WORKER_BASE_URL).await
}

async fn begin_microsoft_oauth_with_base_url(base_url: &str) -> Result<MicrosoftLocalAuthSession> {
    let (listener, callback_port) = bind_loopback_ephemeral().await?;
    let state = generate_oauth_state()?;
    let (code_verifier, code_challenge) = generate_pkce_pair()?;
    let base = base_url.trim_end_matches('/');
    let authorize_url = format!(
        "{base}/start?port={callback_port}&state={state}&code_challenge={code_challenge}&code_challenge_method=S256"
    );

    info!(
        callback_port,
        worker_base = base,
        "已创建本地回环 OAuth 回调监听与 PKCE 参数"
    );

    Ok(MicrosoftLocalAuthSession {
        listener,
        callback_port,
        state,
        code_verifier,
        authorize_url,
    })
}

#[derive(Debug, Deserialize)]
struct WorkerErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

fn format_worker_error(action: &str, status: reqwest::StatusCode, body: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<WorkerErrorBody>(body) {
        if let Some(err) = parsed
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let desc = parsed
                .error_description
                .as_deref()
                .or(parsed.message.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return match desc {
                Some(d) => format!("{action} (HTTP {status}, {err}): {d}"),
                None => format!("{action} (HTTP {status}, {err})"),
            };
        }
        if let Some(msg) = parsed
            .message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!("{action} (HTTP {status}): {msg}");
        }
    }
    format!("{action} (HTTP {status}): {body}")
}

/// 2. 使用回调获得的授权码 `code` 与本地 PKCE `code_verifier`，通过 Worker `POST /token` 换取微软令牌。
pub async fn exchange_microsoft_code(
    client: &reqwest::Client,
    code: &str,
    code_verifier: &str,
) -> Result<MicrosoftOAuthToken> {
    exchange_microsoft_code_with_base_url(client, AUTH_WORKER_BASE_URL, code, code_verifier).await
}

async fn exchange_microsoft_code_with_base_url(
    client: &reqwest::Client,
    base_url: &str,
    code: &str,
    code_verifier: &str,
) -> Result<MicrosoftOAuthToken> {
    let url = format!("{}/token", base_url.trim_end_matches('/'));
    let payload = serde_json::json!({
        "code": code,
        "code_verifier": code_verifier,
    });

    let resp = send_with_transient_retry("微软授权码换取令牌", 1, || {
        client
            .post(&url)
            .json(&payload)
            .timeout(Duration::from_secs(18))
    })
    .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format_worker_error(
            "通过认证服务换取微软令牌失败",
            status,
            &body,
        )));
    }

    let mut token: MicrosoftOAuthToken = resp.json().await?;
    token.refresh_token = token
        .refresh_token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if token.access_token.trim().is_empty() {
        return Err(CoreError::Auth(
            "认证服务返回的 access_token 为空".to_string(),
        ));
    }
    if token.refresh_token.is_none() {
        return Err(CoreError::Auth(
            "认证服务返回的 refresh_token 为空".to_string(),
        ));
    }
    Ok(token)
}

/// 3. 使用钥匙串中保存的 Refresh Token，通过 Worker `POST /refresh` 静默刷新微软令牌。
pub async fn refresh_microsoft_token(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Result<MicrosoftOAuthToken> {
    refresh_microsoft_token_with_base_url(client, AUTH_WORKER_BASE_URL, refresh_token).await
}

async fn refresh_microsoft_token_with_base_url(
    client: &reqwest::Client,
    base_url: &str,
    refresh_token: &str,
) -> Result<MicrosoftOAuthToken> {
    let refresh_token = refresh_token.trim();
    if refresh_token.is_empty() {
        return Err(CoreError::Auth(
            "缺少有效的 Refresh Token，无法执行静默续期，请重新登录微软账号".to_string(),
        ));
    }

    let url = format!("{}/refresh", base_url.trim_end_matches('/'));
    let payload = serde_json::json!({
        "refresh_token": refresh_token,
    });

    let resp = send_with_transient_retry("微软刷新令牌", 2, || {
        client
            .post(&url)
            .json(&payload)
            .timeout(Duration::from_secs(18))
    })
    .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::Auth(format_worker_error(
            "微软令牌静默续期失败，请重新登录",
            status,
            &body,
        )));
    }

    let mut token: MicrosoftOAuthToken = resp.json().await?;
    token.refresh_token = token
        .refresh_token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if token.access_token.trim().is_empty() {
        return Err(CoreError::Auth(
            "微软令牌静默续期响应缺少 access_token，请重新登录".to_string(),
        ));
    }
    Ok(token)
}

async fn bind_loopback_ephemeral() -> Result<(TcpListener, u16)> {
    for _ in 0..8 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        if port >= 1024 {
            return Ok((listener, port));
        }
    }
    Err(CoreError::Auth(
        "无法分配有效的本地回调端口（1024–65535）".to_string(),
    ))
}

fn fill_csprng(buf: &mut [u8]) -> Result<()> {
    getrandom::fill(buf).map_err(|e| CoreError::Auth(format!("系统密码学随机数生成器不可用: {e}")))
}

/// 生成 32 字节密码学安全随机 `state`（43 字符 Base64URL，无填充）。
fn generate_oauth_state() -> Result<String> {
    let mut bytes = [0u8; 32];
    fill_csprng(&mut bytes)?;
    Ok(encode_base64_url_no_pad(&bytes))
}

/// 生成符合 RFC 7636 规范的 PKCE `(code_verifier, code_challenge)`（S256）。
fn generate_pkce_pair() -> Result<(String, String)> {
    // 48 字节 -> 64 字符 Base64URL（合法区间为 43–128 字符）
    let mut bytes = [0u8; 48];
    fill_csprng(&mut bytes)?;
    let verifier = encode_base64_url_no_pad(&bytes);
    let challenge = compute_pkce_s256_challenge(&verifier);
    Ok((verifier, challenge))
}

fn compute_pkce_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    encode_base64_url_no_pad(&digest)
}

/// 零外部依赖的 RFC 4648 §5 Base64URL 无填充编码器（仅输出 `A-Z a-z 0-9 - _`）。
fn encode_base64_url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));

    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        }
    }
    out
}

/// 常量时间字节切片比对，用于校验 OAuth `state`。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn read_http_request_line(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    let read_res = tokio::time::timeout(Duration::from_secs(5), async {
        while buf.len() < 8192 {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        Some(())
    })
    .await;

    if read_res.is_err() || buf.is_empty() {
        return None;
    }

    let text = String::from_utf8_lossy(&buf);
    let first_line = text.lines().next()?.trim();
    if first_line.is_empty() {
        None
    } else {
        Some(first_line.to_string())
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    status_line: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let body_bytes = body.as_bytes();
    let header = format!(
        "HTTP/1.1 {status_line}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body_bytes.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body_bytes).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let key = percent_decode(raw_k);
        let val = percent_decode(raw_v);
        map.insert(key, val);
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn build_callback_html(success: bool, title: &str, message: &str) -> String {
    let accent = if success { "#16a34a" } else { "#dc2626" };
    let badge = if success { "✓" } else { "!" };
    format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Hatchy · {title}</title>
  <style>
    body {{
      margin: 0;
      min-height: 100vh;
      display: flex;
      align-items: center;
      justify-content: center;
      background: #f6f7fb;
      color: #1f2937;
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif;
    }}
    .card {{
      width: min(420px, calc(100vw - 32px));
      background: #ffffff;
      border: 1px solid #e5e7eb;
      border-radius: 16px;
      padding: 28px 24px;
      text-align: center;
      box-shadow: 0 10px 30px rgba(15, 23, 42, 0.08);
    }}
    .icon {{
      width: 48px;
      height: 48px;
      margin: 0 auto 14px;
      border-radius: 999px;
      background: {accent};
      color: #ffffff;
      display: flex;
      align-items: center;
      justify-content: center;
      font-size: 24px;
      font-weight: 700;
    }}
    h1 {{
      margin: 0 0 8px;
      font-size: 19px;
      font-weight: 700;
    }}
    p {{
      margin: 0;
      font-size: 14px;
      line-height: 1.6;
      color: #4b5563;
      word-break: break-word;
    }}
  </style>
</head>
<body>
  <main class="card">
    <div class="icon">{badge}</div>
    <h1>{title}</h1>
    <p>{message}</p>
  </main>
</body>
</html>"#
    )
}

/// 4. 完整执行后半段凭据换取链路：`MS Token → XBL → XSTS → MC Token → 所有权验证 & Profile`。
pub async fn complete_minecraft_auth(
    client: &reqwest::Client,
    ms_token: MicrosoftOAuthToken,
) -> Result<MicrosoftAuthSession> {
    complete_minecraft_auth_inner(client, ms_token, true).await
}

/// 4b. 静默续期专用凭据换取链路：跳过冗余 `entitlements` 往返，直连换取 MC Token 与完整 Profile。
pub async fn complete_minecraft_auth_for_refresh(
    client: &reqwest::Client,
    ms_token: MicrosoftOAuthToken,
) -> Result<MicrosoftAuthSession> {
    complete_minecraft_auth_inner(client, ms_token, false).await
}

async fn complete_minecraft_auth_inner(
    client: &reqwest::Client,
    ms_token: MicrosoftOAuthToken,
    check_entitlements: bool,
) -> Result<MicrosoftAuthSession> {
    let xbl = authenticate_xbl(client, &ms_token.access_token).await?;
    let xsts = authorize_xsts(client, &xbl.token).await?;
    let mc_token = login_minecraft_with_xbox(client, &xsts.uhs, &xsts.token).await?;
    let raw_profile =
        verify_ownership_and_fetch_profile(client, &mc_token.access_token, check_entitlements)
            .await?;

    let formatted_uuid = format_dashed_uuid(&raw_profile.id)?;
    let profile = MinecraftProfile {
        id: formatted_uuid.clone(),
        name: raw_profile.name,
        skins: raw_profile.skins,
        capes: raw_profile.capes,
    };
    let skin_url = profile.active_skin().map(|s| s.url.clone());

    let account = Account {
        username: profile.name.clone(),
        uuid: formatted_uuid,
        access_token: mc_token.access_token,
        account_type: AccountType::Microsoft,
    };

    Ok(MicrosoftAuthSession {
        account,
        refresh_token: ms_token.refresh_token,
        mc_expires_in: mc_token.expires_in,
        skin_url,
        profile,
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

    let resp = send_with_transient_retry("Xbox Live 身份认证", 2, || {
        client
            .post(XBL_AUTH_URL)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(15))
            .json(&payload)
    })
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

    let resp = send_with_transient_retry("XSTS 授权", 2, || {
        client
            .post(XSTS_AUTH_URL)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(15))
            .json(&payload)
    })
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

    let resp = send_with_transient_retry("换取 Minecraft Access Token", 2, || {
        client
            .post(MC_LOGIN_XBOX_URL)
            .timeout(Duration::from_secs(15))
            .json(&payload)
    })
    .await?;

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

/// 拉取微软正版玩家最新的完整 Mojang 档案（含当前皮肤模型与全部已拥有披风，带瞬态重试）。
pub async fn fetch_minecraft_profile(
    client: &reqwest::Client,
    mc_access_token: &str,
) -> Result<MinecraftProfile> {
    fetch_minecraft_profile_with_url(client, MC_PROFILE_URL, mc_access_token).await
}

async fn fetch_minecraft_profile_with_url(
    client: &reqwest::Client,
    profile_url: &str,
    mc_access_token: &str,
) -> Result<MinecraftProfile> {
    let resp = send_with_transient_retry("拉取 Mojang 玩家档案", 2, || {
        client
            .get(profile_url)
            .bearer_auth(mc_access_token)
            .timeout(Duration::from_secs(15))
    })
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

/// 校验字节切片是否为合法 PNG（检查 8 字节头魔数与尾部 `IEND` 块，避免把错误页或半截响应当贴图缓存）。
pub fn is_valid_png_bytes(bytes: &[u8]) -> bool {
    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 33 || &bytes[..8] != PNG_MAGIC {
        return false;
    }
    let tail_start = bytes.len().saturating_sub(16);
    bytes[tail_start..].windows(4).any(|w| w == b"IEND")
}

/// 下载 Mojang 官方纹理（皮肤或披风 PNG 字节，优先 HTTPS + 轻量退避重试，失败回退原始 HTTP 并记录诊断日志）。
pub async fn download_mojang_texture_bytes(
    client: &reqwest::Client,
    raw_url: &str,
) -> Option<Vec<u8>> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut urls: Vec<(String, usize)> = Vec::new();
    if let Some(rest) = trimmed.strip_prefix("http://") {
        urls.push((format!("https://{rest}"), 1));
        urls.push((trimmed.to_string(), 1));
    } else {
        urls.push((trimmed.to_string(), 2));
    }

    let mut last_err = String::new();
    for (u, retries) in urls {
        match send_with_transient_retry("下载 Mojang 纹理", retries, || {
            client.get(&u).timeout(Duration::from_secs(8))
        })
        .await
        {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) => {
                    let vec = bytes.to_vec();
                    if is_valid_png_bytes(&vec) {
                        return Some(vec);
                    }
                    last_err = format!("响应体非有效 PNG（{} 字节）", vec.len());
                    warn!(url = %u, error = %last_err, "下载 Mojang 纹理校验失败");
                }
                Err(err) => {
                    last_err = err.to_string();
                    warn!(url = %u, error = %err, "读取 Mojang 纹理响应体失败");
                }
            },
            Ok(resp) => {
                last_err = format!("HTTP {}", resp.status());
                warn!(url = %u, status = %resp.status(), "下载 Mojang 纹理返回非成功状态");
            }
            Err(err) => {
                last_err = err.to_string();
                warn!(url = %u, error = %err, "下载 Mojang 纹理网络失败");
            }
        }
    }
    warn!(url = %trimmed, last_error = %last_err, "所有尝试均未能下载 Mojang 纹理");
    None
}

async fn verify_ownership_and_fetch_profile(
    client: &reqwest::Client,
    mc_access_token: &str,
    check_entitlements: bool,
) -> Result<McProfileResponse> {
    // 1. 首次登录时校验游戏所有权（兼容购买版与 Xbox Game Pass）；静默续期跳过以减少往返和故障点
    let mut has_entitlement = !check_entitlements;
    if check_entitlements {
        match client
            .get(MC_ENTITLEMENTS_URL)
            .bearer_auth(mc_access_token)
            .timeout(Duration::from_secs(12))
            .send()
            .await
        {
            Ok(ent_resp) if ent_resp.status().is_success() => {
                has_entitlement = ent_resp
                    .json::<EntitlementsResponse>()
                    .await
                    .map(|e| !e.items.is_empty())
                    .unwrap_or(false);
            }
            Ok(ent_resp) => {
                debug!(
                    status = %ent_resp.status(),
                    "entitlements 接口返回非成功状态，继续以后续 Profile 校验为准"
                );
            }
            Err(err) => {
                debug!(
                    error = %err,
                    "entitlements 接口请求异常，继续以后续 Profile 校验为准"
                );
            }
        }
    }

    // 2. 拉取玩家 Profile（含正式游戏名、UUID、皮肤与全部披风，带瞬态重试）
    let prof_resp = send_with_transient_retry("认证阶段拉取玩家档案", 2, || {
        client
            .get(MC_PROFILE_URL)
            .bearer_auth(mc_access_token)
            .timeout(Duration::from_secs(15))
    })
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

/// 校验本地文件是否为合法完整的 PNG（检查 8 字节文件头魔数与尾部 `IEND` 结束块，拦截损坏或截断的半成品缓存）。
pub fn is_valid_png_file(path: &Path) -> bool {
    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let len = meta.len();
    if !meta.is_file() || len < 33 {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 8];
    use std::io::{Read as _, Seek as _, SeekFrom};
    if file.read_exact(&mut header).is_err() || &header != PNG_MAGIC {
        return false;
    }
    let tail_len = len.min(16) as usize;
    if file.seek(SeekFrom::End(-(tail_len as i64))).is_err() {
        return false;
    }
    let mut tail = vec![0u8; tail_len];
    if file.read_exact(&mut tail).is_err() {
        return false;
    }
    tail.windows(4).any(|w| w == b"IEND")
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
    let resp = send_with_transient_retry("查询 Mojang Session 皮肤档案", 2, || {
        client.get(&url).timeout(Duration::from_secs(12))
    })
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

    #[test]
    fn pkce_s256_and_state_conform_to_rfc7636() {
        // RFC 7636 Appendix B 标准测试向量
        let rfc_verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let rfc_challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(compute_pkce_s256_challenge(rfc_verifier), rfc_challenge);

        let state = generate_oauth_state().expect("生成随机 state");
        assert_eq!(state.len(), 43);
        assert!(
            state
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );

        let (verifier, challenge) = generate_pkce_pair().expect("生成 PKCE 密钥对");
        assert!((43..=128).contains(&verifier.len()));
        assert_eq!(challenge.len(), 43);
        assert!(
            verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert!(
            challenge
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }

    #[test]
    fn query_parsing_and_percent_decoding_work() {
        let params = parse_query_params(
            "code=M.C510_BAY.2.U.abc-123&state=st_01&error_description=User+cancelled%20login%21",
        );
        assert_eq!(
            params.get("code").map(String::as_str),
            Some("M.C510_BAY.2.U.abc-123")
        );
        assert_eq!(params.get("state").map(String::as_str), Some("st_01"));
        assert_eq!(
            params.get("error_description").map(String::as_str),
            Some("User cancelled login!")
        );
    }

    #[tokio::test]
    async fn local_callback_accepts_valid_state_and_closes_listener() {
        let session = begin_microsoft_oauth().await.expect("启动本地监听");
        let info = session.start_info();
        assert!(info.callback_port >= 1024);
        assert!(
            info.authorize_url
                .starts_with(&format!("{AUTH_WORKER_BASE_URL}/start?port="))
        );
        assert!(info.authorize_url.contains("&code_challenge_method=S256"));

        let expected_state = session.state.clone();
        let expected_verifier = session.code_verifier.clone();
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let wait_handle = tokio::spawn(async move {
            session
                .wait_for_callback(Duration::from_secs(5), cancel_rx)
                .await
        });

        // 先模拟浏览器请求 /favicon.ico（应返回 404 且不中断等待）
        let mut fav_stream = TcpStream::connect(("127.0.0.1", info.callback_port))
            .await
            .expect("连接本地端口");
        fav_stream
            .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut fav_resp = String::new();
        fav_stream.read_to_string(&mut fav_resp).await.unwrap();
        assert!(fav_resp.starts_with("HTTP/1.1 404 Not Found"));

        // 再发起合法 /callback 请求
        let mut cb_stream = TcpStream::connect(("127.0.0.1", info.callback_port))
            .await
            .expect("连接本地回调端口");
        let req = format!(
            "GET /callback?code=test_auth_code_999&state={expected_state} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
        );
        cb_stream.write_all(req.as_bytes()).await.unwrap();
        let mut cb_resp = String::new();
        cb_stream.read_to_string(&mut cb_resp).await.unwrap();
        assert!(cb_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(cb_resp.contains("授权已完成，可关闭此标签页并返回启动器"));

        let (code, verifier) = wait_handle.await.unwrap().expect("应成功返回 code");
        assert_eq!(code, "test_auth_code_999");
        assert_eq!(verifier, expected_verifier);
    }

    #[tokio::test]
    async fn local_callback_rejects_mismatched_state() {
        let session = begin_microsoft_oauth().await.expect("启动本地监听");
        let port = session.start_info().callback_port;
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let wait_handle = tokio::spawn(async move {
            session
                .wait_for_callback(Duration::from_secs(5), cancel_rx)
                .await
        });

        let mut cb_stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接本地回调端口");
        cb_stream
            .write_all(
                b"GET /callback?code=evil_code&state=wrong_state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .await
            .unwrap();
        let mut cb_resp = String::new();
        cb_stream.read_to_string(&mut cb_resp).await.unwrap();
        assert!(cb_resp.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(cb_resp.contains("授权校验失败"));

        let err = wait_handle
            .await
            .unwrap()
            .expect_err("应拒绝不匹配的 state");
        assert!(err.to_string().contains("state 校验失败"));
    }

    #[tokio::test]
    async fn local_callback_supports_cancel() {
        let session = begin_microsoft_oauth().await.expect("启动本地监听");
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let wait_handle = tokio::spawn(async move {
            session
                .wait_for_callback(Duration::from_secs(30), cancel_rx)
                .await
        });

        let _ = cancel_tx.send(true);
        let err = wait_handle.await.unwrap().expect_err("取消后应立即退出");
        assert!(matches!(err, CoreError::Cancelled));
    }

    #[tokio::test]
    async fn worker_token_and_refresh_follow_json_contract() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");

        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 2048];
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&raw[..pos]);
                        let content_len = header
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if raw.len() >= pos + 4 + content_len {
                            break;
                        }
                    }
                }
                let req_text = String::from_utf8_lossy(&raw);
                let (head, body) = req_text.split_once("\r\n\r\n").unwrap();
                let head_lower = head.to_ascii_lowercase();
                assert!(head_lower.contains("content-type: application/json"));
                let json_body: serde_json::Value = serde_json::from_str(body).unwrap();

                if idx == 0 {
                    assert!(head.starts_with("POST /token HTTP/1.1"));
                    assert_eq!(json_body["code"], "code_123");
                    assert_eq!(json_body["code_verifier"], "verifier_456");
                    let resp_body = r#"{"access_token":"ms_at_1","refresh_token":"ms_rt_1","expires_in":3600,"token_type":"Bearer","scope":"XboxLive.signin offline_access"}"#;
                    write_http_response(&mut stream, "200 OK", "application/json", resp_body)
                        .await
                        .unwrap();
                } else {
                    assert!(head.starts_with("POST /refresh HTTP/1.1"));
                    assert_eq!(json_body["refresh_token"], "ms_rt_1");
                    let resp_body = r#"{"access_token":"ms_at_2","refresh_token":"ms_rt_2","expires_in":3600,"token_type":"Bearer","scope":"XboxLive.signin offline_access"}"#;
                    write_http_response(&mut stream, "200 OK", "application/json", resp_body)
                        .await
                        .unwrap();
                }
            }
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let token =
            exchange_microsoft_code_with_base_url(&client, &base_url, "code_123", "verifier_456")
                .await
                .expect("/token 换取成功");
        assert_eq!(token.access_token, "ms_at_1");
        assert_eq!(token.refresh_token.as_deref(), Some("ms_rt_1"));

        let refreshed = refresh_microsoft_token_with_base_url(&client, &base_url, "ms_rt_1")
            .await
            .expect("/refresh 刷新成功");
        assert_eq!(refreshed.access_token, "ms_at_2");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("ms_rt_2"));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_profile_retries_transient_503_and_does_not_retry_401() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}/minecraft/profile");

        let server = tokio::spawn(async move {
            // 前两次返回 503，第三次返回 200；第四次返回 401（不应重试）
            let responses = [
                ("503 Service Unavailable", r#"{"error":"temporary"}"#),
                ("429 Too Many Requests", r#"{"error":"rate_limit"}"#),
                (
                    "200 OK",
                    r#"{"id":"0123456789abcdef0123456789abcdef","name":"HatchyPlayer","skins":[],"capes":[]}"#,
                ),
                ("401 Unauthorized", r#"{"error":"unauthorized"}"#),
            ];
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                write_http_response(&mut stream, status, "application/json", body)
                    .await
                    .unwrap();
            }
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let profile = fetch_minecraft_profile_with_url(&client, &url, "token_ok")
            .await
            .expect("503/429 瞬态失败后应自动重试成功");
        assert_eq!(profile.name, "HatchyPlayer");

        let err = fetch_minecraft_profile_with_url(&client, &url, "token_expired")
            .await
            .expect_err("401 应直接报错且不重试");
        assert!(is_http_unauthorized_error(&err.to_string()));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn atomic_write_and_png_integrity_reject_truncated_files() {
        let dir = std::env::temp_dir().join(format!(
            "hatchy_png_integrity_test_{}",
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;

        let valid_img = RgbaImage::from_pixel(64, 64, Rgba([10, 20, 30, 255]));
        let valid_png = encode_rgba_as_png(&valid_img).unwrap();
        let good_path = dir.join("good.png");
        write_file_atomic(&good_path, &valid_png).await.unwrap();
        assert!(is_valid_png_bytes(&valid_png));
        assert!(is_valid_png_file(&good_path));

        // 截断末尾 IEND 块后应被严格拒绝，防止坏缓存永久复用
        let truncated = &valid_png[..valid_png.len().saturating_sub(16)];
        let bad_path = dir.join("truncated.png");
        write_file_atomic(&bad_path, truncated).await.unwrap();
        assert!(!is_valid_png_bytes(truncated));
        assert!(!is_valid_png_file(&bad_path));

        // URL 缓存键应归一化 http 与 https
        assert_eq!(
            texture_url_cache_key("http://textures.minecraft.net/texture/abc123"),
            texture_url_cache_key("https://textures.minecraft.net/texture/abc123")
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
