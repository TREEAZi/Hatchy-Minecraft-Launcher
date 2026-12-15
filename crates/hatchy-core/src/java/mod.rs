//! Java 运行时探测与版本匹配模块。
//!
//! Windows 探测优先级（对照 `docs/PLAN.md` 5.3）：
//! 1. 用户手动指定的 Java 路径
//! 2. Windows 注册表（Adoptium / Oracle / Azul / Microsoft OpenJDK / BellSoft 等）
//! 3. `JAVA_HOME` 与 `PATH` 环境变量
//! 4. 常见安装目录与官方启动器运行时目录扫描

pub mod adoptium;

pub use adoptium::{
    AdoptiumMirrorSource, AdoptiumReleaseCatalog, download_temurin_jre,
    download_temurin_jre_with_options, fetch_available_adoptium_releases, find_java_binary_in_dir,
    format_adoptium_release_label, parse_adoptium_major_from_label,
    pick_latest_zip_from_mirror_index,
};

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tracing::debug;

use crate::error::{CoreError, Result};

/// 探测到的单个本机 Java 安装信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JavaInstallation {
    /// `java.exe`（或 Unix `java`）的规范化绝对路径
    pub path: PathBuf,
    /// 原始版本字符串（如 `21.0.5`、`1.8.0_401`）
    pub version_raw: String,
    /// 提取出的主版本号（如 `8`、`17`、`21`）
    pub major_version: u32,
    /// 运行时架构（`x86_64` / `aarch64` / `x86`）
    pub arch: String,
    /// 发行商识别（如 `Adoptium` / `Microsoft` / `Oracle` / `Azul Zulu`）
    pub vendor: Option<String>,
}

impl JavaInstallation {
    /// 是否为 64 位 Java（`x86_64` 或 `aarch64`）。
    pub fn is_64_bit(&self) -> bool {
        matches!(self.arch.as_str(), "x86_64" | "aarch64")
    }

    /// 生成简短展示名称（例如 `Adoptium JDK 21.0.5 (x86_64)`）。
    pub fn display_label(&self) -> String {
        let vendor = self.vendor.as_deref().unwrap_or("Java");
        format!("{vendor} {} ({})", self.version_raw, self.arch)
    }
}

/// 根据 Minecraft 版本与元数据推荐的 Java 主版本号，计算所需 Java 主版本。
///
/// 映射规则：
/// - 若版本 JSON 已声明 `javaVersion.majorVersion`，优先采用该值
/// - `<= 1.16.5` → Java 8
/// - `1.17.x` → Java 16
/// - `1.18 – 1.20.4` → Java 17
/// - `>= 1.20.5` → Java 21
pub fn required_java_major(mc_version: &str, meta_major: Option<u32>) -> u32 {
    if let Some(major) = meta_major {
        return major;
    }

    if let Some((major, minor, patch)) = parse_mc_semver(mc_version)
        && major == 1
    {
        if minor <= 16 {
            return 8;
        }
        if minor == 17 {
            return 16;
        }
        if minor <= 19 || (minor == 20 && patch <= 4) {
            return 17;
        }
        return 21;
    }

    // 快照或未来新版本默认采用 Java 21
    21
}

/// 扫描本机所有可用 Java 安装并探测其真实版本号与架构。
pub async fn discover_java_installations(manual_path: Option<&Path>) -> Vec<JavaInstallation> {
    let mut candidates = collect_candidate_paths(manual_path);
    // 自动纳入启动器托管目录 `.hatchy/runtimes/` 下通过 Adoptium 下载的 JRE
    if let Ok(cwd) = std::env::current_dir() {
        let managed_root = cwd.join(".hatchy").join("runtimes");
        if let Ok(entries) = std::fs::read_dir(&managed_root) {
            for entry in entries.flatten() {
                if let Some(bin) = find_java_binary_in_dir(&entry.path())
                    && !candidates.contains(&bin)
                {
                    candidates.push(bin);
                }
            }
        }
    }
    debug!(
        candidate_count = candidates.len(),
        "已收集本机 Java 候选路径"
    );

    let mut handles = Vec::with_capacity(candidates.len());
    for path in candidates {
        handles.push(tokio::spawn(async move {
            match probe_java_executable(&path).await {
                Ok(info) => Some(info),
                Err(err) => {
                    debug!(path = %path.display(), error = %err, "跳过无效 Java 候选路径");
                    None
                }
            }
        }));
    }

    let mut found = Vec::new();
    for handle in handles {
        if let Ok(Some(info)) = handle.await {
            found.push(info);
        }
    }

    found
}

/// 验证并探测单个指定 Java 可执行文件（允许传入 JDK 根目录或 `bin/java(.exe)` 路径）。
pub async fn probe_java_executable(path: &Path) -> Result<JavaInstallation> {
    let exe_path = normalize_java_executable(path).ok_or_else(|| {
        CoreError::Java(format!("未找到有效的 Java 可执行文件: {}", path.display()))
    })?;

    let canonical = strip_win_verbatim_prefix(std::fs::canonicalize(&exe_path).unwrap_or(exe_path));

    let mut cmd = Command::new(&canonical);
    cmd.arg("-version");

    #[cfg(windows)]
    {
        // 避免探测时在 GUI 环境下弹出控制台闪烁窗口
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .map_err(|_| CoreError::Java(format!("执行 `{} -version` 超时", canonical.display())))?
        .map_err(|e| CoreError::Java(format!("执行 `{}` 失败: {e}", canonical.display())))?;

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );

    parse_java_version_output(&canonical, &combined)
}

/// 从已发现的 Java 列表中，按目标主版本号挑选最佳匹配项。
pub fn select_best_java(
    installations: &[JavaInstallation],
    required_major: u32,
) -> Option<&JavaInstallation> {
    // 1. 首选：主版本精确匹配且为 64 位
    if let Some(exact64) = installations
        .iter()
        .find(|j| j.major_version == required_major && j.is_64_bit())
    {
        return Some(exact64);
    }

    // 2. 次选：主版本精确匹配（任意架构）
    if let Some(exact) = installations
        .iter()
        .find(|j| j.major_version == required_major)
    {
        return Some(exact);
    }

    // Java 8 生态（<= 1.16.5）不兼容高版本模块化 JDK，不向上回退
    if required_major <= 8 {
        return None;
    }

    // 3. 向上兼容（例如 1.17 要求 Java 16，可选 17/21；优先最接近目标版本的 64 位 JDK）
    installations
        .iter()
        .filter(|j| j.major_version > required_major)
        .min_by_key(|j| (!j.is_64_bit(), j.major_version - required_major))
}

/// 收集并去重本机所有候选 Java 可执行文件路径。
fn collect_candidate_paths(manual_path: Option<&Path>) -> Vec<PathBuf> {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();

    let mut push_candidate = |raw: PathBuf| {
        if let Some(exe) = normalize_java_executable(&raw) {
            let key = strip_win_verbatim_prefix(
                std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone()),
            );
            if seen.insert(key.clone()) {
                ordered.push(key);
            }
        }
    };

    // 1. 用户手动指定路径
    if let Some(manual) = manual_path {
        push_candidate(manual.to_path_buf());
    }

    // 2. Windows 注册表扫描
    #[cfg(windows)]
    for reg_dir in scan_windows_registry_java_homes() {
        push_candidate(reg_dir);
    }

    // 3. JAVA_HOME 与 PATH
    if let Ok(java_home) = std::env::var("JAVA_HOME")
        && !java_home.trim().is_empty()
    {
        push_candidate(PathBuf::from(java_home));
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            push_candidate(dir.join(java_exe_name()));
        }
    }

    // 4. 常见安装根目录扫描
    for root in common_java_search_roots() {
        if !root.is_dir() {
            continue;
        }
        // 检查根目录本身及 2 层子目录（兼容 Adoptium / Mojang runtime 等多层布局）
        scan_dir_for_java(&root, 3, &mut push_candidate);
    }

    ordered
}

fn scan_dir_for_java(dir: &Path, depth: usize, push: &mut impl FnMut(PathBuf)) {
    let direct_exe = dir.join("bin").join(java_exe_name());
    if direct_exe.is_file() {
        push(direct_exe);
        return;
    }

    if depth == 0 {
        return;
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_dir_for_java(&path, depth - 1, push);
        }
    }
}

fn common_java_search_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();

    #[cfg(windows)]
    {
        for base in [
            r"C:\Program Files\Java",
            r"C:\Program Files\Eclipse Adoptium",
            r"C:\Program Files\AdoptOpenJDK",
            r"C:\Program Files\Microsoft",
            r"C:\Program Files\Zulu",
            r"C:\Program Files\BellSoft",
            r"C:\Program Files\Amazon Corretto",
            r"C:\Program Files\Semeru",
            r"C:\Program Files\SapMachine",
            r"C:\Program Files (x86)\Java",
            r"C:\Program Files (x86)\Minecraft Launcher\runtime",
        ] {
            roots.push(PathBuf::from(base));
        }

        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let local = PathBuf::from(local_app_data);
            roots.push(local.join("Programs").join("Eclipse Adoptium"));
            roots.push(
                local
                    .join("Packages")
                    .join("Microsoft.4297127D64EC6_8wekyb3d8bbwe")
                    .join("LocalCache")
                    .join("Local")
                    .join("runtime"),
            );
        }
        if let Ok(user_profile) = std::env::var("USERPROFILE") {
            let home = PathBuf::from(user_profile);
            roots.push(home.join(".jdks"));
            roots.push(home.join(".gradle").join("jdks"));
            roots.push(home.join("scoop").join("apps"));
        }
    }

    #[cfg(not(windows))]
    {
        roots.push(PathBuf::from("/usr/lib/jvm"));
        roots.push(PathBuf::from("/Library/Java/JavaVirtualMachines"));
        if let Ok(home) = std::env::var("HOME") {
            roots.push(PathBuf::from(home).join(".jdks"));
        }
    }

    roots
}

#[cfg(windows)]
fn scan_windows_registry_java_homes() -> Vec<PathBuf> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY};

    let mut homes = Vec::new();
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);

    // 常见发行商的注册表路径与值名映射
    const DIRECT_SUBKEY_SPECS: &[(&str, &str)] = &[
        (r"SOFTWARE\JavaSoft\JDK", "JavaHome"),
        (r"SOFTWARE\JavaSoft\Java Development Kit", "JavaHome"),
        (r"SOFTWARE\JavaSoft\Java Runtime Environment", "JavaHome"),
        (r"SOFTWARE\Azul Systems\Zulu", "InstallationPath"),
        (r"SOFTWARE\BellSoft\Liberica", "InstallationPath"),
    ];

    const MSI_NESTED_SPECS: &[&str] = &[
        r"SOFTWARE\Eclipse Adoptium\JDK",
        r"SOFTWARE\Eclipse Adoptium\JRE",
        r"SOFTWARE\AdoptOpenJDK\JDK",
        r"SOFTWARE\AdoptOpenJDK\JRE",
        r"SOFTWARE\Microsoft\JDK",
    ];

    for flags in [KEY_READ | KEY_WOW64_64KEY, KEY_READ | KEY_WOW64_32KEY] {
        for (root_path, value_name) in DIRECT_SUBKEY_SPECS {
            if let Ok(root_key) = hklm.open_subkey_with_flags(root_path, flags) {
                for sub_name in root_key.enum_keys().flatten() {
                    if let Ok(sub_key) = root_key.open_subkey_with_flags(&sub_name, flags)
                        && let Ok(val) = sub_key.get_value::<String, _>(value_name)
                    {
                        homes.push(PathBuf::from(val));
                    }
                }
            }
        }

        for root_path in MSI_NESTED_SPECS {
            if let Ok(root_key) = hklm.open_subkey_with_flags(root_path, flags) {
                for ver_name in root_key.enum_keys().flatten() {
                    let msi_sub = format!(r"{ver_name}\hotspot\MSI");
                    if let Ok(msi_key) = root_key.open_subkey_with_flags(&msi_sub, flags)
                        && let Ok(val) = msi_key.get_value::<String, _>("Path")
                    {
                        homes.push(PathBuf::from(val));
                    }
                }
            }
        }
    }

    homes
}

fn java_exe_name() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}

/// 去除 Windows `canonicalize` 产生的 `\\?\` 扩展路径前缀，避免日志与子进程参数冗长。
fn strip_win_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str()
            && let Some(stripped) = s.strip_prefix(r"\\?\")
            && !stripped.starts_with("UNC\\")
        {
            return PathBuf::from(stripped);
        }
    }
    path
}

/// 将用户输入的 JDK 目录或 `java.exe` 路径规范化为实际存在的 `java` 可执行文件路径。
fn normalize_java_executable(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    if path.is_dir() {
        let in_bin = path.join("bin").join(java_exe_name());
        if in_bin.is_file() {
            return Some(in_bin);
        }
        let direct = path.join(java_exe_name());
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}

/// 解析 `java -version` 输出文本，提取原始版本、主版本号、架构与发行商。
pub fn parse_java_version_output(exe_path: &Path, output: &str) -> Result<JavaInstallation> {
    // 查找第一个双引号内的版本号，例如 `openjdk version "21.0.5" 2024-10-15` 或 `java version "1.8.0_401"`
    let version_raw = output
        .lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            if lower.contains("version") {
                let first_quote = line.find('"')?;
                let rest = &line[first_quote + 1..];
                let second_quote = rest.find('"')?;
                Some(rest[..second_quote].trim().to_string())
            } else {
                None
            }
        })
        .ok_or_else(|| {
            CoreError::Java(format!(
                "无法从 `{}` 输出中解析 Java 版本号",
                exe_path.display()
            ))
        })?;

    let major_version = parse_java_major(&version_raw)
        .ok_or_else(|| CoreError::Java(format!("无法解析 Java 主版本号: `{version_raw}`")))?;

    let lower_all = output.to_ascii_lowercase();
    let arch = if lower_all.contains("aarch64") || lower_all.contains("arm64") {
        "aarch64"
    } else if lower_all.contains("64-bit") || lower_all.contains("amd64") {
        "x86_64"
    } else {
        "x86"
    }
    .to_string();

    let vendor = detect_java_vendor(&lower_all, exe_path);

    Ok(JavaInstallation {
        path: exe_path.to_path_buf(),
        version_raw,
        major_version,
        arch,
        vendor,
    })
}

fn parse_java_major(raw: &str) -> Option<u32> {
    let cleaned = raw.trim();
    let mut parts = cleaned.split(['.', '_', '-', '+']);
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        // 兼容 Java 8 及更早的 `1.8.0_xxx` 写法
        parts.next()?.parse().ok()
    } else {
        Some(first)
    }
}

fn detect_java_vendor(lower_output: &str, exe_path: &Path) -> Option<String> {
    let lower_path = exe_path.to_string_lossy().to_ascii_lowercase();
    if lower_output.contains("temurin") || lower_path.contains("adoptium") {
        Some("Adoptium Temurin".into())
    } else if lower_output.contains("microsoft") || lower_path.contains("microsoft") {
        Some("Microsoft OpenJDK".into())
    } else if lower_output.contains("zulu") || lower_path.contains("zulu") {
        Some("Azul Zulu".into())
    } else if lower_output.contains("corretto") || lower_path.contains("corretto") {
        Some("Amazon Corretto".into())
    } else if lower_output.contains("graalvm") {
        Some("GraalVM".into())
    } else if lower_output.contains("liberica") || lower_path.contains("bellsoft") {
        Some("BellSoft Liberica".into())
    } else if lower_output.contains("openjdk") {
        Some("OpenJDK".into())
    } else if lower_output.contains("java(tm)") || lower_path.contains("oracle") {
        Some("Oracle JDK".into())
    } else {
        None
    }
}

fn parse_mc_semver(version: &str) -> Option<(u32, u32, u32)> {
    // 截断后缀（如 `1.21.4-rc1` -> `1.21.4`）
    let core = version.split(['-', ' ']).next()?;
    let mut parts = core.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_java_mapping_matches_plan() {
        assert_eq!(required_java_major("1.12.2", None), 8);
        assert_eq!(required_java_major("1.16.5", None), 8);
        assert_eq!(required_java_major("1.17.1", None), 16);
        assert_eq!(required_java_major("1.18.2", None), 17);
        assert_eq!(required_java_major("1.20.4", None), 17);
        assert_eq!(required_java_major("1.20.5", None), 21);
        assert_eq!(required_java_major("1.21.4", None), 21);
        // 元数据显式声明优先
        assert_eq!(required_java_major("1.21.4", Some(21)), 21);
    }

    #[test]
    fn parse_java_8_and_21_outputs() {
        let j8_out = r#"java version "1.8.0_401"
Java(TM) SE Runtime Environment (build 1.8.0_401-b10)
Java HotSpot(TM) 64-Bit Server VM (build 25.401-b10, mixed mode)"#;
        let info8 = parse_java_version_output(Path::new(r"C:\Java\jdk8\bin\java.exe"), j8_out)
            .expect("解析 Java 8 失败");
        assert_eq!(info8.major_version, 8);
        assert_eq!(info8.version_raw, "1.8.0_401");
        assert_eq!(info8.arch, "x86_64");

        let j21_out = r#"openjdk version "21.0.5" 2024-10-15 LTS
OpenJDK Runtime Environment Temurin-21.0.5+11 (build 21.0.5+11-LTS)
OpenJDK 64-Bit Server VM Temurin-21.0.5+11 (build 21.0.5+11-LTS, mixed mode, sharing)"#;
        let info21 =
            parse_java_version_output(Path::new(r"C:\Adoptium\jdk-21\bin\java.exe"), j21_out)
                .expect("解析 Java 21 失败");
        assert_eq!(info21.major_version, 21);
        assert_eq!(info21.vendor.as_deref(), Some("Adoptium Temurin"));
        assert!(info21.is_64_bit());
    }

    #[test]
    fn select_best_java_prefers_exact_64bit() {
        let list = vec![
            JavaInstallation {
                path: PathBuf::from("j17-32"),
                version_raw: "17.0.10".into(),
                major_version: 17,
                arch: "x86".into(),
                vendor: None,
            },
            JavaInstallation {
                path: PathBuf::from("j17-64"),
                version_raw: "17.0.12".into(),
                major_version: 17,
                arch: "x86_64".into(),
                vendor: None,
            },
            JavaInstallation {
                path: PathBuf::from("j21-64"),
                version_raw: "21.0.5".into(),
                major_version: 21,
                arch: "x86_64".into(),
                vendor: None,
            },
        ];

        assert_eq!(
            select_best_java(&list, 17).map(|j| j.path.as_path()),
            Some(Path::new("j17-64"))
        );
        assert_eq!(
            select_best_java(&list, 16).map(|j| j.path.as_path()),
            Some(Path::new("j17-64"))
        );
        // Java 8 不应回退到 Java 17/21
        assert!(select_best_java(&list, 8).is_none());
    }
}
