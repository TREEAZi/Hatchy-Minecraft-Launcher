//! Modrinth / CurseForge 双源高速检索服务（MCIM 国内镜像优先 + 800ms 阶梯竞速 + 内存 TTL 缓存）。
//!
//! 架构职责：
//! - 统一管理 MCIM 国内高速镜像（`https://mod.mcimirror.top`）与官方原站端点映射；
//! - 实现单平台 800ms 阶梯延迟竞速（Hedged Request）：主节点慢于 800ms 或提前返回 HTTP 5xx / 429 / 网络错误时，
//!   立即并发向备用/官方节点发起相同请求，谁先返回有效 JSON 结果即采纳并立即 Drop/Cancel 另一未完成 Future；
//! - CurseForge 走 MCIM 镜像时严禁携带硬编码 API Key，仅回退官方源且运行时配置了备用 Key 时按需附加 `x-api-key`；
//! - 强制在服务端参数层面完成游戏版本、加载器与 `limit`/`pageSize`（15–20 条）过滤；
//! - 维护带 10 分钟 TTL 的内存快照缓存，键为 `(平台, 资源类型, 关键词, 游戏版本, 加载器, 页码)`。

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::error::{CoreError, Result};
use crate::loader::LoaderKind;
use crate::platform::curseforge::{
    CurseForgeModHit, loader_to_curseforge_type, parse_curseforge_search_response,
    runtime_curseforge_fallback_api_key,
};
use crate::platform::modrinth::{ModrinthProjectType, ModrinthSearchHit};

/// MCIM 国内高速镜像根域名。
pub const MCIM_MIRROR_ROOT: &str = "https://mod.mcimirror.top";
/// Modrinth MCIM 镜像 API v2 基址。
pub const MCIM_MODRINTH_API_BASE: &str = "https://mod.mcimirror.top/modrinth/v2";
/// Modrinth 官方 API v2 基址。
pub const OFFICIAL_MODRINTH_API_BASE: &str = "https://api.modrinth.com/v2";
/// CurseForge MCIM 镜像 API v1 基址（免 `x-api-key`）。
pub const MCIM_CURSEFORGE_API_BASE: &str = "https://mod.mcimirror.top/curseforge/v1";
/// CurseForge 官方 API v1 基址（仅当运行时配置了备用 Key 或自定义代理时按需降级）。
pub const OFFICIAL_CURSEFORGE_API_BASE: &str = "https://api.curseforge.com/v1";

/// 阶梯延迟竞速默认等待阈值：800ms。
pub const DEFAULT_HEDGE_DELAY: Duration = Duration::from_millis(800);
/// 搜索结果内存快照缓存默认 TTL：10 分钟。
pub const DEFAULT_SEARCH_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
/// 首屏与单页默认检索条数（严格限制在 15–20 条范围内）。
pub const DEFAULT_SEARCH_PAGE_SIZE: usize = 20;
/// 检索每页上限条数。
pub const MAX_SEARCH_PAGE_SIZE: usize = 20;
/// 内存快照缓存最大容量（防止长时间运行无限增长）。
const DEFAULT_MAX_CACHE_ENTRIES: usize = 256;
/// 单次有备用竞速时的 HTTP 请求超时上限（避免死连接长期占用并发槽位）。
const SEARCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// 无可用备用节点时的单源请求超时上限（给公益镜像源留足容忍窗口）。
const SINGLE_SOURCE_REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
/// MCIM 节点被探测到慢于官方源或返回 5xx/429 后，切换为 0ms 立即双源并发竞速的自适应观察窗口（3 分钟）。
const DEFAULT_DEGRADED_WINDOW_SECS: u64 = 180;

/// CurseForge Minecraft 游戏固定 ID。
pub const MINECRAFT_GAME_ID: u32 = 432;
/// CurseForge 模组分类固定 ID。
pub const CURSEFORGE_MODS_CLASS_ID: u32 = 6;

/// 模组检索平台枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModSearchPlatform {
    Modrinth,
    CurseForge,
}

/// 检索结果实际命中的数据源标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchResultOrigin {
    /// 命中 MCIM 国内高速镜像
    McimMirror,
    /// 命中官方/备用兜底源
    Official,
    /// 命中内存 TTL 快照缓存（零网络延迟）
    MemoryCache,
}

/// 阶梯竞速胜出方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HedgeWinner {
    Primary,
    Fallback,
}

/// 双源检索端点配置（默认 MCIM 为主节点、官方原站为备用兜底节点）。
#[derive(Debug, Clone)]
pub struct ModSearchEndpoints {
    pub modrinth_primary_base: String,
    pub modrinth_fallback_base: String,
    pub curseforge_primary_base: String,
    pub curseforge_fallback_base: String,
    /// 可选备用 CurseForge API Key（仅运行时按需配置，绝不硬编码于源码）。
    pub curseforge_fallback_api_key: Option<String>,
    /// 当备用节点为官方源时需携带 `x-api-key`；若配置了免 Key 自建备用代理则可设为 `false`。
    pub curseforge_fallback_requires_key: bool,
}

impl Default for ModSearchEndpoints {
    fn default() -> Self {
        let custom_cf_fallback = std::env::var("HATCHY_CURSEFORGE_FALLBACK_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        let (cf_fallback_base, requires_key) = match custom_cf_fallback {
            Some(proxy_base) => (proxy_base, false),
            None => (OFFICIAL_CURSEFORGE_API_BASE.to_string(), true),
        };
        Self {
            modrinth_primary_base: MCIM_MODRINTH_API_BASE.to_string(),
            modrinth_fallback_base: OFFICIAL_MODRINTH_API_BASE.to_string(),
            curseforge_primary_base: MCIM_CURSEFORGE_API_BASE.to_string(),
            curseforge_fallback_base: cf_fallback_base,
            curseforge_fallback_api_key: runtime_curseforge_fallback_api_key(),
            curseforge_fallback_requires_key: requires_key,
        }
    }
}

impl ModSearchEndpoints {
    /// 拼接 Modrinth 搜索端点完整 URL。
    pub fn modrinth_search_url(&self, primary: bool) -> String {
        let base = if primary {
            self.modrinth_primary_base.as_str()
        } else {
            self.modrinth_fallback_base.as_str()
        };
        format!("{}/search", base.trim_end_matches('/'))
    }

    /// 拼接 CurseForge 搜索端点完整 URL。
    pub fn curseforge_search_url(&self, primary: bool) -> String {
        let base = if primary {
            self.curseforge_primary_base.as_str()
        } else {
            self.curseforge_fallback_base.as_str()
        };
        format!("{}/mods/search", base.trim_end_matches('/'))
    }

    /// 拼接 Modrinth 任意子路径（自动规范化斜杠）。
    pub fn modrinth_url(&self, primary: bool, path: &str) -> String {
        let base = if primary {
            self.modrinth_primary_base.as_str()
        } else {
            self.modrinth_fallback_base.as_str()
        };
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// 拼接 CurseForge 任意子路径（自动规范化斜杠）。
    pub fn curseforge_url(&self, primary: bool, path: &str) -> String {
        let base = if primary {
            self.curseforge_primary_base.as_str()
        } else {
            self.curseforge_fallback_base.as_str()
        };
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// 解析当前请求在回退 CurseForge 备用节点时是否允许发起以及应携带的可选 `x-api-key`。
    pub fn resolve_curseforge_fallback_auth<'a>(
        &'a self,
        override_api_key: Option<&'a str>,
    ) -> Option<Option<&'a str>> {
        let effective_key = override_api_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.curseforge_fallback_api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if self.curseforge_fallback_requires_key {
            effective_key.map(Some)
        } else {
            Some(effective_key)
        }
    }
}

/// 统一检索请求参数模型。
#[derive(Debug, Clone)]
pub struct ModSearchRequest {
    pub platform: ModSearchPlatform,
    pub project_type: ModrinthProjectType,
    pub query: String,
    pub game_version: Option<String>,
    pub loader: Option<LoaderKind>,
    /// 0-based 页码（对应偏移量 `page * page_size`）
    pub page: usize,
    /// 每页条数（自动限制在 `1..=20`，默认 `20`）
    pub page_size: usize,
}

impl ModSearchRequest {
    pub fn modrinth(
        query: impl Into<String>,
        project_type: ModrinthProjectType,
        game_version: Option<String>,
        loader: Option<LoaderKind>,
        page: usize,
    ) -> Self {
        Self {
            platform: ModSearchPlatform::Modrinth,
            project_type,
            query: query.into(),
            game_version,
            loader,
            page,
            page_size: DEFAULT_SEARCH_PAGE_SIZE,
        }
    }

    pub fn curseforge(
        query: impl Into<String>,
        game_version: Option<String>,
        loader: Option<LoaderKind>,
        page: usize,
    ) -> Self {
        Self {
            platform: ModSearchPlatform::CurseForge,
            project_type: ModrinthProjectType::Mod,
            query: query.into(),
            game_version,
            loader,
            page,
            page_size: DEFAULT_SEARCH_PAGE_SIZE,
        }
    }
}

/// 双源归一化模组检索条目模型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NormalizedModHit {
    pub platform: ModSearchPlatform,
    pub id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub author: String,
    pub downloads: u64,
    pub icon_url: Option<String>,
    pub loaders: Vec<String>,
    pub versions: Vec<String>,
    pub categories: Vec<String>,
}

impl From<ModrinthSearchHit> for NormalizedModHit {
    fn from(hit: ModrinthSearchHit) -> Self {
        let loaders = hit
            .categories
            .iter()
            .filter(|c| {
                matches!(
                    c.to_ascii_lowercase().as_str(),
                    "fabric" | "forge" | "neoforge" | "quilt"
                )
            })
            .cloned()
            .collect();
        Self {
            platform: ModSearchPlatform::Modrinth,
            id: hit.project_id,
            slug: hit.slug,
            title: hit.title,
            description: hit.description,
            author: hit.author,
            downloads: hit.downloads,
            icon_url: hit.icon_url,
            loaders,
            versions: hit.versions,
            categories: hit.categories,
        }
    }
}

impl From<CurseForgeModHit> for NormalizedModHit {
    fn from(hit: CurseForgeModHit) -> Self {
        Self {
            platform: ModSearchPlatform::CurseForge,
            id: hit.id.to_string(),
            slug: hit.slug,
            title: hit.name,
            description: hit.summary,
            author: hit.author,
            downloads: hit.download_count,
            icon_url: hit.icon_url,
            loaders: hit.loaders,
            versions: Vec::new(),
            categories: Vec::new(),
        }
    }
}

/// 统一分页检索结果快照。
#[derive(Debug, Clone)]
pub struct ModSearchPage {
    pub hits: Vec<NormalizedModHit>,
    pub total_hits: usize,
    pub page: usize,
    pub page_size: usize,
    pub origin: SearchResultOrigin,
}

/// 内存快照缓存键：`(平台, 资源类型, 关键词, 游戏版本, 加载器, 页码)`。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModSearchCacheKey {
    pub platform: ModSearchPlatform,
    pub project_type: ModrinthProjectType,
    pub query: String,
    pub game_version: Option<String>,
    pub loader: Option<LoaderKind>,
    pub page: usize,
    pub page_size: usize,
}

impl ModSearchCacheKey {
    pub fn new(
        platform: ModSearchPlatform,
        project_type: ModrinthProjectType,
        query: &str,
        game_version: Option<&str>,
        loader: Option<LoaderKind>,
        page: usize,
        page_size: usize,
    ) -> Self {
        let normalized_loader = match (platform, project_type, loader) {
            (
                ModSearchPlatform::Modrinth,
                ModrinthProjectType::ResourcePack | ModrinthProjectType::Shader,
                _,
            ) => None,
            (_, _, Some(LoaderKind::Vanilla)) => None,
            (_, _, other) => other,
        };
        let normalized_type = match platform {
            ModSearchPlatform::Modrinth => project_type,
            ModSearchPlatform::CurseForge => ModrinthProjectType::Mod,
        };
        Self {
            platform,
            project_type: normalized_type,
            query: query.trim().to_ascii_lowercase(),
            game_version: game_version
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase()),
            loader: normalized_loader,
            page,
            page_size,
        }
    }
}

#[derive(Debug, Clone)]
enum CachedPagePayload {
    Modrinth(Vec<ModrinthSearchHit>),
    CurseForge(Vec<CurseForgeModHit>),
}

#[derive(Debug, Clone)]
struct CachedSearchEntry {
    payload: CachedPagePayload,
    total_hits: usize,
    expires_at: Instant,
}

#[derive(Debug, Deserialize)]
struct ModrinthSearchResponseRaw {
    #[serde(default)]
    hits: Vec<ModrinthSearchHit>,
    #[serde(default)]
    total_hits: usize,
}

/// 构造 Modrinth 服务端过滤 `facets` 二维数组（严格在服务端完成资源类型、MC 版本与加载器过滤）。
pub fn build_modrinth_facets(
    project_type: ModrinthProjectType,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
) -> Vec<Vec<String>> {
    let mut facets: Vec<Vec<String>> =
        vec![vec![format!("project_type:{}", project_type.as_str())]];

    if let Some(ver) = mc_version.map(str::trim).filter(|s| !s.is_empty()) {
        facets.push(vec![format!("versions:{ver}")]);
    }
    if matches!(
        project_type,
        ModrinthProjectType::Mod | ModrinthProjectType::Modpack
    ) && let Some(l) = loader
        && l != LoaderKind::Vanilla
    {
        facets.push(vec![format!("categories:{}", l.slug())]);
    }
    facets
}

/// 构造 Modrinth 搜索端点查询参数（首屏/单页 `limit` 严格限制在 `1..=20`）。
///
/// 当关键词为空时省略 `query` 参数，让上游与镜像 CDN 直接命中无关键词热门列表公共缓存。
pub fn build_modrinth_search_params(
    query: &str,
    project_type: ModrinthProjectType,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
    offset: usize,
    limit: usize,
) -> Result<Vec<(String, String)>> {
    let facets = build_modrinth_facets(project_type, mc_version, loader);
    let facets_json = serde_json::to_string(&facets)?;
    let clamped_limit = limit.clamp(1, MAX_SEARCH_PAGE_SIZE);
    let mut params = Vec::with_capacity(4);
    let trimmed = query.trim();
    if !trimmed.is_empty() {
        params.push(("query".to_string(), trimmed.to_string()));
    }
    params.push(("facets".to_string(), facets_json));
    params.push(("offset".to_string(), offset.to_string()));
    params.push(("limit".to_string(), clamped_limit.to_string()));
    Ok(params)
}

/// 构造 CurseForge 搜索端点查询参数（服务端强制 `gameId=432`、`classId=6`，单页 `pageSize` 严格限制 `1..=20`）。
pub fn build_curseforge_search_params(
    query: &str,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
    offset: usize,
    limit: usize,
) -> Vec<(String, String)> {
    let clamped_size = limit
        .clamp(1, MAX_SEARCH_PAGE_SIZE)
        .min(10_000usize.saturating_sub(offset).max(1));
    let mut params: Vec<(String, String)> = vec![
        ("gameId".to_string(), MINECRAFT_GAME_ID.to_string()),
        ("classId".to_string(), CURSEFORGE_MODS_CLASS_ID.to_string()),
        ("sortField".to_string(), "2".to_string()),
        ("sortOrder".to_string(), "desc".to_string()),
        ("index".to_string(), offset.to_string()),
        ("pageSize".to_string(), clamped_size.to_string()),
    ];
    let q = query.trim();
    if !q.is_empty() {
        params.push(("searchFilter".to_string(), q.to_string()));
    }
    if let Some(mc) = mc_version.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("gameVersion".to_string(), mc.to_string()));
    }
    if let Some(lt) = loader.and_then(loader_to_curseforge_type) {
        params.push(("modLoaderType".to_string(), lt.to_string()));
    }
    params
}

/// 通用阶梯延迟竞速原语（Hedged Request）：
///
/// - 优先等待 `primary_fut`；
/// - 若 `hedge_delay` 为 `Duration::ZERO`（自适应快通道模式），主备立即同时并发竞速，谁先返回有效结果即采纳并 Drop 另一方；
/// - 若 `primary_fut` 在 `hedge_delay`（默认 800ms）内成功返回，直接采纳并永不触发备用节点；
/// - 若 `primary_fut` 提前返回错误（如 HTTP 5xx / 429 / 断连 / 非法 JSON），立即触发备用节点而不空等；
/// - 若超过 `hedge_delay` 仍未返回，立即并发启动备用节点，谁先返回 `Ok` 即采纳并自动 Drop/Cancel 另一未完成 Future。
pub async fn execute_hedged_request<T, E, PFut, FFut, FFactory>(
    primary_fut: PFut,
    fallback_factory: Option<FFactory>,
    hedge_delay: Duration,
) -> std::result::Result<(T, HedgeWinner), E>
where
    PFut: Future<Output = std::result::Result<T, E>>,
    FFut: Future<Output = std::result::Result<T, E>>,
    FFactory: FnOnce() -> FFut,
{
    let Some(make_fallback) = fallback_factory else {
        return primary_fut.await.map(|val| (val, HedgeWinner::Primary));
    };

    tokio::pin!(primary_fut);

    if !hedge_delay.is_zero() {
        let timer = tokio::time::sleep(hedge_delay);
        tokio::pin!(timer);

        // 阶段 1：优先等待主节点（最多等待 hedge_delay）
        let primary_early_err: Option<E> = tokio::select! {
            biased;
            res = &mut primary_fut => match res {
                Ok(val) => return Ok((val, HedgeWinner::Primary)),
                Err(err) => Some(err),
            },
            () = &mut timer => None,
        };

        // 主节点在阈值内提前失败（如 5xx / 429 / 网络失败）：立刻降级到备用节点
        if let Some(p_err) = primary_early_err {
            return match make_fallback().await {
                Ok(val) => Ok((val, HedgeWinner::Fallback)),
                Err(_) => Err(p_err),
            };
        }
    }

    // 阶段 2：主节点慢于阈值或处于 0ms 自适应并发模式，立即并发发起备用节点竞速；谁先返回有效结果即 Drop 另一方
    let fallback_fut = make_fallback();
    tokio::pin!(fallback_fut);

    enum FirstDone<T, E> {
        Primary(std::result::Result<T, E>),
        Fallback(std::result::Result<T, E>),
    }

    let first = tokio::select! {
        res = &mut primary_fut => FirstDone::Primary(res),
        res = &mut fallback_fut => FirstDone::Fallback(res),
    };

    match first {
        FirstDone::Primary(Ok(val)) => Ok((val, HedgeWinner::Primary)),
        FirstDone::Fallback(Ok(val)) => Ok((val, HedgeWinner::Fallback)),
        FirstDone::Primary(Err(p_err)) => match fallback_fut.await {
            Ok(val) => Ok((val, HedgeWinner::Fallback)),
            Err(_) => Err(p_err),
        },
        FirstDone::Fallback(Err(f_err)) => match primary_fut.await {
            Ok(val) => Ok((val, HedgeWinner::Primary)),
            Err(_) => Err(f_err),
        },
    }
}

/// 发送单次 GET 请求并解析 JSON（自动校验非 2xx、HTTP 429 / 5xx 并反序列化为目标类型）。
pub(crate) async fn fetch_json_get<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    query: &[(String, String)],
    api_key: Option<&str>,
) -> Result<T> {
    fetch_json_get_with_timeout(client, url, query, api_key, SEARCH_REQUEST_TIMEOUT).await
}

pub(crate) async fn fetch_json_get_with_timeout<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    query: &[(String, String)],
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<T> {
    let mut req = client
        .get(url)
        .timeout(timeout)
        .header("Accept", "application/json");
    if !query.is_empty() {
        req = req.query(query);
    }
    if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("x-api-key", key);
    }

    let resp = req.send().await?;
    let status = resp.status();
    if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(CoreError::Loader(format!(
            "上游服务繁忙或限流（HTTP {status}）"
        )));
    }
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::UNAUTHORIZED {
        let body = resp.text().await.unwrap_or_default();
        let detail = body.trim();
        let suffix = if detail.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {detail}")
        };
        return Err(CoreError::Loader(format!("接口鉴权未通过（{suffix}）")));
    }

    let parsed = resp.error_for_status()?.json::<T>().await?;
    Ok(parsed)
}

/// 发送单次 POST JSON 请求并解析响应 JSON（供批量查询项目/文件元数据复用 MCIM 镜像与阶梯竞速）。
pub(crate) async fn fetch_json_post<B: Serialize, T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    body: &B,
    api_key: Option<&str>,
) -> Result<T> {
    let mut req = client
        .post(url)
        .timeout(SEARCH_REQUEST_TIMEOUT)
        .header("Accept", "application/json")
        .json(body);
    if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("x-api-key", key);
    }

    let resp = req.send().await?;
    let status = resp.status();
    if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(CoreError::Loader(format!(
            "上游服务繁忙或限流（HTTP {status}）"
        )));
    }
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(CoreError::Loader(format!(
            "接口鉴权未通过（HTTP {status}）"
        )));
    }

    let parsed = resp.error_for_status()?.json::<T>().await?;
    Ok(parsed)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Modrinth / CurseForge 统一高速检索服务（线程安全、可进程级单例复用）。
pub struct ModSearchService {
    endpoints: ModSearchEndpoints,
    hedge_delay: Duration,
    cache_ttl: Duration,
    max_cache_entries: usize,
    degraded_window_secs: u64,
    /// 记录各平台 MCIM 主镜像最近一次降级/落败的 Unix 秒级时间戳（`0` 表示健康，非零且在窗口内则直接 0ms 并发竞速）。
    modrinth_mcim_degraded_until: AtomicU64,
    curseforge_mcim_degraded_until: AtomicU64,
    cache: RwLock<HashMap<ModSearchCacheKey, CachedSearchEntry>>,
}

impl Default for ModSearchService {
    fn default() -> Self {
        Self::new(
            ModSearchEndpoints::default(),
            DEFAULT_HEDGE_DELAY,
            DEFAULT_SEARCH_CACHE_TTL,
        )
    }
}

impl ModSearchService {
    /// 按自定义端点、阶梯竞速阈值与缓存 TTL 创建检索服务实例。
    pub fn new(endpoints: ModSearchEndpoints, hedge_delay: Duration, cache_ttl: Duration) -> Self {
        Self {
            endpoints,
            hedge_delay,
            cache_ttl,
            max_cache_entries: DEFAULT_MAX_CACHE_ENTRIES,
            degraded_window_secs: DEFAULT_DEGRADED_WINDOW_SECS,
            modrinth_mcim_degraded_until: AtomicU64::new(0),
            curseforge_mcim_degraded_until: AtomicU64::new(0),
            cache: RwLock::new(HashMap::new()),
        }
    }

    /// 获取当前生效的端点配置。
    pub fn endpoints(&self) -> &ModSearchEndpoints {
        &self.endpoints
    }

    /// 获取阶梯竞速基础延迟阈值。
    pub fn hedge_delay(&self) -> Duration {
        self.hedge_delay
    }

    /// 计算指定平台当前生效的自适应阶梯延迟：
    /// - 主镜像健康时返回 `self.hedge_delay`（默认 800ms）；
    /// - 主镜像近期发生 5xx/429 或被官方源竞速反超时，在观察窗内自动降为 `0ms`（主备同时并发竞速，消除重复白等）。
    pub fn effective_hedge_delay(&self, platform: ModSearchPlatform) -> Duration {
        let slot = match platform {
            ModSearchPlatform::Modrinth => &self.modrinth_mcim_degraded_until,
            ModSearchPlatform::CurseForge => &self.curseforge_mcim_degraded_until,
        };
        let until = slot.load(Ordering::Relaxed);
        if until > 0 && now_unix_secs() < until {
            Duration::ZERO
        } else {
            self.hedge_delay
        }
    }

    /// 根据本次阶梯竞速胜出结果动态更新 MCIM 主镜像健康度：
    /// - 官方备用源胜出 → 标记主镜像进入观察窗（后续请求 0ms 并发竞速，立即提速）；
    /// - MCIM 主镜像胜出 → 立即恢复健康态（重新享受 MCIM 优先，零额外官方请求）。
    pub fn record_hedge_winner(&self, platform: ModSearchPlatform, winner: HedgeWinner) {
        let slot = match platform {
            ModSearchPlatform::Modrinth => &self.modrinth_mcim_degraded_until,
            ModSearchPlatform::CurseForge => &self.curseforge_mcim_degraded_until,
        };
        match winner {
            HedgeWinner::Primary => {
                slot.store(0, Ordering::Relaxed);
            }
            HedgeWinner::Fallback => {
                let until = now_unix_secs().saturating_add(self.degraded_window_secs);
                slot.store(until, Ordering::Relaxed);
            }
        }
    }

    /// 清空全部内存快照缓存。
    pub fn clear_cache(&self) {
        if let Ok(mut guard) = self.cache.write() {
            guard.clear();
        }
    }

    /// 返回当前内存中未过期缓存条目数量。
    pub fn cache_len(&self) -> usize {
        let now = Instant::now();
        self.cache
            .read()
            .map(|g| g.values().filter(|entry| entry.expires_at > now).count())
            .unwrap_or(0)
    }

    fn get_cached(&self, key: &ModSearchCacheKey) -> Option<(CachedPagePayload, usize)> {
        let now = Instant::now();
        let guard = self.cache.read().ok()?;
        let entry = guard.get(key)?;
        if entry.expires_at > now {
            Some((entry.payload.clone(), entry.total_hits))
        } else {
            None
        }
    }

    fn insert_cache(&self, key: ModSearchCacheKey, payload: CachedPagePayload, total_hits: usize) {
        if self.cache_ttl.is_zero() || self.max_cache_entries == 0 {
            return;
        }
        let now = Instant::now();
        let Ok(mut guard) = self.cache.write() else {
            return;
        };
        guard.retain(|_, entry| entry.expires_at > now);
        if guard.len() >= self.max_cache_entries && !guard.contains_key(&key) {
            // 淘汰最早过期的条目，控制常驻内存占用
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            key,
            CachedSearchEntry {
                payload,
                total_hits,
                expires_at: now + self.cache_ttl,
            },
        );
    }

    /// 双源统一归一化检索入口（带内存 TTL 缓存与 MCIM 800ms 阶梯竞速）。
    pub async fn search(
        &self,
        client: &reqwest::Client,
        request: &ModSearchRequest,
    ) -> Result<ModSearchPage> {
        let page_size = request.page_size.clamp(1, MAX_SEARCH_PAGE_SIZE);
        let offset = request.page.saturating_mul(page_size);
        match request.platform {
            ModSearchPlatform::Modrinth => {
                let (hits, total_hits, origin) = self
                    .search_modrinth_page(
                        client,
                        &request.query,
                        request.project_type,
                        request.game_version.as_deref(),
                        request.loader,
                        offset,
                        page_size,
                    )
                    .await?;
                Ok(ModSearchPage {
                    hits: hits.into_iter().map(NormalizedModHit::from).collect(),
                    total_hits,
                    page: request.page,
                    page_size,
                    origin,
                })
            }
            ModSearchPlatform::CurseForge => {
                let (hits, total_hits, origin) = self
                    .search_curseforge_page(
                        client,
                        None,
                        &request.query,
                        request.game_version.as_deref(),
                        request.loader,
                        offset,
                        page_size,
                    )
                    .await?;
                Ok(ModSearchPage {
                    hits: hits.into_iter().map(NormalizedModHit::from).collect(),
                    total_hits,
                    page: request.page,
                    page_size,
                    origin,
                })
            }
        }
    }

    /// 分页检索 Modrinth（MCIM 主镜像 + 800ms 阶梯竞速官方源 + 10 分钟内存 TTL 缓存）。
    #[allow(clippy::too_many_arguments)]
    pub async fn search_modrinth_page(
        &self,
        client: &reqwest::Client,
        query: &str,
        project_type: ModrinthProjectType,
        mc_version: Option<&str>,
        loader: Option<LoaderKind>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<ModrinthSearchHit>, usize, SearchResultOrigin)> {
        let page_size = limit.clamp(1, MAX_SEARCH_PAGE_SIZE);
        let page = offset / page_size;
        let cache_key = ModSearchCacheKey::new(
            ModSearchPlatform::Modrinth,
            project_type,
            query,
            mc_version,
            loader,
            page,
            page_size,
        );
        if let Some((CachedPagePayload::Modrinth(hits), total_hits)) = self.get_cached(&cache_key) {
            debug!(query, page, "Modrinth 搜索命中内存 TTL 快照缓存");
            return Ok((hits, total_hits, SearchResultOrigin::MemoryCache));
        }

        let params = build_modrinth_search_params(
            query,
            project_type,
            mc_version,
            loader,
            offset,
            page_size,
        )?;
        let primary_url = self.endpoints.modrinth_search_url(true);
        let fallback_url = self.endpoints.modrinth_search_url(false);

        debug!(
            query = query.trim(),
            offset,
            page_size,
            primary = %primary_url,
            "发起 Modrinth MCIM 阶梯竞速检索"
        );

        let effective_delay = self.effective_hedge_delay(ModSearchPlatform::Modrinth);
        let primary_fut =
            fetch_json_get::<ModrinthSearchResponseRaw>(client, &primary_url, &params, None);
        let fallback_factory = Some(|| {
            debug!(
                fallback = %fallback_url,
                delay_ms = effective_delay.as_millis(),
                "触发 Modrinth 官方节点并发竞速"
            );
            fetch_json_get::<ModrinthSearchResponseRaw>(client, &fallback_url, &params, None)
        });

        let (parsed, winner) =
            execute_hedged_request(primary_fut, fallback_factory, effective_delay).await?;
        self.record_hedge_winner(ModSearchPlatform::Modrinth, winner);
        let origin = match winner {
            HedgeWinner::Primary => SearchResultOrigin::McimMirror,
            HedgeWinner::Fallback => {
                warn!(
                    query = query.trim(),
                    "Modrinth 检索由官方兜底节点胜出（已开启 0ms 自适应双源竞速）"
                );
                SearchResultOrigin::Official
            }
        };

        self.insert_cache(
            cache_key,
            CachedPagePayload::Modrinth(parsed.hits.clone()),
            parsed.total_hits,
        );
        Ok((parsed.hits, parsed.total_hits, origin))
    }

    /// 分页检索 CurseForge（MCIM 免 Key 主镜像 + 按需 800ms 阶梯竞速备用/官方源 + 10 分钟内存 TTL 缓存）。
    #[allow(clippy::too_many_arguments)]
    pub async fn search_curseforge_page(
        &self,
        client: &reqwest::Client,
        fallback_api_key_override: Option<&str>,
        query: &str,
        mc_version: Option<&str>,
        loader: Option<LoaderKind>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<CurseForgeModHit>, usize, SearchResultOrigin)> {
        if offset >= 10_000 {
            return Ok((Vec::new(), 10_000, SearchResultOrigin::McimMirror));
        }
        let page_size = limit.clamp(1, MAX_SEARCH_PAGE_SIZE).min(10_000 - offset);
        let page = offset / page_size;
        let cache_key = ModSearchCacheKey::new(
            ModSearchPlatform::CurseForge,
            ModrinthProjectType::Mod,
            query,
            mc_version,
            loader,
            page,
            page_size,
        );
        if let Some((CachedPagePayload::CurseForge(hits), total_count)) =
            self.get_cached(&cache_key)
        {
            debug!(query, page, "CurseForge 搜索命中内存 TTL 快照缓存");
            return Ok((hits, total_count, SearchResultOrigin::MemoryCache));
        }

        let params = build_curseforge_search_params(query, mc_version, loader, offset, page_size);
        let primary_url = self.endpoints.curseforge_search_url(true);
        let fallback_url = self.endpoints.curseforge_search_url(false);
        let fallback_auth = self
            .endpoints
            .resolve_curseforge_fallback_auth(fallback_api_key_override);

        debug!(
            query = query.trim(),
            offset,
            page_size,
            primary = %primary_url,
            has_fallback = fallback_auth.is_some(),
            "发起 CurseForge MCIM 免 Key 阶梯竞速检索"
        );

        // 主节点（MCIM 镜像）严禁附加 x-api-key；无备用节点时放宽超时并对偶发 522 自动重试一次
        let params_ref: &[(String, String)] = &params;
        let fallback_url_ref = fallback_url.as_str();
        let has_fallback = fallback_auth.is_some();
        let effective_delay = self.effective_hedge_delay(ModSearchPlatform::CurseForge);
        let primary_timeout = if has_fallback {
            SEARCH_REQUEST_TIMEOUT
        } else {
            SINGLE_SOURCE_REQUEST_TIMEOUT
        };
        let primary_fut = async {
            match fetch_json_get_with_timeout::<serde_json::Value>(
                client,
                &primary_url,
                params_ref,
                None,
                primary_timeout,
            )
            .await
            {
                Ok(v) => Ok(v),
                Err(first_err) if !has_fallback => {
                    warn!(error = %first_err, "MCIM CurseForge 检索失败，正在进行一次快速重试");
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    fetch_json_get_with_timeout::<serde_json::Value>(
                        client,
                        &primary_url,
                        params_ref,
                        None,
                        primary_timeout,
                    )
                    .await
                }
                Err(err) => Err(err),
            }
        };
        let fallback_factory = fallback_auth.map(|opt_key| {
            let key_owned = opt_key.map(str::to_string);
            move || {
                debug!(
                    fallback = %fallback_url_ref,
                    has_key = key_owned.is_some(),
                    delay_ms = effective_delay.as_millis(),
                    "触发 CurseForge 备用节点并发竞速"
                );
                async move {
                    fetch_json_get::<serde_json::Value>(
                        client,
                        fallback_url_ref,
                        params_ref,
                        key_owned.as_deref(),
                    )
                    .await
                }
            }
        });

        let (raw_json, winner) =
            execute_hedged_request(primary_fut, fallback_factory, effective_delay).await?;
        if has_fallback {
            self.record_hedge_winner(ModSearchPlatform::CurseForge, winner);
        }
        let (hits, total_count) = parse_curseforge_search_response(raw_json)?;
        let origin = match winner {
            HedgeWinner::Primary => SearchResultOrigin::McimMirror,
            HedgeWinner::Fallback => {
                warn!(
                    query = query.trim(),
                    "CurseForge 检索由备用/官方兜底节点胜出"
                );
                SearchResultOrigin::Official
            }
        };

        self.insert_cache(
            cache_key,
            CachedPagePayload::CurseForge(hits.clone()),
            total_count,
        );
        Ok((hits, total_count, origin))
    }
}

/// 进程级全局共享 `ModSearchService` 单例（复用跨页面与跨搜索的内存 TTL 快照缓存）。
static GLOBAL_MOD_SEARCH_SERVICE: OnceLock<ModSearchService> = OnceLock::new();

/// 返回进程级全局 `ModSearchService` 单例引用。
pub fn global_mod_search_service() -> &'static ModSearchService {
    GLOBAL_MOD_SEARCH_SERVICE.get_or_init(ModSearchService::default)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn mcim_endpoint_urls_and_default_routing_are_exact() {
        let ep = ModSearchEndpoints {
            curseforge_fallback_base: OFFICIAL_CURSEFORGE_API_BASE.to_string(),
            curseforge_fallback_api_key: None,
            curseforge_fallback_requires_key: true,
            ..ModSearchEndpoints::default()
        };
        assert_eq!(
            ep.modrinth_search_url(true),
            "https://mod.mcimirror.top/modrinth/v2/search"
        );
        assert_eq!(
            ep.modrinth_search_url(false),
            "https://api.modrinth.com/v2/search"
        );
        assert_eq!(
            ep.curseforge_search_url(true),
            "https://mod.mcimirror.top/curseforge/v1/mods/search"
        );
        assert_eq!(
            ep.curseforge_search_url(false),
            "https://api.curseforge.com/v1/mods/search"
        );
        // 未配置备用官方 Key 时不发起官方源请求
        assert!(ep.resolve_curseforge_fallback_auth(None).is_none());
        // 显式提供运行时备用 Key 时才允许附加 x-api-key
        assert_eq!(
            ep.resolve_curseforge_fallback_auth(Some("test-fallback-key")),
            Some(Some("test-fallback-key"))
        );
    }

    #[test]
    fn modrinth_facets_and_curseforge_params_map_correctly() {
        let facets = build_modrinth_facets(
            ModrinthProjectType::Mod,
            Some("1.21.4"),
            Some(LoaderKind::Fabric),
        );
        assert_eq!(
            facets,
            vec![
                vec!["project_type:mod".to_string()],
                vec!["versions:1.21.4".to_string()],
                vec!["categories:fabric".to_string()],
            ]
        );

        // Vanilla 不追加 loader category，资源包/光影也不追加 loader category
        let rp_facets = build_modrinth_facets(
            ModrinthProjectType::ResourcePack,
            Some("1.20.1"),
            Some(LoaderKind::Forge),
        );
        assert_eq!(
            rp_facets,
            vec![
                vec!["project_type:resourcepack".to_string()],
                vec!["versions:1.20.1".to_string()],
            ]
        );

        let mr_params = build_modrinth_search_params(
            "  sodium ",
            ModrinthProjectType::Mod,
            Some("1.21.4"),
            Some(LoaderKind::Fabric),
            20,
            50, // 超出上限应强制裁剪为 20
        )
        .expect("参数构造应成功");
        let mr_map: HashMap<String, String> = mr_params.into_iter().collect();
        assert_eq!(mr_map.get("query").map(String::as_str), Some("sodium"));
        assert_eq!(
            mr_map.get("facets").map(String::as_str),
            Some(r#"[["project_type:mod"],["versions:1.21.4"],["categories:fabric"]]"#)
        );
        assert_eq!(mr_map.get("offset").map(String::as_str), Some("20"));
        assert_eq!(mr_map.get("limit").map(String::as_str), Some("20"));

        // 空关键词时应省略 query 参数，避免影响镜像/CDN 公共热门缓存命中率
        let empty_q_params =
            build_modrinth_search_params("   ", ModrinthProjectType::Shader, None, None, 0, 20)
                .expect("空关键词参数构造应成功");
        let empty_q_map: HashMap<String, String> = empty_q_params.into_iter().collect();
        assert!(!empty_q_map.contains_key("query"));
        assert_eq!(
            empty_q_map.get("facets").map(String::as_str),
            Some(r#"[["project_type:shader"]]"#)
        );

        let cf_params = build_curseforge_search_params(
            "  create  ",
            Some("1.20.1"),
            Some(LoaderKind::NeoForge),
            0,
            100, // 应强制裁剪至 20
        );
        let cf_map: HashMap<String, String> = cf_params.into_iter().collect();
        assert_eq!(cf_map.get("gameId").map(String::as_str), Some("432"));
        assert_eq!(cf_map.get("classId").map(String::as_str), Some("6"));
        assert_eq!(
            cf_map.get("searchFilter").map(String::as_str),
            Some("create")
        );
        assert_eq!(
            cf_map.get("gameVersion").map(String::as_str),
            Some("1.20.1")
        );
        assert_eq!(cf_map.get("modLoaderType").map(String::as_str), Some("6"));
        assert_eq!(cf_map.get("index").map(String::as_str), Some("0"));
        assert_eq!(cf_map.get("pageSize").map(String::as_str), Some("20"));
    }

    #[tokio::test]
    async fn hedged_request_triggers_fallback_after_800ms_and_cancels_slow_primary() {
        let primary_dropped = Arc::new(AtomicBool::new(false));
        let fallback_called = Arc::new(AtomicBool::new(false));

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let start = Instant::now();
        let primary_dropped_ref = Arc::clone(&primary_dropped);
        let primary_fut = async move {
            let _flag = DropFlag(primary_dropped_ref);
            // 模拟主节点卡死 3 秒（远超 800ms）
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok::<&'static str, &'static str>("primary-slow")
        };

        let fallback_called_ref = Arc::clone(&fallback_called);
        let (value, winner) = execute_hedged_request(
            primary_fut,
            Some(move || async move {
                fallback_called_ref.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                Ok::<&'static str, &'static str>("fallback-fast")
            }),
            DEFAULT_HEDGE_DELAY,
        )
        .await
        .expect("备用节点应胜出并返回");

        let elapsed = start.elapsed();
        assert_eq!(value, "fallback-fast");
        assert_eq!(winner, HedgeWinner::Fallback);
        assert!(fallback_called.load(Ordering::SeqCst));
        assert!(
            primary_dropped.load(Ordering::SeqCst),
            "备用节点胜出后，未完成的主节点 Future 应被立即 Drop/Cancel"
        );
        assert!(
            elapsed >= Duration::from_millis(780) && elapsed < Duration::from_millis(2000),
            "应在 800ms 阶梯阈值触发后迅速完成，实际耗时: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn hedged_request_skips_fallback_when_primary_is_fast() {
        let fallback_called = Arc::new(AtomicBool::new(false));
        let fallback_called_ref = Arc::clone(&fallback_called);

        let (value, winner) = execute_hedged_request(
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok::<&'static str, &'static str>("mcim-fast")
            },
            Some(move || async move {
                fallback_called_ref.store(true, Ordering::SeqCst);
                Ok::<&'static str, &'static str>("official")
            }),
            DEFAULT_HEDGE_DELAY,
        )
        .await
        .expect("主节点快速返回应直接成功");

        assert_eq!(value, "mcim-fast");
        assert_eq!(winner, HedgeWinner::Primary);
        assert!(
            !fallback_called.load(Ordering::SeqCst),
            "主节点在 800ms 内成功返回时不应触发备用节点"
        );
    }

    #[tokio::test]
    async fn hedged_request_fails_over_immediately_on_primary_error() {
        let start = Instant::now();
        let (value, winner) = execute_hedged_request(
            async { Err::<&'static str, &'static str>("HTTP 502") },
            Some(|| async { Ok::<&'static str, &'static str>("official-recovered") }),
            DEFAULT_HEDGE_DELAY,
        )
        .await
        .expect("主节点报错时应立即切换备用节点");

        assert_eq!(value, "official-recovered");
        assert_eq!(winner, HedgeWinner::Fallback);
        assert!(
            start.elapsed() < Duration::from_millis(300),
            "主节点返回 5xx/429 时不应傻等 800ms 才降级"
        );
    }

    /// 启动一次性/多请求本地 HTTP 测试服务，记录请求数与请求头并按配置延迟响应 JSON。
    async fn spawn_mock_json_server(
        delay: Duration,
        status_line: &'static str,
        body: String,
    ) -> (
        String,
        Arc<AtomicUsize>,
        Arc<RwLock<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定本地测试端口失败");
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let raw_requests = Arc::new(RwLock::new(Vec::new()));

        let hits_clone = Arc::clone(&hits);
        let reqs_clone = Arc::clone(&raw_requests);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_inner = Arc::clone(&hits_clone);
                let reqs_inner = Arc::clone(&reqs_clone);
                let body_inner = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
                    hits_inner.fetch_add(1, Ordering::SeqCst);
                    if let Ok(mut guard) = reqs_inner.write() {
                        guard.push(req_text);
                    }
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body_inner.len(),
                        body_inner
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (format!("http://{addr}"), hits, raw_requests, handle)
    }

    #[tokio::test]
    async fn mod_search_service_hedges_over_http_and_hits_memory_ttl_cache() {
        let slow_primary_body = serde_json::json!({
            "data": [{
                "id": 100,
                "slug": "from-slow-mcim",
                "name": "Slow MCIM",
                "summary": "should lose race",
                "downloadCount": 1,
                "authors": [{"name": "MCIM"}],
                "latestFilesIndexes": [],
                "latestFiles": []
            }],
            "pagination": {"totalCount": 1}
        })
        .to_string();
        let fast_fallback_body = serde_json::json!({
            "data": [{
                "id": 238222,
                "slug": "jei",
                "name": "Just Enough Items (JEI)",
                "summary": "View Items and Recipes",
                "downloadCount": 250000000,
                "authors": [{"name": "mezz"}],
                "latestFilesIndexes": [{"modLoader": 4}],
                "latestFiles": []
            }],
            "pagination": {"totalCount": 1}
        })
        .to_string();

        // 主节点模拟 2500ms 卡顿，备用节点 30ms 极速响应
        let (primary_base, primary_hits, primary_reqs, h1) = spawn_mock_json_server(
            Duration::from_millis(2500),
            "HTTP/1.1 200 OK",
            slow_primary_body,
        )
        .await;
        let (fallback_base, fallback_hits, fallback_reqs, h2) = spawn_mock_json_server(
            Duration::from_millis(30),
            "HTTP/1.1 200 OK",
            fast_fallback_body,
        )
        .await;

        let service = ModSearchService::new(
            ModSearchEndpoints {
                modrinth_primary_base: primary_base.clone(),
                modrinth_fallback_base: fallback_base.clone(),
                curseforge_primary_base: primary_base,
                curseforge_fallback_base: fallback_base,
                curseforge_fallback_api_key: Some("secret-fallback-only-key".to_string()),
                curseforge_fallback_requires_key: true,
            },
            DEFAULT_HEDGE_DELAY,
            Duration::from_secs(600),
        );
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let req = ModSearchRequest::curseforge(
            "jei",
            Some("1.21.4".to_string()),
            Some(LoaderKind::Fabric),
            0,
        );
        let page = service
            .search(&client, &req)
            .await
            .expect("阶梯竞速应通过备用节点成功返回");
        assert_eq!(page.origin, SearchResultOrigin::Official);
        assert_eq!(page.hits.len(), 1);
        assert_eq!(page.hits[0].slug, "jei");
        assert_eq!(page.hits[0].loaders, vec!["fabric"]);
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 1);

        // 校验：主节点（MCIM）绝不携带 x-api-key；备用官方节点按需携带 x-api-key
        let p_req = primary_reqs
            .read()
            .unwrap()
            .first()
            .cloned()
            .unwrap_or_default();
        assert!(
            !p_req.to_ascii_lowercase().contains("x-api-key"),
            "MCIM 主节点请求严禁携带 x-api-key，实际请求:\n{p_req}"
        );
        assert!(
            p_req.contains("gameId=432")
                && p_req.contains("classId=6")
                && p_req.contains("pageSize=20")
        );

        let f_req = fallback_reqs
            .read()
            .unwrap()
            .first()
            .cloned()
            .unwrap_or_default();
        assert!(
            f_req
                .to_ascii_lowercase()
                .contains("x-api-key: secret-fallback-only-key"),
            "官方备用节点应按需携带 x-api-key，实际请求:\n{f_req}"
        );

        // 二次相同查询应直接命中 10 分钟内存 TTL 缓存（零网络请求）
        let cached_page = service
            .search(&client, &req)
            .await
            .expect("第二次检索应直接命中内存缓存");
        assert_eq!(cached_page.origin, SearchResultOrigin::MemoryCache);
        assert_eq!(cached_page.hits[0].slug, "jei");
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 1);

        // 校验自适应健康度：首次主节点落败后，后续不同查询应立即切换为 0ms 并发竞速（不再白等 800ms）
        assert_eq!(
            service.effective_hedge_delay(ModSearchPlatform::CurseForge),
            Duration::ZERO
        );
        let fast_start = Instant::now();
        let req2 = ModSearchRequest::curseforge(
            "create",
            Some("1.21.4".to_string()),
            Some(LoaderKind::Fabric),
            0,
        );
        let page2 = service
            .search(&client, &req2)
            .await
            .expect("自适应快通道下第二次不同查询应迅速通过备用节点完成");
        assert_eq!(page2.origin, SearchResultOrigin::Official);
        assert!(
            fast_start.elapsed() < Duration::from_millis(500),
            "自适应 0ms 并发模式下不应再空等 800ms，实际耗时: {:?}",
            fast_start.elapsed()
        );

        // 主节点恢复胜出后，应自动恢复 800ms 阶梯策略
        service.record_hedge_winner(ModSearchPlatform::CurseForge, HedgeWinner::Primary);
        assert_eq!(
            service.effective_hedge_delay(ModSearchPlatform::CurseForge),
            DEFAULT_HEDGE_DELAY
        );

        h1.abort();
        h2.abort();
    }
}
