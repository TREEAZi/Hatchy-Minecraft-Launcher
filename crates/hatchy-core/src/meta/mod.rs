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
use crate::download::{
    BytesDownloadRequest, Checksum, DownloadEngine, SourceStrategy, verify_file_integrity,
    write_file_atomic,
};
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

/// 拉取版本总清单（经统一核心引擎自动支持 BMCLAPI → 官方源回退与重试）。
pub async fn fetch_version_manifest(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
) -> Result<VersionManifest> {
    let primary = source.rewrite_url(OFFICIAL_VERSION_MANIFEST_URL);
    debug!(source = source.name(), url = %primary, "正在拉取 Minecraft 版本清单");

    let engine = DownloadEngine::with_client(client.clone());
    let req = BytesDownloadRequest::new(
        "meta/version_manifest_v2.json",
        SourceStrategy::from_download_source(source, OFFICIAL_VERSION_MANIFEST_URL),
        16 * 1024 * 1024,
    );
    let bytes = engine.download_bytes(&req, None).await?;
    let manifest: VersionManifest = serde_json::from_slice(&bytes)?;
    Ok(manifest)
}

/// 下载并保存单个版本详情 JSON 至 `<mc_dir>/versions/<id>/<id>.json`（自动支持镜像回退、SHA1 校验与原子写盘）。
pub async fn fetch_and_save_version_meta(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    summary: &VersionSummary,
) -> Result<VersionMeta> {
    let version_dir = mc_dir.join("versions").join(&summary.id);
    let json_path = version_dir.join(format!("{}.json", summary.id));

    let primary = source.rewrite_url(&summary.url);
    debug!(version = %summary.id, url = %primary, "正在拉取版本详情 JSON");

    let engine = DownloadEngine::with_client(client.clone());
    let mut req = BytesDownloadRequest::new(
        format!("meta/{}.json", summary.id),
        SourceStrategy::from_download_source(source, &summary.url),
        16 * 1024 * 1024,
    );
    if let Some(sha1) = summary.sha1.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.with_checksums(vec![Checksum::Sha1(sha1.to_string())]);
    }
    let bytes = engine.download_bytes(&req, None).await?;
    let meta: VersionMeta = serde_json::from_slice(&bytes)?;

    write_file_atomic(&json_path, &bytes).await?;
    Ok(meta)
}

/// 下载并保存资源索引 JSON 至 `<mc_dir>/assets/indexes/<id>.json`（支持缓存完整性校验、镜像回退、SHA1 校验与原子写盘）。
pub async fn fetch_and_save_asset_index(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    index_ref: &AssetIndexRef,
) -> Result<AssetIndex> {
    let indexes_dir = mc_dir.join("assets").join("indexes");
    let index_path = indexes_dir.join(format!("{}.json", index_ref.id));

    let checksums: Vec<Checksum> = index_ref
        .sha1
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| vec![Checksum::Sha1(s.to_string())])
        .unwrap_or_default();

    // 若本地索引已存在且体积/SHA1 校验完整且可解析，直接复用缓存
    if verify_file_integrity(&index_path, index_ref.size, &checksums).await?
        && let Ok(raw) = tokio::fs::read_to_string(&index_path).await
        && let Ok(parsed) = serde_json::from_str::<AssetIndex>(&raw)
    {
        return Ok(parsed);
    }

    let primary = source.rewrite_url(&index_ref.url);
    debug!(asset_index = %index_ref.id, url = %primary, "正在拉取资源索引 JSON");

    let engine = DownloadEngine::with_client(client.clone());
    let req = BytesDownloadRequest::new(
        format!("assets/indexes/{}.json", index_ref.id),
        SourceStrategy::from_download_source(source, &index_ref.url),
        32 * 1024 * 1024,
    )
    .with_checksums(checksums);
    let bytes = engine.download_bytes(&req, None).await?;
    let index: AssetIndex = serde_json::from_slice(&bytes)
        .map_err(|e| CoreError::Meta(format!("解析资源索引 {} 失败: {e}", index_ref.id)))?;

    write_file_atomic(&index_path, &bytes).await?;
    Ok(index)
}
