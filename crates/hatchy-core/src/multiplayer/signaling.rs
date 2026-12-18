//! Cloudflare Workers 联机信令客户端（零自建服务器控制面）。

use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::download::build_http_client;
use crate::multiplayer::mc_guard::ExtraPortProtocol;
use crate::{CoreError, Result};

/// 默认 Cloudflare Workers 信令服务地址（可通过配置覆盖）。
pub const DEFAULT_SIGNALING_URL: &str = "https://mp.hatchy.top";

/// Worker 下发的 EasyTier 社区公共节点条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicNodeEntry {
    pub url: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub label: String,
}

/// 信令层同步的附加模组端口映射（房主守卫端口 ↔ 本地模组服务端口）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraPortMapping {
    pub protocol: ExtraPortProtocol,
    pub service_port: u16,
    pub guard_port: u16,
}

#[derive(Debug, Serialize)]
pub struct CreateRoomRequest {
    pub room_name: String,
    pub mc_version: String,
    pub host_guard_port: u16,
    pub extra_ports: Vec<ExtraPortMapping>,
    pub max_players: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateRoomResponse {
    pub room_code: String,
    pub room_name: String,
    pub mc_version: String,
    pub host_ip: String,
    pub host_guard_port: u16,
    #[serde(default)]
    pub extra_ports: Vec<ExtraPortMapping>,
    pub max_players: u8,
    pub has_password: bool,
    pub network_name: String,
    pub network_secret: String,
    pub tunnel_hmac_key: String,
    pub host_token: String,
    pub heartbeat_interval_secs: u64,
    #[serde(default)]
    pub public_nodes: Vec<PublicNodeEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JoinRoomResponse {
    pub room_code: String,
    pub room_name: String,
    pub mc_version: String,
    pub host_ip: String,
    pub host_guard_port: u16,
    #[serde(default)]
    pub extra_ports: Vec<ExtraPortMapping>,
    pub guest_ip: String,
    pub max_players: u8,
    pub network_name: String,
    pub network_secret: String,
    pub tunnel_hmac_key: String,
    #[serde(default)]
    pub public_nodes: Vec<PublicNodeEntry>,
}

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    error: Option<String>,
    code: Option<String>,
}

/// 访客向信令服务查询房间存活状态的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomStatusCheck {
    /// 信令确认房间仍在存活
    Alive,
    /// 信令明确返回 `ROOM_NOT_FOUND`（房主已关闭或心跳超时过期）
    Closed,
    /// 网络异常、超时或旧版信令未提供 `/status` 路由（无法判定，交由直连心跳决定）
    Unknown,
}

/// 联机信令 HTTP 客户端封装。
#[derive(Clone)]
pub struct SignalingClient {
    base_url: String,
    http: Client,
}

impl SignalingClient {
    pub fn new(base_url: Option<&str>) -> Result<Self> {
        let resolved = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SIGNALING_URL)
            .trim_end_matches('/')
            .to_string();
        let http = build_http_client()?;
        Ok(Self {
            base_url: resolved,
            http,
        })
    }

    pub async fn create_room(&self, req: &CreateRoomRequest) -> Result<CreateRoomResponse> {
        let url = format!("{}/api/mp/rooms", self.base_url);
        let resp = self
            .http
            .post(&url)
            .header(
                "X-Hatchy-Client",
                concat!("hatchy/", env!("CARGO_PKG_VERSION")),
            )
            .json(req)
            .send()
            .await
            .map_err(|e| CoreError::Multiplayer(format!("连接联机信令服务失败: {e}")))?;

        parse_json_response(resp).await
    }

    pub async fn join_room(
        &self,
        room_code: &str,
        password: Option<&str>,
    ) -> Result<JoinRoomResponse> {
        let clean = normalize_room_code(room_code);
        if clean.len() != 6 {
            return Err(CoreError::Multiplayer(
                "房间码格式不正确（应为 6 位字母数字）".into(),
            ));
        }
        let url = format!("{}/api/mp/rooms/{clean}/join", self.base_url);
        let body = serde_json::json!({
            "password": password.unwrap_or(""),
        });
        let resp = self
            .http
            .post(&url)
            .header(
                "X-Hatchy-Client",
                concat!("hatchy/", env!("CARGO_PKG_VERSION")),
            )
            .json(&body)
            .send()
            .await
            .map_err(|e| CoreError::Multiplayer(format!("连接联机信令服务失败: {e}")))?;

        parse_json_response(resp).await
    }

    pub async fn heartbeat(
        &self,
        room_code: &str,
        host_token: &str,
        online_players: usize,
    ) -> Result<()> {
        let clean = normalize_room_code(room_code);
        let url = format!("{}/api/mp/rooms/{clean}/heartbeat", self.base_url);
        let body = serde_json::json!({
            "host_token": host_token,
            "online_players": online_players,
        });
        let resp = self
            .http
            .post(&url)
            .header(
                "X-Hatchy-Client",
                concat!("hatchy/", env!("CARGO_PKG_VERSION")),
            )
            .json(&body)
            .send()
            .await
            .map_err(|e| CoreError::Multiplayer(format!("房间心跳续期失败: {e}")))?;
        let _: serde_json::Value = parse_json_response(resp).await?;
        Ok(())
    }

    /// 访客端查询指定房间是否仍然存活（用于房主关房或失联时的控制面兜底确认）。
    pub async fn check_room_status(&self, room_code: &str) -> RoomStatusCheck {
        let clean = normalize_room_code(room_code);
        if clean.len() != 6 {
            return RoomStatusCheck::Unknown;
        }
        let url = format!("{}/api/mp/rooms/{clean}/status", self.base_url);
        let resp = match self
            .http
            .get(&url)
            .timeout(Duration::from_secs(4))
            .header(
                "X-Hatchy-Client",
                concat!("hatchy/", env!("CARGO_PKG_VERSION")),
            )
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return RoomStatusCheck::Unknown,
        };
        let status = resp.status();
        if status.is_success() {
            return RoomStatusCheck::Alive;
        }
        if status == reqwest::StatusCode::NOT_FOUND
            && let Ok(text) = resp.text().await
            && let Ok(body) = serde_json::from_str::<ApiErrorBody>(&text)
            && body.code.as_deref() == Some("ROOM_NOT_FOUND")
        {
            return RoomStatusCheck::Closed;
        }
        RoomStatusCheck::Unknown
    }

    pub async fn close_room(&self, room_code: &str, host_token: &str) -> Result<()> {
        let clean = normalize_room_code(room_code);
        let url = format!("{}/api/mp/rooms/{clean}", self.base_url);
        let body = serde_json::json!({
            "host_token": host_token,
        });
        let _ = self
            .http
            .delete(&url)
            .header(
                "X-Hatchy-Client",
                concat!("hatchy/", env!("CARGO_PKG_VERSION")),
            )
            .header("X-Host-Token", host_token)
            .json(&body)
            .send()
            .await;
        Ok(())
    }
}

/// 规整房间码（去除连字符与空白并转大写）。
pub fn normalize_room_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// 将 6 位房间码格式化为易读形式 `XXX-XXX`。
pub fn format_room_code_display(code: &str) -> String {
    let clean = normalize_room_code(code);
    if clean.len() == 6 {
        format!("{}-{}", &clean[..3], &clean[3..])
    } else {
        clean
    }
}

async fn parse_json_response<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| CoreError::Multiplayer(format!("读取信令响应失败: {e}")))?;
    if !status.is_success() {
        let msg = serde_json::from_str::<ApiErrorBody>(&text)
            .ok()
            .and_then(|b| b.error)
            .unwrap_or_else(|| format!("信令服务返回异常状态 {status}"));
        return Err(CoreError::Multiplayer(msg));
    }
    serde_json::from_str(&text)
        .map_err(|e| CoreError::Multiplayer(format!("解析信令响应 JSON 失败: {e}")))
}
