//! `.mrpack`（Modrinth 整合包）解析、并发下载与一键导入为独立实例。

use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use tokio::sync::mpsc;
use tracing::info;

use crate::download::control::DownloadControl;
use crate::download::event::DownloadEvent;
use crate::download::scheduler::{DownloadScheduler, DownloadTask};
use crate::download::source::DownloadSource;
use crate::error::{CoreError, Result};
use crate::instance::InstanceLayout;
use crate::loader::{LoaderKind, install_instance_with_loader, sanitize_instance_dir_name};

/// `.mrpack` 内的 `modrinth.index.json` 元数据模型。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MrpackIndex {
    pub name: String,
    #[serde(default)]
    pub version_id: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub files: Vec<MrpackFile>,
    #[serde(default)]
    pub dependencies: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MrpackFile {
    pub path: String,
    #[serde(default)]
    pub hashes: HashMap<String, String>,
    #[serde(default)]
    pub env: Option<MrpackEnv>,
    #[serde(default)]
    pub downloads: Vec<String>,
    #[serde(default)]
    pub file_size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MrpackEnv {
    #[serde(default)]
    pub client: String,
    #[serde(default)]
    pub server: String,
}

impl MrpackIndex {
    /// 提取整合包要求的 Minecraft 版本号与模组加载器信息。
    pub fn resolve_runtime(&self) -> Result<(String, LoaderKind, Option<String>)> {
        let mc_version = self
            .dependencies
            .get("minecraft")
            .cloned()
            .ok_or_else(|| CoreError::Loader("mrpack 缺少 minecraft 依赖版本号".into()))?;

        if let Some(v) = self.dependencies.get("fabric-loader") {
            Ok((mc_version, LoaderKind::Fabric, Some(v.clone())))
        } else if let Some(v) = self.dependencies.get("quilt-loader") {
            Ok((mc_version, LoaderKind::Quilt, Some(v.clone())))
        } else if let Some(v) = self.dependencies.get("neoforge") {
            Ok((mc_version, LoaderKind::NeoForge, Some(v.clone())))
        } else if let Some(v) = self.dependencies.get("forge") {
            Ok((mc_version, LoaderKind::Forge, Some(v.clone())))
        } else {
            Ok((mc_version, LoaderKind::Vanilla, None))
        }
    }
}

/// 读取 `.mrpack` 压缩包中的 `modrinth.index.json`。
pub fn inspect_mrpack(mrpack_path: &Path) -> Result<MrpackIndex> {
    let file = std::fs::File::open(mrpack_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut entry = archive
        .by_name("modrinth.index.json")
        .map_err(|_| CoreError::Loader("无效的 .mrpack 文件：缺少 modrinth.index.json".into()))?;
    let mut buf = String::new();
    entry.read_to_string(&mut buf)?;
    let index: MrpackIndex = serde_json::from_str(&buf)?;
    Ok(index)
}

/// 完整导入 `.mrpack` 整合包至 `<mc_dir>/versions/<实例名>/` 独立隔离实例。
#[allow(clippy::too_many_arguments)]
pub async fn import_mrpack(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mrpack_path: &Path,
    mc_dir: &Path,
    custom_instance_name: Option<&str>,
    concurrency: usize,
    control: Option<DownloadControl>,
    event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<String> {
    let path_owned = mrpack_path.to_path_buf();
    let index = tokio::task::spawn_blocking(move || inspect_mrpack(&path_owned))
        .await
        .map_err(|e| CoreError::Loader(format!("读取 mrpack 异常: {e}")))??;

    let (mc_version, loader_kind, loader_version) = index.resolve_runtime()?;
    let raw_name = custom_instance_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&index.name);
    let instance_name = sanitize_instance_dir_name(raw_name);
    let instance_dir = mc_dir.join("versions").join(&instance_name);
    let existed_before = instance_dir.exists();

    let run_res: Result<String> = async {
        // 1. 安装基础游戏核心与对应加载器
        install_instance_with_loader(
            client,
            source,
            mc_dir,
            &mc_version,
            loader_kind,
            loader_version.as_deref(),
            &instance_name,
            concurrency,
            control.clone(),
            event_tx.clone(),
        )
        .await?;

        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }

        InstanceLayout::new(&instance_dir).ensure_directories()?;

        // 2. 收集整合包声明的所有客户端 Mod/资源下载任务（防路径穿越）
        let mut tasks = Vec::new();
        for f in &index.files {
            if let Some(env) = &f.env
                && env.client.eq_ignore_ascii_case("unsupported")
            {
                continue;
            }
            let Some(url) = f.downloads.first() else {
                continue;
            };
            let Some(safe_dest) = safe_join(&instance_dir, &f.path) else {
                continue;
            };
            tasks.push(DownloadTask {
                name: format!("mrpack/{}", f.path),
                url: url.clone(),
                fallback_url: f.downloads.get(1).cloned(),
                dest: safe_dest,
                sha1: f.hashes.get("sha1").cloned(),
                size: (f.file_size > 0).then_some(f.file_size),
            });
        }

        if !tasks.is_empty() {
            DownloadScheduler::new(client.clone(), concurrency)
                .with_control(control.clone())
                .run(tasks, event_tx)
                .await?;
        }

        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }

        // 3. 解压 overrides/ 与 client-overrides/ 覆盖配置至实例隔离目录
        let mrpack_for_extract = mrpack_path.to_path_buf();
        let dest_root = instance_dir.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let file = std::fs::File::open(&mrpack_for_extract)?;
            let mut archive = zip::ZipArchive::new(file)?;
            for i in 0..archive.len() {
                let mut entry = archive.by_index(i)?;
                if entry.is_dir() {
                    continue;
                }
                let name = entry.name().to_string();
                let rel = name
                    .strip_prefix("overrides/")
                    .or_else(|| name.strip_prefix("client-overrides/"));
                let Some(rel_path) = rel else {
                    continue;
                };
                let Some(out_path) = safe_join(&dest_root, rel_path) else {
                    continue;
                };
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut out_file = std::fs::File::create(&out_path)?;
                std::io::copy(&mut entry, &mut out_file)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| CoreError::Loader(format!("解压 mrpack overrides 异常: {e}")))??;

        info!(
            instance = %instance_name,
            mc_version = %mc_version,
            loader = loader_kind.display_name(),
            "mrpack 整合包已成功导入为独立实例"
        );
        Ok(instance_name.clone())
    }
    .await;

    if matches!(run_res, Err(CoreError::Cancelled)) && !existed_before && instance_dir.exists() {
        info!(dir = %instance_dir.display(), "整合包导入已取消，清理新建的实例文件夹");
        let _ = tokio::fs::remove_dir_all(&instance_dir).await;
    }

    run_res
}

/// 安全拼接相对路径，拒绝 `..` 与绝对路径防止 Zip Slip 路径穿越。
fn safe_join(base: &Path, rel: &str) -> Option<PathBuf> {
    let mut out = base.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mrpack_index_resolves_fabric_and_rejects_path_traversal() {
        let idx: MrpackIndex = serde_json::from_str(
            r#"{
                "name": "Fabulously Optimized",
                "dependencies": {
                    "minecraft": "1.21.4",
                    "fabric-loader": "0.16.10"
                },
                "files": []
            }"#,
        )
        .unwrap();
        let (mc, kind, lv) = idx.resolve_runtime().unwrap();
        assert_eq!(mc, "1.21.4");
        assert_eq!(kind, LoaderKind::Fabric);
        assert_eq!(lv.as_deref(), Some("0.16.10"));

        assert!(safe_join(Path::new("/inst"), "../evil.txt").is_none());
        assert!(safe_join(Path::new("/inst"), "mods/sodium.jar").is_some());
    }
}
