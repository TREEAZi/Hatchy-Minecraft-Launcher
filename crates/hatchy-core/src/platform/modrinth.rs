//! Modrinth v2 REST API 封装（模组/整合包搜索、版本筛选与前置依赖递归安装）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::download::control::DownloadControl;
use crate::download::scheduler::{DownloadScheduler, DownloadTask};
use crate::download::verify::compute_file_sha1;
use crate::error::{CoreError, Result};
use crate::instance::ModFileEntry;
use crate::loader::LoaderKind;
use crate::platform::mcmod::{McmodDatabase, extract_zh_prefix, format_mod_filename_with_zh};
use crate::platform::mod_search::{
    ModSearchPlatform, execute_hedged_request, fetch_json_get, global_mod_search_service,
};
use crate::platform::rewrite_asset_url_to_mcim;

const MODRINTH_API_BASE: &str = "https://api.modrinth.com/v2";

/// Modrinth 资源项目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModrinthProjectType {
    Mod,
    Modpack,
    ResourcePack,
    Shader,
}

impl ModrinthProjectType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::Modpack => "modpack",
            Self::ResourcePack => "resourcepack",
            Self::Shader => "shader",
        }
    }

    pub const fn display_zh(self) -> &'static str {
        match self {
            Self::Mod => "模组",
            Self::Modpack => "整合包",
            Self::ResourcePack => "资源包",
            Self::Shader => "光影包",
        }
    }
}

/// Modrinth 搜索结果条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModrinthSearchHit {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
}

/// Modrinth 单个版本发布条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModrinthVersion {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub version_number: String,
    #[serde(default)]
    pub version_type: String,
    #[serde(default)]
    pub date_published: String,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    #[serde(default)]
    pub files: Vec<ModrinthFile>,
    #[serde(default)]
    pub dependencies: Vec<ModrinthDependency>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModrinthFile {
    pub url: String,
    pub filename: String,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub hashes: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModrinthDependency {
    #[serde(default)]
    pub version_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    pub dependency_type: String,
}

impl ModrinthVersion {
    /// 获取该版本的主下载文件。
    pub fn primary_file(&self) -> Option<&ModrinthFile> {
        self.files
            .iter()
            .find(|f| f.primary)
            .or_else(|| self.files.first())
    }
}

/// 在 Modrinth 分页搜索模组或资源（经由 `ModSearchService` 优先走 MCIM 国内高速镜像 + 800ms 阶梯竞速官方源 + 内存 TTL 缓存），
/// 返回 `(本页条目, 总匹配数)`。
#[allow(clippy::too_many_arguments)]
pub async fn search_modrinth_page(
    client: &reqwest::Client,
    query: &str,
    project_type: ModrinthProjectType,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
    offset: usize,
    limit: usize,
) -> Result<(Vec<ModrinthSearchHit>, usize)> {
    let (hits, total_hits, origin) = global_mod_search_service()
        .search_modrinth_page(client, query, project_type, mc_version, loader, offset, limit)
        .await?;
    debug!(query, offset, total_hits, ?origin, "Modrinth 分页搜索完成");
    Ok((hits, total_hits))
}

/// 在 Modrinth 搜索模组或整合包（支持按 Minecraft 版本与加载器自动过滤）。
pub async fn search_modrinth(
    client: &reqwest::Client,
    query: &str,
    project_type: ModrinthProjectType,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
    limit: usize,
) -> Result<Vec<ModrinthSearchHit>> {
    let (hits, _) =
        search_modrinth_page(client, query, project_type, mc_version, loader, 0, limit).await?;
    Ok(hits)
}

/// 查询指定 Modrinth 项目适配多个游戏版本（可选）与加载器（可选）的发布版本列表（MCIM 主镜像 + 800ms 阶梯竞速官方源）。
pub async fn list_project_versions_filtered(
    client: &reqwest::Client,
    project_id: &str,
    game_versions: &[String],
    loader: Option<LoaderKind>,
) -> Result<Vec<ModrinthVersion>> {
    let svc = global_mod_search_service();
    let path = format!("project/{project_id}/version");
    let primary_url = svc.endpoints().modrinth_url(true, &path);
    let fallback_url = svc.endpoints().modrinth_url(false, &path);
    let mut query_pairs: Vec<(String, String)> = Vec::new();

    let clean_vers: Vec<&str> = game_versions
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !clean_vers.is_empty() {
        query_pairs.push((
            "game_versions".to_string(),
            serde_json::to_string(&clean_vers)?,
        ));
    }
    if let Some(l) = loader
        && l != LoaderKind::Vanilla
    {
        query_pairs.push(("loaders".to_string(), serde_json::to_string(&[l.slug()])?));
    }

    let delay = svc.effective_hedge_delay(ModSearchPlatform::Modrinth);
    let (versions, winner) = execute_hedged_request(
        fetch_json_get::<Vec<ModrinthVersion>>(client, &primary_url, &query_pairs, None),
        Some(|| fetch_json_get::<Vec<ModrinthVersion>>(client, &fallback_url, &query_pairs, None)),
        delay,
    )
    .await?;
    svc.record_hedge_winner(ModSearchPlatform::Modrinth, winner);
    Ok(versions)
}

/// 查询指定 Modrinth 项目适配目标版本与加载器的发布版本列表。
pub async fn list_project_versions(
    client: &reqwest::Client,
    project_id: &str,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
) -> Result<Vec<ModrinthVersion>> {
    let vers: Vec<String> = mc_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| vec![s.to_string()])
        .unwrap_or_default();
    list_project_versions_filtered(client, project_id, &vers, loader).await
}

/// 拉取单个 Modrinth 精确版本详情（MCIM 主镜像 + 800ms 阶梯竞速官方源）。
pub async fn get_version_by_id(
    client: &reqwest::Client,
    version_id: &str,
) -> Result<ModrinthVersion> {
    let svc = global_mod_search_service();
    let path = format!("version/{version_id}");
    let primary_url = svc.endpoints().modrinth_url(true, &path);
    let fallback_url = svc.endpoints().modrinth_url(false, &path);
    let empty: [(String, String); 0] = [];
    let delay = svc.effective_hedge_delay(ModSearchPlatform::Modrinth);
    let (ver, winner) = execute_hedged_request(
        fetch_json_get::<ModrinthVersion>(client, &primary_url, &empty, None),
        Some(|| fetch_json_get::<ModrinthVersion>(client, &fallback_url, &empty, None)),
        delay,
    )
    .await?;
    svc.record_hedge_winner(ModSearchPlatform::Modrinth, winner);
    Ok(ver)
}

/// 下载指定的 Modrinth 模组 Release 版本至目标目录，按用户勾选的前置项目集合递归下载对应前置依赖。
///
/// - 当 `selected_dep_project_ids` 为 `None` 或空集合时，仅下载主模组本身；
/// - 当 `selected_dep_project_ids` 非空时，将下载当前版本声明且被勾选的前置（支持必需与可选），
///   并对其继续递归下载所有传递 `required` 前置；
/// - 对于未指定精确 `version_id` 的前置项目，严格依据当前所选 Release 支持的游戏版本（优先 `preferred_mc_version`）
///   及目标加载器（`preferred_loader` 或 `version.loaders`）解析兼容版本，杜绝下错版本或加载器。
/// - 当开启中文译名前缀时，主模组使用 `root_zh_name`，递归前置模组通过 `mcmod_db_for_deps` 查表加上 `[中文名]` 前缀。
#[allow(clippy::too_many_arguments)]
pub async fn install_mod_version_with_dependencies(
    client: &reqwest::Client,
    version: &ModrinthVersion,
    preferred_mc_version: Option<&str>,
    preferred_loader: Option<LoaderKind>,
    selected_dep_project_ids: Option<&HashSet<String>>,
    mods_dir: &Path,
    control: Option<DownloadControl>,
    root_zh_name: Option<&str>,
    root_custom_filename: Option<&str>,
    mcmod_db_for_deps: Option<&McmodDatabase>,
) -> Result<Vec<String>> {
    tokio::fs::create_dir_all(mods_dir).await?;

    // 确定用于匹配前置依赖的目标加载器与候选 MC 版本列表（严格与所选 Release 对齐）
    let target_loader = preferred_loader.or_else(|| {
        version
            .loaders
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
    for gv in &version.game_versions {
        if !candidate_mc_versions.contains(gv) {
            candidate_mc_versions.push(gv.clone());
        }
    }

    let mut visited_projects: HashSet<String> = HashSet::new();
    visited_projects.insert(version.project_id.clone());

    let mut tasks: Vec<DownloadTask> = Vec::new();
    let mut installed_names: Vec<String> = Vec::new();
    let mut queue: VecDeque<(Option<String>, Option<String>)> = VecDeque::new();
    let mut resolved_deps: Vec<ModrinthVersion> = Vec::new();

    if let Some(file) = version.primary_file() {
        let saved_name = root_custom_filename
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format_mod_filename_with_zh(root_zh_name, &file.filename));
        let dest = mods_dir.join(&saved_name);
        installed_names.push(saved_name.clone());
        let (dl_url, fb_url) = match rewrite_asset_url_to_mcim(&file.url) {
            Some(mcim) => (mcim, Some(file.url.clone())),
            None => (file.url.clone(), None),
        };
        tasks.push(DownloadTask {
            name: format!("mod/{saved_name}"),
            url: dl_url,
            fallback_url: fb_url,
            dest,
            sha1: file.hashes.get("sha1").cloned(),
            size: (file.size > 0).then_some(file.size),
        });
    }

    let selected_count = selected_dep_project_ids.map_or(0, HashSet::len);
    if let Some(selected) = selected_dep_project_ids
        && !selected.is_empty()
    {
        for dep in &version.dependencies {
            let is_supported_kind = dep.dependency_type.eq_ignore_ascii_case("required")
                || dep.dependency_type.eq_ignore_ascii_case("optional");
            if !is_supported_kind {
                continue;
            }
            let matched = match &dep.project_id {
                Some(pid) => selected.contains(pid),
                // 极少数旧记录仅提供 version_id 而不带 project_id，仅在为 required 时纳入
                None => dep.dependency_type.eq_ignore_ascii_case("required"),
            };
            if matched {
                queue.push_back((dep.project_id.clone(), dep.version_id.clone()));
            }
        }
    }

    while let Some((pid_opt, vid_opt)) = queue.pop_front() {
        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }

        let resolved_ver = if let Some(vid) = vid_opt {
            if let Some(pid) = &pid_opt
                && !visited_projects.insert(pid.clone())
            {
                continue;
            }
            get_version_by_id(client, &vid).await?
        } else if let Some(pid) = pid_opt {
            if !visited_projects.insert(pid.clone()) {
                continue;
            }
            resolve_matching_dependency_version(client, &pid, &candidate_mc_versions, target_loader)
                .await?
        } else {
            continue;
        };

        visited_projects.insert(resolved_ver.project_id.clone());

        for dep in &resolved_ver.dependencies {
            if dep.dependency_type.eq_ignore_ascii_case("required") {
                if let Some(dep_pid) = &dep.project_id
                    && visited_projects.contains(dep_pid)
                {
                    continue;
                }
                queue.push_back((dep.project_id.clone(), dep.version_id.clone()));
            }
        }

        resolved_deps.push(resolved_ver);
    }

    // 若启用了前置中文重命名且存在前置依赖，则一次性批量获取前置项目的 slug/title 查表匹配中文译名
    let dep_meta_map: HashMap<String, (String, String)> =
        if mcmod_db_for_deps.is_some() && !resolved_deps.is_empty() {
            let dep_pids: Vec<String> = resolved_deps
                .iter()
                .map(|v| v.project_id.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            fetch_project_slug_title_map(client, &dep_pids).await
        } else {
            HashMap::new()
        };

    for resolved_ver in &resolved_deps {
        if let Some(file) = resolved_ver.primary_file() {
            let dep_zh_name = mcmod_db_for_deps.and_then(|db| {
                let (slug, title) = dep_meta_map.get(&resolved_ver.project_id)?;
                db.lookup_modrinth_mod(slug, title)
                    .and_then(|entry| entry.localized_zh_name())
            });
            let saved_name = format_mod_filename_with_zh(dep_zh_name, &file.filename);
            let dest = mods_dir.join(&saved_name);
            if !installed_names.contains(&saved_name) {
                installed_names.push(saved_name.clone());
                let (dl_url, fb_url) = match rewrite_asset_url_to_mcim(&file.url) {
                    Some(mcim) => (mcim, Some(file.url.clone())),
                    None => (file.url.clone(), None),
                };
                tasks.push(DownloadTask {
                    name: format!("mod/{saved_name}"),
                    url: dl_url,
                    fallback_url: fb_url,
                    dest,
                    sha1: file.hashes.get("sha1").cloned(),
                    size: (file.size > 0).then_some(file.size),
                });
            }
        }
    }

    if tasks.is_empty() {
        return Err(CoreError::Loader("所选版本没有可下载的 Mod 文件".into()));
    }

    DownloadScheduler::new(client.clone(), 16)
        .with_control(control)
        .run(tasks, None)
        .await?;

    info!(
        project_id = %version.project_id,
        version_id = %version.id,
        selected_deps = selected_count,
        loader = ?target_loader,
        count = installed_names.len(),
        "Modrinth 指定版本模组下载完成"
    );
    Ok(installed_names)
}

/// 为前置依赖项目查找严格匹配目标 MC 版本列表与目标 Loader 的最佳版本。
async fn resolve_matching_dependency_version(
    client: &reqwest::Client,
    project_id: &str,
    candidate_mc_versions: &[String],
    target_loader: Option<LoaderKind>,
) -> Result<ModrinthVersion> {
    // 一次性拉取该前置项目在目标加载器下的全部版本，本地按候选 MC 版本优先级精确匹配，减少网络请求数
    let all_for_loader = list_project_versions(client, project_id, None, target_loader).await?;
    if let Some(matched) = pick_best_matching_version(&all_for_loader, candidate_mc_versions) {
        return Ok(matched.clone());
    }

    let mc_hint = candidate_mc_versions
        .first()
        .map(String::as_str)
        .unwrap_or("任意版本");
    let loader_hint = target_loader
        .map(LoaderKind::display_name)
        .unwrap_or("任意加载器");
    Err(CoreError::Loader(format!(
        "前置依赖 `{project_id}` 未找到兼容 {mc_hint} ({loader_hint}) 的版本"
    )))
}

/// 从已按加载器过滤的版本列表中，按 `candidate_mc_versions` 优先级挑出最匹配的发布版本（同条件下 Release 优先）。
pub fn pick_best_matching_version<'a>(
    versions: &'a [ModrinthVersion],
    candidate_mc_versions: &[String],
) -> Option<&'a ModrinthVersion> {
    if candidate_mc_versions.is_empty() {
        return versions
            .iter()
            .find(|v| v.version_type.eq_ignore_ascii_case("release"))
            .or_else(|| versions.first());
    }

    for mc in candidate_mc_versions {
        if let Some(rel) = versions.iter().find(|v| {
            v.game_versions.iter().any(|g| g == mc)
                && v.version_type.eq_ignore_ascii_case("release")
        }) {
            return Some(rel);
        }
        if let Some(any) = versions
            .iter()
            .find(|v| v.game_versions.iter().any(|g| g == mc))
        {
            return Some(any);
        }
    }
    None
}

/// 下载安装 Modrinth 模组至目标目录，可选是否递归下载所有 `required` 前置依赖。
///
/// 返回本次实际安装的文件名列表。
pub async fn install_mod_with_dependencies(
    client: &reqwest::Client,
    project_id: &str,
    mc_version: Option<&str>,
    loader: Option<LoaderKind>,
    include_dependencies: bool,
    mods_dir: &Path,
    control: Option<DownloadControl>,
) -> Result<Vec<String>> {
    tokio::fs::create_dir_all(mods_dir).await?;

    let mut queue: VecDeque<(Option<String>, Option<String>)> = VecDeque::new();
    queue.push_back((Some(project_id.to_string()), None));

    let mut visited_projects: HashSet<String> = HashSet::new();
    let mut tasks: Vec<DownloadTask> = Vec::new();
    let mut installed_names: Vec<String> = Vec::new();

    while let Some((pid_opt, vid_opt)) = queue.pop_front() {
        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }

        let resolved_ver = if let Some(vid) = vid_opt {
            get_version_by_id(client, &vid).await?
        } else if let Some(pid) = pid_opt {
            if !visited_projects.insert(pid.clone()) {
                continue;
            }
            let candidates = list_project_versions(client, &pid, mc_version, loader).await?;
            candidates.into_iter().next().ok_or_else(|| {
                let ver_label = mc_version.unwrap_or("任意版本");
                let loader_label = loader.map(LoaderKind::display_name).unwrap_or("任意加载器");
                CoreError::Loader(format!(
                    "未找到项目 `{pid}` 适配 {ver_label} ({loader_label}) 的可下载版本"
                ))
            })?
        } else {
            continue;
        };

        visited_projects.insert(resolved_ver.project_id.clone());

        if let Some(file) = resolved_ver.primary_file() {
            let dest = mods_dir.join(&file.filename);
            installed_names.push(file.filename.clone());
            tasks.push(DownloadTask {
                name: format!("mod/{}", file.filename),
                url: file.url.clone(),
                fallback_url: None,
                dest,
                sha1: file.hashes.get("sha1").cloned(),
                size: (file.size > 0).then_some(file.size),
            });
        }

        if include_dependencies {
            for dep in &resolved_ver.dependencies {
                if dep.dependency_type.eq_ignore_ascii_case("required") {
                    if let Some(dep_pid) = &dep.project_id
                        && visited_projects.contains(dep_pid)
                    {
                        continue;
                    }
                    queue.push_back((dep.project_id.clone(), dep.version_id.clone()));
                }
            }
        }
    }

    if tasks.is_empty() {
        return Err(CoreError::Loader("该项目没有可下载的 Mod 文件".into()));
    }

    DownloadScheduler::new(client.clone(), 16)
        .with_control(control)
        .run(tasks, None)
        .await?;

    info!(
        project_id,
        include_dependencies,
        count = installed_names.len(),
        "Modrinth 模组下载完成"
    );
    Ok(installed_names)
}

/// 本地 Mod 文件通过 SHA1 在 Modrinth 反查到的项目信息与更新状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalModUpdateInfo {
    /// 本地 Mod 绝对路径
    pub file_path: PathBuf,
    /// Modrinth 项目 ID
    pub project_id: String,
    /// 可读项目名称（如 `Sodium`）
    pub project_title: String,
    /// 当前本地安装的版本 ID
    pub current_version_id: String,
    /// 当前本地安装的版本号
    pub current_version_number: String,
    /// 若存在更新的兼容版本，则为目标新版本详情；否则为 `None`（已是最新）
    pub latest_version: Option<ModrinthVersion>,
}

impl LocalModUpdateInfo {
    pub fn has_update(&self) -> bool {
        self.latest_version.is_some()
    }
}

/// Modrinth 项目轻量基础信息（用于详情页展示前置模组图标/名称及匹配中文译名）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModrinthProjectMeta {
    pub id: String,
    #[serde(default)]
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub icon_url: Option<String>,
}

/// 批量按 Modrinth `project_id` 查询对应项目的基础元信息（`slug` / `title` / `icon_url`）。
/// 请求失败时静默跳过失败批次，不阻断正常流程。
pub async fn fetch_project_meta_map(
    client: &reqwest::Client,
    project_ids: &[String],
) -> HashMap<String, ModrinthProjectMeta> {
    let mut map = HashMap::new();
    if project_ids.is_empty() {
        return map;
    }

    let mut unique_ids: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for id in project_ids {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            unique_ids.push(trimmed.to_string());
        }
    }

    let svc = global_mod_search_service();
    let primary_url = svc.endpoints().modrinth_url(true, "projects");
    let fallback_url = svc.endpoints().modrinth_url(false, "projects");

    for chunk in unique_ids.chunks(50) {
        let Ok(ids_json) = serde_json::to_string(chunk) else {
            continue;
        };
        let query = vec![("ids".to_string(), ids_json)];
        let delay = svc.effective_hedge_delay(ModSearchPlatform::Modrinth);
        if let Ok((metas, winner)) = execute_hedged_request(
            fetch_json_get::<Vec<ModrinthProjectMeta>>(client, &primary_url, &query, None),
            Some(|| fetch_json_get::<Vec<ModrinthProjectMeta>>(client, &fallback_url, &query, None)),
            delay,
        )
        .await
        {
            svc.record_hedge_winner(ModSearchPlatform::Modrinth, winner);
            for m in metas {
                map.insert(m.id.clone(), m);
            }
        }
    }
    map
}

/// 批量按 Modrinth `project_id` 查询对应项目的 `(slug, title)`，用于前置依赖与模组更新匹配中文译名。
/// 请求失败时静默返回空映射，不阻断正常下载流程。
pub async fn fetch_project_slug_title_map(
    client: &reqwest::Client,
    project_ids: &[String],
) -> HashMap<String, (String, String)> {
    fetch_project_meta_map(client, project_ids)
        .await
        .into_iter()
        .map(|(id, m)| (id, (m.slug, m.title)))
        .collect()
}

/// 批量计算本地 Mod 的 SHA1 哈希，反查 Modrinth 项目信息并检查目标 MC 版本/加载器的最新更新。
pub async fn check_local_mods_updates(
    client: &reqwest::Client,
    mods: &[ModFileEntry],
    mc_version: &str,
    loader: LoaderKind,
) -> Result<HashMap<PathBuf, LocalModUpdateInfo>> {
    if mods.is_empty() {
        return Ok(HashMap::new());
    }

    // 1. 在阻塞线程池计算本地文件 SHA1，不阻塞异步调度线程
    let paths: Vec<PathBuf> = mods.iter().map(|m| m.path.clone()).collect();
    let computed = tokio::task::spawn_blocking(move || {
        let mut pairs = Vec::new();
        for p in paths {
            if let Ok(sha1) = compute_file_sha1(&p) {
                pairs.push((sha1.to_ascii_lowercase(), p));
            }
        }
        pairs
    })
    .await
    .unwrap_or_default();

    let mut hash_to_path: HashMap<String, PathBuf> = HashMap::new();
    let mut hashes: Vec<String> = Vec::new();
    for (lower, p) in computed {
        hash_to_path.insert(lower.clone(), p);
        hashes.push(lower);
    }
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }

    // 2. 批量通过 SHA1 识别本地已安装的 Modrinth 版本
    let current_resp = client
        .post(format!("{MODRINTH_API_BASE}/version_files"))
        .json(&serde_json::json!({
            "hashes": hashes,
            "algorithm": "sha1",
        }))
        .send()
        .await?
        .error_for_status()?;
    let current_map: HashMap<String, ModrinthVersion> = current_resp.json().await?;
    if current_map.is_empty() {
        return Ok(HashMap::new());
    }

    // 3. 批量拉取已识别项目的可读标题（失败不影响主流程）
    let project_ids: Vec<String> = current_map
        .values()
        .map(|v| v.project_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let project_titles: HashMap<String, String> = fetch_project_meta_map(client, &project_ids)
        .await
        .into_iter()
        .map(|(id, meta)| (id, meta.title))
        .collect();

    // 4. 批量探测最新兼容版本（按目标 MC 版本与 Loader）
    let loaders: Vec<&str> = if loader == LoaderKind::Vanilla {
        Vec::new()
    } else {
        vec![loader.slug()]
    };
    let game_versions: Vec<&str> = if mc_version.trim().is_empty() {
        Vec::new()
    } else {
        vec![mc_version.trim()]
    };
    let recognized_hashes: Vec<String> = current_map.keys().cloned().collect();
    let latest_map: HashMap<String, ModrinthVersion> = match client
        .post(format!("{MODRINTH_API_BASE}/version_files/update"))
        .json(&serde_json::json!({
            "hashes": recognized_hashes,
            "algorithm": "sha1",
            "loaders": loaders,
            "game_versions": game_versions,
        }))
        .send()
        .await
    {
        Ok(resp) => match resp.error_for_status() {
            Ok(ok) => ok.json().await.unwrap_or_default(),
            Err(_) => HashMap::new(),
        },
        Err(_) => HashMap::new(),
    };

    // 5. 组装结果映射（按本地文件路径索引）
    let mut result = HashMap::new();
    for (hash, cur_ver) in current_map {
        let Some(file_path) = hash_to_path.get(&hash).cloned() else {
            continue;
        };
        let project_title = project_titles
            .get(&cur_ver.project_id)
            .cloned()
            .unwrap_or_else(|| cur_ver.name.clone());
        let latest_version = latest_map.get(&hash).and_then(|cand| {
            if cand.id != cur_ver.id && cand.primary_file().is_some() {
                Some(cand.clone())
            } else {
                None
            }
        });
        result.insert(
            file_path.clone(),
            LocalModUpdateInfo {
                file_path,
                project_id: cur_ver.project_id,
                project_title,
                current_version_id: cur_ver.id,
                current_version_number: cur_ver.version_number,
                latest_version,
            },
        );
    }

    Ok(result)
}

/// 根据原文件路径（保留 `.disabled` 启用/禁用后缀）计算更新后的目标文件路径。
pub fn compute_updated_mod_dest(old_path: &Path, new_filename: &str) -> PathBuf {
    compute_updated_mod_dest_with_zh(old_path, new_filename, None, false)
}

/// 根据原文件路径（保留 `.disabled` 启停后缀）并按需应用 `[中文名]原文件名` 规则计算更新目标路径。
///
/// 当 `zh_name` 为 `None` 且 `keep_existing_zh_prefix == true` 时，会自动延续旧文件已有的 `[中文名]` 前缀。
pub fn compute_updated_mod_dest_with_zh(
    old_path: &Path,
    new_filename: &str,
    zh_name: Option<&str>,
    keep_existing_zh_prefix: bool,
) -> PathBuf {
    let old_file_name = old_path.file_name().and_then(|n| n.to_str());
    let was_disabled =
        old_file_name.is_some_and(|n| n.to_ascii_lowercase().ends_with(".jar.disabled"));
    let effective_zh = zh_name.or_else(|| {
        if keep_existing_zh_prefix {
            old_file_name.and_then(extract_zh_prefix)
        } else {
            None
        }
    });
    let renamed = format_mod_filename_with_zh(effective_zh, new_filename);
    let final_name = if was_disabled && !renamed.to_ascii_lowercase().ends_with(".disabled") {
        format!("{renamed}.disabled")
    } else {
        renamed
    };
    old_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(final_name)
}

/// 下载新版 Mod 文件并无损替换本地旧文件（完整保留 `.disabled` 启停状态，并按需附加 `[中文名]` 前缀）。
pub async fn apply_local_mod_update(
    client: &reqwest::Client,
    old_path: &Path,
    new_version: &ModrinthVersion,
    zh_name: Option<&str>,
    keep_existing_zh_prefix: bool,
) -> Result<PathBuf> {
    let file = new_version
        .primary_file()
        .ok_or_else(|| CoreError::Loader("目标更新版本缺少主文件".into()))?;
    let dest = compute_updated_mod_dest_with_zh(
        old_path,
        &file.filename,
        zh_name,
        keep_existing_zh_prefix,
    );

    DownloadScheduler::new(client.clone(), 4)
        .run(
            vec![DownloadTask {
                name: format!("mod-update/{}", file.filename),
                url: file.url.clone(),
                fallback_url: None,
                dest: dest.clone(),
                sha1: file.hashes.get("sha1").cloned(),
                size: (file.size > 0).then_some(file.size),
            }],
            None,
        )
        .await?;

    // 下载校验成功后再移除旧文件，避免网络失败破坏原有 Mod
    if old_path != dest && old_path.is_file() {
        let _ = tokio::fs::remove_file(old_path).await;
    }

    info!(
        old = %old_path.display(),
        new = %dest.display(),
        version = %new_version.version_number,
        "本地 Mod 更新替换完成"
    );
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_ver(id: &str, mc: &[&str], vtype: &str) -> ModrinthVersion {
        ModrinthVersion {
            id: id.to_string(),
            project_id: "dep-proj".to_string(),
            name: id.to_string(),
            version_number: id.to_string(),
            version_type: vtype.to_string(),
            date_published: String::new(),
            game_versions: mc.iter().map(|s| s.to_string()).collect(),
            loaders: vec!["fabric".to_string()],
            files: Vec::new(),
            dependencies: Vec::new(),
        }
    }

    #[test]
    fn dependency_matcher_prefers_matching_mc_version_and_release() {
        let versions = vec![
            mock_ver("v-1215-rel", &["1.21.5"], "release"),
            mock_ver("v-1214-beta", &["1.21.4"], "beta"),
            mock_ver("v-1214-rel", &["1.21.4"], "release"),
            mock_ver("v-1201-rel", &["1.20.1"], "release"),
        ];
        let picked = pick_best_matching_version(&versions, &["1.21.4".to_string()])
            .expect("应匹配到 1.21.4 Release");
        assert_eq!(picked.id, "v-1214-rel");

        assert!(pick_best_matching_version(&versions, &["1.19.4".to_string()]).is_none());
    }

    #[test]
    fn updated_mod_dest_preserves_disabled_state() {
        let enabled_old = PathBuf::from(r"C:\mc\mods\sodium-0.5.jar");
        let enabled_new = compute_updated_mod_dest(&enabled_old, "sodium-0.6.jar");
        assert_eq!(enabled_new, PathBuf::from(r"C:\mc\mods\sodium-0.6.jar"));

        let disabled_old = PathBuf::from(r"C:\mc\mods\sodium-0.5.jar.disabled");
        let disabled_new = compute_updated_mod_dest(&disabled_old, "sodium-0.6.jar");
        assert_eq!(
            disabled_new,
            PathBuf::from(r"C:\mc\mods\sodium-0.6.jar.disabled")
        );

        let zh_new =
            compute_updated_mod_dest_with_zh(&disabled_old, "sodium-0.6.jar", Some("钠"), true);
        assert_eq!(
            zh_new,
            PathBuf::from(r"C:\mc\mods\[钠]sodium-0.6.jar.disabled")
        );

        let old_prefixed = PathBuf::from(r"C:\mc\mods\[机械动力]create-0.5.jar");
        let inherited =
            compute_updated_mod_dest_with_zh(&old_prefixed, "create-0.6.jar", None, true);
        assert_eq!(
            inherited,
            PathBuf::from(r"C:\mc\mods\[机械动力]create-0.6.jar")
        );
    }
}
