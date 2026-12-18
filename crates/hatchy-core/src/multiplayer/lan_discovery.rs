//! Minecraft Java 版局域网世界自动发现与伪造广播模块（IPv4 `224.0.2.60:4445` + IPv6 `[ff75:230::60]:4445` 双栈支持）。
//!
//! 兼容范围：
//! - **原版 / Fabric / Quilt**：标准 `[MOTD]...[/MOTD][AD]<port>[/AD]` 与 IPv4 组播 `224.0.2.60:4445`；
//! - **NeoForge / Forge 双栈网络**（`DualStackUtils`）：
//!   1. 兼容 `[AD]<ipv4>:<port>[/AD]`、`[AD][<ipv6>]:<port>[/AD]`、`[AD]<host>:<port>[/AD]` 等带地址格式；
//!   2. 同时监听 IPv4 组播 `224.0.2.60:4445` 与 IPv6 组播 `[ff75:230::60]:4445`，解决开启 IPv6 后 NeoForge 广播发往 IPv6 组播导致收不到的问题；
//!   3. 多网卡（代理 TUN / 虚拟网卡 / 物理网卡）环境下尽力在回环与默认出口接口均加入组播组。

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

use crate::{CoreError, Result};

/// Minecraft Java 版官方 IPv4 局域网发现组播地址。
pub const MC_LAN_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 2, 60);
/// NeoForge / Forge 双栈（`DualStackUtils`）IPv6 局域网发现组播地址（`FF75:230::60`）。
pub const MC_LAN_MULTICAST_V6_ADDR: Ipv6Addr = Ipv6Addr::new(0xff75, 0x0230, 0, 0, 0, 0, 0, 0x0060);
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

/// 从 `[AD]...[/AD]` 载荷中提取 TCP 端口号。
///
/// 完整兼容：
/// - 原版纯端口：`54321`
/// - NeoForge / Forge IPv4 带地址：`192.168.1.5:54321`、`0.0.0.0:54321`、`127.0.0.1:54321`
/// - NeoForge / Forge IPv6 带括号：`[::1]:54321`、`[fe80::1%12]:54321`、`[240e::1]:54321`
/// - 主机名形式：`localhost:54321`
fn parse_ad_port(raw_ad: &str) -> Option<u16> {
    let trimmed = raw_ad.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 1. 纯端口号（原版 / Fabric）
    if let Ok(port) = trimmed.parse::<u16>() {
        return (port > 0).then_some(port);
    }
    // 2. IPv6 方括号形式 `[addr]:port`
    if let Some(after_bracket) = trimmed.strip_prefix('[')
        && let Some((_, rest)) = after_bracket.split_once("]:")
        && let Ok(port) = rest.trim().parse::<u16>()
    {
        return (port > 0).then_some(port);
    }
    // 3. IPv4 / 主机名形式 `host:port`（取最后一个冒号后段）
    if let Some((_, port_part)) = trimmed.rsplit_once(':')
        && let Ok(port) = port_part.trim().parse::<u16>()
    {
        return (port > 0).then_some(port);
    }
    None
}

/// 解析 Minecraft 局域网 UDP 广播报文 `[MOTD]...[/MOTD][AD]...[/AD]`（兼容原版与 NeoForge/Forge 双栈格式）。
pub fn parse_mc_lan_announcement(payload: &str) -> Option<LanWorldInfo> {
    let motd_start = payload.find("[MOTD]")? + "[MOTD]".len();
    let motd_end = payload[motd_start..].find("[/MOTD]")? + motd_start;
    let motd = payload[motd_start..motd_end].trim().to_string();

    let ad_start = payload.find("[AD]")? + "[AD]".len();
    let ad_end = payload[ad_start..].find("[/AD]")? + ad_start;
    let port = parse_ad_port(&payload[ad_start..ad_end])?;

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

/// 探测本机常见活跃 IPv4 接口地址（默认出口、组播路由出口与回环），用于多网卡环境下尽量完整加入 IPv4 组播组。
fn probe_local_ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut ifaces = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |ip: Ipv4Addr| {
        if seen.insert(ip) {
            ifaces.push(ip);
        }
    };
    push(Ipv4Addr::UNSPECIFIED);
    push(Ipv4Addr::LOCALHOST);

    for probe_target in [
        SocketAddrV4::new(MC_LAN_MULTICAST_ADDR, MC_LAN_MULTICAST_PORT),
        SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 1), 80),
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 80),
        SocketAddrV4::new(Ipv4Addr::new(8, 8, 8, 8), 80),
    ] {
        if let Ok(s) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            && s.connect(probe_target).is_ok()
            && let Ok(SocketAddr::V4(local)) = s.local_addr()
        {
            push(*local.ip());
        }
    }
    ifaces
}

fn bind_ipv4_lan_listener() -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| CoreError::Multiplayer(format!("创建 IPv4 UDP 组播监听套接字失败: {e}")))?;
    socket
        .set_reuse_address(true)
        .map_err(|e| CoreError::Multiplayer(format!("设置 IPv4 UDP SO_REUSEADDR 失败: {e}")))?;
    let _ = socket.set_multicast_loop_v4(true);
    socket
        .set_nonblocking(true)
        .map_err(|e| CoreError::Multiplayer(format!("设置 IPv4 UDP 非阻塞模式失败: {e}")))?;

    let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MC_LAN_MULTICAST_PORT);
    socket
        .bind(&SocketAddr::V4(bind_addr).into())
        .map_err(|e| {
            CoreError::Multiplayer(format!("绑定 IPv4 UDP 4445 局域网监听端口失败: {e}"))
        })?;

    let mut joined_any = false;
    for iface in probe_local_ipv4_interfaces() {
        if socket
            .join_multicast_v4(&MC_LAN_MULTICAST_ADDR, &iface)
            .is_ok()
        {
            joined_any = true;
            debug!(%iface, "已加入 Minecraft IPv4 局域网组播组 224.0.2.60");
        }
    }
    if !joined_any {
        warn!("加入 Minecraft IPv4 组播组 224.0.2.60 失败（仍尝试接收本机广播）");
    }

    let std_socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_socket)
        .map_err(|e| CoreError::Multiplayer(format!("转换为 Tokio IPv4 UDP 套接字失败: {e}")))
}

/// 创建 IPv6 局域网组播监听套接字（专门捕获 NeoForge / Forge `FF75:230::60:4445` 广播；本机无 IPv6 时返回 `None` 不阻断）。
fn try_bind_ipv6_lan_listener() -> Option<UdpSocket> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    let _ = socket.set_only_v6(true);
    socket.set_reuse_address(true).ok()?;
    let _ = socket.set_multicast_loop_v6(true);
    socket.set_nonblocking(true).ok()?;

    let bind_addr = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, MC_LAN_MULTICAST_PORT, 0, 0);
    if let Err(e) = socket.bind(&SocketAddr::V6(bind_addr).into()) {
        debug!("绑定 IPv6 UDP 4445 局域网监听端口失败（将仅使用 IPv4 监听）: {e}");
        return None;
    }

    let mut joined_count = 0usize;
    // 接口索引 0 表示默认接口；遍历 1..=32 覆盖 Windows 多网卡（物理网卡/回环/虚拟网卡）
    for if_idx in 0u32..=32 {
        if socket
            .join_multicast_v6(&MC_LAN_MULTICAST_V6_ADDR, if_idx)
            .is_ok()
        {
            joined_count += 1;
        }
    }
    debug!(
        joined_count,
        "Minecraft IPv6 局域网组播监听已就绪 ([ff75:230::60]:4445)"
    );

    let std_socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_socket).ok()
}

/// 启动本地 Minecraft 局域网广播监听任务（同时监听 IPv4 `224.0.2.60:4445` 与 IPv6 `[ff75:230::60]:4445`）。
///
/// 返回一个停止信号发送端与实时世界列表接收通道；当停止信号触发或接收端被丢弃时自动退出。
pub fn spawn_lan_discovery_listener() -> Result<(
    watch::Sender<bool>,
    mpsc::UnboundedReceiver<Vec<LanWorldInfo>>,
)> {
    let udp_v4 = bind_ipv4_lan_listener()?;
    let udp_v6 = try_bind_ipv6_lan_listener();

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let (worlds_tx, worlds_rx) = mpsc::unbounded_channel();

    tokio::spawn(async move {
        let mut buf_v4 = [0u8; 2048];
        let mut buf_v6 = [0u8; 2048];
        let mut seen: HashMap<u16, (String, Instant)> = HashMap::new();
        let mut cleanup_tick = tokio::time::interval(Duration::from_secs(2));
        let mut last_snapshot: Vec<LanWorldInfo> = Vec::new();

        loop {
            let mut handle_packet = |data: &[u8]| {
                let text = String::from_utf8_lossy(data);
                if let Some(info) = parse_mc_lan_announcement(&text) {
                    // 过滤掉 Hatchy 访客自身发出的合成广播，避免自发现死循环
                    if info.motd.starts_with("[Hatchy联机]") {
                        return;
                    }
                    seen.insert(info.port, (info.motd, Instant::now()));
                }
            };

            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                recv = udp_v4.recv_from(&mut buf_v4) => {
                    match recv {
                        Ok((len, _addr)) => handle_packet(&buf_v4[..len]),
                        Err(e) => debug!("IPv4 局域网监听接收异常: {e}"),
                    }
                }
                recv = async {
                    if let Some(sock) = udp_v6.as_ref() {
                        sock.recv_from(&mut buf_v6).await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    match recv {
                        Ok((len, _addr)) => handle_packet(&buf_v6[..len]),
                        Err(e) => debug!("IPv6 局域网监听接收异常: {e}"),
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

/// 访客端后台任务：每 1.5 秒向本机局域网组播（IPv4 `224.0.2.60:4445` + IPv6 `[ff75:230::60]:4445`）广播远程联机房间。
///
/// 同时兼容原版 / Fabric 客户端与启用了双栈发现的 NeoForge / Forge 客户端。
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

    let udp_v4 = UdpSocket::from_std(std_sock)
        .map_err(|e| CoreError::Multiplayer(format!("转换为 Tokio 广播套接字失败: {e}")))?;

    // 可选 IPv6 广播套接字，供 NeoForge / Forge IPv6 局域网发现线程接收
    let udp_v6 = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))
        .ok()
        .and_then(|s| {
            let _ = s.set_only_v6(true);
            let _ = s.set_multicast_loop_v6(true);
            let _ = s.set_multicast_hops_v6(1);
            s.set_nonblocking(true).ok()?;
            s.bind(&SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)).into())
                .ok()?;
            UdpSocket::from_std(s.into()).ok()
        });

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let packet = format_mc_lan_announcement(&format!("[Hatchy联机] {room_name}"), local_port);
    let target_v4 = SocketAddrV4::new(MC_LAN_MULTICAST_ADDR, MC_LAN_MULTICAST_PORT);
    let target_v6 = SocketAddrV6::new(MC_LAN_MULTICAST_V6_ADDR, MC_LAN_MULTICAST_PORT, 0, 0);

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
                    if let Err(e) = udp_v4.send_to(packet.as_bytes(), target_v4).await {
                        debug!("发送访客 IPv4 局域网合成广播失败: {e}");
                    }
                    if let Some(sock_v6) = udp_v6.as_ref() {
                        let _ = sock_v6.send_to(packet.as_bytes(), target_v6).await;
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
    fn parse_neoforge_and_forge_dual_stack_ad_formats() {
        // NeoForge IPv4 `ip:port`
        let nf_v4 = "[MOTD]Player - 机械动力存档[/MOTD][AD]192.168.1.20:51234[/AD]";
        let parsed_v4 = parse_mc_lan_announcement(nf_v4).expect("应兼容 NeoForge IPv4 host:port");
        assert_eq!(parsed_v4.motd, "Player - 机械动力存档");
        assert_eq!(parsed_v4.port, 51234);

        // NeoForge IPv6 `[ipv6]:port`（含 Windows 作用域 ID `%12`）
        let nf_v6 = "[MOTD]Player - NeoForge[/MOTD][AD][fe80::1a2b:3c4d%12]:60123[/AD]";
        let parsed_v6 = parse_mc_lan_announcement(nf_v6).expect("应兼容 NeoForge IPv6 [addr]:port");
        assert_eq!(parsed_v6.motd, "Player - NeoForge");
        assert_eq!(parsed_v6.port, 60123);

        // 主机名形式
        let host_fmt = "[MOTD]Host[/MOTD][AD]localhost:25565[/AD]";
        assert_eq!(
            parse_mc_lan_announcement(host_fmt),
            Some(LanWorldInfo {
                motd: "Host".into(),
                port: 25565,
            })
        );
    }

    #[test]
    fn reject_invalid_lan_announcement() {
        assert!(parse_mc_lan_announcement("random text").is_none());
        assert!(parse_mc_lan_announcement("[MOTD]Test[/MOTD][AD]0[/AD]").is_none());
        assert!(parse_mc_lan_announcement("[MOTD]Test[/MOTD][AD]127.0.0.1:0[/AD]").is_none());
        assert!(parse_mc_lan_announcement("[MOTD]Test[/MOTD][AD][::1]:0[/AD]").is_none());
        assert!(parse_mc_lan_announcement("[MOTD]Test[/MOTD][AD]notaport[/AD]").is_none());
    }
}
