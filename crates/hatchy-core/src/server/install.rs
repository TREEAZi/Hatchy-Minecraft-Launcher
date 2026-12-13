use super::*;
use crate::{
    download::{DownloadControl, DownloadSource, MirrorSource, build_http_client},
    meta::{VersionMeta, fetch_version_manifest},
};
use serde::Deserialize;
use serde_json::Value;
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::UnboundedSender;

const USER_AGENT: &str = concat!(
    "HatchyMCL/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/TREEAZi/Hatchy-Minecraft-Launcher)"
);

/// 服务端安装被用户主动取消时的哨兵错误（供上层精准区分“取消”与“安装失败”）。
#[derive(Debug, Clone, Copy)]
pub struct ServerInstallCancelled;

impl std::fmt::Display for ServerInstallCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("已取消服务端下载安装")
    }
}

impl std::error::Error for ServerInstallCancelled {}

/// 服务端核心可用构建/版本条目（供新建服务器向导 Step 2 展示与点选）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreVersionOption {
    /// 构建号或加载器版本号（如 Paper `138`、Fabric `0.16.10`、NeoForge `21.4.120`）
    pub version: String,
    /// 是否为稳定版（非 alpha / beta / experimental）
    pub stable: bool,
    /// 可选简短标签（如「推荐」「实验版」「Mojang 官方服务端」）
    pub note: Option<String>,
}

/// 服务端创建与下载安装实时进度事件。
#[derive(Debug, Clone)]
pub struct ServerInstallProgress {
    /// 当前阶段中文描述
    pub stage: String,
    /// 估算总进度百分比（0..=100）
    pub percent: u8,
    /// 当前下载文件已下载字节数
    pub downloaded_bytes: u64,
    /// 当前下载文件总字节数（服务端未返回 Content-Length 时为 None）
    pub total_bytes: Option<u64>,
    /// 当前实时下载速率（bytes/s）
    pub speed_bps: u64,
    /// 当前阶段是否支持暂停（HTTP 下载阶段为 `true`，运行安装器子进程与写盘收尾阶段为 `false`）
    pub can_pause: bool,
}

impl ServerInstallProgress {
    fn stage_only(stage: impl Into<String>, percent: u8, can_pause: bool) -> Self {
        Self {
            stage: stage.into(),
            percent: percent.min(100),
            downloaded_bytes: 0,
            total_bytes: None,
            speed_bps: 0,
            can_pause,
        }
    }
}

fn emit_progress(tx: &Option<UnboundedSender<ServerInstallProgress>>, p: ServerInstallProgress) {
    if let Some(sender) = tx {
        let _ = sender.send(p);
    }
}

async fn check_control(control: &Option<DownloadControl>) -> Result<()> {
    if let Some(ctrl) = control {
        ctrl.checkpoint().await.map_err(|e| match e {
            crate::error::CoreError::Cancelled => anyhow::Error::new(ServerInstallCancelled),
            other => anyhow::Error::new(other),
        })?;
    }
    Ok(())
}

/// 在可取消的异步操作中监听 `DownloadControl::wait_cancelled()`，实现毫秒级中断。
async fn run_cancellable<T, F>(control: &Option<DownloadControl>, fut: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    if let Some(ctrl) = control {
        if ctrl.is_cancelled() {
            return Err(anyhow::Error::new(ServerInstallCancelled));
        }
        tokio::select! {
            biased;
            _ = ctrl.wait_cancelled() => Err(anyhow::Error::new(ServerInstallCancelled)),
            res = fut => res,
        }
    } else {
        fut.await
    }
}

#[derive(Debug, Deserialize)]
struct FabricLoaderEntry {
    loader: FabricLoaderMeta,
}

#[derive(Debug, Deserialize)]
struct FabricLoaderMeta {
    version: String,
    #[serde(default)]
    stable: bool,
}

#[derive(Debug, Deserialize)]
struct BmclVersionItem {
    version: String,
}

#[derive(Debug, Deserialize)]
struct NeoForgeMavenVersions {
    #[serde(default)]
    versions: Vec<String>,
}

/// 按全局下载源配置发起 JSON GET 请求：
/// - `MirrorSource::Official`：直连官方地址；
/// - `MirrorSource::Bmclapi`：优先请求镜像地址，失败时自动回退官方地址。
async fn fetch_json_with_mirror<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    official_url: &str,
    mirror: MirrorSource,
) -> Result<T> {
    let primary = mirror.rewrite_url(official_url);
    if mirror == MirrorSource::Bmclapi && primary != official_url {
        if let Ok(resp) = client
            .get(&primary)
            .header("User-Agent", USER_AGENT)
            .send()
            .await
            && resp.status().is_success()
            && let Ok(parsed) = resp.json::<T>().await
        {
            return Ok(parsed);
        }
    }
    let parsed = client
        .get(official_url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await?
        .error_for_status()?
        .json::<T>()
        .await?;
    Ok(parsed)
}

fn neoforge_prefix_for_mc(mc_version: &str) -> String {
    if let Some(rest) = mc_version.strip_prefix("1.") {
        if rest.contains('.') {
            format!("{rest}.")
        } else {
            // 例如 MC 1.21 对应 NeoForge 21.0.x
            format!("{rest}.0.")
        }
    } else {
        format!("{mc_version}.")
    }
}

/// 从官方 NeoForged Maven API 查询指定 MC 版本对应的 NeoForge 版本列表。
async fn list_neoforge_official(
    client: &reqwest::Client,
    mc_version: &str,
) -> Result<Vec<CoreVersionOption>> {
    let official_url =
        "https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/neoforge";
    let parsed: NeoForgeMavenVersions = client
        .get(official_url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let prefix = neoforge_prefix_for_mc(mc_version);
    let mut matched: Vec<CoreVersionOption> = parsed
        .versions
        .into_iter()
        .filter(|v| v.starts_with(&prefix))
        .map(|v| {
            let stable = !v.contains("beta") && !v.contains("alpha");
            CoreVersionOption {
                version: v,
                stable,
                note: (!stable).then(|| "测试版".into()),
            }
        })
        .collect();
    matched.reverse();
    Ok(matched)
}

/// 从官方 Forge Maven 元数据 XML 查询指定 MC 版本对应的 Forge 版本列表（最新在前）。
async fn list_forge_official(
    client: &reqwest::Client,
    mc_version: &str,
) -> Result<Vec<CoreVersionOption>> {
    let xml = client
        .get("https://maven.minecraftforge.net/net/minecraftforge/forge/maven-metadata.xml")
        .header("User-Agent", USER_AGENT)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let prefix = format!("{mc_version}-");
    let mut list = Vec::new();
    let mut rest = xml.as_str();
    while let Some(start) = rest.find("<version>") {
        rest = &rest[start + "<version>".len()..];
        let Some(end) = rest.find("</version>") else {
            break;
        };
        let raw = rest[..end].trim();
        rest = &rest[end + "</version>".len()..];
        if let Some(forge_ver) = raw.strip_prefix(&prefix) {
            // 剔除带冗余 MC 后缀的旧格式（如 1.8.9-11.15.1.1722-1.8.9），保留标准版本号
            let clean = forge_ver
                .strip_suffix(&format!("-{mc_version}"))
                .unwrap_or(forge_ver)
                .trim();
            if !clean.is_empty()
                && !list
                    .iter()
                    .any(|item: &CoreVersionOption| item.version == clean)
            {
                list.push(CoreVersionOption {
                    version: clean.to_string(),
                    stable: true,
                    note: None,
                });
            }
        }
    }
    list.reverse();
    Ok(list)
}

/// 查询指定 Minecraft 游戏版本与服务端核心对应的可用构建/版本列表（最新在前）。
///
/// 模组服（Fabric / NeoForge / Forge / Quilt）与原版严格遵循全局 `mirror` 设置：
/// - `MirrorSource::Bmclapi`：优先走 BMCLAPI 镜像，失败自动回退官方源；
/// - `MirrorSource::Official`：直连官方接口，不请求 BMCLAPI。
pub async fn list_core_versions(
    core: Core,
    mc_version: &str,
    mirror: MirrorSource,
) -> Result<Vec<CoreVersionOption>> {
    validate_name(mc_version)?;
    let client = build_http_client()?;

    match core {
        Core::Custom => Ok(Vec::new()),
        Core::Vanilla => {
            let manifest = fetch_version_manifest(&client, &mirror).await?;
            let Some(entry) = manifest.find(mc_version) else {
                return Ok(Vec::new());
            };
            let meta: VersionMeta = fetch_json_with_mirror(&client, &entry.url, mirror).await?;
            if meta.downloads.and_then(|d| d.server).is_some() {
                Ok(vec![CoreVersionOption {
                    version: mc_version.to_string(),
                    stable: true,
                    note: Some("Mojang 官方服务端".into()),
                }])
            } else {
                Ok(Vec::new())
            }
        }
        Core::Paper | Core::Folia => {
            let project = if core == Core::Paper {
                "paper"
            } else {
                "folia"
            };
            let url = format!(
                "https://fill.papermc.io/v3/projects/{project}/versions/{mc_version}/builds"
            );
            let resp = client
                .get(&url)
                .header("User-Agent", USER_AGENT)
                .send()
                .await?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(Vec::new());
            }
            let builds: Vec<Value> = resp.error_for_status()?.json().await?;
            let mut list: Vec<(u64, CoreVersionOption)> = builds
                .into_iter()
                .filter_map(|b| {
                    let id = b["id"].as_u64()?;
                    let channel = b["channel"].as_str().unwrap_or("STABLE");
                    let stable = channel.eq_ignore_ascii_case("STABLE");
                    let note = if stable {
                        Some("稳定构建".into())
                    } else {
                        Some("实验构建".into())
                    };
                    Some((
                        id,
                        CoreVersionOption {
                            version: id.to_string(),
                            stable,
                            note,
                        },
                    ))
                })
                .collect();
            list.sort_by(|a, b| b.0.cmp(&a.0));
            Ok(list.into_iter().map(|(_, item)| item).collect())
        }
        Core::Purpur => {
            let url = format!("https://api.purpurmc.org/v2/purpur/{mc_version}");
            let resp = client
                .get(&url)
                .header("User-Agent", USER_AGENT)
                .send()
                .await?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(Vec::new());
            }
            let body: Value = resp.error_for_status()?.json().await?;
            let latest = body["builds"]["latest"].as_str().map(str::to_owned);
            let mut all: Vec<String> = body["builds"]["all"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            all.reverse();
            Ok(all
                .into_iter()
                .map(|build| {
                    let is_latest = latest.as_deref() == Some(build.as_str());
                    CoreVersionOption {
                        version: build,
                        stable: true,
                        note: if is_latest {
                            Some("最新构建".into())
                        } else {
                            None
                        },
                    }
                })
                .collect())
        }
        Core::Leaves => {
            let url =
                format!("https://api.leavesmc.org/v2/projects/leaves/versions/{mc_version}/builds");
            let resp = client
                .get(&url)
                .header("User-Agent", USER_AGENT)
                .send()
                .await?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(Vec::new());
            }
            let body: Value = resp.error_for_status()?.json().await?;
            let mut list: Vec<(u64, CoreVersionOption)> = body["builds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| {
                    let id = b["build"].as_u64()?;
                    let channel = b["channel"].as_str().unwrap_or("default");
                    let stable = channel.eq_ignore_ascii_case("default");
                    Some((
                        id,
                        CoreVersionOption {
                            version: id.to_string(),
                            stable,
                            note: if stable {
                                Some("稳定构建".into())
                            } else {
                                Some("实验构建".into())
                            },
                        },
                    ))
                })
                .collect();
            list.sort_by(|a, b| b.0.cmp(&a.0));
            Ok(list.into_iter().map(|(_, item)| item).collect())
        }
        Core::Fabric => {
            let official = format!("https://meta.fabricmc.net/v2/versions/loader/{mc_version}");
            let entries: Vec<FabricLoaderEntry> =
                fetch_json_with_mirror(&client, &official, mirror).await?;
            Ok(entries
                .into_iter()
                .map(|e| CoreVersionOption {
                    version: e.loader.version,
                    stable: e.loader.stable,
                    note: (!e.loader.stable).then(|| "测试版".into()),
                })
                .collect())
        }
        Core::NeoForge => {
            if mirror == MirrorSource::Bmclapi {
                let bmcl_url =
                    format!("https://bmclapi2.bangbang93.com/neoforge/list/{mc_version}");
                if let Ok(resp) = client
                    .get(&bmcl_url)
                    .header("User-Agent", USER_AGENT)
                    .send()
                    .await
                    && resp.status().is_success()
                    && let Ok(items) = resp.json::<Vec<BmclVersionItem>>().await
                {
                    let mut versions: Vec<CoreVersionOption> = items
                        .into_iter()
                        .map(|i| {
                            let stable =
                                !i.version.contains("beta") && !i.version.contains("alpha");
                            CoreVersionOption {
                                version: i.version,
                                stable,
                                note: (!stable).then(|| "测试版".into()),
                            }
                        })
                        .collect();
                    versions.reverse();
                    return Ok(versions);
                }
            }
            list_neoforge_official(&client, mc_version).await
        }
        Core::Forge => {
            if mirror == MirrorSource::Bmclapi {
                let bmcl_url =
                    format!("https://bmclapi2.bangbang93.com/forge/minecraft/{mc_version}");
                if let Ok(resp) = client
                    .get(&bmcl_url)
                    .header("User-Agent", USER_AGENT)
                    .send()
                    .await
                    && resp.status().is_success()
                    && let Ok(items) = resp.json::<Vec<BmclVersionItem>>().await
                {
                    let mut versions: Vec<CoreVersionOption> = items
                        .into_iter()
                        .map(|i| CoreVersionOption {
                            version: i.version,
                            stable: true,
                            note: None,
                        })
                        .collect();
                    versions.reverse();
                    return Ok(versions);
                }
            }
            list_forge_official(&client, mc_version).await
        }
        Core::Quilt => {
            let items = crate::loader::quilt::list_quilt_versions(&client, mc_version).await?;
            Ok(items
                .into_iter()
                .map(|v| CoreVersionOption {
                    version: v.version,
                    stable: v.stable,
                    note: (!v.stable).then(|| "测试版".into()),
                })
                .collect())
        }
    }
}

/// 从 Quilt Maven 元数据 XML 中提取最新的 quilt-installer 版本号。
async fn fetch_latest_quilt_installer_version(client: &reqwest::Client) -> Result<String> {
    let xml = client
        .get("https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-installer/maven-metadata.xml")
        .header("User-Agent", USER_AGENT)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    for tag in ["release", "latest"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        if let Some(start) = xml.find(&open) {
            let rest = &xml[start + open.len()..];
            if let Some(end) = rest.find(&close) {
                let ver = rest[..end].trim();
                if !ver.is_empty() {
                    return Ok(ver.to_string());
                }
            }
        }
    }
    anyhow::bail!("无法解析最新 Quilt Installer 版本号")
}

/// 下载单个文件至目标路径：
/// - 优先主 URL，若配置了 `fallback_url`（仅镜像模式）则在失败时自动回退官方源；
/// - 实时汇报下载字节数、总大小、瞬时速率与映射后的阶段总进度百分比；
/// - 支持运行时暂停/继续（暂停恢复若遇远端断流自动尝试 Range 断点续传或无感重下）与毫秒级取消；
/// - 完成后执行可选 SHA1 / SHA256 校验。
#[allow(clippy::too_many_arguments)]
async fn download_with_progress(
    client: &reqwest::Client,
    primary_url: &str,
    fallback_url: Option<&str>,
    dest: &Path,
    sha1: Option<&str>,
    sha256: Option<&str>,
    stage_label: &str,
    pct_start: u8,
    pct_end: u8,
    control: &Option<DownloadControl>,
    progress_tx: &Option<UnboundedSender<ServerInstallProgress>>,
) -> Result<()> {
    check_control(control).await?;

    let mut urls: Vec<&str> = vec![primary_url];
    if let Some(fb) = fallback_url
        && fb != primary_url
    {
        urls.push(fb);
    }

    let mut last_err: Option<anyhow::Error> = None;

    for url in urls {
        check_control(control).await?;
        let attempt = download_single_url(
            client,
            url,
            dest,
            sha1,
            sha256,
            stage_label,
            pct_start,
            pct_end,
            control,
            progress_tx,
        )
        .await;
        match attempt {
            Ok(()) => return Ok(()),
            Err(e) if e.downcast_ref::<ServerInstallCancelled>().is_some() => return Err(e),
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("下载失败")))
}

#[allow(clippy::too_many_arguments)]
async fn download_single_url(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    sha1: Option<&str>,
    sha256: Option<&str>,
    stage_label: &str,
    pct_start: u8,
    pct_end: u8,
    control: &Option<DownloadControl>,
    progress_tx: &Option<UnboundedSender<ServerInstallProgress>>,
) -> Result<()> {
    let mut downloaded: u64 = 0;
    let mut total_bytes: Option<u64> = None;
    let mut file = tokio::fs::File::create(dest).await?;
    let mut h1 = Sha1::new();
    let mut h256 = Sha256::new();
    let mut reconnect_budget: u8 = 3;

    let pct_span = pct_end.saturating_sub(pct_start) as f64;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut window_start = Instant::now();
    let mut window_bytes: u64 = 0;

    'transfer: loop {
        check_control(control).await?;

        let mut req = client.get(url).header("User-Agent", USER_AGENT);
        let requesting_range = downloaded > 0;
        if requesting_range {
            req = req.header(reqwest::header::RANGE, format!("bytes={downloaded}-"));
        }

        let resp = run_cancellable(control, async {
            let r = req.send().await?;
            Ok(r.error_for_status()?)
        })
        .await?;

        // 若尝试 Range 断点续传但服务端未返回 206 Partial Content，则重置文件与校验器从头写入
        if requesting_range && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            file = tokio::fs::File::create(dest).await?;
            downloaded = 0;
            h1 = Sha1::new();
            h256 = Sha256::new();
            total_bytes = resp.content_length();
        } else if total_bytes.is_none() {
            total_bytes = resp
                .content_length()
                .map(|len| len.saturating_add(downloaded));
        }

        let mut response = resp;
        emit_progress(
            progress_tx,
            ServerInstallProgress {
                stage: stage_label.to_string(),
                percent: compute_stage_percent(pct_start, pct_span, downloaded, total_bytes),
                downloaded_bytes: downloaded,
                total_bytes,
                speed_bps: 0,
                can_pause: true,
            },
        );

        loop {
            if let Some(ctrl) = control {
                if ctrl.is_cancelled() {
                    return Err(anyhow::Error::new(ServerInstallCancelled));
                }
                if ctrl.is_paused() {
                    // 暂停时将速度归零并刷新 UI，避免界面残留过期速率
                    emit_progress(
                        progress_tx,
                        ServerInstallProgress {
                            stage: stage_label.to_string(),
                            percent: compute_stage_percent(
                                pct_start,
                                pct_span,
                                downloaded,
                                total_bytes,
                            ),
                            downloaded_bytes: downloaded,
                            total_bytes,
                            speed_bps: 0,
                            can_pause: true,
                        },
                    );
                    check_control(control).await?;
                    window_start = Instant::now();
                    window_bytes = 0;
                }
            }

            let chunk_res = run_cancellable(control, async { Ok(response.chunk().await) }).await?;
            match chunk_res {
                Ok(Some(bytes)) => {
                    file.write_all(&bytes).await?;
                    h1.update(&bytes);
                    h256.update(&bytes);
                    let n = bytes.len() as u64;
                    downloaded = downloaded.saturating_add(n);
                    window_bytes = window_bytes.saturating_add(n);

                    let now = Instant::now();
                    if now.duration_since(last_emit) >= Duration::from_millis(120) {
                        let elapsed = now.duration_since(window_start).as_secs_f64();
                        let speed = if elapsed > 0.05 {
                            (window_bytes as f64 / elapsed) as u64
                        } else {
                            0
                        };
                        if elapsed >= 0.8 {
                            window_start = now;
                            window_bytes = 0;
                        }
                        last_emit = now;
                        emit_progress(
                            progress_tx,
                            ServerInstallProgress {
                                stage: stage_label.to_string(),
                                percent: compute_stage_percent(
                                    pct_start,
                                    pct_span,
                                    downloaded,
                                    total_bytes,
                                ),
                                downloaded_bytes: downloaded,
                                total_bytes,
                                speed_bps: speed,
                                can_pause: true,
                            },
                        );
                    }
                }
                Ok(None) => break 'transfer,
                Err(err) => {
                    // 若因长时间暂停导致远端关闭连接，允许用 Range 断点续传重连
                    if reconnect_budget > 0 && downloaded > 0 {
                        reconnect_budget -= 1;
                        continue 'transfer;
                    }
                    return Err(err.into());
                }
            }
        }
    }

    file.flush().await?;
    drop(file);

    emit_progress(
        progress_tx,
        ServerInstallProgress {
            stage: format!("{stage_label}（正在校验完整性）"),
            percent: pct_end,
            downloaded_bytes: downloaded,
            total_bytes: total_bytes.or(Some(downloaded)),
            speed_bps: 0,
            can_pause: false,
        },
    );

    ensure!(
        sha1.is_none_or(|s| format!("{:x}", h1.finalize()).eq_ignore_ascii_case(s))
            && sha256.is_none_or(|s| format!("{:x}", h256.finalize()).eq_ignore_ascii_case(s)),
        "核心下载校验失败"
    );
    Ok(())
}

fn compute_stage_percent(
    pct_start: u8,
    pct_span: f64,
    downloaded: u64,
    total_bytes: Option<u64>,
) -> u8 {
    match total_bytes {
        Some(total) if total > 0 => {
            let ratio = (downloaded as f64 / total as f64).clamp(0.0, 1.0);
            (pct_start as f64 + pct_span * ratio).round() as u8
        }
        _ => pct_start,
    }
}

/// 运行 Forge / NeoForge / Quilt 安装器子进程：
/// - 实时消费 stdout/stderr 提取安装器最新阶段摘要推送至 UI；
/// - 监听 `DownloadControl::wait_cancelled()`，取消时立即终止子进程并释放租约；
/// - 返回 `(success, stderr_snippet)`，便于检测旧版 Forge 不支持 `--mirror` 参数时自动回退重试。
#[allow(clippy::too_many_arguments)]
async fn run_installer_process(
    java: &Path,
    dir: &Path,
    args: &[String],
    core_name: &str,
    pct_start: u8,
    pct_end: u8,
    control: &Option<DownloadControl>,
    progress_tx: &Option<UnboundedSender<ServerInstallProgress>>,
) -> Result<(bool, String)> {
    check_control(control).await?;

    let mut cmd = crate::supervised::command(java)?;
    cmd.current_dir(dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let _lease = child.stdin.take();

    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<(bool, String)>();
    if let Some(stdout) = child.stdout.take() {
        let tx = line_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send((false, line)).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx = line_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send((true, line)).is_err() {
                    break;
                }
            }
        });
    }
    drop(line_tx);

    let mut stderr_tail = String::new();
    let mut step_count: u32 = 0;
    let pct_span = pct_end.saturating_sub(pct_start) as f64;
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    let wait_status = loop {
        tokio::select! {
            biased;
            _ = async {
                if let Some(ctrl) = control {
                    ctrl.wait_cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                drop(_lease);
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(anyhow::Error::new(ServerInstallCancelled));
            }
            maybe_line = line_rx.recv() => {
                if let Some((is_err, raw)) = maybe_line {
                    let trimmed = raw.trim();
                    if is_err && !trimmed.is_empty() {
                        if stderr_tail.len() > 2048 {
                            stderr_tail.clear();
                        }
                        stderr_tail.push_str(trimmed);
                        stderr_tail.push('\n');
                    }
                    if !trimmed.is_empty() {
                        step_count = step_count.saturating_add(1);
                        let now = Instant::now();
                        if now.duration_since(last_emit) >= Duration::from_millis(200) {
                            last_emit = now;
                            // 渐近推进安装器进度，避免停滞不动
                            let frac = 1.0 - (1.0 / (1.0 + step_count as f64 * 0.08));
                            let pct = (pct_start as f64 + pct_span * frac).round() as u8;
                            let brief: String = trimmed.chars().take(54).collect();
                            emit_progress(
                                progress_tx,
                                ServerInstallProgress::stage_only(
                                    format!("正在运行 {core_name} 安装器：{brief}"),
                                    pct.min(pct_end),
                                    false,
                                ),
                            );
                        }
                    }
                } else {
                    break child.wait().await?;
                }
            }
            status = child.wait() => {
                break status?;
            }
        }
    };

    Ok((wait_status.success(), stderr_tail))
}

/// 兼容旧签名的安装入口（无暂停/取消与细粒度进度回调）。
pub async fn install(
    root: PathBuf,
    name: String,
    settings: Settings,
    agreed: bool,
    mirror: MirrorSource,
    default_java: Option<PathBuf>,
) -> Result<()> {
    install_with_progress(
        root,
        name,
        settings,
        agreed,
        mirror,
        default_java,
        None,
        None,
    )
    .await
}

/// 下载并安装专用服务端核心（支持全局镜像源策略、实时进度上报、暂停/继续与即时取消）。
#[allow(clippy::too_many_arguments)]
pub async fn install_with_progress(
    root: PathBuf,
    name: String,
    mut settings: Settings,
    agreed: bool,
    mirror: MirrorSource,
    default_java: Option<PathBuf>,
    control: Option<DownloadControl>,
    progress_tx: Option<UnboundedSender<ServerInstallProgress>>,
) -> Result<()> {
    ensure!(agreed, "请先阅读并同意 Mojang EULA");
    validate_name(&name)?;
    validate_name(&settings.version)?;
    settings.validate()?;
    check_control(&control).await?;

    fs::create_dir_all(&root)?;
    let target = root.join(&name);
    ensure!(!target.try_exists()?, "同名目录已存在");
    let stage = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(&root)?;
    let dir = stage.path();

    let core_name = settings.core.display_name();
    let mirror_label = mirror.name();
    emit_progress(
        &progress_tx,
        ServerInstallProgress::stage_only(
            format!(
                "正在获取 MC {} 版本元数据（{mirror_label}）...",
                settings.version
            ),
            4,
            true,
        ),
    );

    let client = build_http_client()?;
    let manifest = run_cancellable(&control, async {
        Ok(fetch_version_manifest(&client, &mirror).await?)
    })
    .await?;
    check_control(&control).await?;

    let entry = manifest
        .find(&settings.version)
        .context("游戏版本不在 Mojang 清单中")?;
    let meta: VersionMeta = run_cancellable(
        &control,
        fetch_json_with_mirror(&client, &entry.url, mirror),
    )
    .await?;
    check_control(&control).await?;

    settings.java_major = meta.java_version.map(|v| v.major_version);
    let mc = settings.version.clone();
    let requested_loader = settings.loader.clone().filter(|s| !s.trim().is_empty());

    emit_progress(
        &progress_tx,
        ServerInstallProgress::stage_only(
            format!("正在解析 {core_name} {mc} 服务端下载地址..."),
            10,
            true,
        ),
    );

    let mut sha1 = None;
    let mut sha256 = None;
    let mut fallback_url: Option<String> = None;

    let primary_url = match settings.core {
        Core::Custom => anyhow::bail!("请选择可下载的服务端核心"),
        Core::Vanilla => {
            let a = meta
                .downloads
                .as_ref()
                .and_then(|d| d.server.as_ref())
                .context("此版本没有官方服务端")?;
            sha1 = a.sha1.clone();
            settings.loader = None;
            if mirror == MirrorSource::Bmclapi {
                fallback_url = Some(a.url.clone());
            }
            mirror.rewrite_url(&a.url)
        }
        Core::Paper | Core::Folia => {
            let project = if settings.core == Core::Paper {
                "paper"
            } else {
                "folia"
            };
            let builds: Vec<Value> = run_cancellable(&control, async {
                let r = client
                    .get(format!(
                        "https://fill.papermc.io/v3/projects/{project}/versions/{mc}/builds"
                    ))
                    .header("User-Agent", USER_AGENT)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                Ok(r)
            })
            .await?;
            let build = if let Some(req) = requested_loader.as_deref() {
                builds
                    .iter()
                    .find(|b| b["id"].as_u64().map(|id| id.to_string()).as_deref() == Some(req))
                    .with_context(|| format!("找不到指定的 {core_name} 构建 #{req}"))?
            } else {
                builds
                    .iter()
                    .find(|b| b["channel"] == "STABLE")
                    .or_else(|| builds.first())
                    .with_context(|| format!("此版本没有可用的 {core_name} 构建"))?
            };
            settings.loader = build["id"].as_u64().map(|id| id.to_string());
            let artifact = &build["downloads"]["server:default"];
            sha256 = artifact["checksums"]["sha256"].as_str().map(str::to_owned);
            artifact["url"]
                .as_str()
                .with_context(|| format!("缺少 {core_name} 下载地址"))?
                .to_owned()
        }
        Core::Purpur => {
            let build_id = if let Some(req) = requested_loader {
                req
            } else {
                let body: Value = run_cancellable(&control, async {
                    let r = client
                        .get(format!("https://api.purpurmc.org/v2/purpur/{mc}"))
                        .header("User-Agent", USER_AGENT)
                        .send()
                        .await?
                        .error_for_status()?
                        .json()
                        .await?;
                    Ok(r)
                })
                .await?;
                body["builds"]["latest"]
                    .as_str()
                    .context("此版本没有可用的 Purpur 构建")?
                    .to_owned()
            };
            validate_name(&build_id)?;
            settings.loader = Some(build_id.clone());
            format!("https://api.purpurmc.org/v2/purpur/{mc}/{build_id}/download")
        }
        Core::Leaves => {
            let body: Value = run_cancellable(&control, async {
                let r = client
                    .get(format!(
                        "https://api.leavesmc.org/v2/projects/leaves/versions/{mc}/builds"
                    ))
                    .header("User-Agent", USER_AGENT)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                Ok(r)
            })
            .await?;
            let builds = body["builds"]
                .as_array()
                .context("Leaves 返回数据格式无效")?;
            let build = if let Some(req) = requested_loader.as_deref() {
                builds
                    .iter()
                    .find(|b| b["build"].as_u64().map(|id| id.to_string()).as_deref() == Some(req))
                    .with_context(|| format!("找不到指定的 Leaves 构建 #{req}"))?
            } else {
                builds
                    .iter()
                    .rev()
                    .find(|b| b["channel"] == "default")
                    .or_else(|| builds.last())
                    .context("此版本没有可用的 Leaves 构建")?
            };
            let id = build["build"].as_u64().context("缺少 Leaves 构建号")?;
            let app = &build["downloads"]["application"];
            let file_name = app["name"].as_str().context("缺少 Leaves 下载文件名")?;
            sha256 = app["sha256"].as_str().map(str::to_owned);
            settings.loader = Some(id.to_string());
            format!(
                "https://api.leavesmc.org/v2/projects/leaves/versions/{mc}/builds/{id}/downloads/{file_name}"
            )
        }
        Core::Fabric => {
            let loader = if let Some(req) = requested_loader {
                req
            } else {
                run_cancellable(&control, list_core_versions(Core::Fabric, &mc, mirror))
                    .await?
                    .into_iter()
                    .find(|v| v.stable)
                    .context("没有稳定版 Fabric Loader")?
                    .version
            };
            let official_inst = "https://meta.fabricmc.net/v2/versions/installer";
            let versions: Vec<Value> = run_cancellable(
                &control,
                fetch_json_with_mirror(&client, official_inst, mirror),
            )
            .await?;
            let installer = versions
                .iter()
                .find(|v| v["stable"] == true)
                .and_then(|v| v["version"].as_str())
                .context("没有稳定版 Fabric Installer")?;
            settings.loader = Some(loader.clone());
            let official_jar = format!(
                "https://meta.fabricmc.net/v2/versions/loader/{mc}/{loader}/{installer}/server/jar"
            );
            if mirror == MirrorSource::Bmclapi {
                fallback_url = Some(official_jar.clone());
            }
            mirror.rewrite_url(&official_jar)
        }
        Core::Forge => {
            let loader = if let Some(req) = requested_loader {
                req
            } else {
                run_cancellable(&control, list_core_versions(Core::Forge, &mc, mirror))
                    .await?
                    .into_iter()
                    .next()
                    .context("没有适配的 Forge 版本")?
                    .version
            };
            validate_name(&loader)?;
            settings.loader = Some(loader.clone());
            let official = format!(
                "https://maven.minecraftforge.net/net/minecraftforge/forge/{mc}-{loader}/forge-{mc}-{loader}-installer.jar"
            );
            if mirror == MirrorSource::Bmclapi {
                fallback_url = Some(official.clone());
            }
            mirror.rewrite_url(&official)
        }
        Core::NeoForge => {
            let loader = if let Some(req) = requested_loader {
                req
            } else {
                run_cancellable(&control, list_core_versions(Core::NeoForge, &mc, mirror))
                    .await?
                    .into_iter()
                    .find(|v| v.stable)
                    .context("没有适配的 NeoForge 版本")?
                    .version
            };
            validate_name(&loader)?;
            settings.loader = Some(loader.clone());
            let official = format!(
                "https://maven.neoforged.net/releases/net/neoforged/neoforge/{loader}/neoforge-{loader}-installer.jar"
            );
            if mirror == MirrorSource::Bmclapi {
                fallback_url = Some(official.clone());
            }
            mirror.rewrite_url(&official)
        }
        Core::Quilt => {
            let loader = if let Some(req) = requested_loader {
                req
            } else {
                run_cancellable(&control, list_core_versions(Core::Quilt, &mc, mirror))
                    .await?
                    .into_iter()
                    .find(|v| v.stable)
                    .context("没有适配的 Quilt Loader 版本")?
                    .version
            };
            validate_name(&loader)?;
            settings.loader = Some(loader.clone());
            let installer_ver =
                run_cancellable(&control, fetch_latest_quilt_installer_version(&client)).await?;
            format!(
                "https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-installer/{installer_ver}/quilt-installer-{installer_ver}.jar"
            )
        }
    };

    check_control(&control).await?;

    let needs_installer = matches!(settings.core, Core::Forge | Core::NeoForge | Core::Quilt);
    let jar = if needs_installer {
        "installer.jar"
    } else {
        "server.jar"
    };

    // Quilt 安装前先按全局下载源下载并校验 Mojang 原版 server.jar，确保镜像源设置对原版核心同样生效
    if settings.core == Core::Quilt
        && let Some(vanilla_srv) = meta.downloads.as_ref().and_then(|d| d.server.as_ref())
    {
        let vanilla_primary = mirror.rewrite_url(&vanilla_srv.url);
        let vanilla_fallback =
            (mirror == MirrorSource::Bmclapi).then_some(vanilla_srv.url.as_str());
        download_with_progress(
            &client,
            &vanilla_primary,
            vanilla_fallback,
            &dir.join("server.jar"),
            vanilla_srv.sha1.as_deref(),
            None,
            &format!("正在下载 MC {mc} 原版服务端（{mirror_label}）"),
            12,
            45,
            &control,
            &progress_tx,
        )
        .await?;
    }

    let (dl_start, dl_end) = match settings.core {
        Core::Quilt => (45, 62),
        Core::Forge | Core::NeoForge => (12, 55),
        _ => (12, 94),
    };
    let dl_stage = if needs_installer {
        format!("正在下载 {core_name} 安装器（{mirror_label}）")
    } else if settings.core == Core::Vanilla || settings.core == Core::Fabric {
        format!("正在下载 {core_name} {mc} 核心（{mirror_label}）")
    } else {
        format!("正在下载 {core_name} {mc} 服务端核心")
    };

    download_with_progress(
        &client,
        &primary_url,
        fallback_url.as_deref(),
        &dir.join(jar),
        sha1.as_deref(),
        sha256.as_deref(),
        &dl_stage,
        dl_start,
        dl_end,
        &control,
        &progress_tx,
    )
    .await?;

    if needs_installer {
        check_control(&control).await?;
        emit_progress(
            &progress_tx,
            ServerInstallProgress::stage_only(
                format!("正在准备 Java 运行环境并启动 {core_name} 安装器..."),
                dl_end,
                false,
            ),
        );
        let java =
            run_cancellable(&control, settings.resolve_java(default_java.as_deref())).await?;
        check_control(&control).await?;

        let (ok, stderr_tail) = match settings.core {
            Core::Forge | Core::NeoForge => {
                // 当全局选择了 BMCLAPI 时，尝试向安装器传入 --mirror 参数加速依赖库下载；
                // 若遇不支持 --mirror 的极旧版 Forge 安装器则自动回退标准参数重试。
                if mirror == MirrorSource::Bmclapi {
                    let mirror_args = vec![
                        "-jar".into(),
                        jar.into(),
                        "--installServer".into(),
                        "--mirror".into(),
                        "https://bmclapi2.bangbang93.com/maven/".into(),
                    ];
                    let (ok, err_out) = run_installer_process(
                        &java,
                        dir,
                        &mirror_args,
                        core_name,
                        dl_end,
                        94,
                        &control,
                        &progress_tx,
                    )
                    .await?;
                    if ok {
                        (true, err_out)
                    } else {
                        emit_progress(
                            &progress_tx,
                            ServerInstallProgress::stage_only(
                                format!(
                                    "镜像参数执行失败，正在使用官方源重试 {core_name} 安装器..."
                                ),
                                dl_end,
                                false,
                            ),
                        );
                        let fallback_args =
                            vec!["-jar".into(), jar.into(), "--installServer".into()];
                        run_installer_process(
                            &java,
                            dir,
                            &fallback_args,
                            core_name,
                            dl_end,
                            94,
                            &control,
                            &progress_tx,
                        )
                        .await?
                    }
                } else {
                    let args = vec!["-jar".into(), jar.into(), "--installServer".into()];
                    run_installer_process(
                        &java,
                        dir,
                        &args,
                        core_name,
                        dl_end,
                        94,
                        &control,
                        &progress_tx,
                    )
                    .await?
                }
            }
            Core::Quilt => {
                let loader = settings.loader.as_deref().context("缺少 Quilt 版本")?;
                let mut args = vec![
                    "-jar".into(),
                    jar.into(),
                    "install".into(),
                    "server".into(),
                    mc.clone(),
                    loader.to_string(),
                    "--install-dir=.".into(),
                ];
                if !dir.join("server.jar").is_file() {
                    args.push("--download-server".into());
                }
                run_installer_process(
                    &java,
                    dir,
                    &args,
                    core_name,
                    dl_end,
                    94,
                    &control,
                    &progress_tx,
                )
                .await?
            }
            _ => (true, String::new()),
        };

        ensure!(
            ok,
            "{core_name} 安装器执行失败{}",
            if stderr_tail.trim().is_empty() {
                String::new()
            } else {
                let last_line = stderr_tail
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or_default();
                format!("：{last_line}")
            }
        );

        match settings.core {
            Core::Forge => {
                let legacy = dir.join(format!(
                    "forge-{mc}-{}.jar",
                    settings.loader.as_deref().unwrap_or_default()
                ));
                if legacy.is_file() {
                    settings.jar = Some(
                        legacy
                            .file_name()
                            .context("Forge 启动文件名无效")?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
            Core::Quilt => {
                if dir.join("quilt-server-launch.jar").is_file() {
                    settings.jar = Some("quilt-server-launch.jar".into());
                }
            }
            _ => {}
        }
        settings.start_args(dir)?;
        let _ = fs::remove_file(dir.join(jar));
    }

    // 若前面是不可暂停的安装器子进程，此处无需因历史暂停位卡住收尾，仅检查是否已取消
    if let Some(ctrl) = &control
        && ctrl.is_cancelled()
    {
        return Err(anyhow::Error::new(ServerInstallCancelled));
    }
    emit_progress(
        &progress_tx,
        ServerInstallProgress::stage_only("正在写入 eula.txt 与默认配置文件...", 97, false),
    );

    fs::write(dir.join("eula.txt"), "eula=true\n")?;
    fs::write(dir.join("server.properties"), properties::DEFAULTS)?;
    fs::write(dir.join(METADATA), toml::to_string_pretty(&settings)?)?;
    ensure!(!target.try_exists()?, "同名目录已存在");
    fs::rename(dir, target)?;

    emit_progress(
        &progress_tx,
        ServerInstallProgress::stage_only("服务端安装完成", 100, false),
    );
    Ok(())
}
