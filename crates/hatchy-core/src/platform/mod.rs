//! 第三方资源平台 API 与整合包生态模块（Modrinth 与 CurseForge 双源支持）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::download::{
    BytesDownloadRequest, DownloadEngine, SourceStrategy, TransferPolicy, compute_bytes_sha1,
    rewrite_cdn_url_to_mcim, write_file_atomic,
};
use crate::error::{CoreError, Result};
use crate::instance::ModFileEntry;
use crate::loader::LoaderKind;

pub mod curseforge;
pub mod mcmod;
pub mod mod_search;
pub mod modpack;
pub mod modrinth;
pub mod mrpack;

pub use curseforge::{
    BUILTIN_CURSEFORGE_API_KEY, CurseForgeDependency, CurseForgeFile, CurseForgeFingerprintMatch,
    CurseForgeModDetail, CurseForgeModHit, CurseForgeModSummary, apply_local_curseforge_mod_update,
    build_edge_cdn_url, builtin_curseforge_api_key, check_local_mods_curseforge_updates,
    check_local_mods_curseforge_updates_streaming, compute_curseforge_fingerprint_bytes, compute_curseforge_fingerprint_file,
    curseforge_class_id_to_subdir, curseforge_file_web_url, curseforge_type_to_loader_slug,
    download_curseforge_file, download_curseforge_file_with_dependencies,
    fetch_curseforge_files_by_ids, fetch_curseforge_mod_details_by_ids,
    fetch_curseforge_mods_by_ids, fetch_curseforge_single_file, list_curseforge_mod_files,
    list_curseforge_mod_files_page, loader_to_curseforge_type, lookup_local_mods_curseforge_meta,
    match_curseforge_fingerprints, normalize_curseforge_loader_tag,
    pick_best_matching_curseforge_file, runtime_curseforge_fallback_api_key,
    search_curseforge_mods, search_curseforge_mods_page,
};
pub use mcmod::{
    MCMOD_CACHE_MAX_AGE_SECS, McmodDatabase, McmodEntry, extract_zh_prefix,
    format_mod_filename_with_zh, is_mcmod_cache_stale, load_cached_mcmod_database,
    mcmod_cache_paths, mcmod_search_url, refresh_mcmod_database,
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
    LocalModUpdateInfo, ModUpdateSource, ModUpdateTarget, ModrinthDependency, ModrinthFile,
    ModrinthProjectMeta, ModrinthProjectType, ModrinthSearchHit, ModrinthVersion,
    apply_local_mod_update, check_local_mods_updates, check_local_mods_updates_streaming,
    compute_updated_mod_dest, compute_updated_mod_dest_with_zh, download_modrinth_file_to_path, fetch_project_meta_map,
    fetch_project_slug_title_map, install_mod_version_with_dependencies,
    install_mod_with_dependencies, list_project_versions, list_project_versions_filtered,
    lookup_local_mods_remote_meta, pick_best_matching_version, search_modrinth,
    search_modrinth_page,
};
pub use mrpack::{MrpackIndex, import_mrpack, inspect_mrpack};

/// 远程模组图标单文件体积上限（4 MiB，防止异常大图占用内存）。
const MAX_REMOTE_ICON_BYTES: usize = 4 * 1024 * 1024;

/// 返回默认远程模组图标磁盘缓存目录：`./.hatchy/cache/icons/`。
pub fn default_icon_cache_dir() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".hatchy")
        .join("cache")
        .join("icons")
}

/// 根据图标 URL 计算确定性的本地缓存路径（基于 SHA1 哈希，避免路径字符与重复下载问题）。
pub fn cached_icon_path(cache_dir: &Path, url: &str) -> PathBuf {
    let hex = compute_bytes_sha1(url.trim().as_bytes());
    cache_dir.join(format!("{hex}.img"))
}

/// 将 Modrinth / CurseForge 官方 CDN 资源链接改写为 MCIM 国内加速镜像链接（不支持的域名返回 `None`）。
pub fn rewrite_asset_url_to_mcim(url: &str) -> Option<String> {
    rewrite_cdn_url_to_mcim(url)
}

/// 下载并缓存远程模组/资源图标至本地磁盘（命中有效缓存时直接返回；经统一引擎对 Modrinth/CurseForge CDN 启用 MCIM + 800ms 官方竞速并原子落盘）。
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

    let engine = DownloadEngine::with_client(client.clone());
    let req = BytesDownloadRequest::new(
        "remote-icon",
        SourceStrategy::from_mcim_hedged(clean_url, DEFAULT_HEDGE_DELAY),
        MAX_REMOTE_ICON_BYTES,
    )
    .with_policy(
        TransferPolicy::default()
            .without_resume()
            .with_timeouts(Duration::from_secs(12), Duration::from_secs(12)),
    );

    let bytes = engine
        .download_bytes(&req, None)
        .await
        .map_err(|err| CoreError::Loader(format!("下载图标失败: {err}")))?;
    if bytes.is_empty() {
        return Err(CoreError::Loader("图标文件为空".into()));
    }

    if let Err(err) = write_file_atomic(&dest, &bytes).await {
        // 并发写入竞争时若目标已就绪则直接复用
        if tokio::fs::metadata(&dest)
            .await
            .is_ok_and(|m| m.is_file() && m.len() > 0)
        {
            return Ok(dest);
        }
        return Err(err);
    }

    Ok(dest)
}

/// 跨平台（Modrinth / CurseForge）反查得到的轻量本地 Mod 远程元信息（用于补全图标与 MC 百科 slug）。
#[derive(Debug, Clone)]
pub struct RemoteModMeta {
    pub source: ModUpdateSource,
    pub slug: String,
    pub title: String,
    pub icon_url: Option<String>,
}

/// 双源静默反查本地 Mod 远程元信息：先查 Modrinth（SHA1），对未命中或缺少图标的文件自动走 CurseForge（MurmurHash2 指纹）补全。
pub async fn lookup_local_mods_remote_meta_dual(
    client: &reqwest::Client,
    curseforge_api_key: &str,
    paths: &[PathBuf],
) -> HashMap<PathBuf, RemoteModMeta> {
    if paths.is_empty() {
        return HashMap::new();
    }

    let mr_map = lookup_local_mods_remote_meta(client, paths).await;
    let mut result: HashMap<PathBuf, RemoteModMeta> = mr_map
        .into_iter()
        .map(|(p, m)| {
            (
                p,
                RemoteModMeta {
                    source: ModUpdateSource::Modrinth,
                    slug: m.slug,
                    title: m.title,
                    icon_url: m.icon_url,
                },
            )
        })
        .collect();

    // 仅对 Modrinth 未命中或命中但无图标的 Mod 再查 CurseForge，避免冗余哈希与网络请求
    let remaining: Vec<PathBuf> = paths
        .iter()
        .filter(|p| {
            result.get(*p).is_none_or(|m| {
                m.icon_url
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty)
            })
        })
        .cloned()
        .collect();
    if remaining.is_empty() {
        return result;
    }

    let cf_map = lookup_local_mods_curseforge_meta(client, curseforge_api_key, &remaining).await;
    for (p, cf) in cf_map {
        match result.get_mut(&p) {
            Some(existing) => {
                if existing
                    .icon_url
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty)
                {
                    existing.icon_url = cf.icon_url;
                }
                if existing.slug.trim().is_empty() {
                    existing.slug = cf.slug;
                }
                if existing.title.trim().is_empty() {
                    existing.title = cf.name;
                }
            }
            None => {
                result.insert(
                    p,
                    RemoteModMeta {
                        source: ModUpdateSource::CurseForge,
                        slug: cf.slug,
                        title: cf.name,
                        icon_url: cf.icon_url,
                    },
                );
            }
        }
    }

    result
}

/// 流式双源本地 Mod 更新检测的增量回传事件。
#[derive(Debug, Clone)]
pub struct ModUpdateStreamEvent {
    /// 本次增量新识别或更新的条目（已完成双源去重，可直接合并进 UI 状态）
    pub updates: HashMap<PathBuf, LocalModUpdateInfo>,
    /// 已完成检查的 Mod 数量（单调递增，上限为 `total`）
    pub checked_done: usize,
    /// 本次检查的 Mod 总数
    pub total: usize,
}

/// 并发在 Modrinth（SHA1）与 CurseForge（MurmurHash2 指纹）双平台流式检查本地 Mod 更新：
/// 每完成一小批（或单个 CurseForge 补查项）立刻通过 `tx` 实时推送增量结果与进度，无需等全部完成。
pub async fn check_local_mods_updates_dual_streaming(
    client: &reqwest::Client,
    curseforge_api_key: &str,
    mods: &[ModFileEntry],
    mc_version: &str,
    loader: LoaderKind,
    tx: tokio::sync::mpsc::UnboundedSender<ModUpdateStreamEvent>,
) -> Result<HashMap<PathBuf, LocalModUpdateInfo>> {
    if mods.is_empty() {
        return Ok(HashMap::new());
    }

    struct DualStreamState {
        total: usize,
        mr_done: usize,
        cf_done: usize,
        merged: HashMap<PathBuf, LocalModUpdateInfo>,
    }

    impl DualStreamState {
        fn progress(&self) -> usize {
            // 取两源已检查进度较小值与已识别条目数的较大值，保证进度单调递增且反映真实队列推进
            self.mr_done
                .min(self.cf_done)
                .max(self.merged.len())
                .min(self.total)
        }
    }

    let total = mods.len();
    let state = Arc::new(Mutex::new(DualStreamState {
        total,
        mr_done: 0,
        cf_done: 0,
        merged: HashMap::with_capacity(total),
    }));

    let paths: Vec<PathBuf> = mods.iter().map(|m| m.path.clone()).collect();
    let state_mr = Arc::clone(&state);
    let tx_mr = tx.clone();
    let mr_fut = check_local_mods_updates_streaming(
        client,
        mods,
        mc_version,
        loader,
        move |batch, done_inc| {
            let mut delta = HashMap::new();
            let checked_done = {
                let mut st = state_mr.lock().unwrap_or_else(|e| e.into_inner());
                st.mr_done = (st.mr_done + done_inc).min(st.total);
                for (path, mut mr_info) in batch {
                    // 若 CurseForge 先到达且带有图标而 Modrinth 缺图标，保留 CurseForge 图标
                    if mr_info
                        .icon_url
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                        && let Some(prev) = st.merged.get(&path)
                        && prev
                            .icon_url
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|u| !u.is_empty())
                    {
                        mr_info.icon_url = prev.icon_url.clone();
                    }
                    st.merged.insert(path.clone(), mr_info.clone());
                    delta.insert(path, mr_info);
                }
                st.progress()
            };
            let _ = tx_mr.send(ModUpdateStreamEvent {
                updates: delta,
                checked_done,
                total,
            });
        },
    );

    let state_cf = Arc::clone(&state);
    let tx_cf = tx.clone();
    let cf_fut = check_local_mods_curseforge_updates_streaming(
        client,
        curseforge_api_key,
        &paths,
        mc_version,
        loader,
        move |batch, done_inc| {
            let mut delta = HashMap::new();
            let checked_done = {
                let mut st = state_cf.lock().unwrap_or_else(|e| e.into_inner());
                st.cf_done = (st.cf_done + done_inc).min(st.total);
                for (path, cf_info) in batch {
                    if let Some(existing) = st.merged.get_mut(&path) {
                        // Modrinth 已命中时仅借用 CurseForge 图标补齐缺失图标
                        if existing
                            .icon_url
                            .as_deref()
                            .map(str::trim)
                            .is_none_or(str::is_empty)
                            && cf_info
                                .icon_url
                                .as_deref()
                                .map(str::trim)
                                .is_some_and(|u| !u.is_empty())
                        {
                            existing.icon_url = cf_info.icon_url.clone();
                            delta.insert(path, existing.clone());
                        }
                    } else {
                        st.merged.insert(path.clone(), cf_info.clone());
                        delta.insert(path, cf_info);
                    }
                }
                st.progress()
            };
            let _ = tx_cf.send(ModUpdateStreamEvent {
                updates: delta,
                checked_done,
                total,
            });
        },
    );

    let (mr_res, cf_res) = tokio::join!(mr_fut, cf_fut);
    match (mr_res, cf_res) {
        (Err(mr_err), Err(cf_err)) => Err(CoreError::Loader(format!(
            "Modrinth 与 CurseForge 更新检查均失败（Modrinth: {mr_err}；CurseForge: {cf_err}）"
        ))),
        _ => {
            let final_map = state
                .lock()
                .map(|st| st.merged.clone())
                .unwrap_or_default();
            Ok(final_map)
        }
    }
}

/// 并发在 Modrinth（SHA1）与 CurseForge（MurmurHash2 指纹）双平台检查本地 Mod 更新，自动合并结果。
pub async fn check_local_mods_updates_dual(
    client: &reqwest::Client,
    curseforge_api_key: &str,
    mods: &[ModFileEntry],
    mc_version: &str,
    loader: LoaderKind,
) -> Result<HashMap<PathBuf, LocalModUpdateInfo>> {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    check_local_mods_updates_dual_streaming(client, curseforge_api_key, mods, mc_version, loader, tx)
        .await
}

/// 统一执行单条双源（Modrinth / CurseForge）本地 Mod 更新替换（保留 `.disabled` 状态与可选 `[中文名]` 前缀）。
pub async fn apply_local_mod_update_target(
    client: &reqwest::Client,
    old_path: &Path,
    target: &ModUpdateTarget,
    zh_name: Option<&str>,
    keep_existing_zh_prefix: bool,
) -> Result<PathBuf> {
    match target {
        ModUpdateTarget::Modrinth(ver) => {
            apply_local_mod_update(client, old_path, ver, zh_name, keep_existing_zh_prefix).await
        }
        ModUpdateTarget::CurseForge { file, .. } => {
            apply_local_curseforge_mod_update(
                client,
                old_path,
                file,
                zh_name,
                keep_existing_zh_prefix,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn default_icon_cache_dir_ends_with_dot_hatchy_cache_icons() {
        let dir = default_icon_cache_dir();
        assert!(dir.ends_with(Path::new(".hatchy").join("cache").join("icons")));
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
        let cache_dir = tmp_dir.path().join(".hatchy").join("cache").join("icons");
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
