//! Minecraft Java 版局域网世界自动发现与伪造广播模块（UDP 组播 `224.0.2.60:4445`）。
//!
//! - **房主侧**：监听本机 UDP `4445` 端口并加入组播组 `224.0.2.60`，自动捕获
//!   Minecraft 单人世界点击「对局域网开放」后发出的 `[MOTD]...[/MOTD][AD]<port>[/AD]` 报文。
//! - **访客侧**：后台每 1.5 秒向 `224.0.2.60:4445` 发送合成局域网广播，使访客在
//!   Minecraft「多人游戏」列表底部直接发现远程联机房间，无需手动输入 IP 与端口。

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

use crate::{CoreError, Result};

/// Minecraft Java 版官方局域网发现组播地址。
pub const MC_LAN_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 2, 60);
/// Minecraft Java 版官方局域网发现端口。
pub const MC_LAN_MULTICAST_PORT: u16 = 4445;

/// 探测到的本地 Minecraft 局域网世界信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanWorldInfo {
    /// 世界广播标题（MOTD）
    pub motd: String,
    /// 本机局域网开放 TCP 端口
    pub port: u16,
}

/// 解析 Minecraft 局域网 UDP 广播报文 `[MOTD]...[/MOTD][AD]<port>[/AD]`。
pub fn parse_mc_lan_announcement(payload: &str) -> Option<LanWorldInfo> {
    let motd_start = payload.find("[MOTD]")? + "[MOTD]".len();
    let motd_end = payload[motd_start..].find("[/MOTD]")? + motd_start;
    let motd = payload[motd_start..motd_end].trim().to_string();

    let ad_start = payload.find("[AD]")? + "[AD]".len();
    let ad_end = payload[ad_start..].find("[/AD]")? + ad_start;
    let port_str = payload[ad_start..ad_end].trim();
    let port = port_str.parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }

    Some(LanWorldInfo { motd, port })
}

/// 构造标准 Minecraft 局域网 UDP 广播报文。
pub fn format_mc_lan_announcement(motd: &str, port: u16) -> String {
    let sanitized = motd
        .replace("[MOTD]", "")
        .replace("[/MOTD]", "")
        .replace("[AD]", "")
        .replace("[/AD]", "")
        .trim()
        .to_string();
    let title = if sanitized.is_empty() {
        "Hatchy 联机房间".to_string()
    } else {
        sanitized
    };
    format!("[MOTD]{title}[/MOTD][AD]{port}[/AD]")
}

/// 启动本地 Minecraft 局域网广播监听任务。
///
/// 返回一个停止信号发送端与实时世界列表接收通道；当停止信号触发或接收端被丢弃时自动退出。
pub fn spawn_lan_discovery_listener() -> Result<(
    watch::Sender<bool>,
    mpsc::UnboundedReceiver<Vec<LanWorldInfo>>,
)> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| CoreError::Multiplayer(format!("创建 UDP 组播监听套接字失败: {e}")))?;
    socket
        .set_reuse_address(true)
        .map_err(|e| CoreError::Multiplayer(format!("设置 UDP SO_REUSEADDR 失败: {e}")))?;
    socket
        .set_nonblocking(true)
        .map_err(|e| CoreError::Multiplayer(format!("设置 UDP 非阻塞模式失败: {e}")))?;

    let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MC_LAN_MULTICAST_PORT);
    socket
        .bind(&SocketAddr::V4(bind_addr).into())
        .map_err(|e| CoreError::Multiplayer(format!("绑定 UDP 4445 局域网监听端口失败: {e}")))?;
    if let Err(e) = socket.join_multicast_v4(&MC_LAN_MULTICAST_ADDR, &Ipv4Addr::UNSPECIFIED) {
        warn!("加入 Minecraft 组播组 224.0.2.60 失败（仍尝试接收本机广播）: {e}");
    }

    let std_socket: std::net::UdpSocket = socket.into();
    let udp = UdpSocket::from_std(std_socket)
        .map_err(|e| CoreError::Multiplayer(format!("转换为 Tokio UDP 套接字失败: {e}")))?;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let (worlds_tx, worlds_rx) = mpsc::unbounded_channel();

    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut seen: HashMap<u16, (String, Instant)> = HashMap::new();
        let mut cleanup_tick = tokio::time::interval(Duration::from_secs(2));
        let mut last_snapshot: Vec<LanWorldInfo> = Vec::new();

        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                recv = udp.recv_from(&mut buf) => {
                    match recv {
                        Ok((len, _addr)) => {
                            let text = String::from_utf8_lossy(&buf[..len]);
                            if let Some(info) = parse_mc_lan_announcement(&text) {
                                // 过滤掉 Hatchy 访客自身发出的合成广播，避免自发现死循环
                                if info.motd.starts_with("[Hatchy联机]") {
                                    continue;
                                }
                                seen.insert(info.port, (info.motd, Instant::now()));
                            }
                        }
                        Err(e) => {
                            debug!("局域网监听接收异常: {e}");
                        }
                    }
                }
                _ = cleanup_tick.tick() => {}
            }

            // 超过 6 秒未再收到广播则认为本地局域网世界已关闭
            let now = Instant::now();
            seen.retain(|_, (_, last_seen)| {
                now.duration_since(*last_seen) <= Duration::from_secs(6)
            });

            let mut snapshot: Vec<LanWorldInfo> = seen
                .iter()
                .map(|(&port, (motd, _))| LanWorldInfo {
                    motd: motd.clone(),
                    port,
                })
                .collect();
            snapshot.sort_by_key(|w| w.port);

            if snapshot != last_snapshot {
                last_snapshot = snapshot.clone();
                if worlds_tx.send(snapshot).is_err() {
                    break;
                }
            }
        }
    });

    Ok((stop_tx, worlds_rx))
}

/// 访客端后台任务：每 1.5 秒向本机局域网组播 `224.0.2.60:4445` 广播远程联机房间。
///
/// 返回停止信号句柄；丢弃或发送 `true` 即停止广播。
pub fn spawn_lan_announcement_broadcaster(
    room_name: String,
    local_port: u16,
) -> Result<watch::Sender<bool>> {
    let std_sock = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|e| CoreError::Multiplayer(format!("创建访客局域网广播套接字失败: {e}")))?;
    std_sock
        .set_nonblocking(true)
        .map_err(|e| CoreError::Multiplayer(format!("设置广播套接字非阻塞失败: {e}")))?;
    let _ = std_sock.set_multicast_loop_v4(true);
    let _ = std_sock.set_multicast_ttl_v4(1);

    let udp = UdpSocket::from_std(std_sock)
        .map_err(|e| CoreError::Multiplayer(format!("转换为 Tokio 广播套接字失败: {e}")))?;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let packet = format_mc_lan_announcement(&format!("[Hatchy联机] {room_name}"), local_port);
    let target = SocketAddrV4::new(MC_LAN_MULTICAST_ADDR, MC_LAN_MULTICAST_PORT);

    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(1500));
        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                _ = tick.tick() => {
                    if let Err(e) = udp.send_to(packet.as_bytes(), target).await {
                        debug!("发送访客局域网合成广播失败: {e}");
                    }
                }
            }
        }
    });

    Ok(stop_tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_lan_announcement_roundtrip() {
        let raw = format_mc_lan_announcement("小鸡的生存世界", 54321);
        assert_eq!(raw, "[MOTD]小鸡的生存世界[/MOTD][AD]54321[/AD]");
        let parsed = parse_mc_lan_announcement(&raw).expect("应成功解析合法局域网广播");
        assert_eq!(parsed.motd, "小鸡的生存世界");
        assert_eq!(parsed.port, 54321);
    }

    #[test]
    fn reject_invalid_lan_announcement() {
        assert!(parse_mc_lan_announcement("random text").is_none());
        assert!(parse_mc_lan_announcement("[MOTD]Test[/MOTD][AD]0[/AD]").is_none());
        assert!(parse_mc_lan_announcement("[MOTD]Test[/MOTD][AD]notaport[/AD]").is_none());
    }
}
