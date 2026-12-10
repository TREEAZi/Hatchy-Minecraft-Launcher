//! 版本元数据与继承合并模块。
//!
//! 负责拉取与解析 `version_manifest_v2.json`、版本详情 JSON、`rules` 判定与 `inheritsFrom` 合并。

pub mod manifest;
pub mod merge;
pub mod rules;
pub mod version;

use std::path::Path;

use tracing::debug;

use crate::download::source::DownloadSource;
use crate::error::{CoreError, Result};

pub use manifest::{
    ALL_MC_VERSIONS_LABEL, LatestVersions, UNKNOWN_MC_VERSION_GROUP, VersionManifest,
    VersionSummary, VersionType, build_mc_version_dropdown_items, compare_mc_version_desc,
    default_expanded_mc_groups,
};
pub use merge::{load_resolved_version_meta, merge_version_meta};
pub use rules::{OsRule, Rule, RuleAction, RuleContext};
pub use version::{
    ArgumentEntry, Arguments, AssetIndex, AssetIndexRef, AssetObject, DownloadArtifact,
    JavaVersionInfo, Library, LibraryDownloads, LibraryExtract, StringOrVec, VersionDownloads,
    VersionMeta, maven_coordinate_to_path,
};

/// Mojang 官方版本清单 v2 地址。
pub const OFFICIAL_VERSION_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

/// 拉取版本总清单（支持通过 `DownloadSource` 自动切换官方源 / BMCLAPI）。
pub async fn fetch_version_manifest(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
) -> Result<VersionManifest> {
    let url = source.rewrite_url(OFFICIAL_VERSION_MANIFEST_URL);
    debug!(source = source.name(), url = %url, "正在拉取 Minecraft 版本清单");

    let resp = client.get(&url).send().await?.error_for_status()?;
    let manifest: VersionManifest = resp.json().await?;
    Ok(manifest)
}

/// 下载并保存单个版本详情 JSON 至 `<mc_dir>/versions/<id>/<id>.json`。
pub async fn fetch_and_save_version_meta(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    summary: &VersionSummary,
) -> Result<VersionMeta> {
    let version_dir = mc_dir.join("versions").join(&summary.id);
    tokio::fs::create_dir_all(&version_dir).await?;
    let json_path = version_dir.join(format!("{}.json", summary.id));

    let url = source.rewrite_url(&summary.url);
    debug!(version = %summary.id, url = %url, "正在拉取版本详情 JSON");

    let resp = client.get(&url).send().await?.error_for_status()?;
    let text = resp.text().await?;
    let meta: VersionMeta = serde_json::from_str(&text)?;

    tokio::fs::write(&json_path, text).await?;
    Ok(meta)
}

/// 下载并保存资源索引 JSON 至 `<mc_dir>/assets/indexes/<id>.json`。
pub async fn fetch_and_save_asset_index(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    index_ref: &AssetIndexRef,
) -> Result<AssetIndex> {
    let indexes_dir = mc_dir.join("assets").join("indexes");
    tokio::fs::create_dir_all(&indexes_dir).await?;
    let index_path = indexes_dir.join(format!("{}.json", index_ref.id));

    // 若本地索引已存在且大小一致（或未声明大小且可解析），直接复用缓存
    if index_path.exists()
        && let Ok(raw) = tokio::fs::read_to_string(&index_path).await
        && let Ok(parsed) = serde_json::from_str::<AssetIndex>(&raw)
    {
        return Ok(parsed);
    }

    let url = source.rewrite_url(&index_ref.url);
    debug!(asset_index = %index_ref.id, url = %url, "正在拉取资源索引 JSON");

    let resp = client.get(&url).send().await?.error_for_status()?;
    let text = resp.text().await?;
    let index: AssetIndex = serde_json::from_str(&text)
        .map_err(|e| CoreError::Meta(format!("解析资源索引 {} 失败: {e}", index_ref.id)))?;

    tokio::fs::write(&index_path, text).await?;
    Ok(index)
}
