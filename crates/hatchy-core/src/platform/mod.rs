//! 第三方资源平台 API 与整合包生态模块（Modrinth 与 CurseForge 双源支持）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha1::{Digest, Sha1};

use crate::error::{CoreError, Result};

pub mod curseforge;
pub mod mcmod;
pub mod modpack;
pub mod modrinth;
pub mod mrpack;

pub use curseforge::{
    BUILTIN_CURSEFORGE_API_KEY, CurseForgeDependency, CurseForgeFile, CurseForgeModDetail,
    CurseForgeModHit, CurseForgeModSummary, build_edge_cdn_url, builtin_curseforge_api_key,
    curseforge_class_id_to_subdir, curseforge_file_web_url, curseforge_type_to_loader_slug,
    download_curseforge_file, download_curseforge_file_with_dependencies,
    fetch_curseforge_files_by_ids, fetch_curseforge_mod_details_by_ids,
    fetch_curseforge_mods_by_ids, fetch_curseforge_single_file, list_curseforge_mod_files,
    list_curseforge_mod_files_page, loader_to_curseforge_type, normalize_curseforge_loader_tag,
    pick_best_matching_curseforge_file, search_curseforge_mods, search_curseforge_mods_page,
};
pub use mcmod::{
    MCMOD_CACHE_MAX_AGE_SECS, McmodDatabase, McmodEntry, extract_zh_prefix,
    format_mod_filename_with_zh, is_mcmod_cache_stale, load_cached_mcmod_database,
    mcmod_cache_paths, refresh_mcmod_database,
};
pub use modpack::{
    LaunchHints, ModpackFormat, ModpackImportOptions, ModpackImportReport, ModpackPreview,
    ModpackStageEvent, RestrictedModInfo, import_modpack, inspect_modpack,
};
pub use modrinth::{
    LocalModUpdateInfo, ModrinthDependency, ModrinthFile, ModrinthProjectMeta, ModrinthProjectType,
    ModrinthSearchHit, ModrinthVersion, apply_local_mod_update, check_local_mods_updates,
    compute_updated_mod_dest, compute_updated_mod_dest_with_zh, fetch_project_meta_map,
    fetch_project_slug_title_map, install_mod_version_with_dependencies,
    install_mod_with_dependencies, list_project_versions, list_project_versions_filtered,
    pick_best_matching_version, search_modrinth, search_modrinth_page,
};
pub use mrpack::{MrpackIndex, import_mrpack, inspect_mrpack};

/// 远程模组图标单文件体积上限（4 MiB，防止异常大图占用内存）。
const MAX_REMOTE_ICON_BYTES: usize = 4 * 1024 * 1024;
static ICON_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// 根据图标 URL 计算确定性的本地缓存路径（基于 SHA1 哈希，避免路径字符与重复下载问题）。
pub fn cached_icon_path(cache_dir: &Path, url: &str) -> PathBuf {
    let mut hasher = Sha1::new();
    hasher.update(url.trim().as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    cache_dir.join(format!("{hex}.img"))
}

/// 下载并缓存远程模组/资源图标至本地磁盘（命中有效缓存时直接返回，写入采用原子替换防止半成品）。
pub async fn fetch_cached_remote_icon(
    client: &reqwest::Client,
    url: &str,
    cache_dir: &Path,
) -> Result<PathBuf> {
    let clean_url = url.trim();
    if clean_url.is_empty() {
        return Err(CoreError::Loader("图标 URL 为空".into()));
    }
    let dest = cached_icon_path(cache_dir, clean_url);
    if let Ok(meta) = tokio::fs::metadata(&dest).await
        && meta.is_file()
        && meta.len() > 0
    {
        return Ok(dest);
    }

    tokio::fs::create_dir_all(cache_dir).await?;
    let resp = client
        .get(clean_url)
        .timeout(Duration::from_secs(12))
        .send()
        .await?
        .error_for_status()?;
    let bytes = resp.bytes().await?;
    if bytes.is_empty() || bytes.len() > MAX_REMOTE_ICON_BYTES {
        return Err(CoreError::Loader("图标文件为空或体积超出限制".into()));
    }

    let seq = ICON_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_extension(format!("tmp.{seq}"));
    tokio::fs::write(&tmp, &bytes).await?;
    if let Err(err) = tokio::fs::rename(&tmp, &dest).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        // 并发写入竞争时若目标已就绪则直接复用
        if tokio::fs::metadata(&dest)
            .await
            .is_ok_and(|m| m.is_file() && m.len() > 0)
        {
            return Ok(dest);
        }
        return Err(CoreError::Io(err));
    }

    Ok(dest)
}
