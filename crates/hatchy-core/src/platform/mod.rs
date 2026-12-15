//! 第三方资源平台 API 与整合包生态模块（Modrinth 与 CurseForge 双源支持）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha1::{Digest, Sha1};

use crate::error::{CoreError, Result};

pub mod curseforge;
pub mod mcmod;
pub mod mod_search;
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
    pick_best_matching_curseforge_file, runtime_curseforge_fallback_api_key,
    search_curseforge_mods, search_curseforge_mods_page,
};
pub use mcmod::{
    MCMOD_CACHE_MAX_AGE_SECS, McmodDatabase, McmodEntry, extract_zh_prefix,
    format_mod_filename_with_zh, is_mcmod_cache_stale, load_cached_mcmod_database,
    mcmod_cache_paths, refresh_mcmod_database,
};
pub use mod_search::{
    CURSEFORGE_MODS_CLASS_ID, DEFAULT_HEDGE_DELAY, DEFAULT_SEARCH_CACHE_TTL,
    DEFAULT_SEARCH_PAGE_SIZE, HedgeWinner, MAX_SEARCH_PAGE_SIZE, MCIM_CURSEFORGE_API_BASE,
    MCIM_MIRROR_ROOT, MCIM_MODRINTH_API_BASE, MINECRAFT_GAME_ID, ModSearchCacheKey,
    ModSearchEndpoints, ModSearchPage, ModSearchPlatform, ModSearchRequest, ModSearchService,
    NormalizedModHit, OFFICIAL_CURSEFORGE_API_BASE, OFFICIAL_MODRINTH_API_BASE,
    SearchResultOrigin, build_curseforge_search_params, build_modrinth_facets,
    build_modrinth_search_params, execute_hedged_request, global_mod_search_service,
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

/// 返回默认远程模组图标磁盘缓存目录：`./hatchy/cache/icons/`。
pub fn default_icon_cache_dir() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("hatchy")
        .join("cache")
        .join("icons")
}

/// 根据图标 URL 计算确定性的本地缓存路径（基于 SHA1 哈希，避免路径字符与重复下载问题）。
pub fn cached_icon_path(cache_dir: &Path, url: &str) -> PathBuf {
    let mut hasher = Sha1::new();
    hasher.update(url.trim().as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    cache_dir.join(format!("{hex}.img"))
}

/// 将 Modrinth / CurseForge 官方 CDN 资源链接改写为 MCIM 国内加速镜像链接（不支持的域名返回 `None`）。
pub fn rewrite_asset_url_to_mcim(url: &str) -> Option<String> {
    let trimmed = url.trim();
    const CDN_PREFIXES: &[&str] = &[
        "https://cdn.modrinth.com",
        "https://edge.forgecdn.net",
        "https://mediafilez.forgecdn.net",
    ];
    for prefix in CDN_PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return Some(format!("{MCIM_MIRROR_ROOT}{rest}"));
        }
    }
    None
}

async fn download_icon_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(12))
        .send()
        .await?
        .error_for_status()?;
    let bytes = resp.bytes().await?;
    if bytes.is_empty() || bytes.len() > MAX_REMOTE_ICON_BYTES {
        return Err(CoreError::Loader("图标文件为空或体积超出限制".into()));
    }
    Ok(bytes.to_vec())
}

/// 下载并缓存远程模组/资源图标至本地磁盘（命中有效缓存时直接返回；对 Modrinth/CurseForge CDN 启用 MCIM 镜像 + 800ms 官方竞速；先写 `.tmp` 再原子 `rename`）。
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
    let bytes = if let Some(mcim_url) = rewrite_asset_url_to_mcim(clean_url) {
        let primary_fut = download_icon_bytes(client, &mcim_url);
        let fallback_factory = Some(|| download_icon_bytes(client, clean_url));
        let (data, _) =
            execute_hedged_request(primary_fut, fallback_factory, DEFAULT_HEDGE_DELAY).await?;
        data
    } else {
        download_icon_bytes(client, clean_url).await?
    };

    let seq = ICON_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let stem = dest
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("icon");
    let tmp = cache_dir.join(format!("{stem}.{seq}.tmp"));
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

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn default_icon_cache_dir_ends_with_hatchy_cache_icons() {
        let dir = default_icon_cache_dir();
        assert!(dir.ends_with(Path::new("hatchy").join("cache").join("icons")));
    }

    #[test]
    fn rewrite_asset_url_to_mcim_covers_modrinth_and_curseforge_cdns() {
        assert_eq!(
            rewrite_asset_url_to_mcim(
                "https://cdn.modrinth.com/data/AANobbMI/icon_96.webp"
            ),
            Some("https://mod.mcimirror.top/data/AANobbMI/icon_96.webp".to_string())
        );
        assert_eq!(
            rewrite_asset_url_to_mcim(
                "https://edge.forgecdn.net/files/5123/456/jei.jar"
            ),
            Some("https://mod.mcimirror.top/files/5123/456/jei.jar".to_string())
        );
        assert_eq!(
            rewrite_asset_url_to_mcim(
                "https://mediafilez.forgecdn.net/avatars/thumbnails/1/2/icon.png"
            ),
            Some(
                "https://mod.mcimirror.top/avatars/thumbnails/1/2/icon.png".to_string()
            )
        );
        assert_eq!(rewrite_asset_url_to_mcim("https://example.com/a.png"), None);
    }

    #[tokio::test]
    async fn fetch_cached_remote_icon_writes_atomically_and_reuses_disk_cache() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = b"\x89PNG\r\n\x1a\nfake-icon-bytes";
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = stream.write_all(body).await;
            let _ = stream.shutdown().await;
        });

        let tmp_dir = tempfile::tempdir().unwrap();
        let cache_dir = tmp_dir.path().join("hatchy").join("cache").join("icons");
        let url = format!("http://{addr}/icon.png");
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let saved = fetch_cached_remote_icon(&client, &url, &cache_dir)
            .await
            .expect("首次图标下载应成功落盘");
        assert!(saved.is_file());
        assert_eq!(saved.parent(), Some(cache_dir.as_path()));
        // 确认无残留 .tmp 临时文件
        let leftover_tmp = std::fs::read_dir(&cache_dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("tmp"));
        assert!(!leftover_tmp, "原子 rename 后不应残留 .tmp 临时文件");

        // 关闭 mock 服务端后二次获取，应直接命中磁盘缓存返回
        server.abort();
        let cached = fetch_cached_remote_icon(&client, &url, &cache_dir)
            .await
            .expect("二次获取应直接命中本地磁盘缓存");
        assert_eq!(cached, saved);
    }
}
