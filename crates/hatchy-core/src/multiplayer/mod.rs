//! HatchyMCL 内置联机核心引擎（零 GUI 依赖、纯 safe Rust）。
//!
//! 架构分层：
//! - [`signaling`]：独立 Cloudflare Workers + KV 房间信令与公共节点清单客户端
//! - [`easytier`]：单文件压缩内嵌 EasyTier 释放、公共节点测速与 `--no-tun` 沙箱子进程管理
//! - [`mc_guard`]：`HMP1`/`HMV1` 应用层专属魔数+HMAC 认证、MC SLP 探活、主 MC 协议守卫与受控附加端口守卫
//! - [`lan_discovery`]：UDP 组播 `224.0.2.60:4445` 本地局域网世界自动发现与访客合成广播

pub mod easytier;
pub mod firewall;
pub mod lan_discovery;
pub mod mc_guard;
pub mod signaling;

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tracing::{info, warn};

pub use easytier::{easytier_binary_name, resolve_easytier_binary};
pub use firewall::{
    FirewallDirection, FirewallPolicyGuard, FirewallRuleSpec, build_multiplayer_firewall_rules,
};
pub use lan_discovery::{
    LanWorldInfo, format_mc_lan_announcement, parse_mc_lan_announcement,
    spawn_lan_announcement_broadcaster, spawn_lan_discovery_listener,
};
pub use mc_guard::{
    ConnectedPeerInfo, ExtraPortProtocol, ExtraPortSpec, GuestDisconnectReason, HostGuardHub,
    HostGuardMetrics, MAX_EXTRA_PORTS, McServerProbeInfo, probe_minecraft_slp,
    validate_extra_ports,
};
pub use signaling::{
    DEFAULT_SIGNALING_URL, ExtraPortMapping, PublicNodeEntry, RoomStatusCheck, SignalingClient,
    format_room_code_display, normalize_room_code,
};

use crate::multiplayer::easytier::{
    EasyTierProcess, GuestForwardRule, build_guest_easytier_args, build_host_easytier_args,
    reserve_ephemeral_port, select_best_peers,
};
use crate::multiplayer::mc_guard::{
    GuestExtraBridgeHandle, GuestMcBridgeHandle, GuestMonitorConfig, GuestMonitorHandle,
    HostExtraGuardHandle, HostMcGuardHandle, spawn_guest_room_monitor, start_guest_extra_bridge,
    start_guest_mc_bridge, start_host_extra_port_guard, start_host_mc_guard,
};
use crate::multiplayer::signaling::CreateRoomRequest;
use crate::{CoreError, Result};

/// 联机角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiplayerRole {
    Host,
    Guest,
}

/// 开房请求参数。
#[derive(Debug, Clone)]
pub struct HostRoomParams {
    pub local_mc_port: u16,
    pub room_name: String,
    pub max_players: u8,
    pub password: Option<String>,
    /// 高级可选附加模组端口（最多 2 个，强绑定活跃 MC 会话门禁与限速）
    pub extra_ports: Vec<ExtraPortSpec>,
    pub signaling_url: Option<String>,
    pub runtime_dir: PathBuf,
}

/// 访客加房请求参数。
#[derive(Debug, Clone)]
pub struct JoinRoomParams {
    pub room_code: String,
    pub password: Option<String>,
    pub signaling_url: Option<String>,
    pub runtime_dir: PathBuf,
}

/// 当前已建立联机房间的摘要信息（供 UI 展示，不包含任何 EasyTier 密钥）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRoomSummary {
    pub role: MultiplayerRole,
    pub room_code: String,
    pub room_name: String,
    pub mc_version: String,
    pub max_players: u8,
    pub has_password: bool,
    /// 房主为本机 MC 端口；访客为本机 `127.0.0.1:<local_port>` 映射端口
    pub local_connect_port: u16,
    /// 已生效的附加模组端口映射列表 `(protocol, local_port)`
    pub extra_ports: Vec<(ExtraPortProtocol, u16)>,
    /// 优选公共节点 TCP 探活延迟（ms）
    pub peer_rtt_ms: Option<u32>,
}

/// 正在运行的联机会话句柄（房主或访客）。
pub struct ActiveMultiplayerSession {
    pub summary: ActiveRoomSummary,
    inner: SessionInner,
}

enum SessionInner {
    Host {
        signaling: SignalingClient,
        room_code: String,
        host_token: String,
        hub: Arc<HostGuardHub>,
        mc_guard: HostMcGuardHandle,
        extra_guards: Vec<HostExtraGuardHandle>,
        easytier: EasyTierProcess,
        heartbeat_stop: watch::Sender<bool>,
        firewall_guard: Option<FirewallPolicyGuard>,
    },
    Guest {
        mc_bridge: GuestMcBridgeHandle,
        extra_bridges: Vec<GuestExtraBridgeHandle>,
        lan_broadcaster_stop: watch::Sender<bool>,
        room_monitor: GuestMonitorHandle,
        easytier: EasyTierProcess,
        firewall_guard: Option<FirewallPolicyGuard>,
    },
}

impl ActiveMultiplayerSession {
    /// 房主开房全流程：
    /// 1. 校验附加端口（≤2）与内置 EasyTier 运行时；
    /// 2. 强制对房主本地 MC 端口执行 SLP 探活（拒绝非 MC 服务）；
    /// 3. 启动主 MC 守卫与附加端口守卫；
    /// 4. 向 Cloudflare Worker 申请房间码与临时密钥；
    /// 5. 并发测速选出最优公共节点并启动 `--no-tun` EasyTier 子进程与 30s 心跳任务。
    pub async fn start_host(params: HostRoomParams) -> Result<Self> {
        validate_extra_ports(&params.extra_ports)?;
        let et_bin = resolve_easytier_binary(&params.runtime_dir)?;

        // 开房前本地 SLP 探活校验，确保目标端口确实是正在运行的 Minecraft 服务器。
        // 服务端刚打印 Done 时首轮 tick 可能尚未构建完 ServerStatus（此时会瞬态关闭连接导致读取包长度失败），
        // 对瞬态连接/空响应错误进行短退避重试，避免「自动开启联机」撞上就绪窗口。
        let probe = probe_minecraft_slp_with_retry(params.local_mc_port).await?;
        info!(
            "本地 MC SLP 探活通过: {} (protocol {})",
            probe.version_name, probe.protocol
        );

        let room_name = if params.room_name.trim().is_empty() {
            probe.motd.clone()
        } else {
            params.room_name.trim().to_string()
        };

        // 1. 先启动守卫拿到系统分配的真实 guard_port（初始密钥为空，拒绝所有连接，且此时 EasyTier 尚未启动，零 TOCTOU 窗口）

        let hub = HostGuardHub::new(Vec::new(), usize::from(params.max_players));
        let mc_guard = start_host_mc_guard(params.local_mc_port, Arc::clone(&hub)).await?;

        let mut extra_guards = Vec::with_capacity(params.extra_ports.len());
        let mut extra_mappings = Vec::with_capacity(params.extra_ports.len());
        let mut tcp_whitelist = vec![mc_guard.guard_port];
        let mut udp_whitelist = Vec::new();

        for spec in &params.extra_ports {
            let guard = start_host_extra_port_guard(*spec, Arc::clone(&hub)).await?;
            match spec.protocol {
                ExtraPortProtocol::Tcp => tcp_whitelist.push(guard.guard_port),
                ExtraPortProtocol::Udp => udp_whitelist.push(guard.guard_port),
            }
            extra_mappings.push(ExtraPortMapping {
                protocol: spec.protocol,
                service_port: spec.service_port,
                guard_port: guard.guard_port,
            });
            extra_guards.push(guard);
        }

        let signaling = SignalingClient::new(params.signaling_url.as_deref())?;
        let created = match signaling
            .create_room(&CreateRoomRequest {
                room_name: room_name.clone(),
                mc_version: probe.version_name.clone(),
                host_guard_port: mc_guard.guard_port,
                extra_ports: extra_mappings.clone(),
                max_players: params.max_players,
                password: params.password.filter(|s| !s.trim().is_empty()),
            })
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                mc_guard.stop();
                for g in &extra_guards {
                    g.stop();
                }
                return Err(e);
            }
        };

        // 注入 Worker 下发的 256-bit 房间级魔数 HMAC 密钥（此时 EasyTier 尚未拉起，零窗口期）
        hub.set_hmac_key(created.tunnel_hmac_key.as_bytes().to_vec());

        let host_ip: Ipv4Addr = created
            .host_ip
            .parse()
            .map_err(|_| CoreError::Multiplayer("信令返回的房主虚拟 IP 无效".into()))?;
        let (peers, best_rtt) = select_best_peers(&created.public_nodes, 4).await;
        let rpc_port = reserve_ephemeral_port(ExtraPortProtocol::Tcp)?;
        let listener_tcp = reserve_ephemeral_port(ExtraPortProtocol::Tcp)?;
        let listener_udp = reserve_ephemeral_port(ExtraPortProtocol::Udp)?;
        let et_args = build_host_easytier_args(
            &created.network_name,
            &created.network_secret,
            host_ip,
            rpc_port,
            listener_tcp,
            listener_udp,
            &tcp_whitelist,
            &udp_whitelist,
            &peers,
        );
        // 4.5 在拉起 EasyTier 前尽力配置系统防火墙策略（放行启动器流量、EasyTier 流量与 ICMPv4 ping）
        let firewall_guard = FirewallPolicyGuard::acquire(&et_bin).await;
        let easytier = match EasyTierProcess::spawn(&et_bin, &et_args) {
            Ok(p) => p,
            Err(e) => {
                firewall_guard.release().await;
                let _ = signaling
                    .close_room(&created.room_code, &created.host_token)
                    .await;
                mc_guard.stop();
                for g in &extra_guards {
                    g.stop();
                }
                return Err(e);
            }
        };

        // 启动房主后台心跳续期任务（默认每 30 秒续期一次，避免 KV 房间过期）
        let (hb_stop_tx, mut hb_stop_rx) = watch::channel(false);
        let hb_client = signaling.clone();
        let hb_code = created.room_code.clone();
        let hb_token = created.host_token.clone();
        let hb_hub = Arc::clone(&hub);
        let hb_interval = created.heartbeat_interval_secs.clamp(15, 45);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(hb_interval));
            tick.tick().await; // 跳过首次立即触发
            loop {
                tokio::select! {
                    changed = hb_stop_rx.changed() => {
                        if changed.is_err() || *hb_stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        let online = hb_hub.snapshot().connected_peers.len();
                        if let Err(e) = hb_client.heartbeat(&hb_code, &hb_token, online).await {
                            warn!("房主心跳续期异常: {e}");
                        }
                    }
                }
            }
        });

        let summary = ActiveRoomSummary {
            role: MultiplayerRole::Host,
            room_code: created.room_code.clone(),
            room_name: created.room_name,
            mc_version: created.mc_version,
            max_players: created.max_players,
            has_password: created.has_password,
            local_connect_port: params.local_mc_port,
            extra_ports: extra_mappings
                .iter()
                .map(|m| (m.protocol, m.service_port))
                .collect(),
            peer_rtt_ms: best_rtt,
        };

        Ok(Self {
            summary,
            inner: SessionInner::Host {
                signaling,
                room_code: created.room_code,
                host_token: created.host_token,
                hub,
                mc_guard,
                extra_guards,
                easytier,
                heartbeat_stop: hb_stop_tx,
                firewall_guard: Some(firewall_guard),
            },
        })
    }

    /// 访客加房全流程：
    /// 1. 校验内置 EasyTier 运行时并向 Cloudflare Worker 凭房间码换取临时凭证；
    /// 2. 分配隧道回环端口并启动访客端魔数封包代理（主 MC 端口 + 最多 2 个附加端口）；
    /// 3. 并发测速择优公共节点并启动 `--no-tun` EasyTier 单向转发子进程；
    /// 4. 启动 UDP 4445 局域网合成广播，让访客 Minecraft 多人界面自动发现房间。
    pub async fn start_guest(params: JoinRoomParams) -> Result<Self> {
        let et_bin = resolve_easytier_binary(&params.runtime_dir)?;
        let signaling = SignalingClient::new(params.signaling_url.as_deref())?;
        let joined = signaling
            .join_room(&params.room_code, params.password.as_deref())
            .await?;

        let host_ip: Ipv4Addr = joined
            .host_ip
            .parse()
            .map_err(|_| CoreError::Multiplayer("信令返回的房主虚拟 IP 无效".into()))?;
        let guest_ip: Ipv4Addr = joined
            .guest_ip
            .parse()
            .map_err(|_| CoreError::Multiplayer("信令分配的访客虚拟 IP 无效".into()))?;
        let hmac_key = joined.tunnel_hmac_key.as_bytes().to_vec();

        // 1. 分配主 MC 隧道端口 + 最多 2 个附加端口隧道
        let main_tunnel_port = reserve_ephemeral_port(ExtraPortProtocol::Tcp)?;
        let mut forwards = vec![GuestForwardRule {
            protocol: ExtraPortProtocol::Tcp,
            local_tunnel_port: main_tunnel_port,
            host_guard_port: joined.host_guard_port,
        }];

        let mut extra_plans = Vec::new();
        for mapping in joined.extra_ports.iter().take(MAX_EXTRA_PORTS) {
            let tunnel_port = reserve_ephemeral_port(mapping.protocol)?;
            forwards.push(GuestForwardRule {
                protocol: mapping.protocol,
                local_tunnel_port: tunnel_port,
                host_guard_port: mapping.guard_port,
            });
            extra_plans.push((
                ExtraPortSpec {
                    protocol: mapping.protocol,
                    service_port: mapping.service_port,
                },
                tunnel_port,
            ));
        }

        // 2. 配置系统防火墙放行策略并启动受限 EasyTier 访客子进程
        let (peers, best_rtt) = select_best_peers(&joined.public_nodes, 4).await;
        let rpc_port = reserve_ephemeral_port(ExtraPortProtocol::Tcp)?;
        let listener_tcp = reserve_ephemeral_port(ExtraPortProtocol::Tcp)?;
        let listener_udp = reserve_ephemeral_port(ExtraPortProtocol::Udp)?;
        let et_args = build_guest_easytier_args(
            &joined.network_name,
            &joined.network_secret,
            guest_ip,
            host_ip,
            rpc_port,
            listener_tcp,
            listener_udp,
            &forwards,
            &peers,
        );
        let firewall_guard = FirewallPolicyGuard::acquire(&et_bin).await;
        let easytier = match EasyTierProcess::spawn(&et_bin, &et_args) {
            Ok(p) => p,
            Err(e) => {
                firewall_guard.release().await;
                return Err(e);
            }
        };

        // 3. 启动主 MC 代理与附加端口代理（自动注入 HMP1 / HMV1 魔数头）
        let mc_bridge =
            match start_guest_mc_bridge(main_tunnel_port, guest_ip, hmac_key.clone()).await {
                Ok(b) => b,
                Err(e) => {
                    let mut et = easytier;
                    et.stop().await;
                    firewall_guard.release().await;
                    return Err(e);
                }
            };
        let mut extra_bridges: Vec<GuestExtraBridgeHandle> = Vec::new();
        let mut extra_summary = Vec::new();
        for (spec, tunnel_port) in extra_plans {
            let bridge =
                match start_guest_extra_bridge(spec, tunnel_port, guest_ip, hmac_key.clone()).await
                {
                    Ok(b) => b,
                    Err(e) => {
                        mc_bridge.stop();
                        for b in &extra_bridges {
                            b.stop();
                        }
                        let mut et = easytier;
                        et.stop().await;
                        firewall_guard.release().await;
                        return Err(e);
                    }
                };
            extra_summary.push((spec.protocol, bridge.bound_local_port));
            extra_bridges.push(bridge);
        }

        // 4. 启动访客局域网合成广播 + HMC1 控制信道/离线监控任务（实时响应房主关房广播与异常离线检测）
        let lan_broadcaster_stop = match spawn_lan_announcement_broadcaster(
            joined.room_name.clone(),
            mc_bridge.local_mc_port,
        ) {
            Ok(tx) => tx,
            Err(e) => {
                mc_bridge.stop();
                for b in &extra_bridges {
                    b.stop();
                }
                let mut et = easytier;
                et.stop().await;
                firewall_guard.release().await;
                return Err(e);
            }
        };
        let room_monitor = spawn_guest_room_monitor(
            main_tunnel_port,
            guest_ip,
            hmac_key,
            Some((signaling, joined.room_code.clone())),
            easytier.peer_offline_notify(),
            easytier.peer_removed_count(),
            GuestMonitorConfig::default(),
        );

        let summary = ActiveRoomSummary {
            role: MultiplayerRole::Guest,
            room_code: joined.room_code,
            room_name: joined.room_name,
            mc_version: joined.mc_version,
            max_players: joined.max_players,
            has_password: params.password.as_deref().is_some_and(|s| !s.is_empty()),
            local_connect_port: mc_bridge.local_mc_port,
            extra_ports: extra_summary,
            peer_rtt_ms: best_rtt,
        };

        Ok(Self {
            summary,
            inner: SessionInner::Guest {
                mc_bridge,
                extra_bridges,
                lan_broadcaster_stop,
                room_monitor,
                easytier,
                firewall_guard: Some(firewall_guard),
            },
        })
    }

    /// 若当前为房主会话，返回绑定的本机 Minecraft 端口（用于后台检测游戏世界是否已关闭）。
    pub fn host_local_mc_port(&self) -> Option<u16> {
        match self.summary.role {
            MultiplayerRole::Host => Some(self.summary.local_connect_port),
            MultiplayerRole::Guest => None,
        }
    }

    /// 房主端获取实时守卫指标（在线玩家列表、拦截非法连接数）。
    pub fn host_metrics(&self) -> Option<HostGuardMetrics> {
        match &self.inner {
            SessionInner::Host { hub, .. } => Some(hub.snapshot()),
            SessionInner::Guest { .. } => None,
        }
    }

    /// 房主踢出并拉黑指定访客虚拟 IP。
    pub fn kick_peer(&self, guest_ip: Ipv4Addr) -> bool {
        match &self.inner {
            SessionInner::Host { hub, .. } => {
                hub.kick_and_ban(guest_ip);
                true
            }
            SessionInner::Guest { .. } => false,
        }
    }

    /// 若当前为访客会话，返回被动断线/房主关房事件接收通道（供上层零延迟响应自动退房）。
    pub fn guest_disconnect_receiver(
        &self,
    ) -> Option<watch::Receiver<Option<GuestDisconnectReason>>> {
        match &self.inner {
            SessionInner::Guest { room_monitor, .. } => Some(room_monitor.disconnect_receiver()),
            SessionInner::Host { .. } => None,
        }
    }

    /// 若当前访客会话已检测到房主关闭房间、被踢或失联，返回对应的原因。
    pub fn guest_disconnect_reason(&self) -> Option<GuestDisconnectReason> {
        match &self.inner {
            SessionInner::Guest { room_monitor, .. } => room_monitor.current_disconnect_reason(),
            SessionInner::Host { .. } => None,
        }
    }

    /// 检查底层 EasyTier 子进程是否发生异常退出。
    pub fn check_process_health(&mut self) -> Option<String> {
        match &mut self.inner {
            SessionInner::Host { easytier, .. } | SessionInner::Guest { easytier, .. } => {
                easytier.try_wait_exited()
            }
        }
    }

    /// 关闭联机会话（房主默认广播“房主已关闭房间”通知给所有在线访客）。
    pub async fn shutdown(self) {
        self.shutdown_with_reason("房主已关闭房间").await;
    }

    /// 关闭联机会话并指定房主关房通知文案：
    /// 1. 房主先通过 `HMC1` 控制信道向所有在线访客广播“房间已关闭”并短暂等待发出；
    /// 2. 停止心跳/守卫/代理/广播与 EasyTier 子进程；
    /// 3. 注销 Worker 房间并释放本进程动态添加的临时防火墙规则。
    pub async fn shutdown_with_reason(mut self, host_close_reason: &str) {
        match &mut self.inner {
            SessionInner::Host {
                signaling,
                room_code,
                host_token,
                hub,
                mc_guard,
                extra_guards,
                easytier,
                heartbeat_stop,
                firewall_guard,
            } => {
                let _ = heartbeat_stop.send(true);
                // 优先广播关闭事件给所有已连接访客，待发送完成（或最多 350ms）后再断开隧道
                hub.notify_room_closed(host_close_reason);
                hub.wait_ctrl_clients_drained(Duration::from_millis(350))
                    .await;
                mc_guard.stop();
                for g in extra_guards.iter() {
                    g.stop();
                }
                easytier.stop().await;
                let _ = signaling.close_room(room_code, host_token).await;
                if let Some(fw) = firewall_guard.take() {
                    fw.release().await;
                }
                info!(
                    "房主联机房间 {} 已关闭（通知原因：{}）",
                    room_code, host_close_reason
                );
            }
            SessionInner::Guest {
                mc_bridge,
                extra_bridges,
                lan_broadcaster_stop,
                room_monitor,
                easytier,
                firewall_guard,
            } => {
                let _ = lan_broadcaster_stop.send(true);
                room_monitor.stop();
                // 给控制信道短暂时间发出 GOODBYE（若仍连通）
                tokio::time::sleep(Duration::from_millis(40)).await;
                mc_bridge.stop();
                for b in extra_bridges.iter() {
                    b.stop();
                }
                easytier.stop().await;
                if let Some(fw) = firewall_guard.take() {
                    fw.release().await;
                }
                info!("访客联机会话已退出");
            }
        }
    }
}

/// 判断一次本地 MC SLP 探活失败是否属于服务端刚启动完成时的瞬态窗口错误（值得短退避重试）。
fn is_transient_slp_startup_error(err: &CoreError) -> bool {
    let msg = err.to_string();
    msg.contains("读取 MC 包长度失败")
        || msg.contains("无法连接本地端口")
        || msg.contains("连接本地端口")
        || msg.contains("发送 MC SLP 探活请求")
        || msg.contains("超时")
}

/// 带短退避重试的本地 Minecraft SLP 探活。
///
/// 当用户开启「服务端就绪后自动创建联机房间」时，日志打印 `Done (...)` 后极短窗口内
/// 服务端主循环首轮 tick 可能尚未构建完 `ServerStatus`，此时收到的 SLP 请求会被服务端
/// 瞬态关闭（返回 EOF 导致「读取 MC 包长度失败」）。对瞬态错误重试最多 10 次（约 4 秒）
/// 即可平滑等待服务端进入可响应状态；对明确的非 MC 协议响应则立即返回失败。
async fn probe_minecraft_slp_with_retry(port: u16) -> Result<McServerProbeInfo> {
    const MAX_ATTEMPTS: usize = 10;
    const RETRY_DELAY_MS: u64 = 400;

    let mut last_err = None;
    for attempt in 1..=MAX_ATTEMPTS {
        match probe_minecraft_slp(port).await {
            Ok(info) => return Ok(info),
            Err(err) => {
                let retryable = is_transient_slp_startup_error(&err);
                if !retryable || attempt == MAX_ATTEMPTS {
                    return Err(err);
                }
                warn!(
                    port,
                    attempt,
                    max_attempts = MAX_ATTEMPTS,
                    error = %err,
                    "本地 MC SLP 探活遇到启动期瞬态响应，稍后自动重试"
                );
                last_err = Some(err);
                tokio::time::sleep(Duration::from_millis(RETRY_DELAY_MS)).await;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| CoreError::Multiplayer("本地 MC SLP 探活失败".into())))
}
