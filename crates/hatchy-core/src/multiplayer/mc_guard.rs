//! Hatchy 应用层专属魔数认证 + Rust L7 Minecraft 协议守卫与受控附加端口代理。
//!
//! 纵深防御设计（100% safe Rust，零 `unsafe`）：
//! 1. **L2 魔数认证（防普通 EasyTier 连入）**：
//!    - TCP 魔数帧（48 字节）：`b"HMP1" (4B) || guest_ipv4 (4B) || timestamp_secs_be (8B) || HMAC-SHA256 (32B)`
//!    - UDP 魔数帧（16 字节）：`b"HMV1" (4B) || guest_ipv4 (4B) || HMAC-SHA256[0..8] (8B)`
//!
//!    将访客虚拟 IP 纳入签名，使房主在 EasyTier `--no-tun` 回环转发下仍能精准识别、踢出和门禁每位访客。
//! 2. **L3 主端口 Minecraft 协议守卫**：
//!    - 开房前强制执行本地 `probe_minecraft_slp`（标准 MC Server List Ping），非 MC 端口直接拒绝开房；
//!    - 入站通过 `HMP1` 认证后紧接着必须收到合法 MC Java Handshake (`0x00`)，非 MC 流量立即断连并计数；
//!    - 尽力解析 Login Start (`0x00`) 展示玩家名（不做账号鉴权，认证完全交由游戏本体）。
//! 3. **受控附加端口守卫（最多 2 个，支持 TCP/UDP，如 Simple Voice Chat 24454/UDP）**：
//!    - 强制通过 `HMP1`/`HMV1` 魔数认证；
//!    - 强制通过 **活跃 MC 会话门禁（ActiveMcPeers）**：仅放行当前已认证并正在玩 MC 的访客 IP；
//!    - 内置单访客令牌桶带宽限速（UDP 256 KB/s，附加 TCP 512 KB/s），防止代理/下载滥用。

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, broadcast, watch};
use tracing::{debug, info, warn};

use crate::multiplayer::signaling::{RoomStatusCheck, SignalingClient};
use crate::{CoreError, Result};

/// TCP 魔数标识（Hatchy Multiplayer Protocol v1，游戏数据通道）。
pub const HMP_TCP_MAGIC: &[u8; 4] = b"HMP1";
/// TCP 魔数认证头总长度：`4 + 4 + 8 + 32 = 48` 字节。
pub const HMP_TCP_HEADER_LEN: usize = 48;

/// 控制信道魔数标识（Hatchy Multiplayer Control v1，房主关房广播 / 踢人通知 / 心跳保活）。
pub const HMC_CTRL_MAGIC: &[u8; 4] = b"HMC1";
/// 控制信道魔数认证头总长度：`4 + 4 + 8 + 32 = 48` 字节。
pub const HMC_CTRL_HEADER_LEN: usize = 48;

/// 控制信道单帧负载上限（字节），防止恶意超大帧导致内存膨胀。
const MAX_CTRL_PAYLOAD_LEN: usize = 512;
/// 访客 -> 房主：心跳探测。
const CTRL_OP_PING: u8 = 0x01;
/// 房主 -> 访客：心跳应答。
const CTRL_OP_PONG: u8 = 0x02;
/// 房主 -> 访客：房间已关闭通知（负载为 UTF-8 原因文案）。
const CTRL_OP_ROOM_CLOSED: u8 = 0x03;
/// 房主 -> 访客：被房主移出/封禁通知（负载为 UTF-8 原因文案）。
const CTRL_OP_KICKED: u8 = 0x04;
/// 访客 -> 房主：访客主动退出通知。
const CTRL_OP_GOODBYE: u8 = 0x05;

/// UDP 魔数标识（Hatchy Multiplayer Voice/Datagram v1）。
pub const HMV_UDP_MAGIC: &[u8; 4] = b"HMV1";
/// UDP 魔数认证头总长度：`4 + 4 + 8 = 16` 字节。
pub const HMV_UDP_HEADER_LEN: usize = 16;

/// 魔数握手时间戳最大允许偏移（±120 秒，防重放同时兼容设备时钟偏差）。
const MAX_CLOCK_SKEW_SECS: i64 = 120;
/// 允许配置的最大附加模组端口数。
pub const MAX_EXTRA_PORTS: usize = 2;
/// 附加 UDP 端口单访客默认限速（256 KB/s，足以支撑高质量语音模组且杜绝大流量滥用）。
const EXTRA_UDP_BYTES_PER_SEC: u64 = 256 * 1024;
/// 附加 TCP 端口单访客默认限速（512 KB/s）。
const EXTRA_TCP_BYTES_PER_SEC: u64 = 512 * 1024;

/// 附加端口传输协议类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtraPortProtocol {
    Tcp,
    Udp,
}

impl ExtraPortProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// 房主可选配置的附加模组端口规格（最多 2 个）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExtraPortSpec {
    pub protocol: ExtraPortProtocol,
    /// 本地模组监听/连接端口（如 Simple Voice Chat 默认 `24454`）
    pub service_port: u16,
}

/// 校验附加端口列表是否符合安全约束（最多 2 个、禁止 `<1024` 系统端口、禁止重复）。
pub fn validate_extra_ports(ports: &[ExtraPortSpec]) -> Result<()> {
    if ports.len() > MAX_EXTRA_PORTS {
        return Err(CoreError::Multiplayer(format!(
            "附加端口最多允许配置 {MAX_EXTRA_PORTS} 个"
        )));
    }
    let mut seen = HashSet::new();
    for spec in ports {
        if spec.service_port < 1024 {
            return Err(CoreError::Multiplayer(format!(
                "附加端口号 {} 无效（仅允许 1024~65535）",
                spec.service_port
            )));
        }
        if !seen.insert(*spec) {
            return Err(CoreError::Multiplayer(format!(
                "存在重复的附加端口配置: {}:{}",
                spec.protocol.as_str(),
                spec.service_port
            )));
        }
    }
    Ok(())
}

/// 本地 Minecraft 服务器 SLP 探活结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McServerProbeInfo {
    pub online: Option<u64>,
    pub capacity: Option<u64>,
    pub version_name: String,
    pub protocol: i32,
    pub motd: String,
}

/// 已连接的访客玩家快照（供 UI 展示与房主踢人/封禁）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedPeerInfo {
    pub guest_ip: Ipv4Addr,
    pub player_name: String,
    /// `> 0` 表示已进入 Minecraft 游戏；`0` 表示已加入 ET 联机房间、等待进服
    pub active_connections: usize,
}

/// 房主守卫实时指标快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostGuardMetrics {
    pub blocked_connections: u64,
    pub active_connections: u64,
    pub connected_peers: Vec<ConnectedPeerInfo>,
}

/// 纯 safe Rust 实现的 HMAC-SHA256（RFC 2104）。
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let outer_digest = outer.finalize();

    let mut out = [0u8; 32];
    out.copy_from_slice(&outer_digest);
    out
}

/// 常量时间字节比较，防时序侧信道。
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

fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 构造 48 字节带指定魔数的 TCP 认证头。
fn encode_magic_header_with_tag(
    magic: &[u8; 4],
    hmac_key: &[u8],
    guest_ip: Ipv4Addr,
    timestamp_secs: i64,
) -> [u8; HMP_TCP_HEADER_LEN] {
    let mut header = [0u8; HMP_TCP_HEADER_LEN];
    header[0..4].copy_from_slice(magic);
    header[4..8].copy_from_slice(&guest_ip.octets());
    header[8..16].copy_from_slice(&timestamp_secs.to_be_bytes());
    let mac = hmac_sha256(hmac_key, &header[0..16]);
    header[16..48].copy_from_slice(&mac);
    header
}

/// 校验 48 字节带指定魔数的 TCP 认证头，返回已认证的访客虚拟 IP。
fn verify_magic_header_with_tag(
    magic: &[u8; 4],
    hmac_key: &[u8],
    header: &[u8; HMP_TCP_HEADER_LEN],
    now_secs: i64,
) -> std::result::Result<Ipv4Addr, &'static str> {
    if &header[0..4] != magic {
        return Err("无效的 Hatchy TCP 魔数");
    }
    let mut ts_bytes = [0u8; 8];
    ts_bytes.copy_from_slice(&header[8..16]);
    let ts = i64::from_be_bytes(ts_bytes);
    if (now_secs - ts).abs() > MAX_CLOCK_SKEW_SECS {
        return Err("魔数握手时间戳过期");
    }
    let expected = hmac_sha256(hmac_key, &header[0..16]);
    if !constant_time_eq(&expected, &header[16..48]) {
        return Err("魔数 HMAC 校验失败");
    }
    Ok(Ipv4Addr::new(header[4], header[5], header[6], header[7]))
}

/// 构造 48 字节 TCP 游戏通道魔数认证头（`HMP1`）。
pub fn encode_tcp_magic_header(
    hmac_key: &[u8],
    guest_ip: Ipv4Addr,
    timestamp_secs: i64,
) -> [u8; HMP_TCP_HEADER_LEN] {
    encode_magic_header_with_tag(HMP_TCP_MAGIC, hmac_key, guest_ip, timestamp_secs)
}

/// 校验 48 字节 TCP 游戏通道魔数认证头（`HMP1`），返回已认证的访客虚拟 IP。
pub fn verify_tcp_magic_header(
    hmac_key: &[u8],
    header: &[u8; HMP_TCP_HEADER_LEN],
    now_secs: i64,
) -> std::result::Result<Ipv4Addr, &'static str> {
    verify_magic_header_with_tag(HMP_TCP_MAGIC, hmac_key, header, now_secs)
}

/// 构造 48 字节控制信道魔数认证头（`HMC1`）。
pub fn encode_ctrl_magic_header(
    hmac_key: &[u8],
    guest_ip: Ipv4Addr,
    timestamp_secs: i64,
) -> [u8; HMC_CTRL_HEADER_LEN] {
    encode_magic_header_with_tag(HMC_CTRL_MAGIC, hmac_key, guest_ip, timestamp_secs)
}

/// 校验 48 字节控制信道魔数认证头（`HMC1`），返回已认证的访客虚拟 IP。
pub fn verify_ctrl_magic_header(
    hmac_key: &[u8],
    header: &[u8; HMC_CTRL_HEADER_LEN],
    now_secs: i64,
) -> std::result::Result<Ipv4Addr, &'static str> {
    verify_magic_header_with_tag(HMC_CTRL_MAGIC, hmac_key, header, now_secs)
}

/// 写入一条轻量控制信道帧：`[op: u8][len: u16 big-endian][payload]`。
async fn write_ctrl_frame(stream: &mut TcpStream, op: u8, payload: &[u8]) -> std::io::Result<()> {
    let clamped_len = payload.len().min(MAX_CTRL_PAYLOAD_LEN);
    let mut buf = Vec::with_capacity(3 + clamped_len);
    buf.push(op);
    buf.extend_from_slice(&(clamped_len as u16).to_be_bytes());
    buf.extend_from_slice(&payload[..clamped_len]);
    stream.write_all(&buf).await?;
    stream.flush().await
}

/// 读取一条轻量控制信道帧：`[op: u8][len: u16 big-endian][payload]`。
async fn read_ctrl_frame(
    stream: &mut TcpStream,
) -> std::result::Result<(u8, Vec<u8>), &'static str> {
    let mut head = [0u8; 3];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|_| "读取控制帧头失败")?;
    let op = head[0];
    let len = u16::from_be_bytes([head[1], head[2]]) as usize;
    if len > MAX_CTRL_PAYLOAD_LEN {
        return Err("控制帧负载超出安全上限");
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        stream
            .read_exact(&mut payload)
            .await
            .map_err(|_| "读取控制帧负载不完整")?;
    }
    Ok((op, payload))
}

/// 封装 UDP 魔数报文：`HMV1 (4B) || guest_ip (4B) || mac[0..8] (8B) || payload`。
pub fn wrap_udp_magic_datagram(hmac_key: &[u8], guest_ip: Ipv4Addr, payload: &[u8]) -> Vec<u8> {
    let mut sign_input = Vec::with_capacity(8 + payload.len());
    sign_input.extend_from_slice(HMV_UDP_MAGIC);
    sign_input.extend_from_slice(&guest_ip.octets());
    sign_input.extend_from_slice(payload);
    let mac = hmac_sha256(hmac_key, &sign_input);

    let mut out = Vec::with_capacity(HMV_UDP_HEADER_LEN + payload.len());
    out.extend_from_slice(HMV_UDP_MAGIC);
    out.extend_from_slice(&guest_ip.octets());
    out.extend_from_slice(&mac[..8]);
    out.extend_from_slice(payload);
    out
}

/// 校验并解包 UDP 魔数报文，返回 `(guest_ip, payload_slice)`。
pub fn unwrap_udp_magic_datagram<'a>(
    hmac_key: &[u8],
    datagram: &'a [u8],
) -> std::result::Result<(Ipv4Addr, &'a [u8]), &'static str> {
    if datagram.len() <= HMV_UDP_HEADER_LEN {
        return Err("UDP 报文长度不足");
    }
    if &datagram[0..4] != HMV_UDP_MAGIC {
        return Err("无效的 Hatchy UDP 魔数");
    }
    let guest_ip = Ipv4Addr::new(datagram[4], datagram[5], datagram[6], datagram[7]);
    let payload = &datagram[HMV_UDP_HEADER_LEN..];

    let mut sign_input = Vec::with_capacity(8 + payload.len());
    sign_input.extend_from_slice(HMV_UDP_MAGIC);
    sign_input.extend_from_slice(&guest_ip.octets());
    sign_input.extend_from_slice(payload);
    let expected = hmac_sha256(hmac_key, &sign_input);
    if !constant_time_eq(&expected[..8], &datagram[8..16]) {
        return Err("UDP 报文 HMAC 校验失败");
    }
    Ok((guest_ip, payload))
}

// ============================================================================
// Minecraft Java 协议 VarInt / Handshake / Login Start / SLP 编解码器
// ============================================================================

/// 写入 Minecraft 协议 VarInt。
pub fn write_varint(buf: &mut Vec<u8>, mut value: i32) {
    let mut uval = value as u32;
    loop {
        if (uval & !0x7F) == 0 {
            buf.push(uval as u8);
            return;
        }
        buf.push(((uval & 0x7F) | 0x80) as u8);
        uval >>= 7;
        value = uval as i32;
        let _ = value;
    }
}

/// 从切片读取 Minecraft 协议 VarInt，返回 `(数值, 消耗字节数)`。
pub fn read_varint(slice: &[u8]) -> std::result::Result<(i32, usize), &'static str> {
    let mut num_read = 0usize;
    let mut result = 0i32;
    loop {
        let byte = *slice.get(num_read).ok_or("VarInt 字节不完整")?;
        let val = i32::from(byte & 0x7F);
        result |= val << (7 * num_read);
        num_read += 1;
        if num_read > 5 {
            return Err("VarInt 超过 5 字节");
        }
        if (byte & 0x80) == 0 {
            return Ok((result, num_read));
        }
    }
}

/// 解析后的 Minecraft Java Handshake (`0x00`) 包信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McHandshake {
    pub protocol_version: i32,
    pub server_address: String,
    pub server_port: u16,
    /// `1` = Status (SLP), `2` = Login, `3` = Transfer (1.20.5+)
    pub next_state: i32,
}

/// 严格校验一个完整的 Minecraft Java Handshake 数据包负载（不含外层长度前缀）。
pub fn parse_mc_handshake_payload(
    payload: &[u8],
) -> std::result::Result<McHandshake, &'static str> {
    let (packet_id, mut pos) = read_varint(payload)?;
    if packet_id != 0x00 {
        return Err("首个数据包不是 MC Handshake (0x00)");
    }

    let (protocol_version, n) = read_varint(&payload[pos..])?;
    pos += n;
    // 合法协议号：现代/历史正式版 (4..=2000) 或快照版 (0x4000_0000..=0x4000_2000) 或 -1（部分客户端探活）
    let valid_proto = protocol_version == -1
        || (4..=2000).contains(&protocol_version)
        || (0x4000_0000..=0x4000_2000).contains(&protocol_version);
    if !valid_proto {
        return Err("MC 协议号超出合法范围");
    }

    let (addr_len, n) = read_varint(&payload[pos..])?;
    pos += n;
    if !(0..=255 * 4).contains(&addr_len) {
        return Err("MC 服务器地址长度异常");
    }
    let addr_len = addr_len as usize;
    if pos + addr_len + 2 > payload.len() {
        return Err("MC Handshake 长度截断");
    }
    let server_address = std::str::from_utf8(&payload[pos..pos + addr_len])
        .map_err(|_| "MC 服务器地址非合法 UTF-8")?
        .to_string();
    pos += addr_len;

    let server_port = u16::from_be_bytes([payload[pos], payload[pos + 1]]);
    pos += 2;

    let (next_state, n) = read_varint(&payload[pos..])?;
    pos += n;
    if !matches!(next_state, 1..=3) {
        return Err("MC Handshake NextState 非法");
    }
    if pos != payload.len() {
        return Err("MC Handshake 存在多余尾部字节");
    }

    Ok(McHandshake {
        protocol_version,
        server_address,
        server_port,
        next_state,
    })
}

/// 尽力解析 Minecraft Java Login Start (`0x00`) 数据包以提取玩家名称（仅用于房间面板展示）。
pub fn try_parse_mc_login_start_username(payload: &[u8]) -> Option<String> {
    let (packet_id, mut pos) = read_varint(payload).ok()?;
    if packet_id != 0x00 {
        return None;
    }
    let (name_len, n) = read_varint(&payload[pos..]).ok()?;
    pos += n;
    if !(1..=64).contains(&name_len) {
        return None;
    }
    let end = pos + name_len as usize;
    if end > payload.len() {
        return None;
    }
    let name = std::str::from_utf8(&payload[pos..end]).ok()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// 异步读取一个带长度前缀的 MC 数据包，返回 `(原始完整字节, 包负载起始偏移)`。
async fn read_mc_framed_packet(
    stream: &mut TcpStream,
    max_packet_len: usize,
) -> std::result::Result<(Vec<u8>, usize), &'static str> {
    let mut raw = Vec::with_capacity(64);
    let mut length = 0i32;
    let mut num_read = 0usize;

    loop {
        let mut b = [0u8; 1];
        stream
            .read_exact(&mut b)
            .await
            .map_err(|_| "读取 MC 包长度失败")?;
        raw.push(b[0]);
        length |= i32::from(b[0] & 0x7F) << (7 * num_read);
        num_read += 1;
        if num_read > 3 {
            return Err("MC 首包 VarInt 长度字段过长");
        }
        if (b[0] & 0x80) == 0 {
            break;
        }
    }

    if length <= 0 || (length as usize) > max_packet_len {
        return Err("MC 数据包长度超出安全上限");
    }
    let payload_offset = raw.len();
    raw.resize(payload_offset + length as usize, 0);
    stream
        .read_exact(&mut raw[payload_offset..])
        .await
        .map_err(|_| "读取 MC 包体不完整")?;

    Ok((raw, payload_offset))
}

/// 开房前本地探活：向 `127.0.0.1:<port>` 发送标准 Minecraft Server List Ping (SLP)，
/// 校验目标端口确实是正在运行的 Minecraft 服务器，防止分享非 MC 本地服务。
pub async fn probe_minecraft_slp(port: u16) -> Result<McServerProbeInfo> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(addr))
        .await
        .map_err(|_| CoreError::Multiplayer(format!("连接本地端口 {port} 超时")))?
        .map_err(|e| CoreError::Multiplayer(format!("无法连接本地端口 {port}: {e}")))?;

    // 1. 构造 Handshake (packet_id = 0x00, protocol = 763, addr = "127.0.0.1", port, next_state = 1)
    let mut hs_body = Vec::with_capacity(32);
    write_varint(&mut hs_body, 0x00);
    write_varint(&mut hs_body, 763);
    let host_bytes = b"127.0.0.1";
    write_varint(&mut hs_body, host_bytes.len() as i32);
    hs_body.extend_from_slice(host_bytes);
    hs_body.extend_from_slice(&port.to_be_bytes());
    write_varint(&mut hs_body, 1);

    let mut frame = Vec::with_capacity(hs_body.len() + 8);
    write_varint(&mut frame, hs_body.len() as i32);
    frame.extend_from_slice(&hs_body);
    // 2. 紧跟 Status Request (length = 1, packet_id = 0x00)
    frame.push(1);
    frame.push(0x00);

    tokio::time::timeout(Duration::from_secs(3), stream.write_all(&frame))
        .await
        .map_err(|_| CoreError::Multiplayer("发送 MC SLP 探活请求超时".into()))?
        .map_err(|e| CoreError::Multiplayer(format!("发送 MC SLP 探活请求失败: {e}")))?;

    // 3. 读取 Status Response (packet_id = 0x00, json_string)
    let (resp_raw, payload_off) = tokio::time::timeout(
        Duration::from_secs(3),
        read_mc_framed_packet(&mut stream, 65536),
    )
    .await
    .map_err(|_| CoreError::Multiplayer("目标端口未返回合法的 Minecraft 状态响应（超时）".into()))?
    .map_err(|reason| {
        CoreError::Multiplayer(format!("目标端口不是有效的 Minecraft 服务端: {reason}"))
    })?;

    let payload = &resp_raw[payload_off..];
    let (packet_id, mut pos) = read_varint(payload)
        .map_err(|e| CoreError::Multiplayer(format!("解析 MC SLP 响应失败: {e}")))?;
    if packet_id != 0x00 {
        return Err(CoreError::Multiplayer(
            "目标端口响应包 ID 非法（不是 Minecraft 服务器）".into(),
        ));
    }
    let (json_len, n) = read_varint(&payload[pos..])
        .map_err(|e| CoreError::Multiplayer(format!("解析 MC SLP JSON 长度失败: {e}")))?;
    pos += n;
    if json_len <= 0 || pos + (json_len as usize) > payload.len() {
        return Err(CoreError::Multiplayer("MC SLP 响应 JSON 长度异常".into()));
    }
    let json_str = std::str::from_utf8(&payload[pos..pos + json_len as usize])
        .map_err(|_| CoreError::Multiplayer("MC SLP 响应不是合法 UTF-8 JSON".into()))?;

    let val: serde_json::Value = serde_json::from_str(json_str)
        .map_err(|e| CoreError::Multiplayer(format!("目标端口返回非合法 MC Status JSON: {e}")))?;

    let version_obj = val.get("version").ok_or_else(|| {
        CoreError::Multiplayer("目标端口 JSON 缺少 Minecraft `version` 字段，拒绝开房".into())
    })?;
    let version_name = version_obj
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Minecraft")
        .to_string();
    let protocol = version_obj
        .get("protocol")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;

    let motd = match val.get("description") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Object(map)) => map
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("Minecraft 世界")
            .to_string(),
        _ => "Minecraft 世界".to_string(),
    };

    Ok(McServerProbeInfo {
        online: val["players"]["online"].as_u64(),
        capacity: val["players"]["max"].as_u64(),
        version_name,
        protocol,
        motd,
    })
}

// ============================================================================
// 房主端共享守卫状态（活跃 MC 会话门禁 + 踢人黑名单 + 拦截指标）
// ============================================================================

#[derive(Debug, Clone)]
struct ActivePeerEntry {
    player_name: String,
    active_mc_conns: usize,
}

/// 房主端主守卫与附加端口守卫共享的状态协调器。
pub struct HostGuardHub {
    hmac_key: RwLock<Vec<u8>>,
    max_players: usize,
    active_mc_peers: RwLock<HashMap<Ipv4Addr, ActivePeerEntry>>,
    /// 已通过 HMP1/HMC1 认证连入 ET 房间的访客最近活跃时间（含尚未进服的访客）
    room_peers: RwLock<HashMap<Ipv4Addr, Instant>>,
    banned_ips: RwLock<HashSet<Ipv4Addr>>,
    blocked_connections: AtomicU64,
    active_connections: AtomicU64,
    active_ctrl_clients: AtomicUsize,
    ctrl_drained_notify: Notify,
    kick_tx: broadcast::Sender<Ipv4Addr>,
    /// 房主关闭房间广播通道（携带关闭原因；`watch` 确保晚到连接也能立即可见关闭状态）
    room_close_tx: watch::Sender<Option<String>>,
}

/// 访客 ET 房间签到保活超时阈值（超过此时间未见探活且无活跃 MC 连接则视为离开房间）。
const ROOM_PEER_TTL: Duration = Duration::from_secs(18);

impl HostGuardHub {
    pub fn new(hmac_key: Vec<u8>, max_players: usize) -> Arc<Self> {
        let (kick_tx, _) = broadcast::channel(64);
        let (room_close_tx, _) = watch::channel(None);
        Arc::new(Self {
            hmac_key: RwLock::new(hmac_key),
            max_players: max_players.max(1),
            active_mc_peers: RwLock::new(HashMap::new()),
            room_peers: RwLock::new(HashMap::new()),
            banned_ips: RwLock::new(HashSet::new()),
            blocked_connections: AtomicU64::new(0),
            active_connections: AtomicU64::new(0),
            active_ctrl_clients: AtomicUsize::new(0),
            ctrl_drained_notify: Notify::new(),
            kick_tx,
            room_close_tx,
        })
    }

    /// 向所有在线访客广播“房间已关闭”通知，并立即阻断新业务连接、断开现存转发连接。
    pub fn notify_room_closed(&self, reason: impl Into<String>) {
        let msg = reason.into();
        let final_msg = if msg.trim().is_empty() {
            "房主已关闭房间".to_string()
        } else {
            msg
        };
        let _ = self.room_close_tx.send(Some(final_msg));
    }

    /// 房间是否已进入关闭流程。
    pub fn is_room_closing(&self) -> bool {
        self.room_close_tx.borrow().is_some()
    }

    /// 读取当前房间关闭原因（若已触发关闭）。
    pub fn close_reason(&self) -> Option<String> {
        self.room_close_tx.borrow().clone()
    }

    /// 等待所有活跃访客控制信道把 `ROOM_CLOSED` 通知发送并 flush 完成（最多等待 `max_wait`）。
    /// 无在线访客时立即返回（0ms）。
    pub async fn wait_ctrl_clients_drained(&self, max_wait: Duration) {
        if self.active_ctrl_clients.load(Ordering::Acquire) == 0 {
            return;
        }
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            let notified = self.ctrl_drained_notify.notified();
            if self.active_ctrl_clients.load(Ordering::Acquire) == 0 {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }

    /// 主动移除指定访客的房间签到记录（用于收到访客 `GOODBYE` 帧时即时更新人数）。
    pub fn remove_room_peer(&self, guest_ip: Ipv4Addr) {
        if let Ok(mut room) = self.room_peers.write() {
            room.remove(&guest_ip);
        }
    }

    /// 注入 Worker 签发的房间级 HMAC 密钥（在 EasyTier 启动前调用）。
    pub fn set_hmac_key(&self, key: Vec<u8>) {
        if let Ok(mut guard) = self.hmac_key.write() {
            *guard = key;
        }
    }

    fn current_hmac_key(&self) -> Vec<u8> {
        self.hmac_key.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// 房主一键踢出并拉黑指定访客虚拟 IP，立即切断其主 MC 连接与所有附加端口通道。
    pub fn kick_and_ban(&self, guest_ip: Ipv4Addr) {
        if let Ok(mut banned) = self.banned_ips.write() {
            banned.insert(guest_ip);
        }
        if let Ok(mut room) = self.room_peers.write() {
            room.remove(&guest_ip);
        }
        let _ = self.kick_tx.send(guest_ip);
    }

    /// 记录通过 HMP1 认证的访客在房间内活跃（用于刚加入 ET 房间但尚未进服时即时展示在线人数）。
    pub fn touch_room_peer(&self, guest_ip: Ipv4Addr) {
        if let Ok(mut room) = self.room_peers.write() {
            room.insert(guest_ip, Instant::now());
        }
    }

    pub fn is_banned(&self, guest_ip: Ipv4Addr) -> bool {
        self.banned_ips
            .read()
            .map(|set| set.contains(&guest_ip))
            .unwrap_or(false)
    }

    /// 活跃 MC 会话门禁：仅当该访客当前持有活跃的已认证 MC TCP 连接时返回 `true`。
    pub fn has_active_mc_session(&self, guest_ip: Ipv4Addr) -> bool {
        self.active_mc_peers
            .read()
            .map(|map| {
                map.get(&guest_ip)
                    .map(|e| e.active_mc_conns > 0)
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    pub fn record_blocked(&self) {
        self.blocked_connections.fetch_add(1, Ordering::Relaxed);
    }

    fn register_mc_session(&self, guest_ip: Ipv4Addr, player_name: Option<String>) {
        if let Ok(mut map) = self.active_mc_peers.write() {
            let entry = map.entry(guest_ip).or_insert_with(|| ActivePeerEntry {
                player_name: player_name
                    .clone()
                    .unwrap_or_else(|| format!("玩家 ({guest_ip})")),
                active_mc_conns: 0,
            });
            if let Some(name) = player_name {
                entry.player_name = name;
            }
            entry.active_mc_conns += 1;
        }
    }

    fn unregister_mc_session(&self, guest_ip: Ipv4Addr) {
        if let Ok(mut map) = self.active_mc_peers.write()
            && let Some(entry) = map.get_mut(&guest_ip)
        {
            entry.active_mc_conns = entry.active_mc_conns.saturating_sub(1);
            if entry.active_mc_conns == 0 {
                map.remove(&guest_ip);
            }
        }
    }

    /// 导出当前房主守卫实时状态快照（合并「游戏中」与「已加入房间等待进服」的访客）。
    pub fn snapshot(&self) -> HostGuardMetrics {
        let now = Instant::now();
        let mut peer_map: HashMap<Ipv4Addr, ConnectedPeerInfo> = HashMap::new();

        if let Ok(mut room) = self.room_peers.write() {
            room.retain(|ip, last_seen| {
                !self.is_banned(*ip) && now.duration_since(*last_seen) <= ROOM_PEER_TTL
            });
            for &guest_ip in room.keys() {
                peer_map.insert(
                    guest_ip,
                    ConnectedPeerInfo {
                        guest_ip,
                        player_name: format!("已连入房间 ({guest_ip})"),
                        active_connections: 0,
                    },
                );
            }
        }

        if let Ok(map) = self.active_mc_peers.read() {
            for (&guest_ip, entry) in map.iter() {
                if entry.active_mc_conns > 0 {
                    peer_map.insert(
                        guest_ip,
                        ConnectedPeerInfo {
                            guest_ip,
                            player_name: entry.player_name.clone(),
                            active_connections: entry.active_mc_conns,
                        },
                    );
                }
            }
        }

        let mut peers: Vec<ConnectedPeerInfo> = peer_map.into_values().collect();
        peers.sort_by_key(|p| (p.active_connections == 0, p.guest_ip));

        HostGuardMetrics {
            blocked_connections: self.blocked_connections.load(Ordering::Relaxed),
            active_connections: self.active_connections.load(Ordering::Relaxed),
            connected_peers: peers,
        }
    }
}

/// 房主主 MC 协议守卫句柄。
pub struct HostMcGuardHandle {
    pub guard_port: u16,
    stop_tx: watch::Sender<bool>,
}

impl HostMcGuardHandle {
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }
}

/// 启动房主端主 Minecraft TCP 协议守卫代理。
pub async fn start_host_mc_guard(
    local_mc_port: u16,
    hub: Arc<HostGuardHub>,
) -> Result<HostMcGuardHandle> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| CoreError::Multiplayer(format!("绑定主 MC 协议守卫端口失败: {e}")))?;
    let guard_port = listener
        .local_addr()
        .map_err(|e| CoreError::Multiplayer(format!("获取守卫本地端口失败: {e}")))?
        .port();

    let (stop_tx, mut stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        info!("主 MC 协议守卫已启动: 127.0.0.1:{guard_port} -> 127.0.0.1:{local_mc_port}");
        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                accept = listener.accept() => {
                    let (stream, _peer) = match accept {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("主 MC 守卫 accept 失败: {e}");
                            continue;
                        }
                    };
                    let hub = Arc::clone(&hub);
                    tokio::spawn(async move {
                        handle_host_mc_connection(stream, local_mc_port, hub).await;
                    });
                }
            }
        }
    });

    Ok(HostMcGuardHandle {
        guard_port,
        stop_tx,
    })
}

/// RAII 计数器守卫：确保控制信道任务无论正常退出还是异常返回都能正确递减计数并唤醒排空等待。
struct CtrlClientGuard {
    hub: Arc<HostGuardHub>,
}

impl CtrlClientGuard {
    fn enter(hub: Arc<HostGuardHub>) -> Self {
        hub.active_ctrl_clients.fetch_add(1, Ordering::AcqRel);
        Self { hub }
    }
}

impl Drop for CtrlClientGuard {
    fn drop(&mut self) {
        if self.hub.active_ctrl_clients.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.hub.ctrl_drained_notify.notify_waiters();
        }
    }
}

async fn handle_host_mc_connection(
    mut inbound: TcpStream,
    local_mc_port: u16,
    hub: Arc<HostGuardHub>,
) {
    let _ = inbound.set_nodelay(true);

    // 1. L2 门禁：5 秒内完成 48 字节 HMP1 / HMC1 魔数 + HMAC-SHA256 认证
    let mut header = [0u8; HMP_TCP_HEADER_LEN];
    if tokio::time::timeout(Duration::from_secs(5), inbound.read_exact(&mut header))
        .await
        .map(|r| r.is_err())
        .unwrap_or(true)
    {
        warn!("主 MC 守卫拦截连接：读取魔数头失败或超时");
        hub.record_blocked();
        return;
    }
    let hmac_key = hub.current_hmac_key();
    if hmac_key.is_empty() {
        warn!("主 MC 守卫拦截连接：HMAC 密钥尚未初始化");
        hub.record_blocked();
        return;
    }

    // 分流：HMC1 为房主-访客长连接控制信道（房间关闭广播、踢人通知与心跳保活）
    if &header[0..4] == HMC_CTRL_MAGIC {
        handle_host_ctrl_connection(inbound, &header, &hmac_key, hub).await;
        return;
    }

    if hub.is_room_closing() {
        return;
    }

    // 并发连接数上限保护（给 Status Ping 预留余量）
    let max_conns = (hub.max_players * 3 + 6) as u64;
    if hub.active_connections.load(Ordering::Relaxed) >= max_conns {
        hub.record_blocked();
        return;
    }

    let guest_ip = match verify_tcp_magic_header(&hmac_key, &header, current_unix_secs()) {
        Ok(ip) => ip,
        Err(reason) => {
            warn!("拦截非 Hatchy 客户端连接: {reason}");
            hub.record_blocked();
            return;
        }
    };

    if hub.is_banned(guest_ip) {
        warn!("拦截已封禁访客 {guest_ip} 的连接");
        hub.record_blocked();
        return;
    }

    // 2. L3 门禁：5 秒内必须收到合法的 Minecraft Java Handshake (0x00)
    let (hs_raw, hs_payload_off) = match tokio::time::timeout(
        Duration::from_secs(5),
        read_mc_framed_packet(&mut inbound, 2048),
    )
    .await
    {
        Ok(Ok(v)) => v,
        _ => {
            warn!("拦截非 MC 协议连接（首包无效或超时），来源 {guest_ip}");
            hub.record_blocked();
            return;
        }
    };
    let handshake = match parse_mc_handshake_payload(&hs_raw[hs_payload_off..]) {
        Ok(h) => h,
        Err(reason) => {
            warn!("拦截非法 MC Handshake ({reason})，来源 {guest_ip}");
            hub.record_blocked();
            return;
        }
    };

    // 通过完整 L2 魔数 + L3 MC Handshake 校验后，刷新该访客在 ET 房间内的在线状态
    hub.touch_room_peer(guest_ip);

    // 若为 Login 阶段，尽力读取第二个包（Login Start 0x00）提取玩家名用于展示，同时保留原样字节重放
    let mut replay_buf = hs_raw;
    let mut player_name = None;
    let is_login = handshake.next_state == 2 || handshake.next_state == 3;
    if is_login
        && let Ok(Ok((login_raw, login_off))) = tokio::time::timeout(
            Duration::from_secs(3),
            read_mc_framed_packet(&mut inbound, 4096),
        )
        .await
    {
        player_name = try_parse_mc_login_start_username(&login_raw[login_off..]);
        replay_buf.extend_from_slice(&login_raw);
    }

    // 3. 连接本机真实 Minecraft 服务器并重放已校验首包
    let mut outbound = match tokio::time::timeout(
        Duration::from_secs(4),
        TcpStream::connect((Ipv4Addr::LOCALHOST, local_mc_port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            warn!("主 MC 守卫连接本机 MC 端口 {local_mc_port} 失败: {e}");
            return;
        }
        Err(_) => {
            warn!("主 MC 守卫连接本机 MC 端口 {local_mc_port} 超时");
            return;
        }
    };
    let _ = outbound.set_nodelay(true);
    if let Err(e) = outbound.write_all(&replay_buf).await {
        warn!("主 MC 守卫重放首包到本机 MC 失败: {e}");
        return;
    }
    info!(
        "主 MC 守卫放行访客 {guest_ip} 连接（next_state={}, player={:?}）",
        handshake.next_state, player_name
    );

    hub.active_connections.fetch_add(1, Ordering::Relaxed);
    if is_login {
        hub.register_mc_session(guest_ip, player_name);
    }
    let mut kick_rx = hub.kick_tx.subscribe();
    let mut close_rx = hub.room_close_tx.subscribe();

    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
        _ = async {
            while let Ok(kicked) = kick_rx.recv().await {
                if kicked == guest_ip {
                    break;
                }
            }
        } => {
            info!("房主已踢出访客 {guest_ip}，断开主 MC 连接");
        }
        _ = async {
            loop {
                if close_rx.borrow().is_some() {
                    break;
                }
                if close_rx.changed().await.is_err() {
                    break;
                }
            }
        } => {
            info!("房间已关闭，断开访客 {guest_ip} 的主 MC 连接");
        }
    }

    if is_login {
        hub.unregister_mc_session(guest_ip);
    }
    hub.active_connections.fetch_sub(1, Ordering::Relaxed);
}

/// 房主端 `HMC1` 长连接控制信道处理器：
/// - 响应访客 `PING` 心跳并实时保活在线访客列表；
/// - 房主关闭房间时第一时间向所有访客下发 `ROOM_CLOSED` 通知帧；
/// - 房主踢出访客时第一时间下发 `KICKED` 通知帧。
async fn handle_host_ctrl_connection(
    mut inbound: TcpStream,
    header: &[u8; HMC_CTRL_HEADER_LEN],
    hmac_key: &[u8],
    hub: Arc<HostGuardHub>,
) {
    let max_ctrl = hub.max_players * 4 + 8;
    if hub.active_ctrl_clients.load(Ordering::Relaxed) >= max_ctrl {
        hub.record_blocked();
        return;
    }

    let guest_ip = match verify_ctrl_magic_header(hmac_key, header, current_unix_secs()) {
        Ok(ip) => ip,
        Err(reason) => {
            warn!("控制信道拦截非法连接: {reason}");
            hub.record_blocked();
            return;
        }
    };

    if hub.is_banned(guest_ip) {
        let _ = write_ctrl_frame(
            &mut inbound,
            CTRL_OP_KICKED,
            "你已被房主移出房间".as_bytes(),
        )
        .await;
        let _ = inbound.shutdown().await;
        hub.record_blocked();
        return;
    }

    if let Some(reason) = hub.close_reason() {
        let _ = write_ctrl_frame(&mut inbound, CTRL_OP_ROOM_CLOSED, reason.as_bytes()).await;
        let _ = inbound.shutdown().await;
        return;
    }

    let _ctrl_guard = CtrlClientGuard::enter(Arc::clone(&hub));
    hub.touch_room_peer(guest_ip);
    debug!("访客 {guest_ip} 已建立 HMC1 控制信道");

    let mut kick_rx = hub.kick_tx.subscribe();
    let mut close_rx = hub.room_close_tx.subscribe();

    loop {
        let pending_close = close_rx.borrow().clone();
        if let Some(reason) = pending_close {
            let _ = write_ctrl_frame(&mut inbound, CTRL_OP_ROOM_CLOSED, reason.as_bytes()).await;
            let _ = inbound.shutdown().await;
            break;
        }

        tokio::select! {
            changed = close_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let close_msg = close_rx.borrow().clone();
                if let Some(reason) = close_msg {
                    debug!("向访客 {guest_ip} 推送房间关闭通知: {reason}");
                    let _ = tokio::time::timeout(
                        Duration::from_millis(250),
                        write_ctrl_frame(&mut inbound, CTRL_OP_ROOM_CLOSED, reason.as_bytes()),
                    ).await;
                    let _ = inbound.shutdown().await;
                    break;
                }
            }
            kicked = kick_rx.recv() => {
                if matches!(kicked, Ok(ip) if ip == guest_ip) {
                    debug!("向访客 {guest_ip} 推送被移出通知");
                    let _ = tokio::time::timeout(
                        Duration::from_millis(250),
                        write_ctrl_frame(&mut inbound, CTRL_OP_KICKED, "你已被房主移出房间".as_bytes()),
                    ).await;
                    let _ = inbound.shutdown().await;
                    break;
                }
            }
            frame_res = tokio::time::timeout(Duration::from_secs(20), read_ctrl_frame(&mut inbound)) => {
                match frame_res {
                    Ok(Ok((CTRL_OP_PING, _))) => {
                        hub.touch_room_peer(guest_ip);
                        if write_ctrl_frame(&mut inbound, CTRL_OP_PONG, &[]).await.is_err() {
                            break;
                        }
                    }
                    Ok(Ok((CTRL_OP_GOODBYE, _))) => {
                        debug!("访客 {guest_ip} 主动退出房间");
                        hub.remove_room_peer(guest_ip);
                        break;
                    }
                    _ => {
                        break;
                    }
                }
            }
        }
    }
}

// ============================================================================
// 房主端受控附加端口守卫（最多 2 个，强绑定活跃 MC 会话 + 魔数 + 令牌桶限速）
// ============================================================================

/// 简单单访客令牌桶限速器。
struct PeerRateLimiter {
    bytes_per_sec: u64,
    burst: u64,
    buckets: HashMap<Ipv4Addr, (u64, Instant)>,
}

impl PeerRateLimiter {
    fn new(bytes_per_sec: u64) -> Self {
        Self {
            bytes_per_sec,
            burst: bytes_per_sec,
            buckets: HashMap::new(),
        }
    }

    fn allow(&mut self, ip: Ipv4Addr, bytes: u64) -> bool {
        let now = Instant::now();
        let entry = self.buckets.entry(ip).or_insert((self.burst, now));
        let elapsed_ms = now.duration_since(entry.1).as_millis() as u64;
        if elapsed_ms > 0 {
            let refill = self.bytes_per_sec.saturating_mul(elapsed_ms) / 1000;
            entry.0 = (entry.0 + refill).min(self.burst);
            entry.1 = now;
        }
        if entry.0 >= bytes {
            entry.0 -= bytes;
            true
        } else {
            false
        }
    }
}

/// 单个受控附加端口守卫句柄。
pub struct HostExtraGuardHandle {
    pub spec: ExtraPortSpec,
    pub guard_port: u16,
    stop_tx: watch::Sender<bool>,
}

impl HostExtraGuardHandle {
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }
}

/// 启动单个受控附加端口守卫（TCP 或 UDP）。
pub async fn start_host_extra_port_guard(
    spec: ExtraPortSpec,
    hub: Arc<HostGuardHub>,
) -> Result<HostExtraGuardHandle> {
    if spec.service_port < 1024 {
        return Err(CoreError::Multiplayer(format!(
            "附加端口 {} 非法",
            spec.service_port
        )));
    }
    match spec.protocol {
        ExtraPortProtocol::Tcp => start_host_extra_tcp_guard(spec, hub).await,
        ExtraPortProtocol::Udp => start_host_extra_udp_guard(spec, hub).await,
    }
}

async fn start_host_extra_tcp_guard(
    spec: ExtraPortSpec,
    hub: Arc<HostGuardHub>,
) -> Result<HostExtraGuardHandle> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| CoreError::Multiplayer(format!("绑定附加 TCP 守卫失败: {e}")))?;
    let guard_port = listener
        .local_addr()
        .map_err(|e| CoreError::Multiplayer(format!("读取附加 TCP 守卫端口失败: {e}")))?
        .port();
    let (stop_tx, mut stop_rx) = watch::channel(false);

    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                accept = listener.accept() => {
                    let (mut inbound, _) = match accept {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let hub = Arc::clone(&hub);
                    let target_port = spec.service_port;
                    tokio::spawn(async move {
                        let mut header = [0u8; HMP_TCP_HEADER_LEN];
                        if tokio::time::timeout(Duration::from_secs(5), inbound.read_exact(&mut header))
                            .await
                            .map(|r| r.is_err())
                            .unwrap_or(true)
                        {
                            hub.record_blocked();
                            return;
                        }
                        let hmac_key = hub.current_hmac_key();
                        if hmac_key.is_empty() {
                            hub.record_blocked();
                            return;
                        }
                        let guest_ip = match verify_tcp_magic_header(&hmac_key, &header, current_unix_secs()) {
                            Ok(ip) => ip,
                            Err(_) => {
                                hub.record_blocked();
                                return;
                            }
                        };
                        // 活跃 MC 会话门禁 + 黑名单检查
                        if hub.is_banned(guest_ip) || !hub.has_active_mc_session(guest_ip) {
                            debug!("附加 TCP 端口拒绝未进入 MC 游戏的访客 {guest_ip}");
                            hub.record_blocked();
                            return;
                        }
                        let mut outbound = match TcpStream::connect((Ipv4Addr::LOCALHOST, target_port)).await {
                            Ok(s) => s,
                            Err(_) => return,
                        };
                        let mut kick_rx = hub.kick_tx.subscribe();
                        let mut close_rx = hub.room_close_tx.subscribe();
                        tokio::select! {
                            _ = copy_rate_limited_bidirectional(&mut inbound, &mut outbound, EXTRA_TCP_BYTES_PER_SEC) => {}
                            _ = async {
                                while let Ok(kicked) = kick_rx.recv().await {
                                    if kicked == guest_ip { break; }
                                }
                            } => {}
                            _ = async {
                                loop {
                                    if close_rx.borrow().is_some() { break; }
                                    if close_rx.changed().await.is_err() { break; }
                                }
                            } => {}
                        }
                    });
                }
            }
        }
    });

    Ok(HostExtraGuardHandle {
        spec,
        guard_port,
        stop_tx,
    })
}

async fn copy_rate_limited_bidirectional(a: &mut TcpStream, b: &mut TcpStream, bytes_per_sec: u64) {
    let (mut ar, mut aw) = a.split();
    let (mut br, mut bw) = b.split();
    let f1 = copy_rate_limited_oneway(&mut ar, &mut bw, bytes_per_sec);
    let f2 = copy_rate_limited_oneway(&mut br, &mut aw, bytes_per_sec);
    let _ = tokio::join!(f1, f2);
}

async fn copy_rate_limited_oneway<R, W>(reader: &mut R, writer: &mut W, bytes_per_sec: u64)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = [0u8; 8192];
    let mut window_start = Instant::now();
    let mut window_bytes = 0u64;

    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if writer.write_all(&buf[..n]).await.is_err() {
            break;
        }
        window_bytes += n as u64;
        if window_bytes >= bytes_per_sec {
            let elapsed = window_start.elapsed();
            if elapsed < Duration::from_secs(1) {
                tokio::time::sleep(Duration::from_secs(1) - elapsed).await;
            }
            window_start = Instant::now();
            window_bytes = 0;
        }
    }
}

async fn start_host_extra_udp_guard(
    spec: ExtraPortSpec,
    hub: Arc<HostGuardHub>,
) -> Result<HostExtraGuardHandle> {
    let guard_sock = Arc::new(
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| CoreError::Multiplayer(format!("绑定附加 UDP 守卫失败: {e}")))?,
    );
    let guard_port = guard_sock
        .local_addr()
        .map_err(|e| CoreError::Multiplayer(format!("读取附加 UDP 守卫端口失败: {e}")))?
        .port();
    let (stop_tx, mut stop_rx) = watch::channel(false);

    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut limiter = PeerRateLimiter::new(EXTRA_UDP_BYTES_PER_SEC);
        // 为每个访客维护一个连接本机模组端口的独立 UDP 套接字，使本机语音模组能正确区分不同访客
        let mut guest_sockets: HashMap<Ipv4Addr, (Arc<UdpSocket>, SocketAddr)> = HashMap::new();
        let target_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, spec.service_port));

        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                recv = guard_sock.recv_from(&mut buf) => {
                    let (len, src_addr) = match recv {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let hmac_key = hub.current_hmac_key();
                    if hmac_key.is_empty() {
                        hub.record_blocked();
                        continue;
                    }
                    let (guest_ip, payload) = match unwrap_udp_magic_datagram(&hmac_key, &buf[..len]) {
                        Ok(v) => v,
                        Err(_) => {
                            hub.record_blocked();
                            continue;
                        }
                    };
                    // 活跃 MC 会话门禁 + 黑名单 + 语音级带宽限速
                    if hub.is_banned(guest_ip) || !hub.has_active_mc_session(guest_ip) {
                        hub.record_blocked();
                        continue;
                    }
                    if !limiter.allow(guest_ip, payload.len() as u64) {
                        continue;
                    }

                    let local_sock = if let Some((sock, last_src)) = guest_sockets.get_mut(&guest_ip) {
                        *last_src = src_addr;
                        Arc::clone(sock)
                    } else {
                        let Ok(new_sock) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await else {
                            continue;
                        };
                        let new_sock = Arc::new(new_sock);
                        guest_sockets.insert(guest_ip, (Arc::clone(&new_sock), src_addr));

                        // 启动回程转发协程：本机语音模组回包 -> 封装 HMV1 魔数头 -> 发回 EasyTier
                        let back_guard = Arc::clone(&guard_sock);
                        let back_local = Arc::clone(&new_sock);
                        let back_hub = Arc::clone(&hub);
                        let mut back_stop = stop_rx.clone();
                        tokio::spawn(async move {
                            let mut rbuf = [0u8; 2048];
                            loop {
                                tokio::select! {
                                    changed = back_stop.changed() => {
                                        if changed.is_err() || *back_stop.borrow() {
                                            break;
                                        }
                                    }
                                    res = back_local.recv_from(&mut rbuf) => {
                                        let Ok((n, _)) = res else { break; };
                                        if !back_hub.has_active_mc_session(guest_ip) {
                                            continue;
                                        }
                                        let key = back_hub.current_hmac_key();
                                        if key.is_empty() {
                                            continue;
                                        }
                                        let wrapped = wrap_udp_magic_datagram(&key, guest_ip, &rbuf[..n]);
                                        let _ = back_guard.send_to(&wrapped, src_addr).await;
                                    }
                                }
                            }
                        });
                        new_sock
                    };

                    let _ = local_sock.send_to(payload, target_addr).await;
                }
            }
        }
    });

    Ok(HostExtraGuardHandle {
        spec,
        guard_port,
        stop_tx,
    })
}

// ============================================================================
// 访客端魔数封包代理（主 MC TCP 端口 + 最多 2 个附加端口）
// ============================================================================

/// 访客端主 MC TCP 代理句柄。
pub struct GuestMcBridgeHandle {
    /// 供访客本机 Minecraft 连接与局域网广播的本地端口
    pub local_mc_port: u16,
    stop_tx: watch::Sender<bool>,
}

impl GuestMcBridgeHandle {
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }
}

/// 判断来源 IP 是否为本机自连、回环或局域网/虚拟网卡私有地址（兼容代理 TUN `198.18.0.0/15` 与 CGNAT `100.64.0.0/10`）。
fn is_local_or_lan_ip(peer_addr: SocketAddr, local_addr: Option<SocketAddr>) -> bool {
    if let Some(local) = local_addr
        && peer_addr.ip() == local.ip()
    {
        return true;
    }
    match peer_addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            let is_benchmark_tun = a == 198 && (b == 18 || b == 19); // 198.18.0.0/15 (Clash/sing-box TUN)
            let is_cgnat = a == 100 && (64..=127).contains(&b); // 100.64.0.0/10
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || is_benchmark_tun
                || is_cgnat
        }
        std::net::IpAddr::V6(ip) => ip.is_loopback(),
    }
}

/// 启动访客端主 MC 代理：监听 `0.0.0.0:0`（兼容 `127.0.0.1` 直连与 MC 局域网发现返回的本机局域网 IP），
/// 收到本机 MC 连接后注入 48 字节 `HMP1` 魔数头并转发到 EasyTier 隧道端口。
pub async fn start_guest_mc_bridge(
    easytier_tunnel_port: u16,
    guest_ip: Ipv4Addr,
    hmac_key: Vec<u8>,
) -> Result<GuestMcBridgeHandle> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .map_err(|e| CoreError::Multiplayer(format!("绑定访客本地 MC 代理端口失败: {e}")))?;
    let local_mc_port = listener
        .local_addr()
        .map_err(|e| CoreError::Multiplayer(format!("获取访客本地端口失败: {e}")))?
        .port();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let hmac_key = Arc::new(hmac_key);

    tokio::spawn(async move {
        info!(
            "访客本地 MC 代理已启动: 0.0.0.0:{local_mc_port} -> 127.0.0.1:{easytier_tunnel_port}"
        );
        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                accept = listener.accept() => {
                    let (mut mc_stream, peer_addr) = match accept {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if !is_local_or_lan_ip(peer_addr, mc_stream.local_addr().ok()) {
                        warn!("访客本地 MC 代理拒绝非本地来源连接: {peer_addr}");
                        continue;
                    }
                    let key = Arc::clone(&hmac_key);
                    tokio::spawn(async move {
                        let _ = mc_stream.set_nodelay(true);
                        let mut tunnel = match tokio::time::timeout(
                            Duration::from_secs(5),
                            TcpStream::connect((Ipv4Addr::LOCALHOST, easytier_tunnel_port)),
                        )
                        .await
                        {
                            Ok(Ok(s)) => s,
                            Ok(Err(e)) => {
                                warn!("访客代理连接 EasyTier 隧道 127.0.0.1:{easytier_tunnel_port} 失败: {e}");
                                return;
                            }
                            Err(_) => {
                                warn!("访客代理连接 EasyTier 隧道 127.0.0.1:{easytier_tunnel_port} 超时");
                                return;
                            }
                        };
                        let _ = tunnel.set_nodelay(true);
                        let header = encode_tcp_magic_header(&key, guest_ip, current_unix_secs());
                        if let Err(e) = tunnel.write_all(&header).await {
                            warn!("访客代理写入 HMP1 魔数头失败: {e}");
                            return;
                        }
                        let _ = tokio::io::copy_bidirectional(&mut mc_stream, &mut tunnel).await;
                    });
                }
            }
        }
    });

    Ok(GuestMcBridgeHandle {
        local_mc_port,
        stop_tx,
    })
}

/// 访客被动离开房间的原因（用于 UI 展示明确提示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestDisconnectReason {
    /// 房主主动关闭房间（收到控制信道 `ROOM_CLOSED` 或信令确认房间已注销）
    HostClosed(String),
    /// 被房主移出/封禁
    Kicked(String),
    /// 房主异常退出或网络失联超时
    HostOffline(String),
}

impl GuestDisconnectReason {
    pub fn into_message(self) -> String {
        match self {
            Self::HostClosed(msg) | Self::Kicked(msg) | Self::HostOffline(msg) => msg,
        }
    }
}

/// 访客房间连接监控与心跳配置参数。
#[derive(Debug, Clone, Copy)]
pub struct GuestMonitorConfig {
    /// 启动 EasyTier 后的首次连接延迟
    pub initial_delay: Duration,
    /// 在线心跳探测周期
    pub heartbeat_interval: Duration,
    /// 单次连接/心跳应答超时
    pub heartbeat_timeout: Duration,
    /// 断线后的重连重试间隔
    pub reconnect_interval: Duration,
    /// 已连上房主后，持续失联多久判定房主异常离线
    pub host_offline_threshold: Duration,
    /// 当 EasyTier 已报告虚拟局域网节点离线时，加速判定的失联阈值
    pub peer_removed_offline_threshold: Duration,
    /// 刚加入房间等待 P2P 打洞建立的初始宽限期
    pub initial_connect_grace: Duration,
    /// 失联期间查询信令房间状态的最小冷却间隔
    pub signaling_check_cooldown: Duration,
}

impl Default for GuestMonitorConfig {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(800),
            heartbeat_interval: Duration::from_secs(3),
            heartbeat_timeout: Duration::from_secs(3),
            reconnect_interval: Duration::from_secs(2),
            host_offline_threshold: Duration::from_secs(12),
            peer_removed_offline_threshold: Duration::from_secs(6),
            initial_connect_grace: Duration::from_secs(30),
            signaling_check_cooldown: Duration::from_secs(4),
        }
    }
}

/// 访客端房间保活与离线监控任务句柄。
pub struct GuestMonitorHandle {
    stop_tx: watch::Sender<bool>,
    disconnect_rx: watch::Receiver<Option<GuestDisconnectReason>>,
}

impl GuestMonitorHandle {
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    pub fn disconnect_receiver(&self) -> watch::Receiver<Option<GuestDisconnectReason>> {
        self.disconnect_rx.clone()
    }

    pub fn current_disconnect_reason(&self) -> Option<GuestDisconnectReason> {
        self.disconnect_rx.borrow().clone()
    }
}

/// 构造标准 Minecraft SLP Status Ping 字节帧（用于向旧版房主兼容降级探活）。
fn build_guest_slp_probe_frame() -> Vec<u8> {
    let mut hs_body = Vec::with_capacity(32);
    write_varint(&mut hs_body, 0x00);
    write_varint(&mut hs_body, 763);
    let host_bytes = b"hatchy.room";
    write_varint(&mut hs_body, host_bytes.len() as i32);
    hs_body.extend_from_slice(host_bytes);
    hs_body.extend_from_slice(&25565u16.to_be_bytes());
    write_varint(&mut hs_body, 1);

    let mut slp_frame = Vec::with_capacity(hs_body.len() + 8);
    write_varint(&mut slp_frame, hs_body.len() as i32);
    slp_frame.extend_from_slice(&hs_body);
    slp_frame.push(1);
    slp_frame.push(0x00);
    slp_frame
}

/// 通过原有 `HMP1` + MC SLP 执行一次单次探活（仅在兼容不支持 `HMC1` 的旧版房主时使用）。
async fn probe_legacy_host_slp(
    easytier_tunnel_port: u16,
    guest_ip: Ipv4Addr,
    hmac_key: &[u8],
    slp_frame: &[u8],
    timeout: Duration,
) -> bool {
    let Ok(Ok(mut stream)) = tokio::time::timeout(
        timeout,
        TcpStream::connect((Ipv4Addr::LOCALHOST, easytier_tunnel_port)),
    )
    .await
    else {
        return false;
    };
    let _ = stream.set_nodelay(true);
    let header = encode_tcp_magic_header(hmac_key, guest_ip, current_unix_secs());
    if stream.write_all(&header).await.is_err() || stream.write_all(slp_frame).await.is_err() {
        return false;
    }
    let mut drain = [0u8; 64];
    matches!(
        tokio::time::timeout(timeout, stream.read(&mut drain)).await,
        Ok(Ok(n)) if n > 0
    )
}

/// 解析控制帧中的 UTF-8 原因文案，若为空则返回默认提示。
fn decode_ctrl_reason(payload: &[u8], fallback: &str) -> String {
    let text = String::from_utf8_lossy(payload).trim().to_string();
    if text.is_empty() {
        fallback.to_string()
    } else {
        text
    }
}

/// 访客端房间连接监控与保活任务：
/// 1. 优先与房主建立 `HMC1` 长连接控制信道：
///    - 房主正常关闭房间时，毫秒级接收 `ROOM_CLOSED` 广播事件并立即通知退出；
///    - 房主踢出访客时，立即接收 `KICKED` 事件并通知退出；
///    - 每 3 秒发送 `PING` / 等待 `PONG`，同时响应 EasyTier 对等节点离线通知立即加速探测；
/// 2. 房主异常崩溃或断网时：
///    - 心跳超时/重连失败期间结合信令 `/status` 校验与 EasyTier 节点离线状态，
///      一旦确认房间注销或持续失联超时即自动触发退出与资源清理；
/// 3. 若连接到旧版房主（不支持 `HMC1`），自动无缝降级为 `HMP1` SLP 心跳探活。
pub fn spawn_guest_room_monitor(
    easytier_tunnel_port: u16,
    guest_ip: Ipv4Addr,
    hmac_key: Vec<u8>,
    signaling: Option<(SignalingClient, String)>,
    peer_offline_notify: Arc<Notify>,
    peer_removed_count: Arc<AtomicU64>,
    config: GuestMonitorConfig,
) -> GuestMonitorHandle {
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let (disconnect_tx, disconnect_rx) = watch::channel(None);

    tokio::spawn(async move {
        // 等待 EasyTier 初始建连窗口
        tokio::select! {
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    return;
                }
            }
            _ = tokio::time::sleep(config.initial_delay) => {}
        }

        let started_at = Instant::now();
        let slp_frame = build_guest_slp_probe_frame();
        let mut ever_connected = false;
        let mut legacy_slp_mode = false;
        let mut disconnected_since: Option<Instant> = None;
        let mut consecutive_failures: u32 = 0;
        let mut last_signaling_check: Option<Instant> = None;
        let mut baseline_peer_removed = peer_removed_count.load(Ordering::Relaxed);

        loop {
            if *stop_rx.borrow() {
                break;
            }

            if legacy_slp_mode {
                let alive = probe_legacy_host_slp(
                    easytier_tunnel_port,
                    guest_ip,
                    &hmac_key,
                    &slp_frame,
                    config.heartbeat_timeout,
                )
                .await;
                if alive {
                    ever_connected = true;
                    disconnected_since = None;
                    consecutive_failures = 0;
                    baseline_peer_removed = peer_removed_count.load(Ordering::Relaxed);
                    tokio::select! {
                        changed = stop_rx.changed() => {
                            if changed.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                        _ = peer_offline_notify.notified() => {}
                        _ = tokio::time::sleep(config.heartbeat_interval) => {}
                    }
                    continue;
                }
            } else {
                // 尝试建立 HMC1 长连接控制信道
                enum CtrlAttemptOutcome {
                    Disconnected(GuestDisconnectReason),
                    Stopped,
                    /// 曾成功建立并完成过心跳，随后连接断开
                    LostAfterOnline,
                    /// 对端立即关闭且未曾连通过 HMC1，可能是旧版房主
                    ImmediateEofBeforeOnline,
                    /// 连接或首帧握手失败/超时
                    Failed,
                }

                let outcome = async {
                    let Ok(Ok(mut stream)) = tokio::time::timeout(
                        config.heartbeat_timeout,
                        TcpStream::connect((Ipv4Addr::LOCALHOST, easytier_tunnel_port)),
                    )
                    .await
                    else {
                        return CtrlAttemptOutcome::Failed;
                    };
                    let _ = stream.set_nodelay(true);

                    let header = encode_ctrl_magic_header(&hmac_key, guest_ip, current_unix_secs());
                    if stream.write_all(&header).await.is_err()
                        || write_ctrl_frame(&mut stream, CTRL_OP_PING, &[]).await.is_err()
                    {
                        return CtrlAttemptOutcome::Failed;
                    }

                    match tokio::time::timeout(config.heartbeat_timeout, read_ctrl_frame(&mut stream))
                        .await
                    {
                        Ok(Ok((CTRL_OP_PONG, _))) => {
                            // 首次握手成功，进入在线长连接保活循环
                            ever_connected = true;
                            disconnected_since = None;
                            consecutive_failures = 0;
                            baseline_peer_removed = peer_removed_count.load(Ordering::Relaxed);
                            debug!("访客 HMC1 控制信道已建立（tunnel=127.0.0.1:{easytier_tunnel_port}）");

                            let mut awaiting_pong = false;
                            let mut pong_deadline =
                                tokio::time::Instant::now() + config.heartbeat_interval;
                            let mut next_ping =
                                tokio::time::Instant::now() + config.heartbeat_interval;

                            loop {
                                tokio::select! {
                                    changed = stop_rx.changed() => {
                                        if changed.is_err() || *stop_rx.borrow() {
                                            let _ = tokio::time::timeout(
                                                Duration::from_millis(150),
                                                write_ctrl_frame(&mut stream, CTRL_OP_GOODBYE, &[]),
                                            ).await;
                                            let _ = stream.shutdown().await;
                                            return CtrlAttemptOutcome::Stopped;
                                        }
                                    }
                                    _ = peer_offline_notify.notified(), if !awaiting_pong => {
                                        // EasyTier 虚拟局域网节点变动时立即发送一次 PING 探测
                                        if write_ctrl_frame(&mut stream, CTRL_OP_PING, &[]).await.is_err() {
                                            return CtrlAttemptOutcome::LostAfterOnline;
                                        }
                                        awaiting_pong = true;
                                        pong_deadline = tokio::time::Instant::now() + config.heartbeat_timeout;
                                    }
                                    _ = tokio::time::sleep_until(next_ping), if !awaiting_pong => {
                                        if write_ctrl_frame(&mut stream, CTRL_OP_PING, &[]).await.is_err() {
                                            return CtrlAttemptOutcome::LostAfterOnline;
                                        }
                                        awaiting_pong = true;
                                        pong_deadline = tokio::time::Instant::now() + config.heartbeat_timeout;
                                    }
                                    _ = tokio::time::sleep_until(pong_deadline), if awaiting_pong => {
                                        warn!("访客控制信道心跳 PONG 超时");
                                        return CtrlAttemptOutcome::LostAfterOnline;
                                    }
                                    frame = read_ctrl_frame(&mut stream) => {
                                        match frame {
                                            Ok((CTRL_OP_PONG, _)) => {
                                                awaiting_pong = false;
                                                next_ping = tokio::time::Instant::now() + config.heartbeat_interval;
                                            }
                                            Ok((CTRL_OP_ROOM_CLOSED, payload)) => {
                                                let msg = decode_ctrl_reason(&payload, "房主已关闭房间");
                                                info!("收到房主关闭房间通知: {msg}");
                                                return CtrlAttemptOutcome::Disconnected(
                                                    GuestDisconnectReason::HostClosed(msg),
                                                );
                                            }
                                            Ok((CTRL_OP_KICKED, payload)) => {
                                                let msg = decode_ctrl_reason(&payload, "你已被房主移出房间");
                                                info!("收到房主移出通知: {msg}");
                                                return CtrlAttemptOutcome::Disconnected(
                                                    GuestDisconnectReason::Kicked(msg),
                                                );
                                            }
                                            _ => {
                                                warn!("访客控制信道连接已断开");
                                                return CtrlAttemptOutcome::LostAfterOnline;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Ok(Ok((CTRL_OP_ROOM_CLOSED, payload))) => {
                            let msg = decode_ctrl_reason(&payload, "房主已关闭房间");
                            CtrlAttemptOutcome::Disconnected(GuestDisconnectReason::HostClosed(msg))
                        }
                        Ok(Ok((CTRL_OP_KICKED, payload))) => {
                            let msg = decode_ctrl_reason(&payload, "你已被房主移出房间");
                            CtrlAttemptOutcome::Disconnected(GuestDisconnectReason::Kicked(msg))
                        }
                        Ok(Err(_)) if !ever_connected => CtrlAttemptOutcome::ImmediateEofBeforeOnline,
                        _ => CtrlAttemptOutcome::Failed,
                    }
                }
                .await;

                match outcome {
                    CtrlAttemptOutcome::Disconnected(reason) => {
                        let _ = disconnect_tx.send(Some(reason));
                        break;
                    }
                    CtrlAttemptOutcome::Stopped => break,
                    CtrlAttemptOutcome::ImmediateEofBeforeOnline => {
                        // 尝试兼容旧版房主（仅识别 HMP1 + MC SLP）
                        if probe_legacy_host_slp(
                            easytier_tunnel_port,
                            guest_ip,
                            &hmac_key,
                            &slp_frame,
                            config.heartbeat_timeout,
                        )
                        .await
                        {
                            info!("检测到旧版房主协议，切换为 HMP1 SLP 兼容保活模式");
                            legacy_slp_mode = true;
                            ever_connected = true;
                            disconnected_since = None;
                            consecutive_failures = 0;
                            baseline_peer_removed = peer_removed_count.load(Ordering::Relaxed);
                            continue;
                        }
                    }
                    CtrlAttemptOutcome::LostAfterOnline | CtrlAttemptOutcome::Failed => {}
                }
            }

            // 走到这里说明本次探活/连接失败或在线后断连：结合信令状态与超时阈值判断是否退出
            consecutive_failures = consecutive_failures.saturating_add(1);
            let now = Instant::now();
            if ever_connected {
                disconnected_since.get_or_insert(now);
            }

            // 1. 查询信令服务确认房间是否已被注销（带冷却间隔，避免频繁请求）
            if let Some((ref client, ref code)) = signaling {
                let should_check = last_signaling_check
                    .map(|t| now.duration_since(t) >= config.signaling_check_cooldown)
                    .unwrap_or(true);
                if should_check {
                    last_signaling_check = Some(now);
                    if client.check_room_status(code).await == RoomStatusCheck::Closed {
                        info!("信令确认房间 {code} 已关闭，自动退出访客会话");
                        let _ = disconnect_tx.send(Some(GuestDisconnectReason::HostClosed(
                            "房主已关闭房间".to_string(),
                        )));
                        break;
                    }
                }
            }

            // 2. 判断是否超过房主离线超时阈值（EasyTier 报节点移除时加速判定）
            if ever_connected {
                let lost_elapsed = disconnected_since
                    .map(|t| now.duration_since(t))
                    .unwrap_or_default();
                let peer_was_removed =
                    peer_removed_count.load(Ordering::Relaxed) > baseline_peer_removed;
                let threshold = if peer_was_removed && consecutive_failures >= 2 {
                    config.peer_removed_offline_threshold
                } else {
                    config.host_offline_threshold
                };
                if lost_elapsed >= threshold {
                    warn!(
                        "房主失联超过 {} 秒（连续失败 {} 次，EasyTier 节点离线事件={}），自动退出房间",
                        lost_elapsed.as_secs(),
                        consecutive_failures,
                        peer_was_removed
                    );
                    let _ = disconnect_tx.send(Some(GuestDisconnectReason::HostOffline(
                        "与房主失去连接，房主可能已关闭房间或断开网络".to_string(),
                    )));
                    break;
                }
            } else if now.duration_since(started_at) >= config.initial_connect_grace {
                warn!(
                    "加入房间超过 {} 秒仍无法连接房主，自动退出房间",
                    config.initial_connect_grace.as_secs()
                );
                let _ = disconnect_tx.send(Some(GuestDisconnectReason::HostOffline(
                    "连接房主超时，房间可能已关闭或 P2P 直连受限".to_string(),
                )));
                break;
            }

            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                _ = peer_offline_notify.notified() => {}
                _ = tokio::time::sleep(config.reconnect_interval) => {}
            }
        }
    });

    GuestMonitorHandle {
        stop_tx,
        disconnect_rx,
    }
}

/// 访客端附加端口代理句柄。
pub struct GuestExtraBridgeHandle {
    pub spec: ExtraPortSpec,
    pub bound_local_port: u16,
    stop_tx: watch::Sender<bool>,
}

impl GuestExtraBridgeHandle {
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }
}

/// 启动访客端附加端口代理（优先绑定与房主一致的 `service_port`，若冲突则回退随机端口）。
pub async fn start_guest_extra_bridge(
    spec: ExtraPortSpec,
    easytier_tunnel_port: u16,
    guest_ip: Ipv4Addr,
    hmac_key: Vec<u8>,
) -> Result<GuestExtraBridgeHandle> {
    match spec.protocol {
        ExtraPortProtocol::Tcp => {
            let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, spec.service_port)).await
            {
                Ok(l) => l,
                Err(_) => TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
                    .await
                    .map_err(|e| {
                        CoreError::Multiplayer(format!("绑定访客附加 TCP 端口失败: {e}"))
                    })?,
            };
            let bound_local_port = listener
                .local_addr()
                .map_err(|e| CoreError::Multiplayer(format!("读取访客附加端口失败: {e}")))?
                .port();
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let key = Arc::new(hmac_key);

            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        changed = stop_rx.changed() => {
                            if changed.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                        accept = listener.accept() => {
                            let (mut local_s, peer_addr) = match accept {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            if !is_local_or_lan_ip(peer_addr, local_s.local_addr().ok()) {
                                continue;
                            }
                            let key = Arc::clone(&key);
                            tokio::spawn(async move {
                                let Ok(mut tunnel) = TcpStream::connect((Ipv4Addr::LOCALHOST, easytier_tunnel_port)).await else {
                                    return;
                                };
                                let header = encode_tcp_magic_header(&key, guest_ip, current_unix_secs());
                                if tunnel.write_all(&header).await.is_err() {
                                    return;
                                }
                                let _ = tokio::io::copy_bidirectional(&mut local_s, &mut tunnel).await;
                            });
                        }
                    }
                }
            });

            Ok(GuestExtraBridgeHandle {
                spec,
                bound_local_port,
                stop_tx,
            })
        }
        ExtraPortProtocol::Udp => {
            let local_sock = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, spec.service_port)).await
            {
                Ok(s) => s,
                Err(_) => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
                    .await
                    .map_err(|e| {
                        CoreError::Multiplayer(format!("绑定访客附加 UDP 端口失败: {e}"))
                    })?,
            };
            let bound_local_port = local_sock
                .local_addr()
                .map_err(|e| CoreError::Multiplayer(format!("读取访客附加 UDP 端口失败: {e}")))?
                .port();
            let tunnel_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .map_err(|e| CoreError::Multiplayer(format!("绑定访客 UDP 隧道发送口失败: {e}")))?;

            let (stop_tx, mut stop_rx) = watch::channel(false);
            let tunnel_target = SocketAddr::from((Ipv4Addr::LOCALHOST, easytier_tunnel_port));

            tokio::spawn(async move {
                let mut local_buf = [0u8; 2048];
                let mut tunnel_buf = [0u8; 2048];
                let mut last_local_client: Option<SocketAddr> = None;

                loop {
                    tokio::select! {
                        changed = stop_rx.changed() => {
                            if changed.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                        res = local_sock.recv_from(&mut local_buf) => {
                            if let Ok((n, client_addr)) = res {
                                last_local_client = Some(client_addr);
                                let wrapped = wrap_udp_magic_datagram(&hmac_key, guest_ip, &local_buf[..n]);
                                let _ = tunnel_sock.send_to(&wrapped, tunnel_target).await;
                            }
                        }
                        res = tunnel_sock.recv_from(&mut tunnel_buf) => {
                            if let Ok((n, _)) = res
                                && let Some(client_addr) = last_local_client
                                && let Ok((_, payload)) = unwrap_udp_magic_datagram(&hmac_key, &tunnel_buf[..n])
                            {
                                let _ = local_sock.send_to(payload, client_addr).await;
                            }
                        }
                    }
                }
            });

            Ok(GuestExtraBridgeHandle {
                spec,
                bound_local_port,
                stop_tx,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_mc_handshake_frame(protocol: i32, addr: &str, port: u16, next_state: i32) -> Vec<u8> {
        let mut body = Vec::new();
        write_varint(&mut body, 0x00);
        write_varint(&mut body, protocol);
        write_varint(&mut body, addr.len() as i32);
        body.extend_from_slice(addr.as_bytes());
        body.extend_from_slice(&port.to_be_bytes());
        write_varint(&mut body, next_state);

        let mut frame = Vec::new();
        write_varint(&mut frame, body.len() as i32);
        frame.extend_from_slice(&body);
        frame
    }

    fn build_mc_login_start_frame(username: &str) -> Vec<u8> {
        let mut body = Vec::new();
        write_varint(&mut body, 0x00);
        write_varint(&mut body, username.len() as i32);
        body.extend_from_slice(username.as_bytes());
        let mut frame = Vec::new();
        write_varint(&mut frame, body.len() as i32);
        frame.extend_from_slice(&body);
        frame
    }

    #[test]
    fn tcp_and_udp_magic_header_verification() {
        let key = b"super-secret-room-key-256bit";
        let guest = Ipv4Addr::new(10, 144, 144, 7);
        let now = 1_750_000_000;

        let hdr = encode_tcp_magic_header(key, guest, now);
        assert_eq!(verify_tcp_magic_header(key, &hdr, now + 10), Ok(guest));
        assert!(verify_tcp_magic_header(b"wrong-key", &hdr, now).is_err());
        assert!(verify_tcp_magic_header(key, &hdr, now + 500).is_err());

        let udp = wrap_udp_magic_datagram(key, guest, b"opus-voice-frame");
        let (ip, payload) = unwrap_udp_magic_datagram(key, &udp).expect("UDP 魔数应校验通过");
        assert_eq!(ip, guest);
        assert_eq!(payload, b"opus-voice-frame");
        assert!(unwrap_udp_magic_datagram(b"wrong", &udp).is_err());
    }

    #[test]
    fn extra_ports_validation_enforces_limit_and_range() {
        assert!(validate_extra_ports(&[]).is_ok());
        assert!(
            validate_extra_ports(&[
                ExtraPortSpec {
                    protocol: ExtraPortProtocol::Udp,
                    service_port: 24454,
                },
                ExtraPortSpec {
                    protocol: ExtraPortProtocol::Tcp,
                    service_port: 8100,
                },
            ])
            .is_ok()
        );
        // 超过 2 个端口应拒绝
        assert!(
            validate_extra_ports(&[
                ExtraPortSpec {
                    protocol: ExtraPortProtocol::Udp,
                    service_port: 24454,
                },
                ExtraPortSpec {
                    protocol: ExtraPortProtocol::Tcp,
                    service_port: 8100,
                },
                ExtraPortSpec {
                    protocol: ExtraPortProtocol::Tcp,
                    service_port: 8101,
                },
            ])
            .is_err()
        );
        // 特权端口 <1024 应拒绝
        assert!(
            validate_extra_ports(&[ExtraPortSpec {
                protocol: ExtraPortProtocol::Tcp,
                service_port: 22,
            }])
            .is_err()
        );
    }

    #[tokio::test]
    async fn host_mc_guard_blocks_raw_and_non_mc_and_allows_valid_mc() {
        // 启动一个模拟本地 Minecraft 服务器（回显收到的所有字节）
        let fake_mc = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let fake_mc_port = fake_mc.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = fake_mc.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    if let Ok(n) = s.read(&mut buf).await {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                });
            }
        });

        let key = b"room-hmac-key-test".to_vec();
        let hub = HostGuardHub::new(key.clone(), 4);
        let guard = start_host_mc_guard(fake_mc_port, Arc::clone(&hub))
            .await
            .unwrap();

        // 1. 模拟普通 EasyTier 客户端直接发送 HTTP 请求（无 HMP1 魔数）→ 应被立即拦截
        {
            let mut raw = TcpStream::connect((Ipv4Addr::LOCALHOST, guard.guard_port))
                .await
                .unwrap();
            let _ = raw.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
            let mut resp = [0u8; 16];
            let n = raw.read(&mut resp).await.unwrap_or(0);
            assert_eq!(n, 0, "无魔数的 HTTP 连接必须被直接关闭");
        }

        // 2. 模拟带合法 HMP1 魔数但发送 SSH 流量 → 应在 L3 MC Handshake 校验层被拦截
        {
            let mut ssh = TcpStream::connect((Ipv4Addr::LOCALHOST, guard.guard_port))
                .await
                .unwrap();
            let hdr =
                encode_tcp_magic_header(&key, Ipv4Addr::new(10, 144, 144, 2), current_unix_secs());
            ssh.write_all(&hdr).await.unwrap();
            ssh.write_all(b"SSH-2.0-OpenSSH_9.0\r\n").await.unwrap();
            let mut resp = [0u8; 16];
            let n = ssh.read(&mut resp).await.unwrap_or(0);
            assert_eq!(n, 0, "伪装魔数的 SSH 流量必须被 MC 守卫拦截");
        }

        // 3. 模拟合法访客通过 GuestMcBridge 发送 MC Handshake + Login Start → 应放行并记录玩家名
        let guest_ip = Ipv4Addr::new(10, 144, 144, 3);
        let bridge = start_guest_mc_bridge(guard.guard_port, guest_ip, key.clone())
            .await
            .unwrap();
        {
            let mut mc = TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.local_mc_port))
                .await
                .unwrap();
            let mut payload = build_mc_handshake_frame(767, "127.0.0.1", 25565, 2);
            payload.extend_from_slice(&build_mc_login_start_frame("Steve"));
            mc.write_all(&payload).await.unwrap();

            let mut echoed = vec![0u8; payload.len()];
            mc.read_exact(&mut echoed).await.unwrap();
            assert_eq!(echoed, payload, "合法 MC 流量应完整透传");

            // 此时该访客应处于活跃 MC 会话中
            assert!(hub.has_active_mc_session(guest_ip));
            let snap = hub.snapshot();
            assert!(snap.blocked_connections >= 2);
            assert_eq!(snap.connected_peers.len(), 1);
            assert_eq!(snap.connected_peers[0].player_name, "Steve");
        }

        bridge.stop();
        guard.stop();
    }

    #[tokio::test]
    async fn probe_slp_rejects_non_mc_server() {
        let http_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = http_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = http_listener.accept().await {
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\nhello").await;
            }
        });
        assert!(probe_minecraft_slp(port).await.is_err());
    }

    #[tokio::test]
    async fn extra_udp_guard_requires_active_mc_session() {
        // 模拟本地语音模组 UDP 端口（收到即回显）
        let fake_voice = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let voice_port = fake_voice.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((n, src)) = fake_voice.recv_from(&mut buf).await {
                let _ = fake_voice.send_to(&buf[..n], src).await;
            }
        });

        let key = b"voice-room-key".to_vec();
        let hub = HostGuardHub::new(key.clone(), 4);
        let extra = start_host_extra_port_guard(
            ExtraPortSpec {
                protocol: ExtraPortProtocol::Udp,
                service_port: voice_port,
            },
            Arc::clone(&hub),
        )
        .await
        .unwrap();

        let guest_ip = Ipv4Addr::new(10, 144, 144, 9);
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let guard_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, extra.guard_port));

        // 未建立 MC 会话前发送合法 HMV1 包 → 必须被活跃 MC 门禁丢弃
        let pkt = wrap_udp_magic_datagram(&key, guest_ip, b"hello-voice");
        client.send_to(&pkt, guard_addr).await.unwrap();
        let mut rbuf = [0u8; 512];
        let timeout_res =
            tokio::time::timeout(Duration::from_millis(200), client.recv_from(&mut rbuf)).await;
        assert!(
            timeout_res.is_err(),
            "未进入 MC 游戏的访客不得使用附加 UDP 端口"
        );

        // 注册活跃 MC 会话后再发 → 应正常收到语音回包
        hub.register_mc_session(guest_ip, Some("Alex".into()));
        client.send_to(&pkt, guard_addr).await.unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut rbuf))
            .await
            .expect("活跃 MC 玩家应收到语音回包")
            .unwrap();
        let (resp_ip, resp_payload) = unwrap_udp_magic_datagram(&key, &rbuf[..n]).unwrap();
        assert_eq!(resp_ip, guest_ip);
        assert_eq!(resp_payload, b"hello-voice");

        extra.stop();
    }

    #[tokio::test]
    async fn host_room_close_notifies_guest_immediately() {
        let key = b"ctrl-close-room-key".to_vec();
        let hub = HostGuardHub::new(key.clone(), 4);
        let guard = start_host_mc_guard(1, Arc::clone(&hub)).await.unwrap();

        let guest_ip = Ipv4Addr::new(10, 144, 144, 5);
        let peer_notify = Arc::new(Notify::new());
        let peer_removed = Arc::new(AtomicU64::new(0));
        let monitor = spawn_guest_room_monitor(
            guard.guard_port,
            guest_ip,
            key,
            None,
            peer_notify,
            peer_removed,
            GuestMonitorConfig {
                initial_delay: Duration::from_millis(20),
                heartbeat_interval: Duration::from_millis(200),
                heartbeat_timeout: Duration::from_secs(1),
                reconnect_interval: Duration::from_millis(100),
                host_offline_threshold: Duration::from_secs(3),
                peer_removed_offline_threshold: Duration::from_secs(1),
                initial_connect_grace: Duration::from_secs(3),
                signaling_check_cooldown: Duration::from_secs(1),
            },
        );

        // 等待访客控制信道上线（房主侧可观测到在线访客）
        let mut online = false;
        for _ in 0..30 {
            if hub
                .snapshot()
                .connected_peers
                .iter()
                .any(|p| p.guest_ip == guest_ip)
            {
                online = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(online, "访客应通过 HMC1 控制信道在房主侧自动签到上线");

        // 房主主动关闭房间并广播关闭通知
        let mut disconnect_rx = monitor.disconnect_receiver();
        hub.notify_room_closed("房主已关闭房间");
        hub.wait_ctrl_clients_drained(Duration::from_millis(400))
            .await;

        tokio::time::timeout(Duration::from_secs(1), disconnect_rx.changed())
            .await
            .expect("访客应在 1 秒内收到房主关房通知")
            .unwrap();
        assert_eq!(
            disconnect_rx.borrow().clone(),
            Some(GuestDisconnectReason::HostClosed("房主已关闭房间".into()))
        );

        monitor.stop();
        guard.stop();
    }

    #[tokio::test]
    async fn host_crash_detected_by_guest_heartbeat_timeout() {
        let guest_ip = Ipv4Addr::new(10, 144, 144, 6);
        let key = b"ctrl-crash-room-key".to_vec();

        // 模拟房主接受 HMC1 握手回复一次 PONG 后进程异常崩溃（无 ROOM_CLOSED 帧直接断连且不再监听）
        let crash_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let crash_port = crash_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = crash_listener.accept().await {
                let mut hdr = [0u8; HMC_CTRL_HEADER_LEN];
                if s.read_exact(&mut hdr).await.is_ok() && read_ctrl_frame(&mut s).await.is_ok() {
                    let _ = write_ctrl_frame(&mut s, CTRL_OP_PONG, &[]).await;
                    tokio::time::sleep(Duration::from_millis(60)).await;
                }
            }
        });

        let peer_notify = Arc::new(Notify::new());
        let peer_removed = Arc::new(AtomicU64::new(0));
        let monitor = spawn_guest_room_monitor(
            crash_port,
            guest_ip,
            key,
            None,
            Arc::clone(&peer_notify),
            Arc::clone(&peer_removed),
            GuestMonitorConfig {
                initial_delay: Duration::from_millis(10),
                heartbeat_interval: Duration::from_millis(100),
                heartbeat_timeout: Duration::from_millis(200),
                reconnect_interval: Duration::from_millis(60),
                host_offline_threshold: Duration::from_millis(450),
                peer_removed_offline_threshold: Duration::from_millis(150),
                initial_connect_grace: Duration::from_secs(2),
                signaling_check_cooldown: Duration::from_secs(1),
            },
        );
        let mut rx = monitor.disconnect_receiver();

        // 模拟 EasyTier 随后上报虚拟局域网节点离线事件，加速访客检出房主掉线
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            peer_removed.fetch_add(1, Ordering::Relaxed);
            peer_notify.notify_waiters();
        });

        tokio::time::timeout(Duration::from_secs(2), rx.changed())
            .await
            .expect("房主异常崩溃后，访客应在超时后自动检出离线")
            .unwrap();
        assert!(matches!(
            rx.borrow().clone(),
            Some(GuestDisconnectReason::HostOffline(_))
        ));
        monitor.stop();
    }

    #[tokio::test]
    async fn guest_exits_when_signaling_reports_room_closed() {
        // 启动一个轻量本地 HTTP 模拟信令服务，对 /status 返回 404 ROOM_NOT_FOUND
        let mock_worker = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let worker_port = mock_worker.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = mock_worker.accept().await {
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req).await;
                let body = r#"{"error":"房间不存在或已关闭","code":"ROOM_NOT_FOUND"}"#;
                let resp = format!(
                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        // 预留一个无人监听的本地端口，确保访客隧道连接必然失败并触发信令状态确认
        let unused_port = {
            let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            l.local_addr().unwrap().port()
        };
        let signaling =
            SignalingClient::new(Some(&format!("http://127.0.0.1:{worker_port}"))).unwrap();

        let monitor = spawn_guest_room_monitor(
            unused_port,
            Ipv4Addr::new(10, 144, 144, 10),
            b"signaling-closed-key".to_vec(),
            Some((signaling, "ABC234".to_string())),
            Arc::new(Notify::new()),
            Arc::new(AtomicU64::new(0)),
            GuestMonitorConfig {
                initial_delay: Duration::from_millis(10),
                heartbeat_interval: Duration::from_millis(200),
                heartbeat_timeout: Duration::from_millis(200),
                reconnect_interval: Duration::from_millis(100),
                host_offline_threshold: Duration::from_secs(10),
                peer_removed_offline_threshold: Duration::from_secs(5),
                initial_connect_grace: Duration::from_secs(10),
                signaling_check_cooldown: Duration::from_millis(50),
            },
        );
        let mut rx = monitor.disconnect_receiver();
        tokio::time::timeout(Duration::from_secs(2), rx.changed())
            .await
            .expect("信令返回 ROOM_NOT_FOUND 后访客应立即退出房间")
            .unwrap();
        assert_eq!(
            rx.borrow().clone(),
            Some(GuestDisconnectReason::HostClosed("房主已关闭房间".into()))
        );
        monitor.stop();
    }

    #[tokio::test]
    async fn host_kick_notifies_guest_immediately() {
        let key = b"ctrl-kick-room-key".to_vec();
        let hub = HostGuardHub::new(key.clone(), 4);
        let guard = start_host_mc_guard(1, Arc::clone(&hub)).await.unwrap();

        let guest_ip = Ipv4Addr::new(10, 144, 144, 8);
        let monitor = spawn_guest_room_monitor(
            guard.guard_port,
            guest_ip,
            key,
            None,
            Arc::new(Notify::new()),
            Arc::new(AtomicU64::new(0)),
            GuestMonitorConfig {
                initial_delay: Duration::from_millis(20),
                heartbeat_interval: Duration::from_millis(200),
                heartbeat_timeout: Duration::from_secs(1),
                reconnect_interval: Duration::from_millis(100),
                host_offline_threshold: Duration::from_secs(3),
                peer_removed_offline_threshold: Duration::from_secs(1),
                initial_connect_grace: Duration::from_secs(3),
                signaling_check_cooldown: Duration::from_secs(1),
            },
        );

        for _ in 0..30 {
            if hub
                .snapshot()
                .connected_peers
                .iter()
                .any(|p| p.guest_ip == guest_ip)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            hub.snapshot()
                .connected_peers
                .iter()
                .any(|p| p.guest_ip == guest_ip)
        );

        let mut rx = monitor.disconnect_receiver();
        hub.kick_and_ban(guest_ip);

        tokio::time::timeout(Duration::from_secs(1), rx.changed())
            .await
            .expect("访客被踢后应立即收到通知")
            .unwrap();
        assert!(matches!(
            rx.borrow().clone(),
            Some(GuestDisconnectReason::Kicked(_))
        ));

        monitor.stop();
        guard.stop();
    }
}
