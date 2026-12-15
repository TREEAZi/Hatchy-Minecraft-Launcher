//! CurseForge v1 REST API 封装（MCIM 国内免 Key 镜像优先、800ms 阶梯竞速与 Edge CDN 兜底下载）。
//!
//! 安全说明：
//! - 默认优先请求 MCIM 镜像（`https://mod.mcimirror.top/curseforge/v1`），**无需且不发送 `x-api-key`**；
//! - 客户端严禁硬编码或编译期静态内嵌 CurseForge API Key；
//! - 仅当运行时显式配置了环境变量 `HATCHY_CURSEFORGE_API_KEY`（或自建备用代理 `HATCHY_CURSEFORGE_FALLBACK_URL`）时，
//!   才在 MCIM 超时或异常时自动降级/竞速备用节点并按需附加 `x-api-key`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::download::scheduler::{DownloadScheduler, DownloadTask};
use crate::error::{CoreError, Result};
use crate::loader::LoaderKind;
use crate::platform::mcmod::{McmodDatabase, format_mod_filename_with_zh};
use crate::platform::mod_search::{
    ModSearchPlatform, execute_hedged_request, fetch_json_get, fetch_json_post,
    global_mod_search_service,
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
    debug!(query, offset, total_count, ?origin, "CurseForge 分页模组检索完成");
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
    let fallback_auth = svc.endpoints().resolve_curseforge_fallback_auth(key_override);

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
    let fallback_auth = svc.endpoints().resolve_curseforge_fallback_auth(key_override);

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
    let fallback_auth = svc.endpoints().resolve_curseforge_fallback_auth(key_override);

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
    let fallback_auth = svc.endpoints().resolve_curseforge_fallback_auth(key_override);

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
    let fallback_auth = svc.endpoints().resolve_curseforge_fallback_auth(key_override);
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

    let mut tasks: Vec<DownloadTask> = Vec::new();
    let mut installed_names: Vec<String> = Vec::new();

    // 主模组下载任务
    let root_saved = root_custom_filename
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format_mod_filename_with_zh(root_zh_name, &file.file_name));
    installed_names.push(root_saved.clone());
    tasks.push(DownloadTask {
        name: format!("curseforge/{root_saved}"),
        url: file.resolved_download_url(),
        fallback_url: Some(build_edge_cdn_url(file.id, &file.file_name)),
        dest: dest_dir.join(&root_saved),
        sha1: file.sha1.clone(),
        size: (file.file_length > 0).then_some(file.file_length),
    });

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
            tasks.push(DownloadTask {
                name: format!("curseforge/{saved_name}"),
                url: dep_file.resolved_download_url(),
                fallback_url: Some(build_edge_cdn_url(dep_file.id, &dep_file.file_name)),
                dest: dest_dir.join(&saved_name),
                sha1: dep_file.sha1.clone(),
                size: (dep_file.file_length > 0).then_some(dep_file.file_length),
            });
        }
    }

    DownloadScheduler::new(client.clone(), 8)
        .run(tasks, None)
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
}
