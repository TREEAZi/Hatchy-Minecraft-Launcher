//! EasyTier 与启动器 Windows 防火墙网络策略管理（纯 safe Rust，零 `unsafe`）。
//!
//! 职责：
//! - 在 `--no-tun` 沙箱模式下，EasyTier 不会自行调用 Windows 防火墙放行接口；
//!   因此由启动器在建立联机会话前，尽力配置 Windows Defender Firewall 放行策略：
//!   1. 允许启动器主程序（`hatchy.exe`）入站/出站 TCP/UDP 流量（本地代理、局域网 UDP 4445、房主守卫等）；
//!   2. 允许 EasyTier 核心程序（`easytier-core.exe`）入站/出站 TCP/UDP 流量（P2P 打洞监听与虚拟组网通信）；
//!   3. 允许 ICMPv4 入站/出站回显请求（ping 探测包，`icmpv4:8,any`）。
//! - **权限与异常处理**：
//!   - 先以只读方式查询规则是否已存在且路径匹配；已存在则复用且退出时不误删用户预配置规则；
//!   - 普通非管理员权限无法修改系统防火墙时，优雅降级仅输出一次清晰警告日志，绝不阻断联机启动；
//!   - 多个联机会话并发时通过全局引用计数共享规则，最后一个会话退出时自动清理本进程动态添加的临时规则。

#[cfg(windows)]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::{Mutex, OnceLock};

#[cfg(windows)]
use tracing::{debug, info, warn};

/// 启动器联机防火墙规则名称前缀。
pub const RULE_NAME_LAUNCHER_IN: &str = "HatchyMCL-Multiplayer-Launcher-In";
pub const RULE_NAME_LAUNCHER_OUT: &str = "HatchyMCL-Multiplayer-Launcher-Out";
pub const RULE_NAME_EASYTIER_IN: &str = "HatchyMCL-Multiplayer-EasyTier-In";
pub const RULE_NAME_EASYTIER_OUT: &str = "HatchyMCL-Multiplayer-EasyTier-Out";
pub const RULE_NAME_ICMPV4_IN: &str = "HatchyMCL-Multiplayer-ICMPv4-In";
pub const RULE_NAME_ICMPV4_OUT: &str = "HatchyMCL-Multiplayer-ICMPv4-Out";

/// 防火墙规则方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirewallDirection {
    In,
    Out,
}

impl FirewallDirection {
    pub const fn as_netsh_value(self) -> &'static str {
        match self {
            Self::In => "in",
            Self::Out => "out",
        }
    }
}

/// 单条 Windows Defender Firewall 规则定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirewallRuleSpec {
    pub name: &'static str,
    pub direction: FirewallDirection,
    /// 可执行文件绝对路径（仅应用放行规则使用；ICMP 规则为 `None`）
    pub program: Option<PathBuf>,
    /// 协议过滤（例如 `"icmpv4:8,any"`；应用全协议规则为 `None`）
    pub protocol: Option<&'static str>,
}

/// 构造联机会话所需的完整 Windows Defender Firewall 放行规则集合：
/// - 启动器主程序入站/出站放行（允许主 MC 代理、局域网发现 UDP 4445、房主守卫等全部流量）
/// - EasyTier 核心程序入站/出站放行（允许 P2P 打洞监听端口与虚拟组网 TCP/UDP 流量）
/// - ICMPv4 入站/出站回显请求放行（允许 ping 探测包）
pub fn build_multiplayer_firewall_rules(
    launcher_exe: &Path,
    easytier_bin: &Path,
) -> Vec<FirewallRuleSpec> {
    let launcher_clean = strip_windows_verbatim_prefix(launcher_exe);
    let easytier_clean = strip_windows_verbatim_prefix(easytier_bin);

    vec![
        FirewallRuleSpec {
            name: RULE_NAME_LAUNCHER_IN,
            direction: FirewallDirection::In,
            program: Some(launcher_clean.clone()),
            protocol: None,
        },
        FirewallRuleSpec {
            name: RULE_NAME_LAUNCHER_OUT,
            direction: FirewallDirection::Out,
            program: Some(launcher_clean),
            protocol: None,
        },
        FirewallRuleSpec {
            name: RULE_NAME_EASYTIER_IN,
            direction: FirewallDirection::In,
            program: Some(easytier_clean.clone()),
            protocol: None,
        },
        FirewallRuleSpec {
            name: RULE_NAME_EASYTIER_OUT,
            direction: FirewallDirection::Out,
            program: Some(easytier_clean),
            protocol: None,
        },
        FirewallRuleSpec {
            name: RULE_NAME_ICMPV4_IN,
            direction: FirewallDirection::In,
            program: None,
            protocol: Some("icmpv4:8,any"),
        },
        FirewallRuleSpec {
            name: RULE_NAME_ICMPV4_OUT,
            direction: FirewallDirection::Out,
            program: None,
            protocol: Some("icmpv4:8,any"),
        },
    ]
}

/// 构造 `netsh advfirewall firewall show rule` 查询参数。
pub fn build_show_rule_args(rule_name: &str) -> Vec<String> {
    vec![
        "advfirewall".to_string(),
        "firewall".to_string(),
        "show".to_string(),
        "rule".to_string(),
        format!("name={rule_name}"),
    ]
}

/// 构造 `netsh advfirewall firewall add rule` 添加参数。
pub fn build_add_rule_args(spec: &FirewallRuleSpec) -> Vec<String> {
    let mut args = vec![
        "advfirewall".to_string(),
        "firewall".to_string(),
        "add".to_string(),
        "rule".to_string(),
        format!("name={}", spec.name),
        format!("dir={}", spec.direction.as_netsh_value()),
        "action=allow".to_string(),
        "enable=yes".to_string(),
        "profile=any".to_string(),
    ];
    if let Some(program) = &spec.program {
        args.push(format!("program={}", program.display()));
    }
    if let Some(protocol) = spec.protocol {
        args.push(format!("protocol={protocol}"));
    }
    args
}

/// 构造 `netsh advfirewall firewall delete rule` 删除参数。
pub fn build_delete_rule_args(rule_name: &str) -> Vec<String> {
    vec![
        "advfirewall".to_string(),
        "firewall".to_string(),
        "delete".to_string(),
        "rule".to_string(),
        format!("name={rule_name}"),
    ]
}

/// 去除 Windows 扩展路径前缀 `\\?\`，避免 `netsh` 无法识别程序路径。
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

/// 进程级联机防火墙策略句柄（RAII + 异步释放，多会话共享引用计数）。
pub struct FirewallPolicyGuard {
    active: bool,
}

impl FirewallPolicyGuard {
    /// 为联机会话申请并应用防火墙放行策略（权限不足或执行失败时优雅降级，绝不阻断联机）。
    pub async fn acquire(easytier_bin: &Path) -> Self {
        #[cfg(windows)]
        {
            let easytier_bin = easytier_bin.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                acquire_windows_firewall_rules(&easytier_bin);
            })
            .await;
            Self { active: true }
        }
        #[cfg(not(windows))]
        {
            let _ = easytier_bin;
            Self { active: false }
        }
    }

    /// 显式异步释放防火墙策略引用计数；当最后一个联机会话关闭时自动清理本进程动态添加的临时规则。
    pub async fn release(mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        #[cfg(windows)]
        {
            let _ = tokio::task::spawn_blocking(release_windows_firewall_rules).await;
        }
    }
}

impl Drop for FirewallPolicyGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        #[cfg(windows)]
        {
            release_windows_firewall_rules();
        }
    }
}

#[cfg(windows)]
#[derive(Default)]
struct FirewallRegistry {
    active_sessions: usize,
    /// 记录本进程动态创建的规则名称（仅清理本进程新增的规则，不误删用户原有预配置规则）
    created_rules: HashSet<String>,
}

#[cfg(windows)]
static FIREWALL_REGISTRY: OnceLock<Mutex<FirewallRegistry>> = OnceLock::new();

#[cfg(windows)]
fn registry() -> &'static Mutex<FirewallRegistry> {
    FIREWALL_REGISTRY.get_or_init(|| Mutex::new(FirewallRegistry::default()))
}

#[cfg(windows)]
fn run_netsh(args: &[String]) -> std::io::Result<std::process::Output> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    std::process::Command::new("netsh")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
}

#[cfg(windows)]
fn rule_already_matches(spec: &FirewallRuleSpec) -> bool {
    let show_args = build_show_rule_args(spec.name);
    let Ok(output) = run_netsh(&show_args) else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    if let Some(program) = &spec.program {
        let stdout = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
        let expected = program.display().to_string().to_ascii_lowercase();
        return stdout.contains(&expected);
    }
    true
}

#[cfg(windows)]
fn acquire_windows_firewall_rules(easytier_bin: &Path) {
    let should_apply = {
        let Ok(mut reg) = registry().lock() else {
            return;
        };
        reg.active_sessions = reg.active_sessions.saturating_add(1);
        reg.active_sessions == 1
    };

    if !should_apply {
        debug!("复用已生效的联机 Windows 防火墙放行策略");
        return;
    }

    let Ok(launcher_exe) = std::env::current_exe() else {
        warn!("无法获取启动器可执行文件路径，跳过自动配置 Windows 防火墙规则");
        return;
    };

    let rules = build_multiplayer_firewall_rules(&launcher_exe, easytier_bin);
    let mut newly_created = Vec::new();
    let mut reused_count = 0usize;

    for spec in &rules {
        if rule_already_matches(spec) {
            reused_count += 1;
            continue;
        }

        // 若存在同名但路径陈旧的规则，先尝试清理再重建，确保规则幂等不堆积
        let _ = run_netsh(&build_delete_rule_args(spec.name));

        let add_args = build_add_rule_args(spec);
        match run_netsh(&add_args) {
            Ok(out) if out.status.success() => {
                newly_created.push(spec.name.to_string());
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let detail = if !stderr.is_empty() { stderr } else { stdout };
                warn!(
                    "未能自动添加 Windows 防火墙规则（{}，退出码 {:?}）：{}。若 P2P 连通或 ping 探测受限，请以管理员身份运行启动器或在 Windows 防火墙中手动放行启动器、EasyTier 与 ICMPv4 回显请求",
                    spec.name,
                    out.status.code(),
                    detail
                );
                // 权限不足等系统级限制对后续规则同样适用，避免重复调用刷屏
                break;
            }
            Err(e) => {
                warn!("执行 netsh 配置 Windows 防火墙失败（{}）：{e}", spec.name);
                break;
            }
        }
    }

    if !newly_created.is_empty() {
        info!(
            "已自动配置 Windows 防火墙联机放行规则（新增 {} 条，复用 {} 条；覆盖启动器、EasyTier 与 ICMPv4 ping）",
            newly_created.len(),
            reused_count
        );
        if let Ok(mut reg) = registry().lock() {
            for name in newly_created {
                reg.created_rules.insert(name);
            }
        }
    } else if reused_count == rules.len() {
        debug!("Windows 防火墙联机放行规则已存在，跳过重复配置");
    }
}

#[cfg(windows)]
fn release_windows_firewall_rules() {
    let rules_to_remove: Vec<String> = {
        let Ok(mut reg) = registry().lock() else {
            return;
        };
        reg.active_sessions = reg.active_sessions.saturating_sub(1);
        if reg.active_sessions > 0 {
            return;
        }
        reg.created_rules.drain().collect()
    };

    if rules_to_remove.is_empty() {
        return;
    }

    let mut removed = 0usize;
    for name in &rules_to_remove {
        match run_netsh(&build_delete_rule_args(name)) {
            Ok(out) if out.status.success() => {
                removed += 1;
            }
            Ok(out) => {
                debug!(
                    "清理联机临时防火墙规则 {} 未生效（退出码 {:?}）",
                    name,
                    out.status.code()
                );
            }
            Err(e) => {
                debug!("清理联机临时防火墙规则 {} 执行异常: {e}", name);
            }
        }
    }

    if removed > 0 {
        info!("已清理 {removed} 条联机临时 Windows 防火墙规则");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firewall_rules_cover_launcher_easytier_and_icmpv4_echo() {
        let launcher = Path::new(r"\\?\E:\Apps\HatchyMCL\hatchy.exe");
        let easytier = Path::new(r"\\?\E:\Apps\HatchyMCL\runtime\easytier\easytier-core.exe");

        let rules = build_multiplayer_firewall_rules(launcher, easytier);
        assert_eq!(rules.len(), 6);

        // 启动器入站 & 出站放行，且去除了 \\?\ 前缀
        let launcher_in = rules
            .iter()
            .find(|r| r.name == RULE_NAME_LAUNCHER_IN)
            .expect("缺少启动器入站规则");
        assert_eq!(launcher_in.direction, FirewallDirection::In);
        assert_eq!(
            launcher_in.program.as_deref(),
            Some(Path::new(r"E:\Apps\HatchyMCL\hatchy.exe"))
        );
        assert_eq!(launcher_in.protocol, None);

        let launcher_out = rules
            .iter()
            .find(|r| r.name == RULE_NAME_LAUNCHER_OUT)
            .expect("缺少启动器出站规则");
        assert_eq!(launcher_out.direction, FirewallDirection::Out);
        assert_eq!(
            launcher_out.program.as_deref(),
            Some(Path::new(r"E:\Apps\HatchyMCL\hatchy.exe"))
        );

        // EasyTier 入站 & 出站放行
        let et_in = rules
            .iter()
            .find(|r| r.name == RULE_NAME_EASYTIER_IN)
            .expect("缺少 EasyTier 入站规则");
        assert_eq!(et_in.direction, FirewallDirection::In);
        assert_eq!(
            et_in.program.as_deref(),
            Some(Path::new(
                r"E:\Apps\HatchyMCL\runtime\easytier\easytier-core.exe"
            ))
        );

        let et_out = rules
            .iter()
            .find(|r| r.name == RULE_NAME_EASYTIER_OUT)
            .expect("缺少 EasyTier 出站规则");
        assert_eq!(et_out.direction, FirewallDirection::Out);

        // ICMPv4 入站 & 出站回显请求（ping）放行
        let icmp_in = rules
            .iter()
            .find(|r| r.name == RULE_NAME_ICMPV4_IN)
            .expect("缺少 ICMPv4 入站规则");
        assert_eq!(icmp_in.direction, FirewallDirection::In);
        assert_eq!(icmp_in.program, None);
        assert_eq!(icmp_in.protocol, Some("icmpv4:8,any"));

        let icmp_out = rules
            .iter()
            .find(|r| r.name == RULE_NAME_ICMPV4_OUT)
            .expect("缺少 ICMPv4 出站规则");
        assert_eq!(icmp_out.direction, FirewallDirection::Out);
        assert_eq!(icmp_out.protocol, Some("icmpv4:8,any"));

        // 验证 netsh add/delete 参数格式
        let icmp_args = build_add_rule_args(icmp_in);
        assert!(icmp_args.contains(&"action=allow".to_string()));
        assert!(icmp_args.contains(&"dir=in".to_string()));
        assert!(icmp_args.contains(&"profile=any".to_string()));
        assert!(icmp_args.contains(&"protocol=icmpv4:8,any".to_string()));

        let del_args = build_delete_rule_args(RULE_NAME_ICMPV4_IN);
        assert_eq!(
            del_args,
            vec![
                "advfirewall",
                "firewall",
                "delete",
                "rule",
                "name=HatchyMCL-Multiplayer-ICMPv4-In",
            ]
        );
    }
}
