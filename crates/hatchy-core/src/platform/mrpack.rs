//! `.mrpack`（Modrinth 整合包）解析、并发下载与一键导入为独立实例。

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;
use tokio::sync::mpsc;

use crate::download::control::DownloadControl;
use crate::download::event::DownloadEvent;
use crate::download::source::DownloadSource;
use crate::error::{CoreError, Result};
use crate::loader::LoaderKind;
use crate::platform::modpack::{ModpackImportOptions, import_modpack};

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

/// 读取 `.mrpack` 压缩包中的 `modrinth.index.json`（兼容单层外框目录包裹与 UTF-8 BOM）。
pub fn inspect_mrpack(mrpack_path: &Path) -> Result<MrpackIndex> {
    let file = std::fs::File::open(mrpack_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let layout = crate::platform::modpack::ZipLayout::scan(&mut archive)?;
    let buf = layout
        .read_text_file(&mut archive, "modrinth.index.json")?
        .ok_or_else(|| CoreError::Loader("无效的 .mrpack 文件：缺少 modrinth.index.json".into()))?;
    let index: MrpackIndex = serde_json::from_str(&buf)?;
    Ok(index)
}

/// 完整导入 `.mrpack` 整合包至 `<mc_dir>/versions/<实例名>/` 独立隔离实例（委托至统一整合包导入引擎）。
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
    let report = import_modpack(
        client,
        source,
        mrpack_path,
        mc_dir,
        ModpackImportOptions {
            custom_instance_name: custom_instance_name.map(str::to_string),
            concurrency,
            ..Default::default()
        },
        control,
        event_tx,
        None,
    )
    .await?;
    Ok(report.instance_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::modpack::safe_join;
    use std::path::Path;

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
