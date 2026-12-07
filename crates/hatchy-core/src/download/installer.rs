//! 完整原版 / 继承版本补全安装流程（支持自定义实例名与暂停/继续/取消控制）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tokio::sync::mpsc;
use tracing::{debug, info};

use crate::download::control::DownloadControl;
use crate::download::event::DownloadEvent;
use crate::download::scheduler::{DownloadScheduler, DownloadSummary, DownloadTask};
use crate::download::source::DownloadSource;
use crate::error::{CoreError, Result};
use crate::meta::{
    Library, RuleContext, VersionMeta, fetch_and_save_asset_index, fetch_and_save_version_meta,
    fetch_version_manifest, load_resolved_version_meta,
};

const OFFICIAL_ASSET_BASE_URL: &str = "https://resources.download.minecraft.net";

/// 单个版本完整安装后的结果摘要。
#[derive(Debug, Clone)]
pub struct InstallReport {
    pub version_meta: VersionMeta,
    pub download_summary: DownloadSummary,
    pub extracted_natives: usize,
}

/// 补全并安装指定版本的全部客户端、依赖库、资源文件与 Natives（无暂停取消控制快捷入口）。
pub async fn install_version(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    version_id: &str,
    concurrency: usize,
    event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<InstallReport> {
    install_version_controlled(
        client,
        source,
        mc_dir,
        version_id,
        None,
        concurrency,
        None,
        event_tx,
    )
    .await
}

/// 带自定义实例目录名与暂停/继续/取消控制器的完整安装流程。
///
/// - 若 `custom_instance_name` 为 `Some("Minecraft · 26.3")`，会将下载的版本 JSON 写入
///   `<mc_dir>/versions/Minecraft · 26.3/Minecraft · 26.3.json`（保留原版 `jar` 与 `id` 一致），
///   同时保证在 `versions/` 扫描中呈现用户定制的实例名！
#[allow(clippy::too_many_arguments)]
pub async fn install_version_controlled(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    version_id: &str,
    custom_instance_name: Option<&str>,
    concurrency: usize,
    control: Option<DownloadControl>,
    event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<InstallReport> {
    if let Some(ctrl) = &control {
        ctrl.checkpoint().await?;
    }

    let target_dir_name = custom_instance_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(version_id);

    let version_dir = mc_dir.join("versions").join(target_dir_name);
    let version_dir_existed = version_dir.exists();
    let version_json_path = version_dir.join(format!("{target_dir_name}.json"));
    let mut created_parent_dirs: Vec<PathBuf> = Vec::new();

    let run_res: Result<InstallReport> = async {
        if !version_json_path.exists() {
            let manifest = fetch_version_manifest(client, source).await?;
            if let Some(ctrl) = &control {
                ctrl.checkpoint().await?;
            }
            let summary = manifest
                .find(version_id)
                .ok_or_else(|| CoreError::Meta(format!("在版本清单中未找到版本 `{version_id}`")))?;

            if target_dir_name == version_id {
                fetch_and_save_version_meta(client, source, mc_dir, summary).await?;
            } else {
                // 自定义名称的原版实例：拉取原版 JSON 后把 `id` 写为目标目录名、保留基础版本号供扫描识别
                let url = source.rewrite_url(&summary.url);
                let resp = client.get(&url).send().await?.error_for_status()?;
                let mut val: serde_json::Value = resp.json().await?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert(
                        "id".to_string(),
                        serde_json::Value::String(target_dir_name.to_string()),
                    );
                    obj.insert(
                        "hatchyBaseVersion".to_string(),
                        serde_json::Value::String(version_id.to_string()),
                    );
                }
                tokio::fs::create_dir_all(&version_dir).await?;
                tokio::fs::write(&version_json_path, serde_json::to_string_pretty(&val)?).await?;
            }
        }

        created_parent_dirs =
            ensure_parent_json_recursive(client, source, mc_dir, target_dir_name, control.as_ref())
                .await?;

        let meta = load_resolved_version_meta(mc_dir, target_dir_name)?;
        let rule_ctx = RuleContext::current_host();

        let mut tasks: Vec<DownloadTask> = Vec::new();
        let mut seen_dests: HashSet<PathBuf> = HashSet::new();
        let mut native_jars_to_extract: Vec<(PathBuf, Vec<String>)> = Vec::new();

        // 3. 添加 Client JAR 任务
        let jar_id = meta.client_jar_id();
        if let Some(client_artifact) = meta.downloads.as_ref().and_then(|d| d.client.as_ref()) {
            let client_dest = mc_dir
                .join("versions")
                .join(jar_id)
                .join(format!("{jar_id}.jar"));
            if seen_dests.insert(client_dest.clone()) {
                tasks.push(DownloadTask {
                    name: format!("client/{jar_id}.jar"),
                    url: source.rewrite_url(&client_artifact.url),
                    fallback_url: Some(client_artifact.url.clone()),
                    dest: client_dest,
                    sha1: client_artifact.sha1.clone(),
                    size: client_artifact.size,
                });
            }
        }

        // 4. 添加过滤后的 Libraries 与老版本 Natives JAR 任务
        let libraries_dir = mc_dir.join("libraries");
        for lib in &meta.libraries {
            if !lib.is_allowed(&rule_ctx) {
                continue;
            }

            if let Some((rel_path, Some(artifact))) = lib.resolve_main_artifact() {
                let dest = libraries_dir.join(&rel_path);
                if seen_dests.insert(dest.clone()) {
                    tasks.push(DownloadTask {
                        name: format!("lib/{}", lib.name),
                        url: source.rewrite_url(&artifact.url),
                        fallback_url: Some(artifact.url),
                        dest,
                        sha1: artifact.sha1,
                        size: artifact.size,
                    });
                }
            }

            if let Some((native_rel, native_artifact)) = lib.resolve_native_artifact(&rule_ctx) {
                let dest = libraries_dir.join(&native_rel);
                let excludes = lib
                    .extract
                    .as_ref()
                    .map(|e| e.exclude.clone())
                    .unwrap_or_else(|| vec!["META-INF/".to_string()]);
                native_jars_to_extract.push((dest.clone(), excludes));

                if seen_dests.insert(dest.clone()) {
                    tasks.push(DownloadTask {
                        name: format!("native/{}", lib.name),
                        url: source.rewrite_url(&native_artifact.url),
                        fallback_url: Some(native_artifact.url),
                        dest,
                        sha1: native_artifact.sha1,
                        size: native_artifact.size,
                    });
                }
            }
        }

        // 5. 拉取 Asset Index 并汇总所有 Asset Objects
        if let Some(asset_index_ref) = &meta.asset_index {
            if let Some(ctrl) = &control {
                ctrl.checkpoint().await?;
            }
            let asset_index =
                fetch_and_save_asset_index(client, source, mc_dir, asset_index_ref).await?;
            let objects_dir = mc_dir.join("assets").join("objects");

            for (logical_name, obj) in &asset_index.objects {
                if obj.hash.len() < 2 {
                    continue;
                }
                let prefix = &obj.hash[..2];
                let dest = objects_dir.join(prefix).join(&obj.hash);
                if seen_dests.insert(dest.clone()) {
                    let official_url = format!("{OFFICIAL_ASSET_BASE_URL}/{prefix}/{}", obj.hash);
                    tasks.push(DownloadTask {
                        name: format!("asset/{logical_name}"),
                        url: source.rewrite_url(&official_url),
                        fallback_url: Some(official_url),
                        dest,
                        sha1: Some(obj.hash.clone()),
                        size: Some(obj.size),
                    });
                }
            }
        }

        info!(
            version = target_dir_name,
            source = source.name(),
            task_count = tasks.len(),
            concurrency,
            "开始校验并并发补全游戏资源"
        );

        let scheduler =
            DownloadScheduler::new(client.clone(), concurrency).with_control(control.clone());
        let download_summary = scheduler.run(tasks, event_tx).await?;

        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }

        let natives_dir = version_dir.join("natives");
        let extracted_natives = extract_native_jars(&natives_dir, native_jars_to_extract).await?;

        Ok(InstallReport {
            version_meta: meta,
            download_summary,
            extracted_natives,
        })
    }
    .await;

    if matches!(run_res, Err(CoreError::Cancelled)) {
        // 取消新建安装时，彻底清理本次新建的版本文件夹与顺带创建的半成品父版本目录
        if !version_dir_existed && version_dir.exists() {
            info!(dir = %version_dir.display(), "下载已取消，清理新建的版本文件夹");
            let _ = tokio::fs::remove_dir_all(&version_dir).await;
        }
        for parent_dir in created_parent_dirs {
            if parent_dir.exists() {
                info!(dir = %parent_dir.display(), "下载已取消，清理本次新建的父版本临时目录");
                let _ = tokio::fs::remove_dir_all(&parent_dir).await;
            }
        }
    }

    run_res
}

async fn ensure_parent_json_recursive(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    version_id: &str,
    control: Option<&DownloadControl>,
) -> Result<Vec<PathBuf>> {
    let mut current_id = version_id.to_string();
    let mut visited = HashSet::new();
    let mut created_dirs = Vec::new();

    while visited.insert(current_id.clone()) {
        if let Some(ctrl) = control {
            ctrl.checkpoint().await?;
        }
        let path = mc_dir
            .join("versions")
            .join(&current_id)
            .join(format!("{current_id}.json"));
        let raw = tokio::fs::read_to_string(&path).await?;
        let meta: VersionMeta = serde_json::from_str(&raw)?;

        let Some(parent_id) = meta.inherits_from else {
            break;
        };

        let parent_dir = mc_dir.join("versions").join(&parent_id);
        let parent_existed = parent_dir.exists();
        let parent_path = parent_dir.join(format!("{parent_id}.json"));

        if !parent_path.exists() {
            let manifest = fetch_version_manifest(client, source).await?;
            let summary = manifest
                .find(&parent_id)
                .ok_or_else(|| CoreError::Meta(format!("未在清单中找到父版本 `{parent_id}`")))?;
            fetch_and_save_version_meta(client, source, mc_dir, summary).await?;
            if !parent_existed {
                created_dirs.push(parent_dir);
            }
        }

        current_id = parent_id;
    }

    Ok(created_dirs)
}

/// 根据已合并的 `VersionMeta` 解压当前系统需要的老式 Natives JAR。
pub async fn extract_natives_for_meta(
    mc_dir: &Path,
    version_id: &str,
    meta: &VersionMeta,
    rule_ctx: &RuleContext,
) -> Result<usize> {
    let libraries_dir = mc_dir.join("libraries");
    let natives_dir = mc_dir.join("versions").join(version_id).join("natives");

    let mut native_jars = Vec::new();
    for lib in &meta.libraries {
        if !lib.is_allowed(rule_ctx) {
            continue;
        }
        if let Some((native_rel, _)) = lib.resolve_native_artifact(rule_ctx) {
            let excludes = extract_excludes_for(lib);
            native_jars.push((libraries_dir.join(native_rel), excludes));
        }
    }

    extract_native_jars(&natives_dir, native_jars).await
}

fn extract_excludes_for(lib: &Library) -> Vec<String> {
    lib.extract
        .as_ref()
        .map(|e| e.exclude.clone())
        .unwrap_or_else(|| vec!["META-INF/".to_string()])
}

async fn extract_native_jars(
    natives_dir: &Path,
    jars: Vec<(PathBuf, Vec<String>)>,
) -> Result<usize> {
    tokio::fs::create_dir_all(natives_dir).await?;
    if jars.is_empty() {
        return Ok(0);
    }

    let dest_root = natives_dir.to_path_buf();
    let count = tokio::task::spawn_blocking(move || -> Result<usize> {
        let mut extracted_jar_count = 0usize;

        for (jar_path, excludes) in jars {
            if !jar_path.exists() {
                continue;
            }
            debug!(jar = %jar_path.display(), "正在解压 Native 库");

            let file = std::fs::File::open(&jar_path)?;
            let mut archive = zip::ZipArchive::new(file)?;

            for i in 0..archive.len() {
                let mut entry = archive.by_index(i)?;
                let entry_name = entry.name().to_string();

                if entry.is_dir()
                    || excludes
                        .iter()
                        .any(|ex| entry_name.starts_with(ex.as_str()))
                {
                    continue;
                }

                let Some(safe_rel) = entry.enclosed_name() else {
                    continue;
                };

                let out_path = dest_root.join(safe_rel);
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }

                let mut out_file = std::fs::File::create(&out_path)?;
                std::io::copy(&mut entry, &mut out_file)?;
            }

            extracted_jar_count += 1;
        }

        Ok(extracted_jar_count)
    })
    .await
    .map_err(|e| CoreError::Download(format!("解压 Native 任务异常: {e}")))??;

    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::source::OfficialSource;

    #[tokio::test]
    async fn cancel_cleans_only_newly_created_version_dir() {
        let base = std::env::temp_dir().join(format!("hatchy-cancel-inst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let client = crate::download::build_http_client().unwrap();
        let ctrl = DownloadControl::new();
        ctrl.cancel();

        // 1. 原本不存在的新版本：取消后目录不得残留
        let new_dir = base.join("versions").join("Fresh-1.21.4");
        let res = install_version_controlled(
            &client,
            &OfficialSource,
            &base,
            "1.21.4",
            Some("Fresh-1.21.4"),
            4,
            Some(ctrl.clone()),
            None,
        )
        .await;
        assert!(matches!(res, Err(CoreError::Cancelled)));
        assert!(!new_dir.exists(), "新建版本取消后不应残留版本文件夹");

        // 2. 原本已存在的老版本：取消校验绝不能删除用户原有文件夹
        let existing_dir = base.join("versions").join("Existing-1.21.4");
        std::fs::create_dir_all(&existing_dir).unwrap();
        std::fs::write(existing_dir.join("Existing-1.21.4.json"), "{}").unwrap();
        let res2 = install_version_controlled(
            &client,
            &OfficialSource,
            &base,
            "1.21.4",
            Some("Existing-1.21.4"),
            4,
            Some(ctrl),
            None,
        )
        .await;
        assert!(matches!(res2, Err(CoreError::Cancelled)));
        assert!(
            existing_dir.join("Existing-1.21.4.json").is_file(),
            "已有版本取消补全校验时不得误删原文件夹"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
