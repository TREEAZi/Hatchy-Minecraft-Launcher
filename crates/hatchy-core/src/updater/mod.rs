//! 启动器自动更新核心引擎（零 GUI 依赖、零 `unsafe`）。
//!
//! 职责：
//! - SemVer 语义化版本解析与精确比对
//! - 静态 `latest.json` 多源（CDN 加速 + Cloudflare R2 + GitHub Releases）故障转移拉取与解析
//! - 多镜像 URL 流式下载、进度汇报、用户取消与 `SHA-256` 严格完整性校验
//! - 安全 ZIP 解压（严格拦截 `..` 路径穿越与绝对路径）至暂存目录
//! - 目标目录写权限预检、`sysinfo` 轮询等待旧进程退出、`.bak` 备份替换与失败自动回滚

pub mod bootstrap;

pub use bootstrap::{
    ApplyUpdateArgs, NormalStartupNotice, StartupAction, parse_current_startup_action,
    parse_startup_args, run_headless_apply_update, spawn_post_update_cleanup, spawn_self_updater,
};

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tracing::{info, warn};

use crate::{CoreError, Result};

/// 默认更新清单拉取源列表（按优先级依次故障转移：CDN 加速优先，Cloudflare R2 备用，GitHub Releases 兜底）。
pub const DEFAULT_UPDATE_MANIFEST_URLS: &[&str] = &[
    "https://dl.cdn.hatchy.top/latest.json",
    "https://dl.hatchy.top/latest.json",
    "https://github.com/TREEAZi/Hatchy-Minecraft-Launcher/releases/latest/download/latest.json",
];

/// 启动时后台静默检查更新的冷却周期（12 小时）。
pub const AUTO_UPDATE_CHECK_INTERVAL_SECS: i64 = 12 * 60 * 60;

/// 当前构建目标对应的 `latest.json` 平台资产键名。
pub const fn current_platform_key() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        "unknown"
    }
}

/// 静态版本清单（`latest.json`）反序列化模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    /// 最新版本号（如 `"0.2.0"` 或 `"v0.2.0"`）
    pub version: String,
    /// 发布日期（如 `"2026-12-10"`）
    #[serde(default)]
    pub pub_date: String,
    /// 更新日志说明（支持单字符串或字符串数组，兼容多行 commit 生成的 JSON）
    #[serde(default, deserialize_with = "deserialize_notes_flexible")]
    pub notes: String,
    /// 最低支持平滑自更新的版本号（预留字段）
    #[serde(default)]
    pub min_supported_version: Option<String>,
    /// 各平台安装包资产映射（如 `"windows-x86_64"`）
    #[serde(default)]
    pub assets: BTreeMap<String, UpdateAsset>,
}

/// 单个平台的安装包资产条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAsset {
    /// 按优先级排列的压缩包下载链接（主源失败自动回退后续源）
    #[serde(default)]
    pub urls: Vec<String>,
    /// 压缩包字节大小
    #[serde(default)]
    pub size: u64,
    /// 压缩包 SHA-256 十六进制摘要（64 位）
    #[serde(default)]
    pub sha256: String,
    /// 可选 Ed25519 签名（预留字段，向后兼容）
    #[serde(default)]
    pub signature: Option<String>,
    /// 可选直链单文件 exe 地址（兼容 CI 附加字段）
    #[serde(default)]
    pub exe_url: Option<String>,
    /// 可选单文件 exe 大小
    #[serde(default)]
    pub exe_size: Option<u64>,
    /// 可选单文件 exe SHA-256
    #[serde(default)]
    pub exe_sha256: Option<String>,
}

/// 检测到可用的新版本详情。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// 当前正在运行的版本号
    pub current_version: String,
    /// 远端最新版本号（已剥离前导 `v`/`V`）
    pub version: String,
    /// 发布日期
    pub pub_date: String,
    /// 更新日志
    pub notes: String,
    /// 压缩包下载源列表（按优先级排序）
    pub urls: Vec<String>,
    /// 压缩包大小（字节，0 表示清单未标注）
    pub size: u64,
    /// 压缩包预期 SHA-256 摘要（小写 64 位十六进制）
    pub sha256: String,
    /// 命中清单的来源地址
    pub manifest_source: String,
}

/// 更新包下载与解压阶段的实时进度快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateDownloadProgress {
    /// 已下载字节数
    pub downloaded: u64,
    /// 总字节数（若服务端或清单提供了体积）
    pub total: Option<u64>,
    /// 当前下载速率（字节/秒）
    pub speed_bps: u64,
    /// 阶段提示文本
    pub stage: String,
}

/// 已完成下载、SHA-256 校验与安全解压的就绪更新包信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    /// 目标新版本号
    pub version: String,
    /// 下载保存的 zip 压缩包路径
    pub zip_path: PathBuf,
    /// 解压后的暂存根目录（`.hatchy/updates/stage-{version}`）
    pub stage_dir: PathBuf,
    /// 暂存目录内的新版主可执行文件路径（`hatchy.exe`）
    pub stage_exe: PathBuf,
}

/// 无头更新器执行文件替换后的结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyUpdateOutcome {
    /// 本次成功写入/覆盖的文件数
    pub replaced_files: usize,
    /// 原主程序的 `.bak` 备份路径（存在时供新版进程启动后清理）
    pub backup_exe_path: Option<PathBuf>,
}

/// 语义化版本号（SemVer 2.0.0 子集：支持主/次/修订号与预发布标签，忽略 `+build` 元数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreIdent>,
}

/// SemVer 预发布段标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreIdent {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            // SemVer 2.0.0：纯数字预发布段优先级低于包含字母/连字符的段
            (Self::Numeric(_), Self::AlphaNumeric(_)) => Ordering::Less,
            (Self::AlphaNumeric(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNumeric(a), Self::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                // 正式版 > 预发布版
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl SemVer {
    /// 解析语义化版本字符串（兼容可选前导 `v` / `V`、可选补丁号缺失与 `+build` 元数据）。
    pub fn parse(raw: &str) -> Option<Self> {
        let cleaned = normalize_version_str(raw);
        if cleaned.is_empty() {
            return None;
        }
        // 剥离构建元数据（`+...` 不参与版本优先级比较）
        let without_build = cleaned.split('+').next()?.trim();
        let (core, pre_str) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };

        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = match parts.next() {
            Some(p) => p.parse::<u64>().ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }

        let mut pre = Vec::new();
        if let Some(p_raw) = pre_str {
            if p_raw.is_empty() {
                return None;
            }
            for seg in p_raw.split('.') {
                if seg.is_empty() {
                    return None;
                }
                if seg.bytes().all(|b| b.is_ascii_digit()) {
                    pre.push(PreIdent::Numeric(seg.parse::<u64>().ok()?));
                } else {
                    pre.push(PreIdent::AlphaNumeric(seg.to_string()));
                }
            }
        }

        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

/// 规整版本字符串：去除首尾空白与可选的前导 `v` / `V`。
pub fn normalize_version_str(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

/// 比较两个版本号的语义化先后顺序。
pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    let va = SemVer::parse(a)?;
    let vb = SemVer::parse(b)?;
    Some(va.cmp(&vb))
}

/// 判断 `remote` 是否严格新于 `current`。
pub fn is_newer_version(current: &str, remote: &str) -> bool {
    matches!(compare_versions(remote, current), Some(Ordering::Greater))
}

/// 将静态 `latest.json` 内容解析为可下载的更新详情（若未比当前版本新则返回 `Ok(None)`）。
pub fn resolve_update_from_manifest(
    manifest: UpdateManifest,
    current_version: &str,
    platform_key: &str,
    manifest_source: &str,
) -> Result<Option<AvailableUpdate>> {
    let remote_ver = normalize_version_str(&manifest.version);
    if SemVer::parse(&remote_ver).is_none() {
        return Err(CoreError::Meta(format!(
            "更新清单版本号格式无效: {}",
            manifest.version
        )));
    }
    if !is_newer_version(current_version, &remote_ver) {
        return Ok(None);
    }

    let Some(asset) = manifest.assets.get(platform_key) else {
        return Err(CoreError::Meta(format!(
            "更新清单未包含当前平台（{platform_key}）的安装包"
        )));
    };

    let urls: Vec<String> = asset
        .urls
        .iter()
        .map(|u| u.trim().to_string())
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .collect();
    if urls.is_empty() {
        return Err(CoreError::Meta("更新清单缺少有效的安装包下载地址".into()));
    }

    let sha256 = asset.sha256.trim().to_ascii_lowercase();
    if !is_valid_sha256_hex(&sha256) {
        return Err(CoreError::Meta("更新清单缺少有效的 SHA-256 校验值".into()));
    }

    Ok(Some(AvailableUpdate {
        current_version: normalize_version_str(current_version),
        version: remote_ver,
        pub_date: manifest.pub_date.trim().to_string(),
        notes: manifest.notes.trim().to_string(),
        urls,
        size: asset.size,
        sha256,
        manifest_source: manifest_source.to_string(),
    }))
}

/// 按优先级依次请求静态 `latest.json`（主源失败自动回退备用源），检查是否存在新版本。
pub async fn check_for_update(
    client: &Client,
    current_version: &str,
    manifest_urls: &[&str],
) -> Result<Option<AvailableUpdate>> {
    if manifest_urls.is_empty() {
        return Err(CoreError::Config("未配置任何更新清单源地址".into()));
    }

    let mut last_error: Option<String> = None;
    for &url in manifest_urls {
        info!(url, "正在拉取启动器更新清单...");
        let resp = match client
            .get(url)
            .header(reqwest::header::CACHE_CONTROL, "no-cache")
            .timeout(Duration::from_secs(15))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => {
                warn!(url, error = %err, "拉取更新清单失败，尝试下一个备用源");
                last_error = Some(err.to_string());
                continue;
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            warn!(url, %status, "更新清单源返回非成功状态码，尝试下一个备用源");
            last_error = Some(format!("HTTP {status}"));
            continue;
        }

        let body = match resp.text().await {
            Ok(text) => text,
            Err(err) => {
                warn!(url, error = %err, "读取更新清单响应体失败，尝试下一个备用源");
                last_error = Some(err.to_string());
                continue;
            }
        };

        let manifest: UpdateManifest = match serde_json::from_str(&body) {
            Ok(m) => m,
            Err(err) => {
                warn!(url, error = %err, "解析更新清单 JSON 失败，尝试下一个备用源");
                last_error = Some(format!("JSON 解析失败: {err}"));
                continue;
            }
        };

        return resolve_update_from_manifest(
            manifest,
            current_version,
            current_platform_key(),
            url,
        );
    }

    Err(CoreError::Download(format!(
        "所有更新源均不可达: {}",
        last_error.unwrap_or_else(|| "未知网络错误".into())
    )))
}

/// 下载更新压缩包（支持多源故障转移、断点复用已校验包与随时取消），
/// 严格执行 `SHA-256` 校验并安全解压到 `.hatchy/updates/stage-{version}/`。
pub async fn download_and_stage_update<F>(
    client: &Client,
    update: &AvailableUpdate,
    updates_dir: &Path,
    cancel_flag: &Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<StagedUpdate>
where
    F: FnMut(UpdateDownloadProgress) + Send,
{
    if cancel_flag.load(AtomicOrdering::Relaxed) {
        return Err(CoreError::Cancelled);
    }
    fs::create_dir_all(updates_dir)?;

    let safe_ver = sanitize_version_for_filename(&update.version);
    let zip_path = updates_dir.join(format!("hatchy-{safe_ver}.zip"));
    let part_path = updates_dir.join(format!("hatchy-{safe_ver}.zip.part"));
    let stage_dir = updates_dir.join(format!("stage-{safe_ver}"));

    // 若本地已存在同版本压缩包且 SHA-256 已匹配，直接复用跳过重复下载
    let already_valid = if zip_path.is_file() {
        verify_file_sha256(&zip_path, &update.sha256).unwrap_or(false)
    } else {
        false
    };

    if already_valid {
        info!(zip = %zip_path.display(), "检测到已校验通过的本地更新包，跳过重复下载");
        let file_size = fs::metadata(&zip_path)
            .map(|m| m.len())
            .unwrap_or(update.size);
        on_progress(UpdateDownloadProgress {
            downloaded: file_size,
            total: Some(file_size),
            speed_bps: 0,
            stage: "本地更新包校验通过，正在解压...".into(),
        });
    } else {
        let mut downloaded_ok = false;
        let mut last_err = String::new();

        for (idx, url) in update.urls.iter().enumerate() {
            if cancel_flag.load(AtomicOrdering::Relaxed) {
                let _ = fs::remove_file(&part_path);
                return Err(CoreError::Cancelled);
            }

            let source_label = if idx == 0 {
                "主下载源"
            } else {
                "备用下载源"
            };
            info!(url, source_label, "开始下载启动器更新包...");
            on_progress(UpdateDownloadProgress {
                downloaded: 0,
                total: (update.size > 0).then_some(update.size),
                speed_bps: 0,
                stage: format!("正在连接{source_label}..."),
            });

            match stream_download_and_verify(
                client,
                url,
                &part_path,
                update.size,
                &update.sha256,
                cancel_flag,
                source_label,
                &mut on_progress,
            )
            .await
            {
                Ok(()) => {
                    downloaded_ok = true;
                    break;
                }
                Err(CoreError::Cancelled) => {
                    let _ = fs::remove_file(&part_path);
                    return Err(CoreError::Cancelled);
                }
                Err(err) => {
                    warn!(url, error = %err, "当前更新包下载源失败，清理临时文件并尝试下一源");
                    let _ = fs::remove_file(&part_path);
                    last_err = err.to_string();
                }
            }
        }

        if !downloaded_ok {
            return Err(CoreError::Download(format!(
                "更新包下载或校验失败: {last_err}"
            )));
        }

        if zip_path.exists() {
            let _ = fs::remove_file(&zip_path);
        }
        fs::rename(&part_path, &zip_path)?;
    }

    if cancel_flag.load(AtomicOrdering::Relaxed) {
        return Err(CoreError::Cancelled);
    }

    on_progress(UpdateDownloadProgress {
        downloaded: update.size,
        total: (update.size > 0).then_some(update.size),
        speed_bps: 0,
        stage: "SHA-256 校验通过，正在安全解压更新包...".into(),
    });

    // 解压属于同步磁盘 I/O，在阻塞线程池中执行避免阻塞 Tokio worker
    let zip_clone = zip_path.clone();
    let stage_clone = stage_dir.clone();
    let stage_exe =
        tokio::task::spawn_blocking(move || extract_update_zip_safely(&zip_clone, &stage_clone))
            .await
            .map_err(|err| CoreError::Download(format!("解压线程异常中断: {err}")))??;

    Ok(StagedUpdate {
        version: update.version.clone(),
        zip_path,
        stage_dir,
        stage_exe,
    })
}

#[allow(clippy::too_many_arguments)]
async fn stream_download_and_verify<F>(
    client: &Client,
    url: &str,
    part_path: &Path,
    expected_size: u64,
    expected_sha256: &str,
    cancel_flag: &Arc<AtomicBool>,
    source_label: &str,
    on_progress: &mut F,
) -> Result<()>
where
    F: FnMut(UpdateDownloadProgress),
{
    let mut resp = client
        .get(url)
        .timeout(Duration::from_secs(300))
        .send()
        .await?;

    if !resp.status().is_success() {
        return Err(CoreError::Download(format!(
            "下载响应异常: HTTP {}",
            resp.status()
        )));
    }

    let total = resp
        .content_length()
        .filter(|&len| len > 0)
        .or_else(|| (expected_size > 0).then_some(expected_size));

    let mut file = File::create(part_path)?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let mut window_bytes = 0u64;
    let mut window_start = Instant::now();
    let mut last_emit = Instant::now();
    let mut speed_bps = 0u64;

    while let Some(chunk) = resp.chunk().await? {
        if cancel_flag.load(AtomicOrdering::Relaxed) {
            return Err(CoreError::Cancelled);
        }
        file.write_all(&chunk)?;
        hasher.update(&chunk);

        let len = chunk.len() as u64;
        downloaded = downloaded.saturating_add(len);
        window_bytes = window_bytes.saturating_add(len);

        let elapsed = window_start.elapsed().as_secs_f64();
        if elapsed >= 0.4 {
            speed_bps = (window_bytes as f64 / elapsed) as u64;
            window_bytes = 0;
            window_start = Instant::now();
        }

        if last_emit.elapsed().as_millis() >= 100 {
            last_emit = Instant::now();
            on_progress(UpdateDownloadProgress {
                downloaded,
                total,
                speed_bps,
                stage: format!("正在从{source_label}下载更新包..."),
            });
        }
    }

    file.flush()?;
    drop(file);

    on_progress(UpdateDownloadProgress {
        downloaded,
        total: total.or(Some(downloaded)),
        speed_bps,
        stage: "下载完成，正在验证 SHA-256 完整性...".into(),
    });

    let actual_hex = encode_hex_lower(&hasher.finalize());
    if !actual_hex.eq_ignore_ascii_case(expected_sha256.trim()) {
        return Err(CoreError::Download(format!(
            "更新包 SHA-256 校验不一致（期望 {expected_sha256}，实际 {actual_hex}）"
        )));
    }

    Ok(())
}

/// 计算指定文件的 SHA-256 小写十六进制摘要。
pub fn compute_file_sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(encode_hex_lower(&hasher.finalize()))
}

/// 校验文件 SHA-256 是否与预期摘要一致（忽略大小写）。
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<bool> {
    let actual = compute_file_sha256(path)?;
    Ok(actual.eq_ignore_ascii_case(expected_hex.trim()))
}

/// 安全解压更新压缩包到 `stage_dir`，严格拒绝路径穿越（Zip Slip），并返回内含 `hatchy.exe` 的路径。
///
/// 若压缩包内所有文件包裹在唯一一层顶层子目录内（例如 `Hatchy-0.2.0/hatchy.exe`），
/// 会自动将其规整平铺至 `stage_dir` 根目录，确保 `stage_dir/hatchy.exe` 位于统一位置。
pub fn extract_update_zip_safely(zip_path: &Path, stage_dir: &Path) -> Result<PathBuf> {
    if stage_dir.exists() {
        fs::remove_dir_all(stage_dir)?;
    }
    fs::create_dir_all(stage_dir)?;

    let file = File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file)?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let raw_name = entry.name().to_string();

        // 严格防路径穿越：必须能被 zip::enclosed_name 安全解析且不得含父目录或绝对前缀
        let Some(rel_path) = entry.enclosed_name() else {
            let _ = fs::remove_dir_all(stage_dir);
            return Err(CoreError::Download(format!(
                "更新压缩包包含非法路径条目，已拒绝解压: {raw_name}"
            )));
        };
        if rel_path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            let _ = fs::remove_dir_all(stage_dir);
            return Err(CoreError::Download(format!(
                "更新压缩包包含越界路径，已拒绝解压: {raw_name}"
            )));
        }

        let out_path = stage_dir.join(&rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out_file = File::create(&out_path)?;
            io::copy(&mut entry, &mut out_file)?;
            out_file.flush()?;
        }
    }

    // 定位可执行文件；若包裹在单层顶层目录中则平铺上移到 stage_dir 根目录
    let expected_exe_name = default_launcher_exe_name();
    if let Some(direct) = find_exe_in_dir(stage_dir, expected_exe_name) {
        return validate_staged_exe(direct);
    }

    // 检查是否存在唯一顶层子目录包裹
    let top_entries: Vec<PathBuf> = fs::read_dir(stage_dir)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    if top_entries.len() == 1 && top_entries[0].is_dir() {
        let nested_dir = &top_entries[0];
        if find_exe_in_dir(nested_dir, expected_exe_name).is_some() {
            flatten_single_nested_dir(nested_dir, stage_dir)?;
            if let Some(flattened_exe) = find_exe_in_dir(stage_dir, expected_exe_name) {
                return validate_staged_exe(flattened_exe);
            }
        }
    }

    let _ = fs::remove_dir_all(stage_dir);
    Err(CoreError::Download(format!(
        "更新包解压后未找到 {expected_exe_name}，安装包结构无效"
    )))
}

fn validate_staged_exe(exe_path: PathBuf) -> Result<PathBuf> {
    let meta = fs::metadata(&exe_path)?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(CoreError::Download(
            "解压出的新版可执行文件为空或已损坏".into(),
        ));
    }
    Ok(exe_path)
}

fn flatten_single_nested_dir(nested_dir: &Path, stage_dir: &Path) -> Result<()> {
    let items: Vec<PathBuf> = fs::read_dir(nested_dir)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    for item in items {
        if let Some(name) = item.file_name() {
            let dest = stage_dir.join(name);
            fs::rename(&item, &dest)?;
        }
    }
    let _ = fs::remove_dir(nested_dir);
    Ok(())
}

/// 预检目标安装目录是否具备普通写入权限（创建并立即清理探测文件）。
pub fn verify_dir_writable(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        return Err(CoreError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("目标目录不存在: {}", dir.display()),
        )));
    }
    let probe = dir.join(format!(".hatchy-write-probe-{}.tmp", std::process::id()));
    let mut f = File::create(&probe)?;
    f.write_all(b"hatchy")?;
    f.flush()?;
    drop(f);
    let _ = fs::remove_file(&probe);
    Ok(())
}

/// 使用 `sysinfo` 轮询等待指定 PID 进程彻底退出（每 150ms 检查一次，零 `unsafe`）。
///
/// 在超时前进程完全退出返回 `true`，超时仍存活返回 `false`。
pub fn wait_for_process_exit(pid: u32, timeout: Duration) -> bool {
    if pid == 0 || pid == std::process::id() {
        return true;
    }
    let target_pid = Pid::from_u32(pid);
    let deadline = Instant::now() + timeout;

    loop {
        // 每轮使用干净的 System 实例仅查询目标 PID，避免已退出进程残留在缓存中
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[target_pid]),
            ProcessRefreshKind::new(),
        );
        if sys.process(target_pid).is_none() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// 将 `stage_dir` 中的新版文件安全替换到 `target_dir`（`.bak` 原子备份 + 失败自动回滚）。
///
/// 规则：
/// - 校验 `stage_dir` 与 `target_dir` 非同一目录，避免自覆盖；
/// - 带短暂重试将 `<target_dir>/<target_exe_name>` 备份为 `<target_exe_name>.bak`；
/// - 将 `stage_dir` 中的主程序与附带文件覆盖复制到 `target_dir`；
/// - 若复制阶段发生任何错误，立即删除残缺新文件并把 `.bak` 还原为原可执行文件。
pub fn apply_staged_files_with_rollback(
    stage_dir: &Path,
    target_dir: &Path,
    target_exe_name: &str,
) -> Result<ApplyUpdateOutcome> {
    if !stage_dir.is_dir() {
        return Err(CoreError::Download(format!(
            "暂存更新目录不存在: {}",
            stage_dir.display()
        )));
    }
    if !target_dir.is_dir() {
        return Err(CoreError::Download(format!(
            "目标安装目录不存在: {}",
            target_dir.display()
        )));
    }

    // 防止误调用把暂存目录当成目标目录导致自毁或死循环
    if paths_refer_to_same_dir(stage_dir, target_dir) {
        return Err(CoreError::Download(
            "更新目标目录与暂存目录相同，已中止覆盖操作".into(),
        ));
    }

    let default_exe = default_launcher_exe_name();
    let stage_exe = find_exe_in_dir(stage_dir, target_exe_name)
        .or_else(|| find_exe_in_dir(stage_dir, default_exe))
        .ok_or_else(|| {
            CoreError::Download(format!(
                "暂存目录中未找到新版可执行文件（{target_exe_name} / {default_exe}）"
            ))
        })?;

    let target_exe = target_dir.join(target_exe_name);
    let backup_exe = target_dir.join(format!("{target_exe_name}.bak"));

    // 若上次残留了旧 .bak，先尝试清理
    if backup_exe.exists() {
        let _ = remove_file_with_retry(&backup_exe, 5, Duration::from_millis(150));
    }

    // 1. 备份当前旧版主程序（带重试规避旧进程句柄或杀软短暂占用）
    let mut backed_up = false;
    if target_exe.exists() {
        rename_with_retry(&target_exe, &backup_exe, 25, Duration::from_millis(200))?;
        backed_up = true;
    }

    // 2. 复制新版主程序及未来可能附带的同级文件/子目录
    let copy_result = (|| -> Result<usize> {
        let mut replaced = 0usize;
        // 主可执行文件写入到目标原文件名（即便用户改过本地 exe 名也能精准覆盖）
        fs::copy(&stage_exe, &target_exe)?;
        let copied_size = fs::metadata(&target_exe)?.len();
        let stage_size = fs::metadata(&stage_exe)?.len();
        if copied_size == 0 || copied_size != stage_size {
            return Err(CoreError::Download(
                "写入新版主程序后文件大小校验不一致".into(),
            ));
        }
        replaced += 1;

        // 同步复制 stage_dir 中除主 exe 以外的其他附带文件/目录（面向未来多文件扩展）
        let stage_exe_name = stage_exe
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(default_exe);
        replaced += copy_extra_stage_entries(stage_dir, target_dir, stage_exe_name)?;
        Ok(replaced)
    })();

    match copy_result {
        Ok(replaced_files) => Ok(ApplyUpdateOutcome {
            replaced_files,
            backup_exe_path: backed_up.then_some(backup_exe),
        }),
        Err(err) => {
            warn!(error = %err, "更新文件覆盖失败，正在回滚至原版本...");
            if backed_up {
                let _ = fs::remove_file(&target_exe);
                if let Err(rb_err) =
                    rename_with_retry(&backup_exe, &target_exe, 10, Duration::from_millis(150))
                {
                    warn!(error = %rb_err, "自动回滚 .bak 失败");
                }
            }
            Err(err)
        }
    }
}

fn copy_extra_stage_entries(
    stage_dir: &Path,
    target_dir: &Path,
    skip_root_exe_name: &str,
) -> Result<usize> {
    copy_dir_recursive(stage_dir, target_dir, Some(skip_root_exe_name))
}

fn copy_dir_recursive(
    src_dir: &Path,
    dst_dir: &Path,
    skip_file_name_at_this_level: Option<&str>,
) -> Result<usize> {
    let mut count = 0usize;
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let src_path = entry.path();
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();

        if let Some(skip) = skip_file_name_at_this_level
            && name_str.eq_ignore_ascii_case(skip)
        {
            continue;
        }
        // 绝不把临时日志或备份文件覆盖到目标目录
        if name_str.ends_with(".bak") || name_str == ".hatchy" {
            continue;
        }

        let dst_path = dst_dir.join(&file_name);
        if src_path.is_dir() {
            fs::create_dir_all(&dst_path)?;
            count += copy_dir_recursive(&src_path, &dst_path, None)?;
        } else if src_path.is_file() {
            fs::copy(&src_path, &dst_path)?;
            count += 1;
        }
    }
    Ok(count)
}

fn rename_with_retry(
    from: &Path,
    to: &Path,
    max_attempts: usize,
    interval: Duration,
) -> Result<()> {
    let mut last_err: Option<io::Error> = None;
    for attempt in 0..max_attempts.max(1) {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < max_attempts {
                    std::thread::sleep(interval);
                }
            }
        }
    }
    Err(CoreError::Io(last_err.unwrap_or_else(|| {
        io::Error::other("重命名原可执行文件失败")
    })))
}

fn remove_file_with_retry(path: &Path, max_attempts: usize, interval: Duration) -> Result<()> {
    let mut last_err: Option<io::Error> = None;
    for attempt in 0..max_attempts.max(1) {
        if !path.exists() {
            return Ok(());
        }
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < max_attempts {
                    std::thread::sleep(interval);
                }
            }
        }
    }
    Err(CoreError::Io(
        last_err.unwrap_or_else(|| io::Error::other("删除文件失败")),
    ))
}

fn paths_refer_to_same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

fn find_exe_in_dir(dir: &Path, expected_name: &str) -> Option<PathBuf> {
    let direct = dir.join(expected_name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.eq_ignore_ascii_case(expected_name)
        {
            return Some(path);
        }
    }
    None
}

fn default_launcher_exe_name() -> &'static str {
    #[cfg(windows)]
    {
        "hatchy.exe"
    }
    #[cfg(not(windows))]
    {
        "hatchy"
    }
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 兼容 `latest.json` 中 `notes` 字段为单字符串、字符串数组或 `null` 的情况。
fn deserialize_notes_flexible<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NotesValue {
        Text(String),
        Lines(Vec<String>),
    }

    match Option::<NotesValue>::deserialize(deserializer)? {
        Some(NotesValue::Text(s)) => Ok(s),
        Some(NotesValue::Lines(lines)) => Ok(lines.join("\n")),
        None => Ok(String::new()),
    }
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn sanitize_version_for_filename(ver: &str) -> String {
    let clean = normalize_version_str(ver);
    let sanitized: String = clean
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "latest".to_string()
    } else {
        sanitized
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hatchy_updater_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建测试临时目录失败");
        dir
    }

    #[test]
    fn semver_parsing_and_comparison_covers_prerelease_and_v_prefix() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("v0.1.9", "0.1.10"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));

        // 预发布版本低于同号正式版
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
        assert!(is_newer_version("0.2.0-alpha.1", "0.2.0-beta.1"));
        assert!(is_newer_version("0.2.0-beta.2", "0.2.0-beta.10"));

        // 构建元数据不影响优先级
        assert_eq!(
            compare_versions("0.2.0+build.1", "0.2.0+build.99"),
            Some(Ordering::Equal)
        );
        assert_eq!(SemVer::parse("not-a-version"), None);
    }

    #[test]
    fn resolve_manifest_parses_r2_and_github_dual_sources() {
        let json = r#"{
            "version": "0.2.0",
            "pub_date": "2026-12-10",
            "notes": "- 新增自动更新\n- 修复已知问题",
            "min_supported_version": "0.1.0",
            "assets": {
                "windows-x86_64": {
                    "urls": [
                        "https://dl.cdn.hatchy.top/releases/v0.2.0/Hatchy-windows-x86_64.zip",
                        "https://dl.hatchy.top/releases/v0.2.0/Hatchy-windows-x86_64.zip",
                        "https://github.com/TREEAZi/Hatchy-Minecraft-Launcher/releases/download/v0.2.0/Hatchy-windows-x86_64.zip"
                    ],
                    "size": 12582912,
                    "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                    "exe_url": "https://dl.cdn.hatchy.top/releases/v0.2.0/hatchy.exe"
                }
            }
        }"#;

        let manifest: UpdateManifest = serde_json::from_str(json).expect("解析 latest.json 失败");
        let resolved = resolve_update_from_manifest(
            manifest.clone(),
            "0.1.0",
            "windows-x86_64",
            DEFAULT_UPDATE_MANIFEST_URLS[0],
        )
        .expect("解析可用更新失败")
        .expect("应当检测到新版本");

        assert_eq!(resolved.version, "0.2.0");
        assert_eq!(resolved.urls.len(), 3);
        assert_eq!(resolved.size, 12582912);

        // 当前版本已是 0.2.0 时返回 None
        let up_to_date = resolve_update_from_manifest(
            manifest,
            "0.2.0",
            "windows-x86_64",
            DEFAULT_UPDATE_MANIFEST_URLS[0],
        )
        .expect("同版本比对不应报错");
        assert!(up_to_date.is_none());

        // 兼容多行 commit 在 PowerShell 下序列化为字符串数组的 notes 字段
        let array_notes_json = r#"{
            "version": "0.2.0",
            "pub_date": "2026-12-10",
            "notes": ["feat: 新增自动更新", "", "- 支持双源切换"],
            "assets": {
                "windows-x86_64": {
                    "urls": ["https://dl.hatchy.top/releases/v0.2.0/Hatchy-windows-x86_64.zip"],
                    "size": 1024,
                    "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                }
            }
        }"#;
        let parsed: UpdateManifest =
            serde_json::from_str(array_notes_json).expect("应兼容字符串数组格式的 notes");
        assert_eq!(parsed.notes, "feat: 新增自动更新\n\n- 支持双源切换");
    }

    #[test]
    fn sha256_verification_matches_and_detects_tampering() {
        let dir = unique_temp_dir("sha256");
        let file = dir.join("payload.bin");
        fs::write(&file, b"hatchy-auto-update-test").unwrap();

        let digest = compute_file_sha256(&file).unwrap();
        assert_eq!(digest.len(), 64);
        assert!(verify_file_sha256(&file, &digest.to_ascii_uppercase()).unwrap());
        assert!(!verify_file_sha256(&file, &"0".repeat(64)).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_zip_safely_flattens_nested_dir_and_rejects_path_traversal() {
        let dir = unique_temp_dir("zip");
        let exe_name = default_launcher_exe_name();

        // 1. 正常带单层包裹目录的 zip
        let good_zip = dir.join("good.zip");
        {
            let f = File::create(&good_zip).unwrap();
            let mut writer = zip::ZipWriter::new(f);
            writer
                .start_file(
                    format!("Hatchy-0.2.0/{exe_name}"),
                    SimpleFileOptions::default(),
                )
                .unwrap();
            writer.write_all(b"MZ-NEW-BINARY").unwrap();
            writer
                .start_file("Hatchy-0.2.0/README.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"notes").unwrap();
            writer.finish().unwrap();
        }
        let stage_good = dir.join("stage-good");
        let exe = extract_update_zip_safely(&good_zip, &stage_good).expect("正常压缩包应解压成功");
        assert_eq!(exe, stage_good.join(exe_name));
        assert!(stage_good.join("README.txt").is_file());

        // 2. 含路径穿越（../evil.exe）的恶意 zip 必须被拒绝
        let evil_zip = dir.join("evil.zip");
        {
            let f = File::create(&evil_zip).unwrap();
            let mut writer = zip::ZipWriter::new(f);
            writer
                .start_file("../escape.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"pwned").unwrap();
            writer.finish().unwrap();
        }
        let stage_evil = dir.join("stage-evil");
        let err = extract_update_zip_safely(&evil_zip, &stage_evil);
        assert!(err.is_err());
        assert!(!dir.join("escape.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_staged_files_replaces_exe_creates_bak_and_guards_same_dir() {
        let dir = unique_temp_dir("apply");
        let target_dir = dir.join("app");
        let stage_dir = dir.join("stage");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let exe_name = default_launcher_exe_name();
        fs::write(target_dir.join(exe_name), b"OLD-EXE-CONTENT").unwrap();
        fs::write(stage_dir.join(exe_name), b"NEW-EXE-CONTENT-V2").unwrap();
        fs::write(stage_dir.join("extra.dat"), b"EXTRA-ASSET").unwrap();

        // 防止同目录误覆盖
        assert!(apply_staged_files_with_rollback(&target_dir, &target_dir, exe_name).is_err());

        // 正常替换
        let outcome =
            apply_staged_files_with_rollback(&stage_dir, &target_dir, exe_name).expect("替换失败");
        assert_eq!(outcome.replaced_files, 2);
        assert_eq!(
            fs::read(target_dir.join(exe_name)).unwrap(),
            b"NEW-EXE-CONTENT-V2"
        );
        assert_eq!(
            fs::read(target_dir.join("extra.dat")).unwrap(),
            b"EXTRA-ASSET"
        );
        let bak = outcome.backup_exe_path.expect("应生成 .bak 备份");
        assert_eq!(fs::read(&bak).unwrap(), b"OLD-EXE-CONTENT");

        // 写权限探测通过
        verify_dir_writable(&target_dir).expect("临时目录应可写");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_staged_files_rolls_back_bak_when_copy_fails() {
        let dir = unique_temp_dir("rollback");
        let target_dir = dir.join("app");
        let stage_dir = dir.join("stage");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let exe_name = default_launcher_exe_name();
        fs::write(target_dir.join(exe_name), b"ORIGINAL-GOOD-EXE").unwrap();
        // 放置一个 0 字节的损坏 stage exe 触发大小校验失败与自动回滚
        fs::write(stage_dir.join(exe_name), b"").unwrap();

        let res = apply_staged_files_with_rollback(&stage_dir, &target_dir, exe_name);
        assert!(res.is_err());
        // 必须自动还原原版本且不遗留 .bak
        assert_eq!(
            fs::read(target_dir.join(exe_name)).unwrap(),
            b"ORIGINAL-GOOD-EXE"
        );
        assert!(!target_dir.join(format!("{exe_name}.bak")).exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
