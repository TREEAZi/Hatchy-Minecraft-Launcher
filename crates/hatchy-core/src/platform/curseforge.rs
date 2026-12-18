//! CurseForge v1 REST API 封装（MCIM 国内免 Key 镜像优先、800ms 阶梯竞速与 Edge CDN 兜底下载）。
//!
//! 安全说明：
//! - 默认优先请求 MCIM 镜像（`https://mod.mcimirror.top/curseforge/v1`），**无需且不发送 `x-api-key`**；
//! - 客户端严禁硬编码或编译期静态内嵌 CurseForge API Key；
//! - 仅当运行时显式配置了环境变量 `HATCHY_CURSEFORGE_API_KEY`（或自建备用代理 `HATCHY_CURSEFORGE_FALLBACK_URL`）时，
//!   才在 MCIM 超时或异常时自动降级/竞速备用节点并按需附加 `x-api-key`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::download::{
    BatchOptions, Checksum, DownloadEngine, FileDownloadRequest, SourceStrategy,
    rewrite_cdn_url_to_mcim,
};
use crate::error::{CoreError, Result};
use crate::loader::LoaderKind;
use crate::platform::mcmod::{McmodDatabase, format_mod_filename_with_zh};
use crate::platform::mod_search::{
    MINECRAFT_GAME_ID, ModSearchPlatform, execute_hedged_request, fetch_json_get, fetch_json_post,
    global_mod_search_service,
};
use crate::platform::modrinth::{
    LocalModUpdateInfo, ModUpdateSource, ModUpdateTarget, compute_updated_mod_dest_with_zh,
    format_curseforge_version_label,
};

/// 保留向后兼容常量（客户端严禁硬编码或静态内嵌 CurseForge API Key，恒为 `None`）。
pub const BUILTIN_CURSEFORGE_API_KEY: Option<&str> = None;

/// 保留向后兼容导出：客户端不再内置硬编码 CurseForge API Key（恒返回 `None`）。
pub fn builtin_curseforge_api_key() -> Option<&'static str> {
    BUILTIN_CURSEFORGE_API_KEY
}

/// 仅在运行时按需从环境变量 `HATCHY_CURSEFORGE_API_KEY` 读取可选的官方备用兜底 Key（绝不硬编码进源码或发行二进制）。
pub fn runtime_curseforge_fallback_api_key() -> Option<String> {
    std::env::var("HATCHY_CURSEFORGE_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// CurseForge 模组搜索结果条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurseForgeModHit {
    pub id: u64,
    pub slug: String,
    pub name: String,
    pub summary: String,
    pub author: String,
    pub download_count: u64,
    /// 模组图标地址（优先缩略图 `thumbnailUrl`，缺失时回退原图 `url`）
    #[serde(default)]
    pub icon_url: Option<String>,
    /// 该模组在最新索引中标注支持的加载器标识列表（小写规范名，如 `fabric` / `neoforge` / `forge` / `quilt`）
    #[serde(default)]
    pub loaders: Vec<String>,
}

/// CurseForge 单个发布文件声明的前置依赖关系。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CurseForgeDependency {
    pub mod_id: u64,
    /// CurseForge 关系枚举：1=EmbeddedLibrary, 2=OptionalDependency, 3=RequiredDependency, 4=Tool, 5=Incompatible, 6=Include
    pub relation_type: u32,
}

impl CurseForgeDependency {
    /// 是否为必需前置依赖（`RequiredDependency = 3`）。
    pub const fn is_required(&self) -> bool {
        self.relation_type == 3
    }

    /// 是否为可选前置/联动依赖（`OptionalDependency = 2`）。
    pub const fn is_optional(&self) -> bool {
        self.relation_type == 2
    }
}

/// CurseForge 模组轻量基础信息（用于前置展示与中文译名匹配）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurseForgeModSummary {
    pub id: u64,
    pub slug: String,
    pub name: String,
    pub icon_url: Option<String>,
}

/// CurseForge 模组/资源扩展元数据（用于整合包导入分类落盘与受限文件网页链接拼接）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurseForgeModDetail {
    pub id: u64,
    /// CurseForge 资源分类 ID：6=Mod, 12=ResourcePack, 6552=Shader, 17=World, 6945=DataPack
    pub class_id: Option<u32>,
    pub slug: String,
    pub name: String,
    pub website_url: Option<String>,
    pub icon_url: Option<String>,
}

/// CurseForge 单个模组发布文件信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurseForgeFile {
    pub id: u64,
    pub mod_id: u64,
    pub display_name: String,
    pub file_name: String,
    pub file_length: u64,
    /// 1 = Release, 2 = Beta, 3 = Alpha
    pub release_type: u32,
    pub file_date: String,
    pub download_url: Option<String>,
    pub game_versions: Vec<String>,
    pub sha1: Option<String>,
    /// 该发布文件声明的前置依赖列表
    #[serde(default)]
    pub dependencies: Vec<CurseForgeDependency>,
}

impl CurseForgeFile {
    /// 返回有效下载地址；当 CurseForge 某些作者禁用第三方 API 直链返回 `null` 时，
    /// 自动回退至 CurseForge Edge CDN 标准地址格式。
    pub fn resolved_download_url(&self) -> String {
        if let Some(url) = self
            .download_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return url.to_string();
        }
        build_edge_cdn_url(self.id, &self.file_name)
    }

    pub const fn release_type_label(&self) -> &'static str {
        match self.release_type {
            1 => "Release",
            2 => "Beta",
            3 => "Alpha",
            _ => "Build",
        }
    }

    /// 从 CurseForge 文件的 `gameVersions` 标签中提取规范化加载器列表（如 `fabric`、`neoforge`、`forge`、`quilt`）。
    pub fn loaders(&self) -> Vec<String> {
        extract_loaders_from_tags(&self.game_versions)
    }

    /// 从 `gameVersions` 中过滤掉加载器与 `Client`/`Server` 环境标签，仅保留 Minecraft 版本号。
    pub fn mc_versions(&self) -> Vec<String> {
        let filtered: Vec<String> = self
            .game_versions
            .iter()
            .filter(|tag| {
                let lower = tag.trim().to_ascii_lowercase();
                !lower.is_empty()
                    && lower != "client"
                    && lower != "server"
                    && normalize_curseforge_loader_tag(&lower).is_none()
            })
            .cloned()
            .collect();
        if filtered.is_empty() {
            self.game_versions.clone()
        } else {
            filtered
        }
    }
}

/// 将 CurseForge 数值枚举 `modLoader` 转为统一小写加载器标识。
pub fn curseforge_type_to_loader_slug(code: u32) -> Option<&'static str> {
    match code {
        1 => Some("forge"),
        2 => Some("cauldron"),
        3 => Some("liteloader"),
        4 => Some("fabric"),
        5 => Some("quilt"),
        6 => Some("neoforge"),
        _ => None,
    }
}

/// 识别 CurseForge `gameVersions` 数组中的加载器标签并转为统一小写标识。
pub fn normalize_curseforge_loader_tag(tag: &str) -> Option<&'static str> {
    match tag.trim().to_ascii_lowercase().as_str() {
        "fabric" => Some("fabric"),
        "neoforge" => Some("neoforge"),
        "forge" => Some("forge"),
        "quilt" => Some("quilt"),
        "liteloader" => Some("liteloader"),
        "rift" => Some("rift"),
        "cauldron" => Some("cauldron"),
        _ => None,
    }
}

/// 从一组 CurseForge 标签字符串中提取并去重排序后的加载器列表。
fn extract_loaders_from_tags(tags: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for tag in tags {
        if let Some(slug) = normalize_curseforge_loader_tag(tag)
            && !found.iter().any(|s| s == slug)
        {
            found.push(slug.to_string());
        }
    }
    sort_loader_slugs(&mut found);
    found
}

fn sort_loader_slugs(list: &mut [String]) {
    let rank = |s: &str| match s {
        "fabric" => 0usize,
        "neoforge" => 1,
        "forge" => 2,
        "quilt" => 3,
        _ => 10,
    };
    list.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
}

/// 将 `LoaderKind` 映射为 CurseForge API 的 `modLoaderType` 数值枚举。
pub const fn loader_to_curseforge_type(loader: LoaderKind) -> Option<u32> {
    match loader {
        LoaderKind::Forge => Some(1),
        LoaderKind::Fabric => Some(4),
        LoaderKind::Quilt => Some(5),
        LoaderKind::NeoForge => Some(6),
        LoaderKind::Vanilla => None,
    }
}

/// 构造 CurseForge Edge CDN 兜底文件直链。
pub fn build_edge_cdn_url(file_id: u64, file_name: &str) -> String {
    let high = file_id / 1000;
    let low = file_id % 1000;
    format!("https://edge.forgecdn.net/files/{high}/{low}/{file_name}")
}

#[derive(Debug, Default, Deserialize)]
struct CfPagination {
    #[serde(rename = "totalCount", default)]
    total_count: usize,
}

#[derive(Debug, Deserialize)]
struct CfSearchResp {
    #[serde(default)]
    data: Vec<CfRawMod>,
    #[serde(default)]
    pagination: CfPagination,
}

#[derive(Debug, Deserialize)]
struct CfRawMod {
    id: u64,
    #[serde(rename = "classId", default)]
    class_id: Option<u32>,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    summary: String,
    #[serde(rename = "downloadCount", default)]
    download_count: u64,
    #[serde(default)]
    authors: Vec<CfAuthor>,
    #[serde(default)]
    logo: Option<CfModLogo>,
    #[serde(default)]
    links: Option<CfModLinks>,
    #[serde(rename = "latestFilesIndexes", default)]
    latest_files_indexes: Vec<CfFileIndex>,
    #[serde(rename = "latestFiles", default)]
    latest_files: Vec<CfRawFile>,
}

#[derive(Debug, Deserialize)]
struct CfModLinks {
    #[serde(rename = "websiteUrl", default)]
    website_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CfModLogo {
    #[serde(rename = "thumbnailUrl", default)]
    thumbnail_url: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CfFileIndex {
    #[serde(rename = "modLoader", default)]
    mod_loader: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct CfAuthor {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct CfFilesResp {
    #[serde(default)]
    data: Vec<CfRawFile>,
    #[serde(default)]
    pagination: CfPagination,
}

#[derive(Debug, Deserialize)]
struct CfRawFile {
    id: u64,
    #[serde(rename = "modId", default)]
    mod_id: u64,
    #[serde(rename = "displayName", default)]
    display_name: String,
    #[serde(rename = "fileName", default)]
    file_name: String,
    #[serde(rename = "fileLength", default)]
    file_length: u64,
    #[serde(rename = "releaseType", default)]
    release_type: u32,
    #[serde(rename = "fileDate", default)]
    file_date: String,
    #[serde(rename = "downloadUrl")]
    download_url: Option<String>,
    #[serde(rename = "gameVersions", default)]
    game_versions: Vec<String>,
    #[serde(rename = "fileFingerprint", default)]
    file_fingerprint: u64,
    #[serde(default)]
    hashes: Vec<CfFileHash>,
    #[serde(default)]
    dependencies: Vec<CfRawDependency>,
}

#[derive(Debug, Deserialize)]
struct CfRawDependency {
    #[serde(rename = "modId", default)]
    mod_id: u64,
    #[serde(rename = "relationType", default)]
    relation_type: u32,
}

#[derive(Debug, Deserialize)]
struct CfModsResp {
    #[serde(default)]
    data: Vec<CfRawMod>,
}

#[derive(Debug, Serialize)]
struct CfGetModsReq<'a> {
    #[serde(rename = "modIds")]
    mod_ids: &'a [u64],
}

#[derive(Debug, Serialize)]
struct CfGetFilesReq<'a> {
    #[serde(rename = "fileIds")]
    file_ids: &'a [u64],
}

#[derive(Debug, Deserialize)]
struct CfFilesBatchResp {
    #[serde(default)]
    data: Vec<CfRawFile>,
}

#[derive(Debug, Deserialize)]
struct CfSingleFileResp {
    data: CfRawFile,
}

fn raw_file_to_cf_file(f: CfRawFile) -> CurseForgeFile {
    let sha1 = f
        .hashes
        .into_iter()
        .find(|h| h.algo == 1 && !h.value.is_empty())
        .map(|h| h.value);
    let dependencies = f
        .dependencies
        .into_iter()
        .filter(|d| d.mod_id > 0)
        .map(|d| CurseForgeDependency {
            mod_id: d.mod_id,
            relation_type: d.relation_type,
        })
        .collect();
    CurseForgeFile {
        id: f.id,
        mod_id: f.mod_id,
        display_name: f.display_name,
        file_name: f.file_name,
        file_length: f.file_length,
        release_type: f.release_type,
        file_date: f.file_date,
        download_url: f.download_url,
        game_versions: f.game_versions,
        sha1,
        dependencies,
    }
}

#[derive(Debug, Deserialize)]
struct CfFileHash {
    #[serde(default)]
    value: String,
    /// 1 = SHA1, 2 = MD5
    #[serde(default)]
    algo: u32,
}

/// 将 CurseForge `/mods/search` 原始 JSON 响应解析为归一化 `CurseForgeModHit` 列表与总条目数。
pub(crate) fn parse_curseforge_search_response(
    raw: serde_json::Value,
) -> Result<(Vec<CurseForgeModHit>, usize)> {
    let parsed: CfSearchResp = serde_json::from_value(raw)?;
    let total_count = parsed.pagination.total_count.min(10_000);
    let hits = parsed
        .data
        .into_iter()
        .map(|m| {
            let icon_url = m.logo.and_then(|logo| {
                logo.thumbnail_url
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| logo.url.filter(|s| !s.trim().is_empty()))
            });
            let mut loaders: Vec<String> = Vec::new();
            for idx in &m.latest_files_indexes {
                if let Some(code) = idx.mod_loader
                    && let Some(slug) = curseforge_type_to_loader_slug(code)
                    && !loaders.iter().any(|s| s == slug)
                {
                    loaders.push(slug.to_string());
                }
            }
            for f in &m.latest_files {
                for slug in extract_loaders_from_tags(&f.game_versions) {
                    if !loaders.iter().any(|s| s == &slug) {
                        loaders.push(slug);
                    }
                }
            }
            sort_loader_slugs(&mut loaders);

            CurseForgeModHit {
                id: m.id,
                slug: m.slug,
                name: m.name,
                summary: m.summary,
                author: m
                    .authors
                    .into_iter()
                    .next()
                    .map(|a| a.name)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "CurseForge".to_string()),
                download_count: m.download_count,
                icon_url,
                loaders,
            }
        })
        .collect();
    Ok((hits, total_count))
}

/// 在 CurseForge 分页检索 Minecraft 模组（优先走 MCIM 免 Key 国内高速镜像 + 800ms 阶梯竞速 + 内存 TTL 缓存）。
///
/// `api_key` 可传空字符串 `""`：仅在触发官方源兜底时按需附加，走 MCIM 主镜像时绝不携带 `x-api-key`。
#[allow(clippy::too_many_arguments)]
pub async fn search_curseforge_mods_page(
    client: &reqwest::Client,
    api_key: &str,
    query: &str,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
    offset: usize,
    limit: usize,
) -> Result<(Vec<CurseForgeModHit>, usize)> {
    let key_override = (!api_key.trim().is_empty()).then_some(api_key.trim());
    let (hits, total_count, origin) = global_mod_search_service()
        .search_curseforge_page(
            client,
            key_override,
            query,
            mc_version,
            loader,
            offset,
            limit,
        )
        .await?;
    debug!(
        query,
        offset,
        total_count,
        ?origin,
        "CurseForge 分页模组检索完成"
    );
    Ok((hits, total_count))
}

/// 在 CurseForge 检索 Minecraft 模组（支持按关键字、MC 版本与加载器筛选）。
pub async fn search_curseforge_mods(
    client: &reqwest::Client,
    api_key: &str,
    query: &str,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
    limit: usize,
) -> Result<Vec<CurseForgeModHit>> {
    let (hits, _) =
        search_curseforge_mods_page(client, api_key, query, mc_version, loader, 0, limit).await?;
    Ok(hits)
}

/// 分页拉取指定 CurseForge 模组的发布文件列表（MCIM 免 Key 主镜像 + 800ms 按需官方降级竞速），返回 `(本页文件, 总文件数)`。
#[allow(clippy::too_many_arguments)]
pub async fn list_curseforge_mod_files_page(
    client: &reqwest::Client,
    api_key: &str,
    mod_id: u64,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
    index: usize,
    page_size: usize,
) -> Result<(Vec<CurseForgeFile>, usize)> {
    if index >= 10_000 {
        return Ok((Vec::new(), 10_000));
    }
    let clamped_size = page_size.clamp(1, 50).min(10_000 - index);

    let mut params: Vec<(String, String)> = vec![
        ("index".to_string(), index.to_string()),
        ("pageSize".to_string(), clamped_size.to_string()),
    ];
    if let Some(mc) = mc_version.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("gameVersion".to_string(), mc.to_string()));
    }
    if let Some(lt) = loader.and_then(loader_to_curseforge_type) {
        params.push(("modLoaderType".to_string(), lt.to_string()));
    }

    let svc = global_mod_search_service();
    let path = format!("mods/{mod_id}/files");
    let primary_url = svc.endpoints().curseforge_url(true, &path);
    let fallback_url = svc.endpoints().curseforge_url(false, &path);
    let key_override = (!api_key.trim().is_empty()).then_some(api_key.trim());
    let fallback_auth = svc
        .endpoints()
        .resolve_curseforge_fallback_auth(key_override);

    let params_ref: &[(String, String)] = &params;
    let fallback_url_ref = fallback_url.as_str();
    let primary_fut = fetch_json_get::<CfFilesResp>(client, &primary_url, params_ref, None);
    let fallback_factory = fallback_auth.map(|opt_key| {
        let key_owned = opt_key.map(str::to_string);
        move || async move {
            fetch_json_get::<CfFilesResp>(
                client,
                fallback_url_ref,
                params_ref,
                key_owned.as_deref(),
            )
            .await
        }
    });

    let has_fallback = fallback_factory.is_some();
    let delay = svc.effective_hedge_delay(ModSearchPlatform::CurseForge);
    let (parsed, winner) = execute_hedged_request(primary_fut, fallback_factory, delay).await?;
    if has_fallback {
        svc.record_hedge_winner(ModSearchPlatform::CurseForge, winner);
    }
    let total_count = parsed.pagination.total_count.min(10_000);
    let files = parsed.data.into_iter().map(raw_file_to_cf_file).collect();
    Ok((files, total_count))
}

/// 拉取指定 CurseForge 模组的发布文件列表（最新 50 个发布版本）。
pub async fn list_curseforge_mod_files(
    client: &reqwest::Client,
    api_key: &str,
    mod_id: u64,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
) -> Result<Vec<CurseForgeFile>> {
    let (files, _) =
        list_curseforge_mod_files_page(client, api_key, mod_id, mc_version, loader, 0, 50).await?;
    Ok(files)
}

/// 批量按 CurseForge `mod_id` 查询对应模组的名称、slug 与图标（MCIM 免 Key 主镜像 + 按需官方降级）。
/// 请求失败时静默跳过失败批次，不阻断主流程。
pub async fn fetch_curseforge_mods_by_ids(
    client: &reqwest::Client,
    api_key: &str,
    mod_ids: &[u64],
) -> HashMap<u64, CurseForgeModSummary> {
    let mut map = HashMap::new();
    if mod_ids.is_empty() {
        return map;
    }

    let mut unique_ids: Vec<u64> = Vec::new();
    let mut seen = HashSet::new();
    for &id in mod_ids {
        if id > 0 && seen.insert(id) {
            unique_ids.push(id);
        }
    }

    let svc = global_mod_search_service();
    let primary_url = svc.endpoints().curseforge_url(true, "mods");
    let fallback_url = svc.endpoints().curseforge_url(false, "mods");
    let key_override = (!api_key.trim().is_empty()).then_some(api_key.trim());
    let fallback_auth = svc
        .endpoints()
        .resolve_curseforge_fallback_auth(key_override);

    for chunk in unique_ids.chunks(50) {
        let req_body = CfGetModsReq { mod_ids: chunk };
        let primary_fut = fetch_json_post::<_, CfModsResp>(client, &primary_url, &req_body, None);
        let fallback_factory = fallback_auth.map(|opt_key| {
            let key_owned = opt_key.map(str::to_string);
            let url = fallback_url.clone();
            move || async move {
                fetch_json_post::<_, CfModsResp>(
                    client,
                    &url,
                    &CfGetModsReq { mod_ids: chunk },
                    key_owned.as_deref(),
                )
                .await
            }
        });
        if let Ok((parsed, _)) =
            execute_hedged_request(primary_fut, fallback_factory, svc.hedge_delay()).await
        {
            for m in parsed.data {
                let icon_url = m.logo.and_then(|logo| {
                    logo.thumbnail_url
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| logo.url.filter(|s| !s.trim().is_empty()))
                });
                map.insert(
                    m.id,
                    CurseForgeModSummary {
                        id: m.id,
                        slug: m.slug,
                        name: m.name,
                        icon_url,
                    },
                );
            }
        }
    }
    map
}

/// 批量按 CurseForge `mod_id` 查询扩展元数据（含 `classId`、`slug` 与官方页面链接），供整合包分类落盘与受限 Mod 提示复用。
pub async fn fetch_curseforge_mod_details_by_ids(
    client: &reqwest::Client,
    api_key: &str,
    mod_ids: &[u64],
) -> HashMap<u64, CurseForgeModDetail> {
    let mut map = HashMap::new();
    if mod_ids.is_empty() {
        return map;
    }

    let mut unique_ids: Vec<u64> = Vec::new();
    let mut seen = HashSet::new();
    for &id in mod_ids {
        if id > 0 && seen.insert(id) {
            unique_ids.push(id);
        }
    }

    let svc = global_mod_search_service();
    let primary_url = svc.endpoints().curseforge_url(true, "mods");
    let fallback_url = svc.endpoints().curseforge_url(false, "mods");
    let key_override = (!api_key.trim().is_empty()).then_some(api_key.trim());
    let fallback_auth = svc
        .endpoints()
        .resolve_curseforge_fallback_auth(key_override);

    for chunk in unique_ids.chunks(50) {
        let req_body = CfGetModsReq { mod_ids: chunk };
        let primary_fut = fetch_json_post::<_, CfModsResp>(client, &primary_url, &req_body, None);
        let fallback_factory = fallback_auth.map(|opt_key| {
            let key_owned = opt_key.map(str::to_string);
            let url = fallback_url.clone();
            move || async move {
                fetch_json_post::<_, CfModsResp>(
                    client,
                    &url,
                    &CfGetModsReq { mod_ids: chunk },
                    key_owned.as_deref(),
                )
                .await
            }
        });
        if let Ok((parsed, _)) =
            execute_hedged_request(primary_fut, fallback_factory, svc.hedge_delay()).await
        {
            for m in parsed.data {
                let icon_url = m.logo.and_then(|logo| {
                    logo.thumbnail_url
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| logo.url.filter(|s| !s.trim().is_empty()))
                });
                let website_url = m
                    .links
                    .and_then(|l| l.website_url)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                map.insert(
                    m.id,
                    CurseForgeModDetail {
                        id: m.id,
                        class_id: m.class_id,
                        slug: m.slug,
                        name: m.name,
                        website_url,
                        icon_url,
                    },
                );
            }
        }
    }
    map
}

/// 批量按 `file_id` 查询 CurseForge 文件元数据（`POST /v1/mods/files`，MCIM 免 Key 主镜像 + 按需官方降级），
/// 供 CurseForge 整合包解析下载链接与校验信息。
pub async fn fetch_curseforge_files_by_ids(
    client: &reqwest::Client,
    api_key: &str,
    file_ids: &[u64],
) -> Result<HashMap<u64, CurseForgeFile>> {
    let mut map = HashMap::new();
    if file_ids.is_empty() {
        return Ok(map);
    }

    let mut unique_ids: Vec<u64> = Vec::new();
    let mut seen = HashSet::new();
    for &id in file_ids {
        if id > 0 && seen.insert(id) {
            unique_ids.push(id);
        }
    }

    let svc = global_mod_search_service();
    let primary_url = svc.endpoints().curseforge_url(true, "mods/files");
    let fallback_url = svc.endpoints().curseforge_url(false, "mods/files");
    let key_override = (!api_key.trim().is_empty()).then_some(api_key.trim());
    let fallback_auth = svc
        .endpoints()
        .resolve_curseforge_fallback_auth(key_override);

    for chunk in unique_ids.chunks(50) {
        let req_body = CfGetFilesReq { file_ids: chunk };
        let primary_fut =
            fetch_json_post::<_, CfFilesBatchResp>(client, &primary_url, &req_body, None);
        let fallback_factory = fallback_auth.map(|opt_key| {
            let key_owned = opt_key.map(str::to_string);
            let url = fallback_url.clone();
            move || async move {
                fetch_json_post::<_, CfFilesBatchResp>(
                    client,
                    &url,
                    &CfGetFilesReq { file_ids: chunk },
                    key_owned.as_deref(),
                )
                .await
            }
        });
        let (parsed, _) =
            execute_hedged_request(primary_fut, fallback_factory, svc.hedge_delay()).await?;
        for raw in parsed.data {
            let cf_file = raw_file_to_cf_file(raw);
            map.insert(cf_file.id, cf_file);
        }
    }

    Ok(map)
}

/// 单个按 `(mod_id, file_id)` 补查 CurseForge 文件元数据（MCIM 免 Key 主镜像 + 按需官方降级）。
pub async fn fetch_curseforge_single_file(
    client: &reqwest::Client,
    api_key: &str,
    mod_id: u64,
    file_id: u64,
) -> Option<CurseForgeFile> {
    if mod_id == 0 || file_id == 0 {
        return None;
    }
    let svc = global_mod_search_service();
    let path = format!("mods/{mod_id}/files/{file_id}");
    let primary_url = svc.endpoints().curseforge_url(true, &path);
    let fallback_url = svc.endpoints().curseforge_url(false, &path);
    let key_override = (!api_key.trim().is_empty()).then_some(api_key.trim());
    let fallback_auth = svc
        .endpoints()
        .resolve_curseforge_fallback_auth(key_override);
    let empty: &[(String, String)] = &[];
    let fallback_url_ref = fallback_url.as_str();

    let primary_fut = fetch_json_get::<CfSingleFileResp>(client, &primary_url, empty, None);
    let fallback_factory = fallback_auth.map(|opt_key| {
        let key_owned = opt_key.map(str::to_string);
        move || async move {
            fetch_json_get::<CfSingleFileResp>(
                client,
                fallback_url_ref,
                empty,
                key_owned.as_deref(),
            )
            .await
        }
    });
    let (parsed, _) = execute_hedged_request(primary_fut, fallback_factory, svc.hedge_delay())
        .await
        .ok()?;
    Some(raw_file_to_cf_file(parsed.data))
}

/// 根据 CurseForge `classId` 与文件名决定在实例目录中的落盘子目录，防止资源包/光影被误放进 `mods/`。
pub fn curseforge_class_id_to_subdir(class_id: Option<u32>, file_name: &str) -> &'static str {
    match class_id {
        Some(6) => "mods",
        Some(12) => "resourcepacks",
        Some(6552) => "shaderpacks",
        Some(17) => "saves",
        Some(6945) => "datapacks",
        Some(4546) => "config",
        _ => {
            let lower = file_name.to_ascii_lowercase();
            if lower.ends_with(".jar") {
                "mods"
            } else if lower.contains("shader") {
                "shaderpacks"
            } else if lower.ends_with(".zip") {
                "resourcepacks"
            } else {
                "mods"
            }
        }
    }
}

/// 构造 CurseForge 指定文件对应的官方下载网页链接（供受限 Mod 一键跳转手动下载）。
pub fn curseforge_file_web_url(
    detail: Option<&CurseForgeModDetail>,
    project_id: u64,
    file_id: u64,
) -> String {
    if let Some(d) = detail {
        if let Some(web) = d
            .website_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let trimmed = web.trim_end_matches('/');
            return format!("{trimmed}/files/{file_id}");
        }
        let slug = d.slug.trim();
        if !slug.is_empty() {
            let section = match d.class_id {
                Some(12) => "texture-packs",
                Some(6552) => "shaders",
                Some(17) => "worlds",
                Some(6945) => "data-packs",
                _ => "mc-mods",
            };
            return format!(
                "https://www.curseforge.com/minecraft/{section}/{slug}/files/{file_id}"
            );
        }
    }
    format!("https://www.curseforge.com/projects/{project_id}/files/{file_id}")
}

/// 从候选 CurseForge 文件列表中，按 `candidate_mc_versions` 与 `target_loader` 优先级挑出最匹配的发布文件（同条件下 Release 优先）。
pub fn pick_best_matching_curseforge_file<'a>(
    files: &'a [CurseForgeFile],
    candidate_mc_versions: &[String],
    target_loader: Option<LoaderKind>,
) -> Option<&'a CurseForgeFile> {
    let target_slug = target_loader
        .filter(|l| *l != LoaderKind::Vanilla)
        .map(LoaderKind::slug);

    let matches_loader = |f: &CurseForgeFile| -> bool {
        let Some(slug) = target_slug else {
            return true;
        };
        let fl = f.loaders();
        // 部分基础前置库在 CurseForge 上未显式标注 loader 标签，此时不排除
        fl.is_empty() || fl.iter().any(|l| l.eq_ignore_ascii_case(slug))
    };

    if candidate_mc_versions.is_empty() {
        return files
            .iter()
            .find(|f| matches_loader(f) && f.release_type == 1)
            .or_else(|| files.iter().find(|f| matches_loader(f)))
            .or_else(|| files.iter().find(|f| f.release_type == 1))
            .or_else(|| files.first());
    }

    for mc in candidate_mc_versions {
        let matches_mc =
            |f: &CurseForgeFile| f.mc_versions().iter().any(|v| v.eq_ignore_ascii_case(mc));
        if let Some(rel) = files
            .iter()
            .find(|f| matches_mc(f) && matches_loader(f) && f.release_type == 1)
        {
            return Some(rel);
        }
        if let Some(any) = files.iter().find(|f| matches_mc(f) && matches_loader(f)) {
            return Some(any);
        }
    }

    // 若严格 loader 匹配失败，回退至仅按 MC 版本匹配（兼容通用跨加载器前置）
    if target_slug.is_some() {
        for mc in candidate_mc_versions {
            let matches_mc =
                |f: &CurseForgeFile| f.mc_versions().iter().any(|v| v.eq_ignore_ascii_case(mc));
            if let Some(rel) = files.iter().find(|f| matches_mc(f) && f.release_type == 1) {
                return Some(rel);
            }
            if let Some(any) = files.iter().find(|f| matches_mc(f)) {
                return Some(any);
            }
        }
    }
    None
}

/// 为指定 CurseForge 前置模组查找严格匹配目标 MC 版本列表与目标 Loader 的最佳发布文件。
async fn resolve_matching_curseforge_dependency_file(
    client: &reqwest::Client,
    api_key: &str,
    mod_id: u64,
    candidate_mc_versions: &[String],
    target_loader: Option<LoaderKind>,
) -> Result<CurseForgeFile> {
    let primary_mc = candidate_mc_versions.first().map(String::as_str);

    // 1. 优先精确按 (首候选 MC 版本, 目标加载器) 查询，命中率最高且仅需 1 次请求
    if let Some(mc) = primary_mc
        && let Ok((files, _)) =
            list_curseforge_mod_files_page(client, api_key, mod_id, Some(mc), target_loader, 0, 50)
                .await
        && let Some(best) =
            pick_best_matching_curseforge_file(&files, candidate_mc_versions, target_loader)
    {
        return Ok(best.clone());
    }

    // 2. 若包含多候选 MC 版本或首次查询未命中，则按目标加载器拉取最近 50 个版本做本地匹配
    if let Ok((files, _)) =
        list_curseforge_mod_files_page(client, api_key, mod_id, None, target_loader, 0, 50).await
        && let Some(best) =
            pick_best_matching_curseforge_file(&files, candidate_mc_versions, target_loader)
    {
        return Ok(best.clone());
    }

    // 3. 兜底：部分跨加载器库模组未标注 modLoaderType，去掉加载器过滤再查一次
    if target_loader.is_some()
        && let Ok((files, _)) =
            list_curseforge_mod_files_page(client, api_key, mod_id, primary_mc, None, 0, 50).await
        && let Some(best) = pick_best_matching_curseforge_file(&files, candidate_mc_versions, None)
    {
        return Ok(best.clone());
    }

    let mc_hint = primary_mc.unwrap_or("任意版本");
    let loader_hint = target_loader
        .map(LoaderKind::display_name)
        .unwrap_or("任意加载器");
    Err(CoreError::Loader(format!(
        "CurseForge 前置模组 `{mod_id}` 未找到兼容 {mc_hint} ({loader_hint}) 的版本"
    )))
}

/// 下载指定的 CurseForge 模组文件，并根据用户勾选的前置模组 ID 集合递归下载匹配的前置与传递必需前置。
///
/// - 当 `selected_dep_mod_ids` 为空时，仅下载主模组本身；
/// - 当 `selected_dep_mod_ids` 非空时，将下载当前文件声明且被用户勾选的前置（支持必需与可选），
///   并继续递归解析每个前置自身声明的 `RequiredDependency`（`relation_type == 3`）。
#[allow(clippy::too_many_arguments)]
pub async fn download_curseforge_file_with_dependencies(
    client: &reqwest::Client,
    api_key: &str,
    file: &CurseForgeFile,
    preferred_mc_version: Option<&str>,
    preferred_loader: Option<LoaderKind>,
    selected_dep_mod_ids: &HashSet<u64>,
    dest_dir: &Path,
    root_zh_name: Option<&str>,
    root_custom_filename: Option<&str>,
    mcmod_db_for_deps: Option<&McmodDatabase>,
) -> Result<Vec<String>> {
    tokio::fs::create_dir_all(dest_dir).await?;

    let target_loader = preferred_loader
        .filter(|l| *l != LoaderKind::Vanilla)
        .or_else(|| {
            file.loaders()
                .iter()
                .map(|s| LoaderKind::from_slug(s))
                .find(|l| *l != LoaderKind::Vanilla)
        });
    let mut candidate_mc_versions: Vec<String> = Vec::new();
    if let Some(mc) = preferred_mc_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        candidate_mc_versions.push(mc.to_string());
    }
    for gv in file.mc_versions() {
        if !candidate_mc_versions
            .iter()
            .any(|v| v.eq_ignore_ascii_case(&gv))
        {
            candidate_mc_versions.push(gv);
        }
    }

    let mut visited_mods: HashSet<u64> = HashSet::new();
    visited_mods.insert(file.mod_id);

    let mut queue: VecDeque<u64> = VecDeque::new();
    if !selected_dep_mod_ids.is_empty() {
        for dep in &file.dependencies {
            if (dep.is_required() || dep.is_optional())
                && selected_dep_mod_ids.contains(&dep.mod_id)
                && visited_mods.insert(dep.mod_id)
            {
                queue.push_back(dep.mod_id);
            }
        }
    }

    let mut resolved_dep_files: Vec<CurseForgeFile> = Vec::new();
    while let Some(dep_mod_id) = queue.pop_front() {
        let resolved_file = resolve_matching_curseforge_dependency_file(
            client,
            api_key,
            dep_mod_id,
            &candidate_mc_versions,
            target_loader,
        )
        .await?;

        for sub_dep in &resolved_file.dependencies {
            if sub_dep.is_required() && visited_mods.insert(sub_dep.mod_id) {
                queue.push_back(sub_dep.mod_id);
            }
        }
        resolved_dep_files.push(resolved_file);
    }

    // 若开启中文重命名且存在前置文件，一次性批量拉取前置模组元信息查表匹配中文译名
    let dep_meta_map: HashMap<u64, CurseForgeModSummary> =
        if mcmod_db_for_deps.is_some() && !resolved_dep_files.is_empty() {
            let dep_ids: Vec<u64> = resolved_dep_files.iter().map(|f| f.mod_id).collect();
            fetch_curseforge_mods_by_ids(client, api_key, &dep_ids).await
        } else {
            HashMap::new()
        };

    let build_cf_req = |name: String, cf_file: &CurseForgeFile, dest: std::path::PathBuf| {
        let primary = cf_file.resolved_download_url();
        let edge = build_edge_cdn_url(cf_file.id, &cf_file.file_name);
        let mut urls = Vec::with_capacity(4);
        if let Some(mcim) = rewrite_cdn_url_to_mcim(&primary) {
            urls.push(mcim);
        }
        urls.push(primary);
        if let Some(mcim_edge) = rewrite_cdn_url_to_mcim(&edge) {
            urls.push(mcim_edge);
        }
        urls.push(edge);

        let mut req = FileDownloadRequest::new(name, SourceStrategy::sequential(urls, 1), dest)
            .with_size((cf_file.file_length > 0).then_some(cf_file.file_length));
        if let Some(sha1) = cf_file.sha1.as_deref().filter(|s| !s.trim().is_empty()) {
            req = req.with_checksum(Checksum::Sha1(sha1.to_string()));
        }
        req
    };

    let mut requests: Vec<FileDownloadRequest> = Vec::new();
    let mut installed_names: Vec<String> = Vec::new();

    // 主模组下载任务
    let root_saved = root_custom_filename
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format_mod_filename_with_zh(root_zh_name, &file.file_name));
    installed_names.push(root_saved.clone());
    requests.push(build_cf_req(
        format!("curseforge/{root_saved}"),
        file,
        dest_dir.join(&root_saved),
    ));

    // 递归前置下载任务
    for dep_file in &resolved_dep_files {
        let dep_zh_name = mcmod_db_for_deps.and_then(|db| {
            let meta = dep_meta_map.get(&dep_file.mod_id)?;
            db.lookup_curseforge_mod(&meta.slug, &meta.name)
                .and_then(|entry| entry.localized_zh_name())
        });
        let saved_name = format_mod_filename_with_zh(dep_zh_name, &dep_file.file_name);
        if !installed_names.contains(&saved_name) {
            installed_names.push(saved_name.clone());
            requests.push(build_cf_req(
                format!("curseforge/{saved_name}"),
                dep_file,
                dest_dir.join(&saved_name),
            ));
        }
    }

    DownloadEngine::with_client(client.clone())
        .download_batch(requests, BatchOptions::new(8), None, None)
        .await?;

    info!(
        mod_id = file.mod_id,
        file_id = file.id,
        loader = ?target_loader,
        count = installed_names.len(),
        "CurseForge 模组及所选前置下载完成"
    );
    Ok(installed_names)
}

/// 下载指定的 CurseForge 模组文件至用户选择的保存目录（支持自定义保存文件名或自动添加 `[中文名]` 前缀）。
pub async fn download_curseforge_file(
    client: &reqwest::Client,
    file: &CurseForgeFile,
    dest_dir: &Path,
    zh_name: Option<&str>,
    custom_filename: Option<&str>,
) -> Result<String> {
    let files = download_curseforge_file_with_dependencies(
        client,
        "",
        file,
        None,
        None,
        &HashSet::new(),
        dest_dir,
        zh_name,
        custom_filename,
        None,
    )
    .await?;
    Ok(files
        .into_iter()
        .next()
        .unwrap_or_else(|| file.file_name.clone()))
}

// ============================================================================
// CurseForge Fingerprint（MurmurHash2 过滤空白字节）本地 Mod 识别、图标反查与更新
// ============================================================================

#[inline]
const fn is_cf_whitespace(b: u8) -> bool {
    matches!(b, 0x09 | 0x0a | 0x0d | 0x20)
}

/// 按 CurseForge 官方规范计算字节切片的 MurmurHash2 (32-bit, seed=1) 指纹（自动忽略 `\t`/`\n`/`\r`/` `）。
pub fn compute_curseforge_fingerprint_bytes(bytes: &[u8]) -> u32 {
    const M: u32 = 0x5bd1_e995;
    const R: u32 = 24;
    const SEED: u32 = 1;

    let normalized_len = bytes.iter().filter(|&&b| !is_cf_whitespace(b)).count() as u32;
    let mut h: u32 = SEED ^ normalized_len;
    let mut chunk = [0u8; 4];
    let mut chunk_len = 0usize;

    for &b in bytes {
        if is_cf_whitespace(b) {
            continue;
        }
        chunk[chunk_len] = b;
        chunk_len += 1;
        if chunk_len == 4 {
            let mut k = u32::from_le_bytes(chunk);
            k = k.wrapping_mul(M);
            k ^= k >> R;
            k = k.wrapping_mul(M);
            h = h.wrapping_mul(M);
            h ^= k;
            chunk_len = 0;
        }
    }

    if chunk_len > 0 {
        if chunk_len >= 3 {
            h ^= u32::from(chunk[2]) << 16;
        }
        if chunk_len >= 2 {
            h ^= u32::from(chunk[1]) << 8;
        }
        h ^= u32::from(chunk[0]);
        h = h.wrapping_mul(M);
    }

    h ^= h >> 13;
    h = h.wrapping_mul(M);
    h ^= h >> 15;
    h
}

/// 流式计算本地文件的 CurseForge MurmurHash2 指纹（常数 64 KiB 内存占用，不将大文件一次性载入内存）。
pub fn compute_curseforge_fingerprint_file(path: &Path) -> Result<u32> {
    const M: u32 = 0x5bd1_e995;
    const R: u32 = 24;
    const SEED: u32 = 1;

    // 第一遍：统计去除空白字节后的有效长度
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    let mut normalized_len: u32 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if !is_cf_whitespace(b) {
                normalized_len = normalized_len.wrapping_add(1);
            }
        }
    }

    // 第二遍：按 4 字节小端块流式混合 MurmurHash2
    let mut file = std::fs::File::open(path)?;
    let mut h: u32 = SEED ^ normalized_len;
    let mut chunk = [0u8; 4];
    let mut chunk_len = 0usize;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if is_cf_whitespace(b) {
                continue;
            }
            chunk[chunk_len] = b;
            chunk_len += 1;
            if chunk_len == 4 {
                let mut k = u32::from_le_bytes(chunk);
                k = k.wrapping_mul(M);
                k ^= k >> R;
                k = k.wrapping_mul(M);
                h = h.wrapping_mul(M);
                h ^= k;
                chunk_len = 0;
            }
        }
    }

    if chunk_len > 0 {
        if chunk_len >= 3 {
            h ^= u32::from(chunk[2]) << 16;
        }
        if chunk_len >= 2 {
            h ^= u32::from(chunk[1]) << 8;
        }
        h ^= u32::from(chunk[0]);
        h = h.wrapping_mul(M);
    }

    h ^= h >> 13;
    h = h.wrapping_mul(M);
    h ^= h >> 15;
    Ok(h)
}

/// CurseForge 指纹精确匹配结果（包含所属 `mod_id`、当前文件与平台返回的最新文件列表）。
#[derive(Debug, Clone)]
pub struct CurseForgeFingerprintMatch {
    pub mod_id: u64,
    pub file: CurseForgeFile,
    pub latest_files: Vec<CurseForgeFile>,
}

#[derive(Debug, Serialize)]
struct CfFingerprintsReq<'a> {
    fingerprints: &'a [u32],
}

#[derive(Debug, Deserialize)]
struct CfFingerprintsResp {
    data: CfFingerprintsData,
}

#[derive(Debug, Default, Deserialize)]
struct CfFingerprintsData {
    #[serde(rename = "exactMatches", default)]
    exact_matches: Vec<CfFingerprintExactMatch>,
}

#[derive(Debug, Deserialize)]
struct CfFingerprintExactMatch {
    id: u64,
    file: CfRawFile,
    #[serde(rename = "latestFiles", default)]
    latest_files: Vec<CfRawFile>,
}

/// 在阻塞线程池中并发计算多个本地文件的 CurseForge MurmurHash2 指纹。
async fn compute_files_curseforge_fingerprints_parallel(
    paths: Vec<PathBuf>,
) -> Vec<(u32, PathBuf)> {
    if paths.is_empty() {
        return Vec::new();
    }
    tokio::task::spawn_blocking(move || {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let worker_count = paths.len().min(4).max(1);
        let next_idx = AtomicUsize::new(0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                let tx = tx.clone();
                let paths_ref = &paths;
                let next_idx_ref = &next_idx;
                scope.spawn(move || {
                    loop {
                        let i = next_idx_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(p) = paths_ref.get(i) else {
                            break;
                        };
                        if let Ok(fp) = compute_curseforge_fingerprint_file(p) {
                            let _ = tx.send((fp, p.clone()));
                        }
                    }
                });
            }
            drop(tx);
        });
        rx.into_iter().collect()
    })
    .await
    .unwrap_or_default()
}

/// 批量提交 CurseForge 指纹至 `POST /v1/fingerprints/432`（MCIM 免 Key 主镜像 + 按需备用源阶梯竞速）。
pub async fn match_curseforge_fingerprints(
    client: &reqwest::Client,
    api_key: &str,
    fingerprints: &[u32],
) -> Result<HashMap<u32, CurseForgeFingerprintMatch>> {
    let mut out = HashMap::new();
    if fingerprints.is_empty() {
        return Ok(out);
    }

    let mut unique_fps = Vec::new();
    let mut seen = HashSet::new();
    for &fp in fingerprints {
        if fp > 0 && seen.insert(fp) {
            unique_fps.push(fp);
        }
    }
    if unique_fps.is_empty() {
        return Ok(out);
    }

    let svc = global_mod_search_service();
    let endpoint_path = format!("fingerprints/{MINECRAFT_GAME_ID}");
    let primary_url = svc.endpoints().curseforge_url(true, &endpoint_path);
    let fallback_url = svc.endpoints().curseforge_url(false, &endpoint_path);
    let key_override = (!api_key.trim().is_empty()).then_some(api_key.trim());
    let fallback_auth = svc
        .endpoints()
        .resolve_curseforge_fallback_auth(key_override);

    let mut any_ok = false;
    let mut last_err: Option<CoreError> = None;

    for chunk in unique_fps.chunks(50) {
        let req_body = CfFingerprintsReq {
            fingerprints: chunk,
        };
        let delay = svc.effective_hedge_delay(ModSearchPlatform::CurseForge);
        let primary_fut =
            fetch_json_post::<_, CfFingerprintsResp>(client, &primary_url, &req_body, None);
        let fallback_factory = fallback_auth.map(|opt_key| {
            let key_owned = opt_key.map(str::to_string);
            let url = fallback_url.clone();
            move || async move {
                fetch_json_post::<_, CfFingerprintsResp>(
                    client,
                    &url,
                    &CfFingerprintsReq {
                        fingerprints: chunk,
                    },
                    key_owned.as_deref(),
                )
                .await
            }
        });

        match execute_hedged_request(primary_fut, fallback_factory, delay).await {
            Ok((parsed, winner)) => {
                if fallback_auth.is_some() {
                    svc.record_hedge_winner(ModSearchPlatform::CurseForge, winner);
                }
                any_ok = true;
                for m in parsed.data.exact_matches {
                    let fp = m.file.file_fingerprint as u32;
                    let mod_id = if m.id > 0 { m.id } else { m.file.mod_id };
                    let file = raw_file_to_cf_file(m.file);
                    let latest_files = m
                        .latest_files
                        .into_iter()
                        .map(raw_file_to_cf_file)
                        .collect();
                    if fp > 0 {
                        out.insert(
                            fp,
                            CurseForgeFingerprintMatch {
                                mod_id,
                                file,
                                latest_files,
                            },
                        );
                    }
                }
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    if any_ok {
        Ok(out)
    } else if let Some(err) = last_err {
        Err(err)
    } else {
        Ok(out)
    }
}

/// 批量按 CurseForge 指纹静默反查本地 Mod 对应的项目摘要（`slug` / `name` / `icon_url`）。
/// 网络失败时静默返回已成功部分，绝不阻断 UI。
pub async fn lookup_local_mods_curseforge_meta(
    client: &reqwest::Client,
    api_key: &str,
    paths: &[PathBuf],
) -> HashMap<PathBuf, CurseForgeModSummary> {
    if paths.is_empty() {
        return HashMap::new();
    }

    let computed = compute_files_curseforge_fingerprints_parallel(paths.to_vec()).await;
    let mut fp_to_paths: HashMap<u32, Vec<PathBuf>> = HashMap::new();
    let mut fps = Vec::new();
    for (fp, p) in computed {
        let entry = fp_to_paths.entry(fp).or_default();
        if entry.is_empty() {
            fps.push(fp);
        }
        entry.push(p);
    }
    if fps.is_empty() {
        return HashMap::new();
    }

    let Ok(matched) = match_curseforge_fingerprints(client, api_key, &fps).await else {
        return HashMap::new();
    };
    if matched.is_empty() {
        return HashMap::new();
    }

    let mod_ids: Vec<u64> = matched
        .values()
        .map(|m| m.mod_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let summaries = fetch_curseforge_mods_by_ids(client, api_key, &mod_ids).await;

    let mut result = HashMap::new();
    for (fp, m) in matched {
        let Some(summary) = summaries.get(&m.mod_id) else {
            continue;
        };
        if let Some(file_paths) = fp_to_paths.get(&fp) {
            for p in file_paths {
                result.insert(p.clone(), summary.clone());
            }
        }
    }
    result
}

/// 判断候选 CurseForge 文件是否严格新于当前本地已安装文件。
fn is_curseforge_file_newer(candidate: &CurseForgeFile, current: &CurseForgeFile) -> bool {
    if candidate.id == current.id {
        return false;
    }
    if !candidate.file_date.is_empty() && !current.file_date.is_empty() {
        match candidate.file_date.cmp(&current.file_date) {
            std::cmp::Ordering::Greater => return true,
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Equal => {}
        }
    }
    candidate.id > current.id
}

/// 从一组 CurseForge 候选文件中挑选兼容目标 MC 版本与加载器的最新版本（按发布时间/ID 降序，同版本优先 Release）。
fn pick_latest_compatible_curseforge_update<'a>(
    candidates: &'a [CurseForgeFile],
    current: &CurseForgeFile,
    mc_version: &str,
    loader: LoaderKind,
) -> Option<&'a CurseForgeFile> {
    let mc_trimmed = mc_version.trim();
    let target_loader = (loader != LoaderKind::Vanilla).then_some(loader);
    let target_slug = target_loader.map(LoaderKind::slug);

    let mut compatible: Vec<&CurseForgeFile> = candidates
        .iter()
        .filter(|f| {
            let mc_ok = mc_trimmed.is_empty()
                || f.mc_versions()
                    .iter()
                    .any(|v| v.eq_ignore_ascii_case(mc_trimmed));
            let loader_ok = match target_slug {
                None => true,
                Some(slug) => {
                    let fl = f.loaders();
                    fl.is_empty() || fl.iter().any(|l| l.eq_ignore_ascii_case(slug))
                }
            };
            mc_ok && loader_ok
        })
        .collect();

    if compatible.is_empty() {
        return None;
    }

    // 按发布日期降序 → 文件 ID 降序排列
    compatible.sort_by(|a, b| b.file_date.cmp(&a.file_date).then_with(|| b.id.cmp(&a.id)));

    // 优先选择新于当前版本的最新 Release；若无更新的 Release，则允许更新的 Beta/Alpha（与原版保持同级或升级）
    let newer_release = compatible
        .iter()
        .copied()
        .find(|f| f.release_type == 1 && is_curseforge_file_newer(f, current));
    if newer_release.is_some() {
        return newer_release;
    }
    compatible.into_iter().find(|f| {
        f.release_type <= current.release_type.max(2) && is_curseforge_file_newer(f, current)
    })
}

/// 流式分片通过 CurseForge 指纹识别本地 Mod 并检查更新：
/// - 每片 20 个文件算指纹并批量识别；
/// - `latestFiles` 已包含目标版本兼容文件的 Mod 当场立即通过 `on_batch` 回调推送；
/// - 需要额外拉取文件列表的 Mod 并发查询，**每完成 1 个立刻推送 1 个**，实现队列式逐条呈现。
pub async fn check_local_mods_curseforge_updates_streaming<F>(
    client: &reqwest::Client,
    api_key: &str,
    paths: &[PathBuf],
    mc_version: &str,
    loader: LoaderKind,
    mut on_batch: F,
) -> Result<HashMap<PathBuf, LocalModUpdateInfo>>
where
    F: FnMut(HashMap<PathBuf, LocalModUpdateInfo>, usize),
{
    const CHUNK_SIZE: usize = 20;
    if paths.is_empty() {
        return Ok(HashMap::new());
    }

    let mc_filter = (!mc_version.trim().is_empty()).then_some(mc_version.trim().to_string());
    let loader_filter = (loader != LoaderKind::Vanilla).then_some(loader);

    let mut all_results = HashMap::new();
    let mut any_ok = false;
    let mut last_err: Option<CoreError> = None;

    for chunk in paths.chunks(CHUNK_SIZE) {
        let chunk_len = chunk.len();
        let computed = compute_files_curseforge_fingerprints_parallel(chunk.to_vec()).await;
        let mut fp_to_paths: HashMap<u32, Vec<PathBuf>> = HashMap::new();
        let mut fps = Vec::new();
        for (fp, p) in computed {
            let entry = fp_to_paths.entry(fp).or_default();
            if entry.is_empty() {
                fps.push(fp);
            }
            entry.push(p);
        }
        if fps.is_empty() {
            on_batch(HashMap::new(), chunk_len);
            continue;
        }

        let matched = match match_curseforge_fingerprints(client, api_key, &fps).await {
            Ok(m) => {
                any_ok = true;
                m
            }
            Err(err) => {
                last_err = Some(err);
                on_batch(HashMap::new(), chunk_len);
                continue;
            }
        };
        if matched.is_empty() {
            on_batch(HashMap::new(), chunk_len);
            continue;
        }

        let mod_ids: Vec<u64> = matched
            .values()
            .map(|m| m.mod_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let summaries = fetch_curseforge_mods_by_ids(client, api_key, &mod_ids).await;

        let mut immediate_batch = HashMap::new();
        let mut deferred_items: Vec<(
            Vec<PathBuf>,
            CurseForgeFingerprintMatch,
            Option<CurseForgeModSummary>,
        )> = Vec::new();
        let mut matched_paths_count = 0usize;
        let mut deferred_paths_count = 0usize;

        for (fp, m) in matched {
            let Some(file_paths) = fp_to_paths.get(&fp).cloned() else {
                continue;
            };
            matched_paths_count += file_paths.len();
            let summary = summaries.get(&m.mod_id).cloned();

            let has_mc_match_in_latest = m.latest_files.iter().any(|f| {
                let mc_ok = mc_filter
                    .as_deref()
                    .is_none_or(|mc| f.mc_versions().iter().any(|v| v.eq_ignore_ascii_case(mc)));
                let loader_ok = loader_filter.is_none_or(|l| {
                    let fl = f.loaders();
                    fl.is_empty() || fl.iter().any(|s| s.eq_ignore_ascii_case(l.slug()))
                });
                mc_ok && loader_ok
            });

            if has_mc_match_in_latest {
                let project_slug = summary.as_ref().map(|s| s.slug.clone()).unwrap_or_default();
                let project_title = summary
                    .as_ref()
                    .map(|s| s.name.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format_curseforge_version_label(&m.file));
                let icon_url = summary.as_ref().and_then(|s| s.icon_url.clone());
                let latest_target = pick_latest_compatible_curseforge_update(
                    &m.latest_files,
                    &m.file,
                    mc_version,
                    loader,
                )
                .map(|cand| ModUpdateTarget::CurseForge {
                    file: cand.clone(),
                    mod_slug: project_slug.clone(),
                    mod_name: project_title.clone(),
                });
                let cur_label = format_curseforge_version_label(&m.file);
                for file_path in file_paths {
                    let info = LocalModUpdateInfo {
                        file_path: file_path.clone(),
                        source: ModUpdateSource::CurseForge,
                        project_id: m.mod_id.to_string(),
                        project_slug: project_slug.clone(),
                        project_title: project_title.clone(),
                        icon_url: icon_url.clone(),
                        current_version_id: m.file.id.to_string(),
                        current_version_number: cur_label.clone(),
                        latest_version: latest_target.clone(),
                    };
                    all_results.insert(file_path.clone(), info.clone());
                    immediate_batch.insert(file_path, info);
                }
            } else {
                deferred_paths_count += file_paths.len();
                deferred_items.push((file_paths, m, summary));
            }
        }

        // 未命中 CurseForge 的文件 + 已直接确定结果的文件，立刻推送给 UI
        let immediate_done = chunk_len.saturating_sub(deferred_paths_count);
        if !immediate_batch.is_empty() || immediate_done > 0 {
            on_batch(immediate_batch, immediate_done);
        }
        let _ = matched_paths_count;

        // 对需要单独查兼容版本列表的 Mod 并发查询：每完成 1 个立刻推送 1 个
        if !deferred_items.is_empty() {
            let sem = Arc::new(tokio::sync::Semaphore::new(6));
            let mut join_set = tokio::task::JoinSet::new();
            for (file_paths, m, summary) in deferred_items {
                let client = client.clone();
                let api_key = api_key.to_string();
                let mc_opt = mc_filter.clone();
                let mc_ver_owned = mc_version.to_string();
                let sem = Arc::clone(&sem);
                join_set.spawn(async move {
                    let _permit = sem.acquire_owned().await.ok();
                    let extra_files = list_curseforge_mod_files_page(
                        &client,
                        &api_key,
                        m.mod_id,
                        mc_opt.as_deref(),
                        loader_filter,
                        0,
                        20,
                    )
                    .await
                    .map(|(f, _)| f)
                    .unwrap_or_default();

                    let project_slug = summary.as_ref().map(|s| s.slug.clone()).unwrap_or_default();
                    let project_title = summary
                        .as_ref()
                        .map(|s| s.name.clone())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format_curseforge_version_label(&m.file));
                    let icon_url = summary.as_ref().and_then(|s| s.icon_url.clone());

                    let mut all_candidates = m.latest_files;
                    all_candidates.extend(extra_files);
                    let latest_target = pick_latest_compatible_curseforge_update(
                        &all_candidates,
                        &m.file,
                        &mc_ver_owned,
                        loader,
                    )
                    .map(|cand| ModUpdateTarget::CurseForge {
                        file: cand.clone(),
                        mod_slug: project_slug.clone(),
                        mod_name: project_title.clone(),
                    });
                    let cur_label = format_curseforge_version_label(&m.file);
                    let count = file_paths.len();
                    let mut single_batch = HashMap::with_capacity(count);
                    for file_path in file_paths {
                        single_batch.insert(
                            file_path.clone(),
                            LocalModUpdateInfo {
                                file_path,
                                source: ModUpdateSource::CurseForge,
                                project_id: m.mod_id.to_string(),
                                project_slug: project_slug.clone(),
                                project_title: project_title.clone(),
                                icon_url: icon_url.clone(),
                                current_version_id: m.file.id.to_string(),
                                current_version_number: cur_label.clone(),
                                latest_version: latest_target.clone(),
                            },
                        );
                    }
                    (single_batch, count)
                });
            }

            while let Some(res) = join_set.join_next().await {
                if let Ok((single_batch, count)) = res {
                    for (p, info) in &single_batch {
                        all_results.insert(p.clone(), info.clone());
                    }
                    on_batch(single_batch, count);
                }
            }
        }
    }

    if any_ok || last_err.is_none() {
        Ok(all_results)
    } else {
        Err(last_err.unwrap())
    }
}

/// 通过 CurseForge MurmurHash2 指纹批量识别本地 Mod 并检查目标 MC 版本与加载器的最新更新。
pub async fn check_local_mods_curseforge_updates(
    client: &reqwest::Client,
    api_key: &str,
    paths: &[PathBuf],
    mc_version: &str,
    loader: LoaderKind,
) -> Result<HashMap<PathBuf, LocalModUpdateInfo>> {
    check_local_mods_curseforge_updates_streaming(
        client,
        api_key,
        paths,
        mc_version,
        loader,
        |_, _| {},
    )
    .await
}

/// 下载新版 CurseForge Mod 文件并无损替换本地旧文件（完整保留 `.disabled` 启停状态，并按需附加 `[中文名]` 前缀）。
pub async fn apply_local_curseforge_mod_update(
    client: &reqwest::Client,
    old_path: &Path,
    new_file: &CurseForgeFile,
    zh_name: Option<&str>,
    keep_existing_zh_prefix: bool,
) -> Result<PathBuf> {
    let dest = compute_updated_mod_dest_with_zh(
        old_path,
        &new_file.file_name,
        zh_name,
        keep_existing_zh_prefix,
    );
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let primary = new_file.resolved_download_url();
    let edge = build_edge_cdn_url(new_file.id, &new_file.file_name);
    let mut urls = Vec::with_capacity(4);
    if let Some(mcim) = rewrite_cdn_url_to_mcim(&primary) {
        urls.push(mcim);
    }
    urls.push(primary);
    if let Some(mcim_edge) = rewrite_cdn_url_to_mcim(&edge) {
        urls.push(mcim_edge);
    }
    urls.push(edge);

    let mut req = FileDownloadRequest::new(
        format!("curseforge/update/{}", new_file.file_name),
        SourceStrategy::sequential(urls, 1),
        dest.clone(),
    )
    .with_size((new_file.file_length > 0).then_some(new_file.file_length));
    if let Some(sha1) = new_file.sha1.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.with_checksum(Checksum::Sha1(sha1.to_string()));
    }

    DownloadEngine::with_client(client.clone())
        .download_file(&req, None, None)
        .await?;

    // 下载校验成功后再移除旧文件，避免网络失败破坏原有 Mod
    if old_path != dest && old_path.is_file() {
        let _ = tokio::fs::remove_file(old_path).await;
    }

    info!(
        old = %old_path.display(),
        new = %dest.display(),
        file_id = new_file.id,
        "本地 CurseForge Mod 更新替换完成"
    );
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curseforge_loader_mapping_and_edge_cdn_work() {
        assert_eq!(loader_to_curseforge_type(LoaderKind::Forge), Some(1));
        assert_eq!(loader_to_curseforge_type(LoaderKind::Fabric), Some(4));
        assert_eq!(loader_to_curseforge_type(LoaderKind::Quilt), Some(5));
        assert_eq!(loader_to_curseforge_type(LoaderKind::NeoForge), Some(6));
        assert_eq!(loader_to_curseforge_type(LoaderKind::Vanilla), None);

        assert_eq!(
            build_edge_cdn_url(5123456, "jei-1.21.4.jar"),
            "https://edge.forgecdn.net/files/5123/456/jei-1.21.4.jar"
        );

        let file = CurseForgeFile {
            id: 1,
            mod_id: 238222,
            display_name: "jei-1.21.1".into(),
            file_name: "jei-1.21.1.jar".into(),
            file_length: 1024,
            release_type: 1,
            file_date: "2026-01-01T00:00:00Z".into(),
            download_url: None,
            game_versions: vec![
                "Client".into(),
                "NeoForge".into(),
                "Server".into(),
                "1.21.1".into(),
                "Fabric".into(),
            ],
            sha1: None,
            dependencies: vec![
                CurseForgeDependency {
                    mod_id: 306612,
                    relation_type: 3,
                },
                CurseForgeDependency {
                    mod_id: 238222,
                    relation_type: 2,
                },
            ],
        };
        assert_eq!(file.loaders(), vec!["fabric", "neoforge"]);
        assert_eq!(file.mc_versions(), vec!["1.21.1"]);
        assert!(file.dependencies[0].is_required());
        assert!(file.dependencies[1].is_optional());

        let beta_fabric = CurseForgeFile {
            id: 10,
            mod_id: 306612,
            display_name: "fabric-api-beta".into(),
            file_name: "fabric-api-beta.jar".into(),
            file_length: 100,
            release_type: 2,
            file_date: "2026-01-02T00:00:00Z".into(),
            download_url: None,
            game_versions: vec!["1.21.1".into(), "Fabric".into()],
            sha1: None,
            dependencies: Vec::new(),
        };
        let release_fabric = CurseForgeFile {
            id: 11,
            mod_id: 306612,
            display_name: "fabric-api-rel".into(),
            file_name: "fabric-api-rel.jar".into(),
            file_length: 100,
            release_type: 1,
            file_date: "2026-01-01T00:00:00Z".into(),
            download_url: None,
            game_versions: vec!["1.21.1".into(), "Fabric".into()],
            sha1: None,
            dependencies: Vec::new(),
        };
        let candidates = [beta_fabric, release_fabric];
        let picked = pick_best_matching_curseforge_file(
            &candidates,
            &["1.21.1".to_string()],
            Some(LoaderKind::Fabric),
        )
        .expect("应优先选中匹配版本的 Release 文件");
        assert_eq!(picked.id, 11);
    }

    #[test]
    fn curseforge_fingerprint_ignores_whitespace_and_matches_streaming_file() {
        // 验证空白字节（\t \n \r space）会被严格过滤，与无空白版本指纹完全一致
        let clean = b"HelloCurseForgeModJarBytes1234567890!";
        let noisy = b"  Hello\tCurse\r\nForge ModJar\nBytes1234567890! \t";
        let fp_clean = compute_curseforge_fingerprint_bytes(clean);
        let fp_noisy = compute_curseforge_fingerprint_bytes(noisy);
        assert_eq!(fp_clean, fp_noisy);
        assert_ne!(fp_clean, 0);

        // 验证空数据（过滤后长度 0）在 MurmurHash2 seed=1 下返回确定性结果
        assert_eq!(
            compute_curseforge_fingerprint_bytes(b" \t\r\n "),
            compute_curseforge_fingerprint_bytes(b"")
        );

        // 验证跨越 64 KiB 缓冲边界的流式文件指纹与内存切片计算 100% 一致
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("big-mock.jar");
        let mut big = Vec::with_capacity(140_000);
        for i in 0..35_000u32 {
            big.extend_from_slice(&i.to_le_bytes());
            if i % 7 == 0 {
                big.push(b' ');
                big.push(b'\n');
            }
        }
        std::fs::write(&file_path, &big).unwrap();
        assert_eq!(
            compute_curseforge_fingerprint_file(&file_path).unwrap(),
            compute_curseforge_fingerprint_bytes(&big)
        );
    }

    #[test]
    fn curseforge_update_picker_selects_strictly_newer_compatible_release() {
        let current = CurseForgeFile {
            id: 100,
            mod_id: 238222,
            display_name: "jei-1.21.1-neoforge-19.10.0.jar".into(),
            file_name: "jei-1.21.1-neoforge-19.10.0.jar".into(),
            file_length: 1000,
            release_type: 1,
            file_date: "2025-02-01T00:00:00Z".into(),
            download_url: None,
            game_versions: vec!["1.21.1".into(), "NeoForge".into()],
            sha1: None,
            dependencies: Vec::new(),
        };
        let older_same = CurseForgeFile {
            id: 90,
            file_date: "2025-01-01T00:00:00Z".into(),
            ..current.clone()
        };
        let wrong_loader = CurseForgeFile {
            id: 150,
            file_date: "2025-04-01T00:00:00Z".into(),
            game_versions: vec!["1.21.1".into(), "Fabric".into()],
            ..current.clone()
        };
        let newer_rel = CurseForgeFile {
            id: 120,
            display_name: "jei-1.21.1-neoforge-19.21.0.jar".into(),
            file_date: "2025-03-01T00:00:00Z".into(),
            ..current.clone()
        };

        let candidates = [older_same.clone(), wrong_loader.clone(), newer_rel.clone()];
        let picked = pick_latest_compatible_curseforge_update(
            &candidates,
            &current,
            "1.21.1",
            LoaderKind::NeoForge,
        )
        .expect("应选中更新的 NeoForge 1.21.1 版本");
        assert_eq!(picked.id, 120);

        // 仅含旧版或不同加载器版本时，应判定已是最新（返回 None）
        assert!(
            pick_latest_compatible_curseforge_update(
                &[older_same, wrong_loader, current.clone()],
                &current,
                "1.21.1",
                LoaderKind::NeoForge,
            )
            .is_none()
        );
    }
}
