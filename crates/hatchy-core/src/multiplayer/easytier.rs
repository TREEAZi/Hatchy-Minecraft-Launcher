//! EasyTier 受限沙箱子进程管理、单文件压缩内嵌释放与私有 WSS/自定义引导节点测速。
//!
//! 安全约束（L1 沙箱）：
//! - 强制 `--no-tun`（不创建虚拟网卡，不改系统路由表，免管理员权限）
//! - 强制 `--private-mode true`（拒绝为无关网络中转流量）
//! - 强制 `--p2p-only`（仅辅助 P2P 打洞，绝不中继任何游戏业务流量）
//! - 严格禁止 `--socks5`、`--enable-exit-node`、`--proxy-networks`、`--mapped-listeners`
//! - 房主端仅放行主 MC 守卫端口 + 最多 2 个受控附加守卫端口；访客端拒绝全部入站仅建单向转发
//! - Windows 下使用 `CREATE_NO_WINDOW` 隐藏黑框，并开启 `kill_on_drop(true)` 防止僵尸进程

#[cfg(feature = "embed-easytier")]
use std::fs;
#[cfg(feature = "embed-easytier")]
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(feature = "embed-easytier")]
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::multiplayer::mc_guard::ExtraPortProtocol;
use crate::multiplayer::signaling::PublicNodeEntry;
use crate::{CoreError, Result};

/// 当前平台对应的 `easytier-core` 可执行文件名。
pub const fn easytier_binary_name() -> &'static str {
    #[cfg(windows)]
    {
        "easytier-core.exe"
    }
    #[cfg(not(windows))]
    {
        "easytier-core"
    }
}

/// 当开启 `embed-easytier` feature（Release 构建）时，将官方 `easytier-core.zip` 压缩字节静态内嵌进单个 `hatchy.exe`。
#[cfg(feature = "embed-easytier")]
const EMBEDDED_EASYTIER_ZIP: &[u8] = include_bytes!(env!("HATCHY_EMBEDDED_EASYTIER_ZIP"));

/// 定位或从单文件 `hatchy.exe` 内嵌数据中解压释放 `easytier-core` 可执行文件。
pub fn resolve_easytier_binary(runtime_dir: &Path) -> Result<PathBuf> {
    let bin_name = easytier_binary_name();

    // 1. 优先支持开发者通过环境变量显式指定
    if let Ok(env_path) = std::env::var("HATCHY_EASYTIER_PATH") {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Ok(p);
        }
    }

    // 2. 开启单文件内嵌特性时：按 SHA-256 校验并毫秒级释放至 runtime_dir/easytier/
    #[cfg(feature = "embed-easytier")]
    {
        return extract_embedded_easytier(runtime_dir, bin_name);
    }

    // 3. 未开启内嵌特性（本地开发模式）：依次探测同目录 runtime/、同目录与缓存目录
    #[cfg(not(feature = "embed-easytier"))]
    {
        let mut candidates = Vec::new();
        if let Ok(exe_path) = std::env::current_exe()
            && let Some(exe_dir) = exe_path.parent()
        {
            candidates.push(exe_dir.join("runtime").join(bin_name));
            candidates.push(exe_dir.join(bin_name));
        }
        candidates.push(runtime_dir.join("easytier").join(bin_name));

        for candidate in &candidates {
            if candidate.is_file() {
                return Ok(candidate.clone());
            }
        }

        Err(CoreError::Multiplayer(format!(
            "未找到内置 EasyTier 组件（{bin_name}）。正式版已单文件内嵌；开发调试请将 {bin_name} 放入 runtime/ 目录或设置 HATCHY_EASYTIER_PATH 环境变量"
        )))
    }
}

#[cfg(feature = "embed-easytier")]
fn extract_embedded_easytier(runtime_dir: &Path, bin_name: &str) -> Result<PathBuf> {
    let target_dir = runtime_dir.join("easytier");
    let target_exe = target_dir.join(bin_name);
    let stamp_path = target_dir.join("embedded.sha256");

    fs::create_dir_all(&target_dir)?;
    // 普通联机与多个服务端可能同时首次开房。只允许一个进程发布运行时文件。
    let extraction_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(target_dir.join("extract.lock"))?;
    extraction_lock.lock()?;
    let expected_hash = hex_sha256(EMBEDDED_EASYTIER_ZIP);
    if target_exe.is_file()
        && let Ok(existing) = fs::read_to_string(&stamp_path)
        && existing.trim() == expected_hash
    {
        return Ok(target_exe);
    }

    let cursor = io::Cursor::new(EMBEDDED_EASYTIER_ZIP);
    let mut archive = zip::ZipArchive::new(cursor)?;
    let mut extracted_core = false;
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx)?;
        if entry.is_dir() {
            continue;
        }
        let Some(enclosed) = entry.enclosed_name() else {
            continue;
        };
        let Some(name) = enclosed.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // 释放 easytier-core.exe 以及其运行时依赖的同目录 DLL（如 Packet.dll、wintun.dll）
        let is_core = name.eq_ignore_ascii_case(bin_name);
        let is_dll = name.to_ascii_lowercase().ends_with(".dll");
        if !is_core && !is_dll {
            continue;
        }
        let dest_path = target_dir.join(name);
        let tmp_path = target_dir.join(format!("{name}.tmp"));
        let mut out = fs::File::create(&tmp_path)?;
        io::copy(&mut entry, &mut out)?;
        drop(out);
        let _ = fs::remove_file(&dest_path);
        fs::rename(&tmp_path, &dest_path)?;
        if is_core {
            extracted_core = true;
        }
    }

    if !extracted_core {
        return Err(CoreError::Multiplayer(format!(
            "内嵌 EasyTier 压缩包中未找到 {bin_name}"
        )));
    }
    fs::write(&stamp_path, &expected_hash)?;
    info!(
        "已从单文件内嵌数据释放 EasyTier 运行时至 {}",
        target_exe.display()
    );
    Ok(target_exe)
}

#[cfg(feature = "embed-easytier")]
fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// 对信令 Worker 下发的默认 Cloudflare WSS 引导节点去重并并发测速。
pub async fn select_best_peers(
    bootstrap_nodes: &[PublicNodeEntry],
    max_count: usize,
) -> (Vec<String>, Option<u32>) {
    let mut urls: Vec<String> = Vec::new();
    for node in bootstrap_nodes {
        let u = node.url.trim().to_string();
        if !u.is_empty() && !urls.contains(&u) {
            urls.push(u);
        }
    }

    let mut handles = Vec::with_capacity(urls.len());
    for url in &urls {
        let u = url.clone();
        handles.push(tokio::spawn(async move {
            let rtt = probe_peer_tcp_rtt(&u).await;
            (u, rtt)
        }));
    }

    let mut rtt_map: Vec<(String, Option<u32>)> = Vec::with_capacity(urls.len());
    for h in handles {
        if let Ok(item) = h.await {
            rtt_map.push(item);
        }
    }

    let best_rtt = rtt_map.iter().filter_map(|(_, r)| *r).min();

    let limit = max_count.max(1);
    urls.truncate(limit);

    (urls, best_rtt)
}

/// 从 EasyTier 节点 URL（支持 `wss://`、`ws://`、`tcp://`、`udp://` 等）提取用于 TCP 探活的 `host:port`。
pub fn parse_peer_tcp_target(peer_url: &str) -> Option<String> {
    let trimmed = peer_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => (String::new(), trimmed),
    };
    let authority = rest.split(['/', '?']).next()?.trim();
    if authority.is_empty() {
        return None;
    }
    // 已包含显式端口（兼容 IPv6 `[::1]:443` 与 IPv4/域名 `host:port`）
    if authority.starts_with('[') {
        if authority.contains("]:") {
            return Some(authority.to_string());
        }
    } else if authority.contains(':') {
        return Some(authority.to_string());
    }
    let default_port = match scheme.as_str() {
        "wss" | "https" => 443,
        "ws" | "http" => 80,
        _ => return None,
    };
    Some(format!("{authority}:{default_port}"))
}

async fn probe_peer_tcp_rtt(peer_url: &str) -> Option<u32> {
    let host_port = parse_peer_tcp_target(peer_url)?;
    let start = Instant::now();
    let res =
        tokio::time::timeout(Duration::from_millis(1800), TcpStream::connect(&host_port)).await;
    match res {
        Ok(Ok(_)) => Some(start.elapsed().as_millis().min(u32::MAX as u128) as u32),
        _ => None,
    }
}

/// 访客端 EasyTier 单向端口转发规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestForwardRule {
    pub protocol: ExtraPortProtocol,
    pub local_tunnel_port: u16,
    pub host_guard_port: u16,
}

/// 构造房主端受限 EasyTier 命令行参数（纯函数，便于安全审计单元测试）。
///
/// 网络策略说明：
/// - `--no-tun true`：无 TUN 虚拟网卡，免修改系统路由表，由应用层端口映射 + 系统防火墙放行保障连通；
/// - `--p2p-only true`、`--private-mode true`：仅允许同房间网络 P2P 直连，拒绝为无关网络中转流量；
/// - `--tcp-whitelist` / `--udp-whitelist`：EasyTier 自动生成的入站 ACL 链默认动作为 `Allow`，
///   仅拦截未在白名单内的 TCP/UDP 端口，**不会拦截 ICMP（ping）探测包**；
/// - `--console-log-level info`：确保 Release 构建同样能实时捕获 EasyTier 对等节点上下线事件。
#[allow(clippy::too_many_arguments)]
pub fn build_host_easytier_args(
    network_name: &str,
    network_secret: &str,
    host_ip: Ipv4Addr,
    rpc_port: u16,
    listener_tcp_port: u16,
    listener_udp_port: u16,
    tcp_guard_ports: &[u16],
    udp_guard_ports: &[u16],
    peers: &[String],
) -> Vec<String> {
    let mut args = vec![
        "--no-tun".to_string(),
        "true".to_string(),
        "--p2p-only".to_string(),
        "true".to_string(),
        "--private-mode".to_string(),
        "true".to_string(),
        "--ipv4".to_string(),
        host_ip.to_string(),
        "--network-name".to_string(),
        network_name.to_string(),
        "--network-secret".to_string(),
        network_secret.to_string(),
        "--rpc-portal".to_string(),
        format!("127.0.0.1:{rpc_port}"),
        "--listeners".to_string(),
        format!("tcp://0.0.0.0:{listener_tcp_port}"),
        format!("udp://0.0.0.0:{listener_udp_port}"),
        "--console-log-level".to_string(),
        "info".to_string(),
    ];

    args.push("--tcp-whitelist".to_string());
    if tcp_guard_ports.is_empty() {
        args.push("0".to_string());
    } else {
        for port in tcp_guard_ports {
            args.push(port.to_string());
        }
    }

    args.push("--udp-whitelist".to_string());
    if udp_guard_ports.is_empty() {
        args.push("0".to_string());
    } else {
        for port in udp_guard_ports {
            args.push(port.to_string());
        }
    }

    for peer in peers {
        args.push("--peers".to_string());
        args.push(peer.clone());
    }
    args
}

/// 构造访客端受限 EasyTier 命令行参数（禁止业务端口入站，仅配置单向 `--port-forward`，不拦截 ICMP）。
#[allow(clippy::too_many_arguments)]
pub fn build_guest_easytier_args(
    network_name: &str,
    network_secret: &str,
    guest_ip: Ipv4Addr,
    host_ip: Ipv4Addr,
    rpc_port: u16,
    listener_tcp_port: u16,
    listener_udp_port: u16,
    forwards: &[GuestForwardRule],
    peers: &[String],
) -> Vec<String> {
    let mut args = vec![
        "--no-tun".to_string(),
        "true".to_string(),
        "--p2p-only".to_string(),
        "true".to_string(),
        "--private-mode".to_string(),
        "true".to_string(),
        "--ipv4".to_string(),
        guest_ip.to_string(),
        "--network-name".to_string(),
        network_name.to_string(),
        "--network-secret".to_string(),
        network_secret.to_string(),
        "--rpc-portal".to_string(),
        format!("127.0.0.1:{rpc_port}"),
        "--listeners".to_string(),
        format!("tcp://0.0.0.0:{listener_tcp_port}"),
        format!("udp://0.0.0.0:{listener_udp_port}"),
        "--console-log-level".to_string(),
        "info".to_string(),
        "--tcp-whitelist".to_string(),
        "0".to_string(),
        "--udp-whitelist".to_string(),
        "0".to_string(),
    ];

    for fw in forwards {
        args.push("--port-forward".to_string());
        args.push(format!(
            "{}://127.0.0.1:{}/{}:{}",
            fw.protocol.as_str(),
            fw.local_tunnel_port,
            host_ip,
            fw.host_guard_port
        ));
    }

    for peer in peers {
        args.push("--peers".to_string());
        args.push(peer.clone());
    }
    args
}

/// 受控 EasyTier 子进程句柄（Drop 时自动强杀，杜绝僵尸进程残留）。
pub struct EasyTierProcess {
    child: Child,
    /// 记录子进程最近一条 ERROR / stderr 输出，便于意外退出时直接展示在 UI 与日志页中。
    last_error_line: Arc<Mutex<Option<String>>>,
    /// 当 EasyTier 输出节点离线/连接断开事件（`peer removed` / `peer connection removed`）时立即唤醒监控任务。
    peer_offline_notify: Arc<Notify>,
    /// EasyTier 报告对等节点离线/连接移除事件的累计次数。
    peer_removed_count: Arc<AtomicU64>,
}

/// 判断 EasyTier 日志行是否指示对等节点或连接已离线/断开。
pub(crate) fn is_easytier_peer_offline_log(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("peer removed") || lower.contains("peer connection removed")
}

impl EasyTierProcess {
    pub fn spawn(binary_path: &Path, args: &[String]) -> Result<Self> {
        let mut cmd = crate::supervised::command(binary_path)?;
        if let Some(dir) = binary_path.parent() {
            cmd.current_dir(dir);
        }
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| CoreError::Multiplayer(format!("启动 EasyTier 子进程失败: {e}")))?;

        let last_error_line: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let peer_offline_notify = Arc::new(Notify::new());
        let peer_removed_count = Arc::new(AtomicU64::new(0));

        if let Some(stdout) = child.stdout.take() {
            let err_slot = Arc::clone(&last_error_line);
            let offline_notify = Arc::clone(&peer_offline_notify);
            let removed_count = Arc::clone(&peer_removed_count);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if is_easytier_peer_offline_log(trimmed) {
                        removed_count.fetch_add(1, Ordering::Relaxed);
                        offline_notify.notify_waiters();
                        info!("[EasyTier] 检测到虚拟局域网节点断开: {trimmed}");
                        continue;
                    }
                    if trimmed.contains("ERROR") {
                        if let Ok(mut guard) = err_slot.lock() {
                            *guard = Some(trimmed.to_string());
                        }
                        warn!("[EasyTier] {trimmed}");
                    } else if trimmed.contains("WARN") {
                        warn!("[EasyTier] {trimmed}");
                    } else if cfg!(debug_assertions)
                        || trimmed.contains("new peer added")
                        || trimmed.contains("new peer connection added")
                        || trimmed.contains("new listener added")
                    {
                        info!("[EasyTier] {trimmed}");
                    } else {
                        debug!("[EasyTier] {trimmed}");
                    }
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let err_slot = Arc::clone(&last_error_line);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        if let Ok(mut guard) = err_slot.lock() {
                            *guard = Some(trimmed.to_string());
                        }
                        warn!("[EasyTier/stderr] {trimmed}");
                    }
                }
            });
        }

        info!(
            "EasyTier 受限子进程已启动（PID: {:?}，--no-tun --p2p-only --private-mode 沙箱模式）",
            child.id()
        );
        Ok(Self {
            child,
            last_error_line,
            peer_offline_notify,
            peer_removed_count,
        })
    }

    /// 获取 EasyTier 对等节点离线事件通知句柄（供访客监控任务即时加速探活）。
    pub fn peer_offline_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.peer_offline_notify)
    }

    /// 获取 EasyTier 对等节点离线事件计数器句柄。
    pub fn peer_removed_count(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.peer_removed_count)
    }

    /// 检查子进程是否已异常退出（附带捕获到的最近一条错误输出）。
    pub fn try_wait_exited(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                let detail = self.last_error_line.lock().ok().and_then(|g| g.clone());
                match detail {
                    Some(msg) => Some(format!(
                        "EasyTier 子进程意外退出（退出码: {status}）：{msg}"
                    )),
                    None => Some(format!("EasyTier 子进程意外退出（退出码: {status}）")),
                }
            }
            Ok(None) => None,
            Err(e) => {
                warn!("查询 EasyTier 子进程状态失败: {e}");
                None
            }
        }
    }

    /// 立即终止 EasyTier 子进程（关闭租约 stdin，若 3 秒内未退出则强制 kill）。
    pub async fn stop(&mut self) {
        drop(self.child.stdin.take());
        if tokio::time::timeout(Duration::from_secs(3), self.child.wait())
            .await
            .is_err()
        {
            warn!("等待 EasyTier 子进程退出超时，执行强制终止");
            let _ = self.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        }
    }
}

/// 为访客 EasyTier 端口转发预先挑选一个当前空闲的本机回环端口。
pub fn reserve_ephemeral_port(protocol: ExtraPortProtocol) -> Result<u16> {
    match protocol {
        ExtraPortProtocol::Tcp => {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .map_err(|e| CoreError::Multiplayer(format!("分配本机临时 TCP 端口失败: {e}")))?;
            Ok(listener.local_addr()?.port())
        }
        ExtraPortProtocol::Udp => {
            let sock = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .map_err(|e| CoreError::Multiplayer(format!("分配本机临时 UDP 端口失败: {e}")))?;
            Ok(sock.local_addr()?.port())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(windows, feature = "embed-easytier"))]
    #[test]
    fn concurrent_hosts_extract_one_complete_runtime() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            let hosts: Vec<_> = (0..3)
                .map(|_| {
                    scope.spawn(|| {
                        extract_embedded_easytier(dir.path(), easytier_binary_name()).unwrap()
                    })
                })
                .collect();
            for host in hosts {
                let path = host.join().unwrap();
                assert!(path.metadata().unwrap().len() > 0);
            }
        });
        let mut archive = zip::ZipArchive::new(io::Cursor::new(EMBEDDED_EASYTIER_ZIP)).unwrap();
        let entry = archive
            .file_names()
            .find(|name| name.ends_with(easytier_binary_name()))
            .unwrap()
            .to_string();
        let unpacked = fs::read(dir.path().join("easytier").join(easytier_binary_name())).unwrap();
        let mut expected = Vec::new();
        io::copy(&mut archive.by_name(&entry).unwrap(), &mut expected).unwrap();
        assert_eq!(hex_sha256(&unpacked), hex_sha256(&expected));
    }

    const FORBIDDEN_FLAGS: &[&str] = &[
        "--socks5",
        "--enable-exit-node",
        "--proxy-networks",
        "--mapped-listeners",
        "--multi-thread",
    ];

    #[test]
    fn host_args_enforce_sandbox_and_forbid_vpn_flags() {
        let args = build_host_easytier_args(
            "hmp-test",
            "secret",
            Ipv4Addr::new(10, 144, 144, 1),
            48764,
            48765,
            48766,
            &[45001],
            &[],
            &["wss://et.hatchy.top".into()],
        );
        assert!(args.windows(2).any(|w| w == ["--no-tun", "true"]));
        assert!(args.windows(2).any(|w| w == ["--p2p-only", "true"]));
        assert!(args.windows(2).any(|w| w == ["--private-mode", "true"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--console-log-level", "info"])
        );
        assert!(args.windows(2).any(|w| w == ["--tcp-whitelist", "45001"]));
        assert!(args.windows(2).any(|w| w == ["--udp-whitelist", "0"]));
        // 确认未配置自定义默认拒绝 ACL（EasyTier 白名单链默认动作允许 ICMP ping 通过）
        assert!(!args.iter().any(|a| a == "--config-file"));
        for forbidden in FORBIDDEN_FLAGS {
            assert!(
                !args.iter().any(|a| a == forbidden),
                "房主参数不得包含危险标志 {forbidden}"
            );
        }
    }

    #[test]
    fn guest_args_block_all_inbound_and_use_port_forward() {
        let args = build_guest_easytier_args(
            "hmp-test",
            "secret",
            Ipv4Addr::new(10, 144, 144, 2),
            Ipv4Addr::new(10, 144, 144, 1),
            48766,
            48767,
            48768,
            &[
                GuestForwardRule {
                    protocol: ExtraPortProtocol::Tcp,
                    local_tunnel_port: 50001,
                    host_guard_port: 45001,
                },
                GuestForwardRule {
                    protocol: ExtraPortProtocol::Udp,
                    local_tunnel_port: 50002,
                    host_guard_port: 45002,
                },
            ],
            &["wss://et.hatchy.top".into()],
        );
        assert!(args.windows(2).any(|w| w == ["--no-tun", "true"]));
        assert!(args.windows(2).any(|w| w == ["--p2p-only", "true"]));
        assert!(args.windows(2).any(|w| w == ["--private-mode", "true"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--console-log-level", "info"])
        );
        assert!(args.windows(2).any(|w| w == ["--tcp-whitelist", "0"]));
        assert!(args.windows(2).any(|w| w == ["--udp-whitelist", "0"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--port-forward", "tcp://127.0.0.1:50001/10.144.144.1:45001"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--port-forward", "udp://127.0.0.1:50002/10.144.144.1:45002"])
        );
        for forbidden in FORBIDDEN_FLAGS {
            assert!(
                !args.iter().any(|a| a == forbidden),
                "访客参数不得包含危险标志 {forbidden}"
            );
        }
    }

    #[test]
    fn peer_offline_log_detector_matches_easytier_events() {
        assert!(is_easytier_peer_offline_log(
            "2026-12-17 INFO [abc] peer removed peer_id=12345"
        ));
        assert!(is_easytier_peer_offline_log(
            "2026-12-17 INFO [abc] peer connection removed conn_info=..."
        ));
        assert!(!is_easytier_peer_offline_log(
            "2026-12-17 INFO [abc] new peer added peer_id=12345"
        ));
    }

    #[test]
    fn parse_peer_tcp_target_handles_wss_and_explicit_ports() {
        assert_eq!(
            parse_peer_tcp_target("wss://mp.hatchy.top/et/ABC123?t=deadbeef").as_deref(),
            Some("mp.hatchy.top:443")
        );
        assert_eq!(
            parse_peer_tcp_target("ws://127.0.0.1:8787/et/ABC123").as_deref(),
            Some("127.0.0.1:8787")
        );
        assert_eq!(
            parse_peer_tcp_target("tcp://relay.example.com:11010").as_deref(),
            Some("relay.example.com:11010")
        );
    }
}
