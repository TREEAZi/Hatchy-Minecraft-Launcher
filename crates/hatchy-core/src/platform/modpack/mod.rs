//! 统一整合包探测、多格式解析与受控导入引擎。
//!
//! 支持格式（按内容优先级自动探测，自动剥离单层外框目录并兼容 GBK/GB18030 中文路径）：
//! 1. Modrinth (`.mrpack` — `modrinth.index.json`)
//! 2. MCBBS / HMCL (`.zip` — `mcbbs.packmeta`)
//! 3. CurseForge (`.zip` — `manifest.json`，复用内置 CurseForge API 并妥善汇总受限 Mod)
//! 4. MultiMC / Prism Launcher (`.zip` — `mmc-pack.json` + `instance.cfg`)
//! 5. 通用 / 裸包客户端压缩包 (`.zip` — `.minecraft/` / `versions/` / `mods/` 等)

pub mod archive;
pub mod parsers;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::download::control::DownloadControl;
use crate::download::event::DownloadEvent;
use crate::download::scheduler::{DownloadScheduler, DownloadTask, part_file_path};
use crate::download::source::DownloadSource;
use crate::download::verify::{hex_lower, is_file_valid};
use crate::error::{CoreError, Result};
use crate::instance::{InstanceLayout, VersionSettings, detach_all_junctions_in_dir};
use crate::loader::{LoaderKind, install_instance_with_loader, sanitize_instance_dir_name};
use crate::platform::curseforge::{
    CurseForgeFile, CurseForgeModDetail, build_edge_cdn_url, builtin_curseforge_api_key,
    curseforge_class_id_to_subdir, curseforge_file_web_url, fetch_curseforge_files_by_ids,
    fetch_curseforge_mod_details_by_ids, fetch_curseforge_single_file,
};

pub use archive::{
    ZipEntryInfo, ZipLayout, decode_text_bytes, decode_zip_entry_name, safe_join,
    sanitize_zip_rel_path,
};
pub use parsers::{
    LaunchHints, ModpackFormat, ModpackPreview, OverrideStrategy, ParsedModpack, RemoteModSpec,
    map_generic_entry_to_rel_path, parse_curseforge_loader_id, parse_modpack_file,
    parse_modpack_from_reader,
};

/// 整合包导入执行参数（支持覆盖实例名以及为通用 `.zip` 手动指定 MC 版本与加载器）。
#[derive(Debug, Clone, Default)]
pub struct ModpackImportOptions {
    /// 用户自定义的实例目录名称（留空则采用整合包解析出的名称）
    pub custom_instance_name: Option<String>,
    /// 手动覆盖的 Minecraft 版本号（通用压缩包未自动识别时必填）
    pub mc_version_override: Option<String>,
    /// 手动覆盖的模组加载器类型
    pub loader_kind_override: Option<LoaderKind>,
    /// 手动覆盖的模组加载器版本号
    pub loader_version_override: Option<String>,
    /// 可选 CurseForge API Key（缺省自动复用项目内置 `builtin_curseforge_api_key()`）
    pub curseforge_api_key: Option<String>,
    /// 并发下载数
    pub concurrency: usize,
}

/// 无法通过第三方 API 自动下载的受限 Mod 条目（主要用于 CurseForge 禁止分发项）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestrictedModInfo {
    /// 模组展示名
    pub mod_name: String,
    /// 目标文件名（若元数据缺失则为占位文件名）
    pub file_name: String,
    /// CurseForge Project ID
    pub project_id: u64,
    /// CurseForge File ID
    pub file_id: u64,
    /// 官方网页下载页链接（供用户一键在浏览器打开）
    pub download_page_url: String,
    /// 归属子目录名（如 `mods`、`resourcepacks`、`shaderpacks`）
    pub subdir: String,
    /// 实例下应放入的目标子目录绝对路径（供 UI 一键在资源管理器打开）
    pub target_dir: PathBuf,
    /// 无法自动下载的简要中文原因
    pub reason: String,
}

/// 统一整合包导入阶段进度事件。
#[derive(Debug, Clone)]
pub enum ModpackStageEvent {
    /// 正在探测压缩包结构并解析清单
    Detecting,
    /// 正在安装 Minecraft 核心与加载器
    InstallingRuntime {
        mc_version: String,
        loader_label: String,
    },
    /// 正在通过 CurseForge API 批量查询整合包 Mod 元数据
    ResolvingCurseForge { total: usize },
    /// 正在并发下载整合包声明的 Mod / 资源
    DownloadingMods { done: usize, total: usize },
    /// 正在解压覆盖整合包配置与内置文件
    ExtractingOverrides { done: usize, total: usize },
    /// 正在应用整合包内存 / JVM 启动配置
    ApplyingSettings,
    /// 全部导入流程完成
    Completed,
}

/// 整合包导入最终结果摘要。
#[derive(Debug, Clone)]
pub struct ModpackImportReport {
    /// 最终创建并落盘的实例名称
    pub instance_name: String,
    /// 实例隔离目录绝对路径（`<mc_dir>/versions/<instance_name>`）
    pub instance_dir: PathBuf,
    /// 识别出的整合包格式
    pub format: ModpackFormat,
    /// 最终安装的 Minecraft 版本号
    pub mc_version: String,
    /// 最终安装的加载器类型
    pub loader_kind: LoaderKind,
    /// 最终安装的加载器版本号
    pub loader_version: Option<String>,
    /// 网络新下载的文件数
    pub downloaded_files: usize,
    /// 本地已存在校验跳过的文件数
    pub skipped_files: usize,
    /// 从整合包解压覆盖的文件数
    pub extracted_files: usize,
    /// 受限无法自动下载、需用户手动补齐的 Mod 清单
    pub restricted_mods: Vec<RestrictedModInfo>,
    /// 非致命提醒信息
    pub warnings: Vec<String>,
}

/// 探测任意 `.mrpack` 或 `.zip` 整合包，返回面向 UI 预览确认页的结构化摘要。
pub fn inspect_modpack(pack_path: &Path) -> Result<ModpackPreview> {
    let parsed = parse_modpack_file(pack_path)?;
    Ok(parsed.preview)
}

/// 统一执行任意受支持整合包（`.mrpack` / `.zip`）的完整导入流程：
/// 探测解析 → 安装 MC 与加载器 → 下载缺失 Mod → 解压覆盖文件 → 应用启动配置 → 完成。
///
/// 取消或任意阶段异常失败时，自动清理本次新建的半成品实例目录，避免残留脏文件。
#[allow(clippy::too_many_arguments)]
pub async fn import_modpack(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    pack_path: &Path,
    mc_dir: &Path,
    options: ModpackImportOptions,
    control: Option<DownloadControl>,
    download_event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
    stage_tx: Option<mpsc::UnboundedSender<ModpackStageEvent>>,
) -> Result<ModpackImportReport> {
    emit_stage(&stage_tx, ModpackStageEvent::Detecting);

    if let Some(ctrl) = &control {
        ctrl.checkpoint().await?;
    }

    let path_owned = pack_path.to_path_buf();
    let parsed = tokio::task::spawn_blocking(move || parse_modpack_file(&path_owned))
        .await
        .map_err(|e| CoreError::Loader(format!("解析整合包任务异常: {e}")))??;

    let mc_version = options
        .mc_version_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| parsed.preview.mc_version.clone())
        .ok_or_else(|| {
            CoreError::Loader("未能自动识别整合包的 Minecraft 版本，请手动选择目标 MC 版本".into())
        })?;

    let loader_kind = options
        .loader_kind_override
        .unwrap_or(parsed.preview.loader_kind);
    let loader_version = if options.loader_kind_override.is_some() {
        options
            .loader_version_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                (loader_kind == parsed.preview.loader_kind)
                    .then(|| parsed.preview.loader_version.clone())
                    .flatten()
            })
    } else {
        options
            .loader_version_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| parsed.preview.loader_version.clone())
    };

    if loader_kind != LoaderKind::Vanilla && loader_version.is_none() {
        return Err(CoreError::Loader(format!(
            "安装 {} 需要选择具体的加载器版本号",
            loader_kind.display_name()
        )));
    }

    let raw_name = options
        .custom_instance_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&parsed.preview.name);
    let instance_name = sanitize_instance_dir_name(raw_name);
    let instance_dir = mc_dir.join("versions").join(&instance_name);
    let existed_before = instance_dir.exists();
    let concurrency = options.concurrency.max(1);
    let cf_api_key = options
        .curseforge_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| builtin_curseforge_api_key().map(str::to_string));

    let loader_label = match &loader_version {
        Some(v) => format!("{} {v}", loader_kind.display_name()),
        None => loader_kind.display_name().to_string(),
    };

    let run_res: Result<ModpackImportReport> = async {
        // 阶段 1：安装基础 Minecraft 核心与对应 Mod 加载器（完全复用现有安装管线）
        emit_stage(
            &stage_tx,
            ModpackStageEvent::InstallingRuntime {
                mc_version: mc_version.clone(),
                loader_label: loader_label.clone(),
            },
        );

        let install_report = install_instance_with_loader(
            client,
            source,
            mc_dir,
            &mc_version,
            loader_kind,
            loader_version.as_deref(),
            &instance_name,
            concurrency,
            control.clone(),
            download_event_tx.clone(),
        )
        .await?;

        let mut total_downloaded = install_report.download_summary.downloaded_files;
        let mut total_skipped = install_report.download_summary.skipped_files;

        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }

        // 按实例能力初始化基础隔离目录（不破坏按需隔离策略，覆盖或下载到具体子目录时再按需创建）
        InstanceLayout::new(&instance_dir)
            .ensure_directories_for(loader_kind != LoaderKind::Vanilla, false)?;

        // 阶段 2：下载缺失 Mod / 远程资源
        let mut restricted_mods: Vec<RestrictedModInfo> = Vec::new();
        let mut direct_tasks: Vec<DownloadTask> = Vec::new();
        let mut cf_specs: Vec<(u64, u64, bool)> = Vec::new();

        for spec in &parsed.remote_files {
            match spec {
                RemoteModSpec::Direct {
                    rel_path,
                    urls,
                    sha1,
                    size,
                } => {
                    let Some(url) = urls.first() else {
                        continue;
                    };
                    let Some(safe_dest) = safe_join(&instance_dir, rel_path) else {
                        continue;
                    };
                    direct_tasks.push(DownloadTask {
                        name: format!("modpack/{rel_path}"),
                        url: url.clone(),
                        fallback_url: urls.get(1).cloned(),
                        dest: safe_dest,
                        sha1: sha1.clone(),
                        size: *size,
                    });
                }
                RemoteModSpec::CurseForge {
                    project_id,
                    file_id,
                    required,
                } => {
                    cf_specs.push((*project_id, *file_id, *required));
                }
            }
        }

        // 2a. Modrinth 直链并发下载（完全复用现有 DownloadScheduler）
        if !direct_tasks.is_empty() {
            emit_stage(
                &stage_tx,
                ModpackStageEvent::DownloadingMods {
                    done: 0,
                    total: direct_tasks.len(),
                },
            );
            let dl_summary = DownloadScheduler::new(client.clone(), concurrency)
                .with_control(control.clone())
                .run(direct_tasks, download_event_tx.clone())
                .await?;
            total_downloaded += dl_summary.downloaded_files;
            total_skipped += dl_summary.skipped_files;
        }

        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }

        // 2b. CurseForge 批量解析 + 并发下载 + 受限 Mod 容错汇总
        if !cf_specs.is_empty() {
            let api_key = cf_api_key.as_deref().unwrap_or("");
            let (cf_dl, cf_skip, cf_restricted) = download_curseforge_modpack_files(
                client,
                api_key,
                &cf_specs,
                &instance_dir,
                concurrency,
                control.clone(),
                download_event_tx.clone(),
                stage_tx.clone(),
            )
            .await?;
            total_downloaded += cf_dl;
            total_skipped += cf_skip;
            restricted_mods.extend(cf_restricted);
        }

        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }

        // 阶段 3：解压覆盖整合包本地文件（防 Zip Slip、GBK 文件名兼容、支持中途取消）
        let extracted_files = extract_overrides(
            pack_path,
            &parsed.layout,
            &parsed.override_strategy,
            &instance_dir,
            control.clone(),
            stage_tx.clone(),
        )
        .await?;

        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }

        // 阶段 4：将 MCBBS / MultiMC 声明的内存与 JVM 参数映射写入单版本配置 `hatchy-version.toml`
        if has_launch_hints(&parsed.preview.launch_hints) {
            emit_stage(&stage_tx, ModpackStageEvent::ApplyingSettings);
            apply_launch_hints_to_instance(&instance_dir, &parsed.preview.launch_hints)?;
        }

        let mut warnings = parsed.preview.warnings.clone();
        if !restricted_mods.is_empty() {
            warnings.push(format!(
                "有 {} 个 CurseForge Mod 因作者限制第三方分发未能自动下载，请在导入结束页手动下载补齐。",
                restricted_mods.len()
            ));
        }

        emit_stage(&stage_tx, ModpackStageEvent::Completed);

        info!(
            instance = %instance_name,
            format = parsed.preview.format.display_label(),
            mc_version = %mc_version,
            loader = %loader_label,
            downloaded = total_downloaded,
            skipped = total_skipped,
            extracted = extracted_files,
            restricted = restricted_mods.len(),
            "整合包已成功导入为独立实例"
        );

        Ok(ModpackImportReport {
            instance_name: instance_name.clone(),
            instance_dir: instance_dir.clone(),
            format: parsed.preview.format,
            mc_version,
            loader_kind,
            loader_version,
            downloaded_files: total_downloaded,
            skipped_files: total_skipped,
            extracted_files,
            restricted_mods,
            warnings,
        })
    }
    .await;

    // 取消或异常失败时统一清理本次新建的半成品实例目录，杜绝脏文件残留
    if run_res.is_err() && !existed_before && instance_dir.exists() {
        let reason = if matches!(run_res, Err(CoreError::Cancelled)) {
            "取消"
        } else {
            "异常失败"
        };
        info!(
            dir = %instance_dir.display(),
            reason,
            "整合包导入未完成，自动清理半成品实例文件夹"
        );
        let _ = detach_all_junctions_in_dir(&instance_dir);
        let _ = tokio::fs::remove_dir_all(&instance_dir).await;
    }

    run_res
}

// ============================================================================
// CurseForge 批量解析、分类落盘与受限 Mod 容错下载
// ============================================================================

#[derive(Debug, Clone)]
struct PreparedCfDownload {
    project_id: u64,
    file_id: u64,
    mod_name: String,
    file_name: String,
    subdir: String,
    target_dir: PathBuf,
    dest: PathBuf,
    primary_url: Option<String>,
    edge_cdn_url: String,
    download_page_url: String,
    sha1: Option<String>,
    size: Option<u64>,
}

#[allow(clippy::too_many_arguments)]
async fn download_curseforge_modpack_files(
    client: &reqwest::Client,
    api_key: &str,
    specs: &[(u64, u64, bool)],
    instance_dir: &Path,
    concurrency: usize,
    control: Option<DownloadControl>,
    event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
    stage_tx: Option<mpsc::UnboundedSender<ModpackStageEvent>>,
) -> Result<(usize, usize, Vec<RestrictedModInfo>)> {
    if let Some(ctrl) = &control {
        ctrl.checkpoint().await?;
    }

    emit_stage(
        &stage_tx,
        ModpackStageEvent::ResolvingCurseForge { total: specs.len() },
    );

    let file_ids: Vec<u64> = specs.iter().map(|(_, fid, _)| *fid).collect();
    let mod_ids: Vec<u64> = specs.iter().map(|(pid, _, _)| *pid).collect();

    // 复用现有 CurseForge API 批量查询文件元数据与模组分类/网页链接
    let (files_res, mod_details) = tokio::join!(
        fetch_curseforge_files_by_ids(client, api_key, &file_ids),
        fetch_curseforge_mod_details_by_ids(client, api_key, &mod_ids)
    );
    let mut files_map: HashMap<u64, CurseForgeFile> = files_res?;

    if let Some(ctrl) = &control {
        ctrl.checkpoint().await?;
    }

    // 对批量接口极少数漏返的文件，逐一补查一次（并发限流 8）
    let missing_pairs: Vec<(u64, u64)> = specs
        .iter()
        .filter(|(_, fid, _)| !files_map.contains_key(fid))
        .map(|(pid, fid, _)| (*pid, *fid))
        .collect();
    if !missing_pairs.is_empty() {
        let sem = Arc::new(Semaphore::new(8));
        let mut js = JoinSet::new();
        for (pid, fid) in missing_pairs {
            let permit = sem.clone().acquire_owned().await.ok();
            let cli = client.clone();
            let key = api_key.to_string();
            js.spawn(async move {
                let _p = permit;
                (
                    fid,
                    fetch_curseforge_single_file(&cli, &key, pid, fid).await,
                )
            });
        }
        while let Some(joined) = js.join_next().await {
            if let Ok((fid, Some(cf_file))) = joined {
                files_map.insert(fid, cf_file);
            }
        }
    }

    let mut prepared: Vec<PreparedCfDownload> = Vec::with_capacity(specs.len());
    let mut restricted: Vec<RestrictedModInfo> = Vec::new();
    let mut seen_file_ids: HashSet<u64> = HashSet::new();

    for &(project_id, file_id, _required) in specs {
        if !seen_file_ids.insert(file_id) {
            continue;
        }
        let detail: Option<&CurseForgeModDetail> = mod_details.get(&project_id);
        let download_page_url = curseforge_file_web_url(detail, project_id, file_id);

        let Some(cf_file) = files_map.get(&file_id) else {
            let mod_name = detail
                .map(|d| d.name.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("CurseForge 项目 #{project_id}"));
            let subdir = curseforge_class_id_to_subdir(detail.and_then(|d| d.class_id), "");
            restricted.push(RestrictedModInfo {
                mod_name,
                file_name: format!("file-{file_id}.jar"),
                project_id,
                file_id,
                download_page_url,
                subdir: subdir.to_string(),
                target_dir: instance_dir.join(subdir),
                reason: "未能从 CurseForge 获取文件信息（可能已归档或下架）".to_string(),
            });
            continue;
        };

        let mod_name = detail
            .map(|d| d.name.clone())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let dn = cf_file.display_name.trim();
                (!dn.is_empty()).then(|| dn.to_string())
            })
            .unwrap_or_else(|| cf_file.file_name.clone());

        let clean_name = sanitize_single_file_name(&cf_file.file_name, file_id);
        let subdir = curseforge_class_id_to_subdir(detail.and_then(|d| d.class_id), &clean_name);
        let target_dir = instance_dir.join(subdir);
        let Some(dest) = safe_join(&target_dir, &clean_name) else {
            continue;
        };

        let primary_url = cf_file
            .download_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let edge_cdn_url = build_edge_cdn_url(cf_file.id, &cf_file.file_name);

        prepared.push(PreparedCfDownload {
            project_id,
            file_id,
            mod_name,
            file_name: clean_name,
            subdir: subdir.to_string(),
            target_dir,
            dest,
            primary_url,
            edge_cdn_url,
            download_page_url,
            sha1: cf_file.sha1.clone(),
            size: (cf_file.file_length > 0).then_some(cf_file.file_length),
        });
    }

    if prepared.is_empty() {
        return Ok((0, 0, restricted));
    }

    let total_files = prepared.len();
    let total_bytes: u64 = prepared.iter().filter_map(|p| p.size).sum();
    emit_stage(
        &stage_tx,
        ModpackStageEvent::DownloadingMods {
            done: 0,
            total: total_files,
        },
    );
    emit_dl(
        &event_tx,
        DownloadEvent::Started {
            total_files,
            total_bytes,
        },
    );

    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let done_counter = Arc::new(AtomicUsize::new(0));
    let downloaded_count = Arc::new(AtomicUsize::new(0));
    let skipped_count = Arc::new(AtomicUsize::new(0));
    let mut join_set = JoinSet::new();
    let mut dispatched_parts: Vec<PathBuf> = Vec::with_capacity(prepared.len());
    let mut cancelled = false;

    for item in prepared {
        if let Some(ctrl) = &control
            && ctrl.checkpoint().await.is_err()
        {
            cancelled = true;
            join_set.abort_all();
            break;
        }
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        if let Some(ctrl) = &control
            && ctrl.checkpoint().await.is_err()
        {
            drop(permit);
            cancelled = true;
            join_set.abort_all();
            break;
        }

        dispatched_parts.push(part_file_path(&item.dest));

        let cli = client.clone();
        let ctrl = control.clone();
        let dl_tx = event_tx.clone();
        let st_tx = stage_tx.clone();
        let done_c = Arc::clone(&done_counter);
        let dl_c = Arc::clone(&downloaded_count);
        let skip_c = Arc::clone(&skipped_count);

        join_set.spawn(async move {
            let _permit = permit;
            let outcome = download_single_cf_item(&cli, &item, ctrl.as_ref(), &dl_tx).await;
            let finished_now = done_c.fetch_add(1, Ordering::Relaxed) + 1;
            emit_stage(
                &st_tx,
                ModpackStageEvent::DownloadingMods {
                    done: finished_now,
                    total: total_files,
                },
            );
            match outcome {
                Ok(CfDownloadOutcome::Downloaded) => {
                    dl_c.fetch_add(1, Ordering::Relaxed);
                    Ok(None)
                }
                Ok(CfDownloadOutcome::Skipped) => {
                    skip_c.fetch_add(1, Ordering::Relaxed);
                    Ok(None)
                }
                Ok(CfDownloadOutcome::Restricted(reason)) => Ok(Some(RestrictedModInfo {
                    mod_name: item.mod_name,
                    file_name: item.file_name,
                    project_id: item.project_id,
                    file_id: item.file_id,
                    download_page_url: item.download_page_url,
                    subdir: item.subdir,
                    target_dir: item.target_dir,
                    reason,
                })),
                Err(CoreError::Cancelled) => Err(CoreError::Cancelled),
                Err(err) => {
                    warn!(
                        mod_name = %item.mod_name,
                        file = %item.file_name,
                        error = %err,
                        "CurseForge 整合包单个 Mod 下载失败，归入手动补齐清单以避免整包崩溃"
                    );
                    Ok(Some(RestrictedModInfo {
                        mod_name: item.mod_name,
                        file_name: item.file_name,
                        project_id: item.project_id,
                        file_id: item.file_id,
                        download_page_url: item.download_page_url,
                        subdir: item.subdir,
                        target_dir: item.target_dir,
                        reason: format!("自动下载失败（{err}）"),
                    }))
                }
            }
        });
    }

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(Some(rest_info))) => restricted.push(rest_info),
            Ok(Ok(None)) => {}
            Ok(Err(CoreError::Cancelled)) => {
                cancelled = true;
                join_set.abort_all();
            }
            Ok(Err(_)) | Err(_) => {}
        }
    }

    if cancelled {
        for part in dispatched_parts {
            if part.exists() {
                let _ = tokio::fs::remove_file(&part).await;
            }
        }
        return Err(CoreError::Cancelled);
    }

    let dl = downloaded_count.load(Ordering::Relaxed);
    let skip = skipped_count.load(Ordering::Relaxed);
    emit_dl(
        &event_tx,
        DownloadEvent::Finished {
            downloaded_files: dl,
            skipped_files: skip,
            total_bytes,
        },
    );

    restricted.sort_by_key(|a| a.mod_name.to_lowercase());
    Ok((dl, skip, restricted))
}

enum CfDownloadOutcome {
    Downloaded,
    Skipped,
    Restricted(String),
}

async fn download_single_cf_item(
    client: &reqwest::Client,
    item: &PreparedCfDownload,
    control: Option<&DownloadControl>,
    tx: &Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<CfDownloadOutcome> {
    if let Some(ctrl) = control {
        ctrl.checkpoint().await?;
    }

    if is_file_valid(&item.dest, item.sha1.as_deref(), item.size).await? {
        let bytes = item
            .size
            .unwrap_or_else(|| std::fs::metadata(&item.dest).map(|m| m.len()).unwrap_or(0));
        emit_dl(
            tx,
            DownloadEvent::FileSkipped {
                name: format!("{}/{}", item.subdir, item.file_name),
                path: item.dest.clone(),
                bytes,
            },
        );
        return Ok(CfDownloadOutcome::Skipped);
    }

    tokio::fs::create_dir_all(&item.target_dir).await?;

    // 若 CurseForge API 返回 downloadUrl 为空，先尝试一次 Edge CDN 兜底；
    // 若遭遇 403/404 则立即认定为作者禁止第三方分发，不反复重试，归入手动补齐清单。
    let candidate_urls: Vec<(&str, bool)> = match &item.primary_url {
        Some(primary) => {
            if primary == &item.edge_cdn_url {
                vec![(primary.as_str(), false)]
            } else {
                vec![
                    (primary.as_str(), false),
                    (item.edge_cdn_url.as_str(), true),
                ]
            }
        }
        None => vec![(item.edge_cdn_url.as_str(), true)],
    };

    let tmp_path = part_file_path(&item.dest);
    let mut last_err = String::new();
    let mut hit_forbidden = item.primary_url.is_none();

    for (url, is_edge_fallback) in candidate_urls {
        let max_attempts = if item.primary_url.is_none() || is_edge_fallback {
            1
        } else {
            2
        };

        for attempt in 0..max_attempts {
            if let Some(ctrl) = control {
                ctrl.checkpoint().await?;
            }

            let resp_res = tokio::time::timeout(Duration::from_secs(15), client.get(url).send())
                .await
                .map_err(|_| CoreError::Download("连接超时".into()));

            let resp = match resp_res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    last_err = e.to_string();
                    continue;
                }
                Err(e) => {
                    last_err = e.to_string();
                    continue;
                }
            };

            let status = resp.status();
            if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::NOT_FOUND
            {
                hit_forbidden = true;
                last_err = format!("HTTP {status}");
                break;
            }
            if !status.is_success() {
                last_err = format!("HTTP {status}");
                if attempt + 1 < max_attempts {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                continue;
            }

            match stream_cf_response_to_file(resp, item, &tmp_path, control, tx).await {
                Ok(bytes) => {
                    emit_dl(
                        tx,
                        DownloadEvent::FileCompleted {
                            name: format!("{}/{}", item.subdir, item.file_name),
                            bytes,
                        },
                    );
                    return Ok(CfDownloadOutcome::Downloaded);
                }
                Err(CoreError::Cancelled) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(CoreError::Cancelled);
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    last_err = e.to_string();
                    if attempt + 1 < max_attempts {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                }
            }
        }
    }

    let _ = tokio::fs::remove_file(&tmp_path).await;
    let reason = if item.primary_url.is_none() {
        "作者禁止第三方启动器自动下载（CurseForge 未开放直链）".to_string()
    } else if hit_forbidden {
        format!("文件下载被拒绝或不可用（{last_err}）")
    } else {
        format!("下载失败（{last_err}）")
    };
    Ok(CfDownloadOutcome::Restricted(reason))
}

async fn stream_cf_response_to_file(
    mut resp: reqwest::Response,
    item: &PreparedCfDownload,
    tmp_path: &Path,
    control: Option<&DownloadControl>,
    tx: &Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<u64> {
    let mut file = tokio::fs::File::create(tmp_path).await?;
    let mut hasher = Sha1::new();
    let mut written: u64 = 0;

    loop {
        if let Some(ctrl) = control {
            ctrl.checkpoint().await?;
        }
        let chunk_opt = tokio::time::timeout(Duration::from_secs(15), resp.chunk())
            .await
            .map_err(|_| CoreError::Download("下载流读取超时".into()))??;
        let Some(chunk) = chunk_opt else {
            break;
        };
        file.write_all(&chunk).await?;
        hasher.update(&chunk);
        let len = chunk.len() as u64;
        written += len;
        emit_dl(
            tx,
            DownloadEvent::FileProgress {
                name: format!("{}/{}", item.subdir, item.file_name),
                downloaded_delta: len,
            },
        );
    }
    file.flush().await?;
    drop(file);

    if let Some(expected_size) = item.size
        && written != expected_size
    {
        return Err(CoreError::Download(format!(
            "文件大小不匹配（期望 {expected_size}，实际 {written}）"
        )));
    }
    if let Some(expected_sha1) = &item.sha1 {
        let actual = hex_lower(&hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected_sha1) {
            return Err(CoreError::Download("SHA1 校验失败".into()));
        }
    }

    if item.dest.exists() {
        let _ = tokio::fs::remove_file(&item.dest).await;
    }
    tokio::fs::rename(tmp_path, &item.dest).await?;
    Ok(written)
}

fn sanitize_single_file_name(raw: &str, file_id: u64) -> String {
    let base = raw
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0' => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        format!("curseforge-{file_id}.jar")
    } else {
        trimmed.to_string()
    }
}

// ============================================================================
// 安全解压覆盖与启动配置落盘
// ============================================================================

async fn extract_overrides(
    pack_path: &Path,
    layout: &ZipLayout,
    strategy: &OverrideStrategy,
    instance_dir: &Path,
    control: Option<DownloadControl>,
    stage_tx: Option<mpsc::UnboundedSender<ModpackStageEvent>>,
) -> Result<usize> {
    // 预先收集待解压条目列表（索引、相对目标路径、是否禁止覆盖）
    let mut plan: Vec<(usize, String, bool)> = Vec::new();
    match strategy {
        OverrideStrategy::Prefixes {
            prefixes,
            no_overwrite_paths,
        } => {
            for prefix in prefixes {
                for entry in &layout.entries {
                    if entry.is_dir {
                        continue;
                    }
                    let Some(rel) = archive::strip_prefix_ci(&entry.logical_path, prefix) else {
                        continue;
                    };
                    if rel.is_empty() {
                        continue;
                    }
                    let no_overwrite = no_overwrite_paths.contains(&rel.to_ascii_lowercase());
                    plan.push((entry.index, rel.to_string(), no_overwrite));
                }
            }
        }
        OverrideStrategy::GenericGameRoot {
            game_root_prefix,
            isolated_version_prefix,
        } => {
            // 先写根级用户文件，再写隔离版本子目录内文件（后者若同名则覆盖，确保版本专属配置优先）
            let mut root_items = Vec::new();
            let mut iso_items = Vec::new();
            for entry in &layout.entries {
                if entry.is_dir {
                    continue;
                }
                if let Some(iso_prefix) = isolated_version_prefix
                    && archive::strip_prefix_ci(&entry.logical_path, iso_prefix).is_some()
                {
                    if let Some(rel) = map_generic_entry_to_rel_path(
                        &entry.logical_path,
                        game_root_prefix,
                        Some(iso_prefix),
                    ) {
                        iso_items.push((entry.index, rel.to_string(), false));
                    }
                } else if let Some(rel) =
                    map_generic_entry_to_rel_path(&entry.logical_path, game_root_prefix, None)
                {
                    root_items.push((entry.index, rel.to_string(), false));
                }
            }
            plan.extend(root_items);
            plan.extend(iso_items);
        }
    }

    let total = plan.len();
    if total == 0 {
        return Ok(0);
    }

    emit_stage(
        &stage_tx,
        ModpackStageEvent::ExtractingOverrides { done: 0, total },
    );

    let pack_owned = pack_path.to_path_buf();
    let dest_root = instance_dir.to_path_buf();
    let extracted = tokio::task::spawn_blocking(move || -> Result<usize> {
        let file = std::fs::File::open(&pack_owned)?;
        let mut archive = zip::ZipArchive::new(file)?;
        let mut count = 0usize;

        for (idx_in_plan, (zip_idx, rel_path, no_overwrite)) in plan.into_iter().enumerate() {
            if idx_in_plan.is_multiple_of(16)
                && let Some(ctrl) = &control
                && ctrl.is_cancelled()
            {
                return Err(CoreError::Cancelled);
            }

            let Some(out_path) = safe_join(&dest_root, &rel_path) else {
                continue;
            };
            if no_overwrite && out_path.exists() {
                continue;
            }
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut entry = archive.by_index(zip_idx)?;
            let mut out_file = std::fs::File::create(&out_path)?;
            std::io::copy(&mut entry, &mut out_file)?;
            count += 1;

            if count.is_multiple_of(10) || count == total {
                emit_stage(
                    &stage_tx,
                    ModpackStageEvent::ExtractingOverrides { done: count, total },
                );
            }
        }
        Ok(count)
    })
    .await
    .map_err(|e| CoreError::Loader(format!("解压整合包覆盖文件异常: {e}")))??;

    Ok(extracted)
}

fn has_launch_hints(hints: &LaunchHints) -> bool {
    hints.max_memory_mb.is_some() || hints.min_memory_mb.is_some() || !hints.jvm_args.is_empty()
}

fn apply_launch_hints_to_instance(instance_dir: &Path, hints: &LaunchHints) -> Result<()> {
    let mut cfg = VersionSettings::load_or_default(instance_dir);
    if let Some(mem) = hints.max_memory_mb.or(hints.min_memory_mb) {
        cfg.max_memory_mb = Some(mem.max(1024));
    }
    if !hints.jvm_args.is_empty() {
        let mut merged = cfg.parsed_jvm_args();
        for arg in &hints.jvm_args {
            if !merged.iter().any(|existing| existing == arg) {
                merged.push(arg.clone());
            }
        }
        cfg.extra_jvm_args = merged
            .into_iter()
            .map(|a| {
                if a.contains(' ') {
                    format!("\"{a}\"")
                } else {
                    a
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
    }
    cfg.save(instance_dir)
}

fn emit_stage(tx: &Option<mpsc::UnboundedSender<ModpackStageEvent>>, ev: ModpackStageEvent) {
    if let Some(sender) = tx {
        let _ = sender.send(ev);
    }
}

fn emit_dl(tx: &Option<mpsc::UnboundedSender<DownloadEvent>>, ev: DownloadEvent) {
    if let Some(sender) = tx {
        let _ = sender.send(ev);
    }
}
