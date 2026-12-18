//! Adoptium（Eclipse Temurin）官方 JRE 自动下载与托管解压模块。
//!
//! 免去玩家手动寻找并安装 Java 的门槛：按本机 OS 与架构拉取 Temurin 官方 JRE 压缩包，
//! 校验 SHA-256 后解压至启动器托管目录（`.hatchy/runtimes/temurin-<major>/`）并自动探测可用路径。

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use tracing::{debug, info};

use crate::download::{
    BytesDownloadRequest, Checksum, DownloadControl, DownloadEngine, FileDownloadRequest,
    SourceStrategy, TransferPolicy, TransferProgress,
};
use crate::error::{CoreError, Result};
use crate::java::{JavaInstallation, probe_java_executable};

const ADOPTIUM_API_BASE: &str = "https://api.adoptium.net/v3/assets/latest";
const ADOPTIUM_RELEASES_URL: &str = "https://api.adoptium.net/v3/info/available_releases";

/// Adoptium JRE 下载源选择（首项为官方源，其余为实测可用的国内高校/科研开源镜像源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AdoptiumMirrorSource {
    /// Adoptium 官方源（GitHub Release）
    #[default]
    Official,
    /// 清华大学开源软件镜像站（TUNA）
    Tuna,
    /// 南京大学开源镜像站（NJU）
    Nju,
    /// 中国科技云开源镜像站（CSTCloud）
    CstCloud,
    /// 兰州大学开源软件镜像站（LZU）
    Lzu,
}

impl AdoptiumMirrorSource {
    /// 按展示顺序排列的全部可选下载源（首项为官方源，其余为国内镜像源）。
    pub const ALL: &'static [Self] = &[
        Self::Official,
        Self::Tuna,
        Self::Nju,
        Self::CstCloud,
        Self::Lzu,
    ];

    /// 返回面向用户的中文展示名称。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Official => "Adoptium 官方源",
            Self::Tuna => "清华大学镜像源 (TUNA)",
            Self::Nju => "南京大学镜像源 (NJU)",
            Self::CstCloud => "中国科技云镜像源 (CSTCloud)",
            Self::Lzu => "兰州大学镜像源 (LZU)",
        }
    }

    /// 根据下拉框展示名称反查对应下载源。
    pub fn from_display_name(name: &str) -> Option<Self> {
        let trimmed = name.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|src| src.display_name() == trimmed)
    }

    /// 返回镜像站根地址（官方源返回 `None`）。
    pub const fn mirror_root(self) -> Option<&'static str> {
        match self {
            Self::Official => None,
            Self::Tuna => Some("https://mirrors.tuna.tsinghua.edu.cn/Adoptium"),
            Self::Nju => Some("https://mirrors.nju.edu.cn/adoptium"),
            Self::CstCloud => Some("https://mirrors.cstcloud.cn/Adoptium"),
            Self::Lzu => Some("https://mirrors.lzu.edu.cn/Adoptium"),
        }
    }

    /// 构造指定主版本、类型（`jre`/`jdk`）、架构与系统的镜像目录 URL。
    pub fn build_mirror_dir_url(
        self,
        major_version: u32,
        image_type: &str,
        arch: &str,
        os: &str,
    ) -> Option<String> {
        let root = self.mirror_root()?;
        Some(format!(
            "{}/{major_version}/{image_type}/{arch}/{os}/",
            root.trim_end_matches('/')
        ))
    }
}

/// Adoptium 可下载 Java 主版本清单（按主版本号降序排列）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptiumReleaseCatalog {
    /// 全部可下载主版本号（降序，例如 `[27, 26, 25, ..., 8]`）
    pub available_releases: Vec<u32>,
    /// 长期支持（LTS）主版本号列表（降序，例如 `[25, 21, 17, 11, 8]`）
    pub lts_releases: Vec<u32>,
}

impl Default for AdoptiumReleaseCatalog {
    fn default() -> Self {
        Self::builtin_default()
    }
}

impl AdoptiumReleaseCatalog {
    /// 内置 Adoptium 全版本兜底清单（冷启动/离线时立即展示全部主版本，联网后自动刷新）。
    pub fn builtin_default() -> Self {
        Self {
            available_releases: vec![27, 26, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16, 11, 8],
            lts_releases: vec![25, 21, 17, 11, 8],
        }
    }

    /// 判断指定主版本号是否为 LTS 长期支持版。
    pub fn is_lts(&self, major: u32) -> bool {
        self.lts_releases.contains(&major)
    }

    /// 构造供下拉框展示的全版本可读标签列表（降序排列）。
    pub fn display_labels(&self) -> Vec<String> {
        self.available_releases
            .iter()
            .map(|&major| format_adoptium_release_label(major, self.is_lts(major)))
            .collect()
    }
}

#[derive(Debug, Deserialize)]
struct AvailableReleasesResp {
    #[serde(default)]
    available_releases: Vec<u32>,
    #[serde(default)]
    available_lts_releases: Vec<u32>,
}

/// 格式化单个 Java 主版本的下拉展示文案（标注 LTS 与常见 Minecraft 版本对应关系）。
pub fn format_adoptium_release_label(major: u32, is_lts: bool) -> String {
    match (major, is_lts) {
        (25, true) => "Java 25 (LTS · MC 26.x+)".to_string(),
        (21, true) => "Java 21 (LTS · MC 1.20.5+)".to_string(),
        (17, true) => "Java 17 (LTS · MC 1.18–1.20.4)".to_string(),
        (16, _) => "Java 16 (MC 1.17.x)".to_string(),
        (8, true) => "Java 8 (LTS · MC ≤1.16.5)".to_string(),
        (m, true) => format!("Java {m} (LTS)"),
        (m, false) => format!("Java {m}"),
    }
}

/// 从 `format_adoptium_release_label` 生成的标签中解析回主版本号（如 `"Java 25 (LTS ...)" -> Some(25)`）。
pub fn parse_adoptium_major_from_label(label: &str) -> Option<u32> {
    let rest = label.trim().strip_prefix("Java")?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok().filter(|&v| v >= 8)
}

/// 从 Adoptium 官方接口实时获取当前全量可下载 Java 主版本列表（降序去重）。
pub async fn fetch_available_adoptium_releases(
    client: &reqwest::Client,
) -> Result<AdoptiumReleaseCatalog> {
    let resp = client
        .get(ADOPTIUM_RELEASES_URL)
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?;
    let raw: AvailableReleasesResp = resp.json().await?;
    let mut releases: Vec<u32> = raw
        .available_releases
        .into_iter()
        .filter(|&v| v >= 8)
        .collect();
    releases.sort_unstable_by(|a, b| b.cmp(a));
    releases.dedup();
    if releases.is_empty() {
        return Ok(AdoptiumReleaseCatalog::builtin_default());
    }
    let mut lts: Vec<u32> = raw
        .available_lts_releases
        .into_iter()
        .filter(|&v| v >= 8)
        .collect();
    lts.sort_unstable_by(|a, b| b.cmp(a));
    lts.dedup();
    Ok(AdoptiumReleaseCatalog {
        available_releases: releases,
        lts_releases: lts,
    })
}

#[derive(Debug, Deserialize)]
struct AdoptiumAsset {
    binary: AdoptiumBinary,
    version: AdoptiumVersionData,
}

#[derive(Debug, Deserialize)]
struct AdoptiumBinary {
    image_type: String,
    package: AdoptiumPackage,
}

#[derive(Debug, Deserialize)]
struct AdoptiumPackage {
    name: String,
    link: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    checksum: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdoptiumVersionData {
    semver: String,
}

/// 返回 Adoptium API 对应的本机 OS 名称。
pub const fn current_adoptium_os() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "windows"
    }
    #[cfg(target_os = "macos")]
    {
        "mac"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "linux"
    }
}

/// 返回 Adoptium API 对应的本机 CPU 架构名称。
pub const fn current_adoptium_arch() -> &'static str {
    #[cfg(target_arch = "aarch64")]
    {
        "aarch64"
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        "x64"
    }
}

async fn query_adoptium_zip_asset(
    client: &reqwest::Client,
    url: &str,
    os: &str,
    arch: &str,
    image_type: &str,
) -> Result<Option<AdoptiumAsset>> {
    let resp = client
        .get(url)
        .query(&[
            ("architecture", arch),
            ("image_type", image_type),
            ("os", os),
            ("vendor", "eclipse"),
        ])
        .send()
        .await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let assets: Vec<AdoptiumAsset> = resp.error_for_status()?.json().await?;
    Ok(assets.into_iter().find(|a| {
        a.binary.image_type.eq_ignore_ascii_case(image_type)
            && a.binary.package.name.ends_with(".zip")
    }))
}

async fn run_cancellable<T, F>(control: Option<&DownloadControl>, fut: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    if let Some(ctrl) = control {
        ctrl.checkpoint().await?;
        tokio::select! {
            biased;
            () = ctrl.wait_cancelled() => Err(CoreError::Cancelled),
            res = fut => res,
        }
    } else {
        fut.await
    }
}

/// 从高校/科研镜像站目录页 HTML 中提取最新 `.zip` 压缩包文件名（过滤校验与签名文件，按版本号自然降序择优）。
pub fn pick_latest_zip_from_mirror_index(html: &str, image_type: &str) -> Option<String> {
    let want_tag = format!("-{}_", image_type.to_ascii_lowercase());
    let mut candidates: Vec<String> = Vec::new();
    let mut rest = html;

    while let Some(pos) = rest.find("href=") {
        rest = &rest[pos + 5..];
        let Some(quote) = rest.chars().next() else {
            break;
        };
        if quote != '"' && quote != '\'' {
            continue;
        }
        rest = &rest[1..];
        let Some(end) = rest.find(quote) else {
            break;
        };
        let href = &rest[..end];
        rest = &rest[end + 1..];

        let clean = href.split(['?', '#']).next().unwrap_or(href).trim();
        let file_name = clean.rsplit('/').next().unwrap_or(clean).trim();
        let lower = file_name.to_ascii_lowercase();
        if !lower.ends_with(".zip")
            || lower.contains("debugimage")
            || lower.contains("testimage")
            || lower.contains("static-libs")
        {
            continue;
        }
        if !lower.contains(&want_tag) && !lower.contains("openjdk") {
            continue;
        }
        if !candidates.iter().any(|c| c == file_name) {
            candidates.push(file_name.to_string());
        }
    }

    candidates.sort_by(|a, b| compare_natural_version(a, b));
    candidates.pop()
}

fn compare_natural_version(a: &str, b: &str) -> std::cmp::Ordering {
    fn tokenize(s: &str) -> Vec<(bool, u64, String)> {
        let mut out = Vec::new();
        let mut chars = s.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch.is_ascii_digit() {
                let mut num = 0u64;
                while let Some(&d) = chars.peek() {
                    if let Some(digit) = d.to_digit(10) {
                        num = num.saturating_mul(10).saturating_add(digit as u64);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push((true, num, String::new()));
            } else {
                let mut text = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_ascii_digit() {
                        break;
                    }
                    text.push(c.to_ascii_lowercase());
                    chars.next();
                }
                out.push((false, 0, text));
            }
        }
        out
    }

    let ta = tokenize(a);
    let tb = tokenize(b);
    for (xa, xb) in ta.iter().zip(tb.iter()) {
        let ord = match (xa.0, xb.0) {
            (true, true) => xa.1.cmp(&xb.1),
            (false, false) => xa.2.cmp(&xb.2),
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    ta.len().cmp(&tb.len()).then_with(|| a.cmp(b))
}

struct ResolvedTemurinPackage {
    package_name: String,
    download_url: String,
    display_version: String,
    expected_size: u64,
    expected_sha256: Option<String>,
}

/// 解析 `.sha256.txt` 首段 64 位十六进制 SHA-256 摘要。
fn parse_sha256_txt(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?.trim();
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

async fn resolve_from_mirror(
    client: &reqwest::Client,
    mirror: AdoptiumMirrorSource,
    major_version: u32,
    os: &str,
    arch: &str,
    control: Option<&DownloadControl>,
) -> Result<Option<ResolvedTemurinPackage>> {
    let engine = DownloadEngine::with_client(client.clone());
    for image_type in ["jre", "jdk"] {
        let Some(dir_url) = mirror.build_mirror_dir_url(major_version, image_type, arch, os) else {
            return Ok(None);
        };
        debug!(
            mirror = mirror.display_name(),
            major_version,
            image_type,
            url = %dir_url,
            "尝试从国内镜像目录解析 Adoptium 压缩包"
        );
        let dir_req = BytesDownloadRequest::new(
            format!("adoptium-mirror/{major_version}/{image_type}"),
            SourceStrategy::Direct {
                url: dir_url.clone(),
                max_retries: 0,
            },
            4 * 1024 * 1024,
        )
        .with_policy(
            TransferPolicy::default()
                .without_resume()
                .with_timeouts(Duration::from_secs(10), Duration::from_secs(10)),
        );
        let html_opt = match engine.download_bytes(&dir_req, control).await {
            Ok(bytes) => String::from_utf8(bytes).ok(),
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(_) => None,
        };

        if let Some(html) = html_opt
            && let Some(file_name) = pick_latest_zip_from_mirror_index(&html, image_type)
        {
            let download_url = format!("{dir_url}{file_name}");
            // 镜像目录通常附带同名 `.sha256.txt`，快速获取用于完整性校验（缺失时不阻断）
            let sha_url = format!("{download_url}.sha256.txt");
            let sha_req = BytesDownloadRequest::new(
                format!("adoptium-mirror/{file_name}.sha256.txt"),
                SourceStrategy::Direct {
                    url: sha_url,
                    max_retries: 0,
                },
                16 * 1024,
            )
            .with_policy(
                TransferPolicy::default()
                    .without_resume()
                    .with_timeouts(Duration::from_secs(6), Duration::from_secs(6)),
            );
            let expected_sha256 = match engine.download_bytes(&sha_req, control).await {
                Ok(b) => String::from_utf8(b).ok().and_then(|s| parse_sha256_txt(&s)),
                Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
                Err(_) => None,
            };

            let display_version = format!(
                "{major_version} ({}, {})",
                image_type.to_ascii_uppercase(),
                mirror.display_name()
            );
            return Ok(Some(ResolvedTemurinPackage {
                package_name: file_name,
                download_url,
                display_version,
                expected_size: 0,
                expected_sha256,
            }));
        }
    }
    Ok(None)
}

async fn resolve_from_official(
    client: &reqwest::Client,
    major_version: u32,
    os: &str,
    arch: &str,
    control: Option<&DownloadControl>,
    on_progress: &mut impl FnMut(&str, u8),
) -> Result<ResolvedTemurinPackage> {
    let url = format!("{ADOPTIUM_API_BASE}/{major_version}/hotspot");
    debug!(major_version, os, arch, url = %url, "正在请求 Adoptium 官方 API");

    let chosen = match run_cancellable(
        control,
        query_adoptium_zip_asset(client, &url, os, arch, "jre"),
    )
    .await?
    {
        Some(asset) => asset,
        None => {
            on_progress(
                &format!("Java {major_version} 无独立 JRE 包，正在获取同版本 JDK 兼容包..."),
                8,
            );
            run_cancellable(
                control,
                query_adoptium_zip_asset(client, &url, os, arch, "jdk"),
            )
            .await?
            .ok_or_else(|| {
                CoreError::Java(format!(
                    "Adoptium 未找到适用于 {os}/{arch} 的 Java {major_version} (.zip) 发行包"
                ))
            })?
        }
    };

    Ok(ResolvedTemurinPackage {
        package_name: chosen.binary.package.name,
        download_url: chosen.binary.package.link,
        display_version: chosen.version.semver,
        expected_size: chosen.binary.package.size,
        expected_sha256: chosen
            .binary
            .package
            .checksum
            .and_then(|s| parse_sha256_txt(&s)),
    })
}

/// 自动下载并解压指定主版本号的 Adoptium Eclipse Temurin JRE（默认使用官方源、不可取消兼容包装）。
pub async fn download_temurin_jre(
    client: &reqwest::Client,
    major_version: u32,
    runtimes_dir: &Path,
    on_progress: impl FnMut(&str, u8),
) -> Result<JavaInstallation> {
    download_temurin_jre_with_options(
        client,
        major_version,
        AdoptiumMirrorSource::Official,
        runtimes_dir,
        None,
        on_progress,
    )
    .await
}

/// 自动下载并解压指定主版本号的 Adoptium Eclipse Temurin 运行时（支持国内镜像源选择、自动回退官方源与随时取消）。
///
/// - 选择国内镜像源时，优先直连镜像站目录解析最新 `JRE/JDK (.zip)` 高速下载；若镜像暂未收录该版本或访问失败，自动回退官方源；
/// - 传入 `control` 后，在查询、流式下载和解压前均可毫秒级取消并自动清理 `.zip.part` 临时文件。
pub async fn download_temurin_jre_with_options(
    client: &reqwest::Client,
    major_version: u32,
    mirror: AdoptiumMirrorSource,
    runtimes_dir: &Path,
    control: Option<DownloadControl>,
    mut on_progress: impl FnMut(&str, u8),
) -> Result<JavaInstallation> {
    let os = current_adoptium_os();
    let arch = current_adoptium_arch();

    if let Some(ctrl) = control.as_ref() {
        ctrl.checkpoint().await?;
    }

    on_progress(
        &format!(
            "正在从{}查询 Java {major_version} 发行版...",
            mirror.display_name()
        ),
        5,
    );

    let resolved = if mirror != AdoptiumMirrorSource::Official {
        match resolve_from_mirror(client, mirror, major_version, os, arch, control.as_ref()).await {
            Ok(Some(pkg)) => pkg,
            Ok(None) => {
                on_progress(
                    &format!(
                        "{}暂未收录 Java {major_version}，自动切换官方源...",
                        mirror.display_name()
                    ),
                    7,
                );
                resolve_from_official(
                    client,
                    major_version,
                    os,
                    arch,
                    control.as_ref(),
                    &mut on_progress,
                )
                .await?
            }
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(err) => {
                debug!(
                    mirror = mirror.display_name(),
                    error = %err,
                    "访问镜像源失败，自动回退 Adoptium 官方源"
                );
                on_progress(
                    &format!("{}连接失败，自动切换官方源...", mirror.display_name()),
                    7,
                );
                resolve_from_official(
                    client,
                    major_version,
                    os,
                    arch,
                    control.as_ref(),
                    &mut on_progress,
                )
                .await?
            }
        }
    } else {
        resolve_from_official(
            client,
            major_version,
            os,
            arch,
            control.as_ref(),
            &mut on_progress,
        )
        .await?
    };

    tokio::fs::create_dir_all(runtimes_dir).await?;
    let archive_path = runtimes_dir.join(&resolved.package_name);
    let target_dir = runtimes_dir.join(format!("temurin-{major_version}"));

    on_progress(
        &format!("正在下载 Temurin {} ...", resolved.display_version),
        12,
    );

    let engine = DownloadEngine::with_client(client.clone());
    let mut dl_req = FileDownloadRequest::new(
        format!("java/{}", resolved.package_name),
        SourceStrategy::direct(resolved.download_url.clone()),
        archive_path.clone(),
    )
    .with_size((resolved.expected_size > 0).then_some(resolved.expected_size))
    .with_skip_if_valid(resolved.expected_sha256.is_some());
    if let Some(sha256) = &resolved.expected_sha256 {
        dl_req = dl_req.with_checksum(Checksum::Sha256(sha256.clone()));
    }

    let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel::<TransferProgress>();
    let dl_fut = async {
        let res = engine
            .download_file(&dl_req, control.as_ref(), Some(&ptx))
            .await;
        drop(ptx);
        res
    };
    let display_ver = resolved.display_version.clone();
    let progress_fut = async {
        while let Some(p) = prx.recv().await {
            if p.verifying {
                on_progress(&format!("正在校验 Temurin {display_ver} 完整性..."), 85);
            } else if let Some(total_bytes) = p.total.filter(|&t| t > 0) {
                let ratio = p.downloaded.saturating_mul(73) / total_bytes;
                let pct = 12 + ratio.min(73) as u8;
                on_progress(
                    &format!(
                        "正在下载 Temurin {display_ver} ({:.1} / {:.1} MB)",
                        p.downloaded as f64 / (1024.0 * 1024.0),
                        total_bytes as f64 / (1024.0 * 1024.0)
                    ),
                    pct,
                );
            } else {
                on_progress(
                    &format!(
                        "正在下载 Temurin {display_ver} ({:.1} MB)",
                        p.downloaded as f64 / (1024.0 * 1024.0)
                    ),
                    40,
                );
            }
        }
    };

    let (dl_res, ()) = tokio::join!(dl_fut, progress_fut);
    dl_res?;

    if let Some(ctrl) = control.as_ref()
        && ctrl.is_cancelled()
    {
        let _ = tokio::fs::remove_file(&archive_path).await;
        return Err(CoreError::Cancelled);
    }

    on_progress(
        &format!("正在解压 Temurin {} ...", resolved.display_version),
        88,
    );

    let archive_clone = archive_path.clone();
    let target_clone = target_dir.clone();
    let extract_res =
        tokio::task::spawn_blocking(move || extract_zip_safely(&archive_clone, &target_clone))
            .await
            .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())));

    // 无论成败先清理压缩包释放磁盘空间
    let _ = tokio::fs::remove_file(&archive_path).await;
    extract_res??;

    if let Some(ctrl) = control.as_ref()
        && ctrl.is_cancelled()
    {
        let _ = tokio::fs::remove_dir_all(&target_dir).await;
        return Err(CoreError::Cancelled);
    }

    on_progress("正在验证已安装的 Java 运行时...", 96);
    let java_exe = find_java_binary_in_dir(&target_dir).ok_or_else(|| {
        CoreError::Java(format!(
            "解压 Temurin {major_version} 后未在 {} 找到 java 可执行文件",
            target_dir.display()
        ))
    })?;

    let info = probe_java_executable(&java_exe).await?;
    on_progress(&format!("Java {} 安装完成！", info.major_version), 100);
    info!(
        major = info.major_version,
        mirror = mirror.display_name(),
        path = %info.path.display(),
        "Adoptium Temurin JRE 自动下载安装成功"
    );
    Ok(info)
}

fn extract_zip_safely(archive_path: &Path, target_dir: &Path) -> Result<()> {
    if target_dir.exists() {
        let _ = std::fs::remove_dir_all(target_dir);
    }
    std::fs::create_dir_all(target_dir)?;

    let file = std::fs::File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let Some(rel_path) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let out_path = target_dir.join(rel_path);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out_file = std::fs::File::create(&out_path)?;
            std::io::copy(&mut entry, &mut out_file)?;
        }
    }
    Ok(())
}

/// 在解压目录（兼容一层顶层子目录，如 `jdk-21.0.5+11-jre/bin/java.exe`）内查找 Java 可执行文件。
pub fn find_java_binary_in_dir(root: &Path) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) { "java.exe" } else { "java" };
    let direct = root.join("bin").join(bin_name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let candidate = path.join("bin").join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
            // macOS bundle 目录结构兼容
            let mac_candidate = path
                .join("Contents")
                .join("Home")
                .join("bin")
                .join(bin_name);
            if mac_candidate.is_file() {
                return Some(mac_candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adoptium_catalog_and_label_roundtrip_cover_all_versions() {
        let catalog = AdoptiumReleaseCatalog::builtin_default();
        assert!(catalog.available_releases.contains(&8));
        assert!(catalog.available_releases.contains(&16));
        assert!(catalog.available_releases.contains(&17));
        assert!(catalog.available_releases.contains(&21));
        assert!(catalog.available_releases.contains(&25));
        assert!(catalog.available_releases.contains(&27));
        assert!(catalog.is_lts(25));
        assert!(!catalog.is_lts(16));

        for &major in &catalog.available_releases {
            let label = format_adoptium_release_label(major, catalog.is_lts(major));
            assert_eq!(parse_adoptium_major_from_label(&label), Some(major));
        }
    }

    #[test]
    fn mirror_sources_start_with_official_and_build_valid_urls() {
        assert_eq!(AdoptiumMirrorSource::ALL[0], AdoptiumMirrorSource::Official);
        assert!(AdoptiumMirrorSource::ALL.len() >= 4);
        for &src in AdoptiumMirrorSource::ALL {
            assert_eq!(
                AdoptiumMirrorSource::from_display_name(src.display_name()),
                Some(src)
            );
        }
        assert_eq!(
            AdoptiumMirrorSource::Tuna.build_mirror_dir_url(21, "jre", "x64", "windows"),
            Some("https://mirrors.tuna.tsinghua.edu.cn/Adoptium/21/jre/x64/windows/".to_string())
        );
        assert_eq!(
            AdoptiumMirrorSource::Nju.build_mirror_dir_url(25, "jre", "x64", "windows"),
            Some("https://mirrors.nju.edu.cn/adoptium/25/jre/x64/windows/".to_string())
        );
    }

    #[test]
    fn pick_latest_zip_from_mirror_index_selects_newest_and_filters_sidecars() {
        let html = r#"
            <a href="OpenJDK21U-jre_x64_windows_hotspot_21.0.9_10.zip">old</a>
            <a href="OpenJDK21U-jre_x64_windows_hotspot_21.0.13.1_2.zip.sha256.txt">sha</a>
            <a href="OpenJDK21U-jre_x64_windows_hotspot_21.0.13.1_2.zip">newest</a>
            <a href="OpenJDK21U-jre_x64_windows_hotspot_21.0.13.1_2.msi">msi</a>
            <a href="OpenJDK21U-debugimage_x64_windows_hotspot_21.0.13.1_2.zip">debug</a>
        "#;
        assert_eq!(
            pick_latest_zip_from_mirror_index(html, "jre"),
            Some("OpenJDK21U-jre_x64_windows_hotspot_21.0.13.1_2.zip".to_string())
        );
    }

    #[tokio::test]
    async fn download_temurin_jre_respects_cancel_immediately() {
        let ctrl = DownloadControl::new();
        ctrl.cancel();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let err = download_temurin_jre_with_options(
            &client,
            21,
            AdoptiumMirrorSource::Tuna,
            tmp.path(),
            Some(ctrl),
            |_, _| {},
        )
        .await
        .expect_err("预取消状态应立即返回 Cancelled");
        assert!(matches!(err, CoreError::Cancelled));
    }
}
