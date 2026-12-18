//! Fabric Meta API 对接与一键安装实现。

use std::path::Path;

use serde::Deserialize;
use tracing::{debug, info};

use crate::download::source::DownloadSource;
use crate::download::{BytesDownloadRequest, DownloadEngine, SourceStrategy, write_file_atomic};
use crate::error::{CoreError, Result};
use crate::loader::LoaderVersionOption;

const FABRIC_META_ORIGIN: &str = "https://meta.fabricmc.net";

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

/// 查询指定 Minecraft 版本可用的 Fabric Loader 版本列表。
pub async fn list_fabric_versions(
    client: &reqwest::Client,
    mc_version: &str,
) -> Result<Vec<LoaderVersionOption>> {
    let url = format!("{FABRIC_META_ORIGIN}/v2/versions/loader/{mc_version}");
    debug!(mc_version, url = %url, "正在查询 Fabric Loader 可用版本");

    let resp = client.get(&url).send().await?.error_for_status()?;
    let entries: Vec<FabricLoaderEntry> = resp.json().await?;

    Ok(entries
        .into_iter()
        .map(|e| LoaderVersionOption {
            version: e.loader.version,
            stable: e.loader.stable,
        })
        .collect())
}

/// 从 Fabric Meta 拉取 Profile JSON，并以自定义实例名写入 `<mc_dir>/versions/<instance_name>/<instance_name>.json`。
pub async fn write_fabric_version_json(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    mc_version: &str,
    loader_version: &str,
    instance_name: &str,
) -> Result<()> {
    let official_url = format!(
        "{FABRIC_META_ORIGIN}/v2/versions/loader/{mc_version}/{loader_version}/profile/json"
    );

    let engine = DownloadEngine::with_client(client.clone());
    let req = BytesDownloadRequest::new(
        format!("fabric/{mc_version}-{loader_version}.json"),
        SourceStrategy::from_download_source(source, &official_url),
        8 * 1024 * 1024,
    );
    let raw_bytes = engine.download_bytes(&req, None).await?;
    let mut json_val: serde_json::Value = serde_json::from_slice(&raw_bytes)?;
    let obj = json_val
        .as_object_mut()
        .ok_or_else(|| CoreError::Loader("Fabric Profile JSON 根结构无效".to_string()))?;

    obj.insert(
        "id".to_string(),
        serde_json::Value::String(instance_name.to_string()),
    );
    obj.insert(
        "inheritsFrom".to_string(),
        serde_json::Value::String(mc_version.to_string()),
    );
    obj.insert(
        "hatchyBaseVersion".to_string(),
        serde_json::Value::String(mc_version.to_string()),
    );
    obj.insert(
        "hatchyLoaderKind".to_string(),
        serde_json::Value::String("fabric".to_string()),
    );
    obj.insert(
        "hatchyLoaderVersion".to_string(),
        serde_json::Value::String(loader_version.to_string()),
    );

    let version_dir = mc_dir.join("versions").join(instance_name);
    let dest = version_dir.join(format!("{instance_name}.json"));
    let pretty = serde_json::to_string_pretty(&json_val)?;
    write_file_atomic(&dest, pretty.as_bytes()).await?;

    info!(
        instance = instance_name,
        mc_version, loader_version, "已写入 Fabric 版本清单 JSON"
    );
    Ok(())
}
