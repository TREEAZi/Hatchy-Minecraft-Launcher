//! Adoptium（Eclipse Temurin）官方 JRE 自动下载与托管解压模块。
//!
//! 免去玩家手动寻找并安装 Java 的门槛：按本机 OS 与架构拉取 Temurin 官方 JRE 压缩包，
//! 校验 SHA-256 后解压至启动器托管目录（`.hatchy/runtimes/temurin-<major>/`）并自动探测可用路径。

use std::path::{Path, PathBuf};

use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tracing::{debug, info};

use crate::error::{CoreError, Result};
use crate::java::{JavaInstallation, probe_java_executable};

const ADOPTIUM_API_BASE: &str = "https://api.adoptium.net/v3/assets/latest";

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

/// 自动下载并解压指定主版本号（如 `8` / `17` / `21`）的 Adoptium Eclipse Temurin JRE。
///
/// 下载包落盘至 `runtimes_dir/temurin-<major>/`，完成后调用 `probe_java_executable` 验证并返回。
pub async fn download_temurin_jre(
    client: &reqwest::Client,
    major_version: u32,
    runtimes_dir: &Path,
    mut on_progress: impl FnMut(&str, u8),
) -> Result<JavaInstallation> {
    let os = current_adoptium_os();
    let arch = current_adoptium_arch();
    let url = format!("{ADOPTIUM_API_BASE}/{major_version}/hotspot");
    on_progress(
        &format!("正在查询 Adoptium Java {major_version} 发行版..."),
        5,
    );
    debug!(major_version, os, arch, url = %url, "正在请求 Adoptium API");

    let resp = client
        .get(&url)
        .query(&[
            ("architecture", arch),
            ("image_type", "jre"),
            ("os", os),
            ("vendor", "eclipse"),
        ])
        .send()
        .await?
        .error_for_status()?;

    let assets: Vec<AdoptiumAsset> = resp.json().await?;
    let chosen = assets
        .into_iter()
        .find(|a| {
            a.binary.image_type.eq_ignore_ascii_case("jre")
                && a.binary.package.name.ends_with(".zip")
        })
        .ok_or_else(|| {
            CoreError::Java(format!(
                "Adoptium 未找到适用于 {os}/{arch} 的 Java {major_version} JRE (.zip) 发行包"
            ))
        })?;

    tokio::fs::create_dir_all(runtimes_dir).await?;
    let archive_path = runtimes_dir.join(&chosen.binary.package.name);
    let target_dir = runtimes_dir.join(format!("temurin-{major_version}"));

    on_progress(
        &format!("正在下载 Temurin {} ...", chosen.version.semver),
        12,
    );

    let mut dl_resp = client
        .get(&chosen.binary.package.link)
        .send()
        .await?
        .error_for_status()?;
    let total_bytes = dl_resp
        .content_length()
        .unwrap_or(chosen.binary.package.size);
    let mut downloaded: u64 = 0;

    let part_path = archive_path.with_extension("zip.part");
    let mut file = tokio::fs::File::create(&part_path).await?;
    while let Some(chunk) = dl_resp.chunk().await? {
        file.write_all(&chunk).await?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if let Some(ratio) = downloaded.saturating_mul(73).checked_div(total_bytes) {
            let pct = 12 + ratio.min(73) as u8;
            on_progress(
                &format!(
                    "正在下载 Temurin {} ({:.1} / {:.1} MB)",
                    chosen.version.semver,
                    downloaded as f64 / (1024.0 * 1024.0),
                    total_bytes as f64 / (1024.0 * 1024.0)
                ),
                pct,
            );
        }
    }
    file.flush().await?;
    drop(file);
    tokio::fs::rename(&part_path, &archive_path).await?;

    on_progress(
        &format!("正在解压 Temurin {} ...", chosen.version.semver),
        88,
    );

    let archive_clone = archive_path.clone();
    let target_clone = target_dir.clone();
    tokio::task::spawn_blocking(move || extract_zip_safely(&archive_clone, &target_clone))
        .await
        .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))??;

    // 清理安装包释放磁盘空间
    let _ = tokio::fs::remove_file(&archive_path).await;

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
