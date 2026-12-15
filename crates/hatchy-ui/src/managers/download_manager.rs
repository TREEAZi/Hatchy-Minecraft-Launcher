//! 下载中心长期存活业务状态管理器 `DownloadManager`。
//!
//! 职责边界：
//! - 持有后台下载/安装任务状态（`active_download` + `install_task`），离开下载中心页面时绝不中断；
//! - 持有公共远端缓存（Minecraft 版本清单、远程模组/资源图标磁盘缓存）；
//! - 托管 Modrinth / CurseForge 列表分页结果与详情页流式版本/前置依赖查询；
//! - 在 `DownloadPage` 重建初始化时提供清晰的状态分流：
//!   - **有进行中下载/暂停任务**，或**已完成且存在 CurseForge 受限 Mod 待补齐清单** → 不重置，直接恢复显示进度/补齐视图；
//!   - **空闲（含常规已完成 / 失败 / 已取消）** → 自动清理旧结果与筛选缓存、取消残留详情流式拉取，并按需刷新版本清单。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui_kit::{Context, EventEmitter};
use hatchy_core::brief_ui_error;
use hatchy_core::loader::{LoaderKind, LoaderVersionOption};
use hatchy_core::meta::{VersionManifest, VersionSummary, VersionType};
use hatchy_core::platform::{
    CurseForgeFile, CurseForgeModHit, ModrinthProjectType, ModrinthSearchHit, ModrinthVersion,
    RestrictedModInfo, default_icon_cache_dir, runtime_curseforge_fallback_api_key,
};
use hatchy_storage::DownloadMirror;

use crate::runtime::{CoreBridge, CoreCommand, DownloadTaskSnapshot};
use crate::state::{
    CurseForgeModDetailState, DetailDependencyMeta, ModDownloadSource, ModrinthProjectDetailState,
    SearchPagination, UNKNOWN_MC_VERSION_GROUP, VersionFilter, compare_mc_version_desc,
    default_expanded_mc_groups,
};

/// 后台实例安装任务阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTaskPhase {
    Running,
    Paused,
    Completed,
    Cancelled,
    Failed(String),
}

/// 长期存活的核心/整合包安装任务详情（供下载中心 Step 3 进度页与受限 Mod 补齐页订阅）。
#[derive(Debug, Clone)]
pub struct InstallTaskState {
    pub instance_name: String,
    pub mc_version: String,
    pub loader_label: String,
    pub stage: String,
    pub percent: u8,
    pub speed_bps: u64,
    pub done_files: usize,
    pub total_files: usize,
    pub phase: InstallTaskPhase,
    /// 当前阶段是否支持暂停（运行外部安装器/处理器、解压覆盖与写盘阶段为 `false`）
    pub can_pause: bool,
    /// 安装完成后的实例隔离目录（用于受限 Mod 补齐页快捷打开）
    pub instance_dir: Option<PathBuf>,
    /// CurseForge 等整合包中无法自动下载、需用户手动补齐的受限 Mod 清单
    pub restricted_mods: Vec<RestrictedModInfo>,
    /// 导入完成后的非致命提示信息
    pub import_warnings: Vec<String>,
}

impl InstallTaskState {
    pub fn is_active(&self) -> bool {
        matches!(
            self.phase,
            InstallTaskPhase::Running | InstallTaskPhase::Paused
        )
    }

    pub fn is_paused(&self) -> bool {
        self.phase == InstallTaskPhase::Paused
    }

    pub fn is_finished(&self) -> bool {
        self.phase == InstallTaskPhase::Completed
    }

    pub fn is_cancelled(&self) -> bool {
        self.phase == InstallTaskPhase::Cancelled
    }

    pub fn error_message(&self) -> Option<&str> {
        match &self.phase {
            InstallTaskPhase::Failed(err) => Some(err.as_str()),
            _ => None,
        }
    }

    pub fn has_pending_restricted_mods(&self) -> bool {
        self.phase == InstallTaskPhase::Completed && !self.restricted_mods.is_empty()
    }
}

/// Step 2 后台加载器版本查询快照（供下载页按需订阅）。
#[derive(Debug, Clone, Default)]
pub struct LoaderFetchState {
    pub mc_version: String,
    pub loader_kind: LoaderKind,
    pub available_loaders: Vec<LoaderVersionOption>,
    pub loading: bool,
    pub error: Option<String>,
    /// 每次回包递增，方便 `DownloadPage` 感知并自动更新未手改的默认实例名
    pub revision: u64,
}

/// `DownloadManager` 向订阅视图发出的异步信号（便于页面在持有 `Window` 的回调中同步下拉框与默认命名）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadSignal {
    ManifestUpdated,
    LoaderVersionsUpdated,
}

/// 下载中心长期业务状态管理器。
pub struct DownloadManager {
    bridge: CoreBridge,
    /// 标题栏胶囊与后台实时下载进度快照
    pub active_download: Option<DownloadTaskSnapshot>,
    /// 当前或最近一次安装任务的长期状态（运行中/暂停/含受限 Mod 清单跨切页保留）
    pub install_task: Option<InstallTaskState>,
    /// 在线 Minecraft 版本总清单缓存
    pub version_manifest: Option<VersionManifest>,
    pub manifest_loading: bool,
    pub manifest_error: Option<String>,
    /// 版本清单加载完成递增序号（驱动页面及弹窗刷新版本下拉选项）
    pub manifest_revision: u64,
    /// Step 2 后台加载器版本查询状态
    pub loader_fetch: LoaderFetchState,
    /// Modrinth 四类项目搜索结果与分页状态
    pub modrinth_mod_hits: Vec<ModrinthSearchHit>,
    pub modrinth_pack_hits: Vec<ModrinthSearchHit>,
    pub modrinth_rp_hits: Vec<ModrinthSearchHit>,
    pub modrinth_shader_hits: Vec<ModrinthSearchHit>,
    pub modrinth_mod_page: SearchPagination,
    pub modrinth_pack_page: SearchPagination,
    pub modrinth_rp_page: SearchPagination,
    pub modrinth_shader_page: SearchPagination,
    pub modrinth_loading: bool,
    pub modrinth_error: Option<String>,
    pub modrinth_project_detail: Option<ModrinthProjectDetailState>,
    /// CurseForge 搜索结果、分页与详情状态
    pub curseforge_mod_hits: Vec<CurseForgeModHit>,
    pub curseforge_mod_page: SearchPagination,
    pub curseforge_loading: bool,
    pub curseforge_error: Option<String>,
    pub curseforge_mod_detail: Option<CurseForgeModDetailState>,
    /// 搜索与详情页递增请求序号（丢弃旧回包，避免新旧检索竞态覆盖）
    mr_search_req_seq: HashMap<ModrinthProjectType, u64>,
    cf_search_req_seq: u64,
    mr_detail_req_seq: u64,
    cf_detail_req_seq: u64,
    /// 远程模组/资源图标本地磁盘缓存（`url -> 本地图片路径`）
    pub mod_icon_cache: HashMap<String, PathBuf>,
    pub mod_icon_inflight: HashSet<String>,
}

impl EventEmitter<DownloadSignal> for DownloadManager {}

impl DownloadManager {
    pub fn new(bridge: CoreBridge) -> Self {
        Self {
            bridge,
            active_download: None,
            install_task: None,
            version_manifest: None,
            manifest_loading: true,
            manifest_error: None,
            manifest_revision: 0,
            loader_fetch: LoaderFetchState::default(),
            modrinth_mod_hits: Vec::new(),
            modrinth_pack_hits: Vec::new(),
            modrinth_rp_hits: Vec::new(),
            modrinth_shader_hits: Vec::new(),
            modrinth_mod_page: SearchPagination::default(),
            modrinth_pack_page: SearchPagination::default(),
            modrinth_rp_page: SearchPagination::default(),
            modrinth_shader_page: SearchPagination::default(),
            modrinth_loading: false,
            modrinth_error: None,
            modrinth_project_detail: None,
            curseforge_mod_hits: Vec::new(),
            curseforge_mod_page: SearchPagination::default(),
            curseforge_loading: false,
            curseforge_error: None,
            curseforge_mod_detail: None,
            mr_search_req_seq: HashMap::new(),
            cf_search_req_seq: 0,
            mr_detail_req_seq: 0,
            cf_detail_req_seq: 0,
            mod_icon_cache: HashMap::new(),
            mod_icon_inflight: HashSet::new(),
        }
    }

    /// 是否存在正在执行（运行中或已暂停）的后台下载/安装任务。
    pub fn is_installing_busy(&self) -> bool {
        self.active_download.is_some()
            || self
                .install_task
                .as_ref()
                .is_some_and(InstallTaskState::is_active)
    }

    /// 是否存在已完成但尚有 CurseForge 受限 Mod 待用户手动补齐的清单。
    pub fn has_pending_restricted_mods(&self) -> bool {
        self.install_task
            .as_ref()
            .is_some_and(InstallTaskState::has_pending_restricted_mods)
    }

    /// 切回下载中心时，是否应直接恢复安装详情/补齐视图（不执行空闲重置）。
    pub fn should_restore_install_view(&self) -> bool {
        self.is_installing_busy() || self.has_pending_restricted_mods()
    }

    /// `DownloadPage` 构造初始化时调用：
    /// - 若有进行中任务或待补齐的受限 Mod 清单，保持原样返回 `true`；
    /// - 若空闲（含常规已完成 / 失败 / 已取消），自动重置历史残留数据并按需刷新版本清单，返回 `false`。
    pub fn prepare_for_page_enter(
        &mut self,
        mirror: DownloadMirror,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.should_restore_install_view() {
            return true;
        }
        self.install_task = None;
        self.cancel_and_clear_browsing_state();
        // 后台静默预热 Modrinth 模组/整合包/资源包/光影包热门首页至内存 TTL 缓存（已缓存自动零开销跳过）
        self.bridge.send(CoreCommand::PrewarmModSearchLists);
        if (self.version_manifest.is_none() && !self.manifest_loading)
            || self.manifest_error.is_some()
        {
            self.refresh_version_manifest(mirror, cx);
        } else {
            cx.notify();
        }
        false
    }

    /// 离开下载中心页面时调用：仅中止未完成的详情页后台流式拉取，绝不中断下载/安装任务。
    pub fn on_page_leave(&mut self) {
        if self.modrinth_project_detail.take().is_some() {
            self.bridge.send(CoreCommand::CancelModrinthVersionsFetch);
        }
        if self.curseforge_mod_detail.take().is_some() {
            self.bridge.send(CoreCommand::CancelCurseForgeFilesFetch);
        }
    }

    /// 清理非进行中的浏览/搜索/详情/加载器临时状态（绝不影响 `active_download` 与 `install_task`）。
    fn cancel_and_clear_browsing_state(&mut self) {
        if self.modrinth_project_detail.take().is_some() {
            self.bridge.send(CoreCommand::CancelModrinthVersionsFetch);
        }
        if self.curseforge_mod_detail.take().is_some() {
            self.bridge.send(CoreCommand::CancelCurseForgeFilesFetch);
        }
        self.loader_fetch = LoaderFetchState::default();
        self.modrinth_mod_hits.clear();
        self.modrinth_pack_hits.clear();
        self.modrinth_rp_hits.clear();
        self.modrinth_shader_hits.clear();
        self.modrinth_mod_page = SearchPagination::default();
        self.modrinth_pack_page = SearchPagination::default();
        self.modrinth_rp_page = SearchPagination::default();
        self.modrinth_shader_page = SearchPagination::default();
        self.modrinth_loading = false;
        self.modrinth_error = None;
        self.curseforge_mod_hits.clear();
        self.curseforge_mod_page = SearchPagination::default();
        self.curseforge_loading = false;
        self.curseforge_error = None;
    }

    /// 用户点击「返回版本列表 / 完成」关闭安装结果卡片（含受限 Mod 清单确认完毕）。
    pub fn dismiss_install_result(&mut self, cx: &mut Context<Self>) {
        if !self.is_installing_busy() {
            self.install_task = None;
            cx.notify();
        }
    }

    /// 按筛选类型与搜索关键字过滤在线版本清单。
    pub fn filtered_manifest_versions(
        &self,
        filter: VersionFilter,
        search: &str,
    ) -> Vec<VersionSummary> {
        let Some(manifest) = &self.version_manifest else {
            return Vec::new();
        };
        let kw = search.trim().to_ascii_lowercase();
        manifest
            .versions
            .iter()
            .filter(|v| match filter {
                VersionFilter::Release => v.version_type == VersionType::Release,
                VersionFilter::Snapshot => v.version_type == VersionType::Snapshot,
                VersionFilter::All => true,
            })
            .filter(|v| kw.is_empty() || v.id.to_ascii_lowercase().contains(&kw))
            .cloned()
            .collect()
    }

    pub fn refresh_version_manifest(&mut self, mirror: DownloadMirror, cx: &mut Context<Self>) {
        self.manifest_loading = true;
        self.manifest_error = None;
        self.bridge
            .send(CoreCommand::FetchVersionManifest { mirror });
        cx.notify();
    }

    /// 开始拉取指定 MC 版本与加载器的可用版本列表（供 Step 2 使用）。
    pub fn fetch_loader_versions(
        &mut self,
        mc_version: String,
        loader_kind: LoaderKind,
        cx: &mut Context<Self>,
    ) {
        self.loader_fetch.mc_version = mc_version.clone();
        self.loader_fetch.loader_kind = loader_kind;
        self.loader_fetch.available_loaders.clear();
        self.loader_fetch.error = None;
        self.loader_fetch.loading = loader_kind != LoaderKind::Vanilla;
        if loader_kind != LoaderKind::Vanilla {
            self.bridge.send(CoreCommand::FetchLoaderVersions {
                mc_version,
                loader_kind,
            });
        }
        cx.notify();
    }

    /// 启动游戏核心三步向导安装任务。
    #[allow(clippy::too_many_arguments)]
    pub fn start_wizard_install(
        &mut self,
        game_dir: PathBuf,
        mc_version: String,
        loader_kind: LoaderKind,
        loader_version: Option<String>,
        instance_name: String,
        mirror: DownloadMirror,
        concurrency: usize,
        cx: &mut Context<Self>,
    ) {
        let loader_label = match (&loader_kind, &loader_version) {
            (LoaderKind::Vanilla, _) => "原版".to_string(),
            (kind, Some(lv)) => format!("{} {lv}", kind.display_name()),
            (kind, None) => kind.display_name().to_string(),
        };
        self.install_task = Some(InstallTaskState {
            instance_name: instance_name.clone(),
            mc_version: mc_version.clone(),
            loader_label,
            stage: "正在准备下载清单与依赖...".to_string(),
            percent: 0,
            speed_bps: 0,
            done_files: 0,
            total_files: 0,
            phase: InstallTaskPhase::Running,
            can_pause: true,
            instance_dir: None,
            restricted_mods: Vec::new(),
            import_warnings: Vec::new(),
        });
        self.bridge.send(CoreCommand::InstallWithLoader {
            game_dir,
            mc_version,
            loader_kind,
            loader_version,
            instance_name,
            mirror,
            concurrency,
        });
        cx.notify();
    }

    /// 启动 Modrinth 整合包（自动最新）导入任务。
    #[allow(clippy::too_many_arguments)]
    pub fn start_modrinth_modpack_install(
        &mut self,
        game_dir: PathBuf,
        project_id: String,
        title: String,
        mirror: DownloadMirror,
        concurrency: usize,
        cx: &mut Context<Self>,
    ) {
        self.install_task = Some(InstallTaskState {
            instance_name: title.clone(),
            mc_version: "整合包自动解析".to_string(),
            loader_label: "Modrinth 整合包".to_string(),
            stage: "正在拉取整合包 .mrpack 元数据...".to_string(),
            percent: 0,
            speed_bps: 0,
            done_files: 0,
            total_files: 0,
            phase: InstallTaskPhase::Running,
            can_pause: true,
            instance_dir: None,
            restricted_mods: Vec::new(),
            import_warnings: Vec::new(),
        });
        self.bridge.send(CoreCommand::InstallModrinthModpack {
            project_id,
            title,
            game_dir,
            mirror,
            concurrency,
        });
        cx.notify();
    }

    /// 启动 Modrinth 整合包指定 Release 版本导入任务。
    #[allow(clippy::too_many_arguments)]
    pub fn start_modrinth_modpack_version_install(
        &mut self,
        game_dir: PathBuf,
        version: ModrinthVersion,
        title: String,
        mirror: DownloadMirror,
        concurrency: usize,
        cx: &mut Context<Self>,
    ) {
        let mc_label = version
            .game_versions
            .first()
            .cloned()
            .unwrap_or_else(|| "整合包自动解析".to_string());
        let loader_label = if version.version_number.trim().is_empty() {
            "Modrinth 整合包".to_string()
        } else {
            format!("Modrinth 整合包 · {}", version.version_number)
        };
        self.install_task = Some(InstallTaskState {
            instance_name: title.clone(),
            mc_version: mc_label,
            loader_label,
            stage: "正在拉取所选整合包版本 .mrpack ...".to_string(),
            percent: 0,
            speed_bps: 0,
            done_files: 0,
            total_files: 0,
            phase: InstallTaskPhase::Running,
            can_pause: true,
            instance_dir: None,
            restricted_mods: Vec::new(),
            import_warnings: Vec::new(),
        });
        self.bridge
            .send(CoreCommand::InstallModrinthModpackVersion {
                version,
                title,
                game_dir,
                mirror,
                concurrency,
            });
        cx.notify();
    }

    /// 启动本地 `.mrpack` / `.zip` 整合包导入任务。
    #[allow(clippy::too_many_arguments)]
    pub fn start_local_modpack_install(
        &mut self,
        pack_path: PathBuf,
        game_dir: PathBuf,
        instance_name: String,
        mc_version: String,
        loader_kind: LoaderKind,
        loader_version: Option<String>,
        loader_label: String,
        mirror: DownloadMirror,
        concurrency: usize,
        cx: &mut Context<Self>,
    ) {
        self.install_task = Some(InstallTaskState {
            instance_name: instance_name.clone(),
            mc_version: mc_version.clone(),
            loader_label,
            stage: "正在解包并校验整合包元数据...".to_string(),
            percent: 0,
            speed_bps: 0,
            done_files: 0,
            total_files: 0,
            phase: InstallTaskPhase::Running,
            can_pause: true,
            instance_dir: None,
            restricted_mods: Vec::new(),
            import_warnings: Vec::new(),
        });
        self.bridge.send(CoreCommand::ImportLocalModpack {
            pack_path,
            game_dir,
            custom_instance_name: instance_name,
            mc_version_override: Some(mc_version),
            loader_kind_override: Some(loader_kind),
            loader_version_override: loader_version,
            mirror,
            concurrency,
        });
        cx.notify();
    }

    /// 暂停或继续当前下载安装任务，返回操作提示文案。
    pub fn toggle_pause(&mut self, cx: &mut Context<Self>) -> Option<&'static str> {
        let task = self.install_task.as_mut()?;
        match task.phase {
            InstallTaskPhase::Running => {
                if !task.can_pause {
                    return Some("当前安装/解压阶段不支持暂停，如需中断请点击取消");
                }
                task.phase = InstallTaskPhase::Paused;
                self.bridge.send(CoreCommand::PauseDownload);
                cx.notify();
                Some("已暂停下载任务")
            }
            InstallTaskPhase::Paused => {
                task.phase = InstallTaskPhase::Running;
                self.bridge.send(CoreCommand::ResumeDownload);
                cx.notify();
                Some("已继续下载任务")
            }
            _ => None,
        }
    }

    /// 取消当前下载安装任务。
    pub fn cancel_download(&mut self) {
        self.bridge.send(CoreCommand::CancelDownload);
    }

    pub fn modrinth_page(&self, project_type: ModrinthProjectType) -> &SearchPagination {
        match project_type {
            ModrinthProjectType::Mod => &self.modrinth_mod_page,
            ModrinthProjectType::Modpack => &self.modrinth_pack_page,
            ModrinthProjectType::ResourcePack => &self.modrinth_rp_page,
            ModrinthProjectType::Shader => &self.modrinth_shader_page,
        }
    }

    pub fn modrinth_page_mut(
        &mut self,
        project_type: ModrinthProjectType,
    ) -> &mut SearchPagination {
        match project_type {
            ModrinthProjectType::Mod => &mut self.modrinth_mod_page,
            ModrinthProjectType::Modpack => &mut self.modrinth_pack_page,
            ModrinthProjectType::ResourcePack => &mut self.modrinth_rp_page,
            ModrinthProjectType::Shader => &mut self.modrinth_shader_page,
        }
    }

    pub fn modrinth_hits(&self, project_type: ModrinthProjectType) -> &[ModrinthSearchHit] {
        match project_type {
            ModrinthProjectType::Mod => &self.modrinth_mod_hits,
            ModrinthProjectType::Modpack => &self.modrinth_pack_hits,
            ModrinthProjectType::ResourcePack => &self.modrinth_rp_hits,
            ModrinthProjectType::Shader => &self.modrinth_shader_hits,
        }
    }

    /// 发起 Modrinth 首页检索（自动递增序号，由后台中止上一次未完成的同类型检索任务）。
    pub fn search_modrinth(
        &mut self,
        project_type: ModrinthProjectType,
        query: String,
        mc_version: Option<String>,
        loader: Option<LoaderKind>,
        cx: &mut Context<Self>,
    ) {
        let loader_for_type = match project_type {
            ModrinthProjectType::Mod | ModrinthProjectType::Modpack => loader,
            ModrinthProjectType::ResourcePack | ModrinthProjectType::Shader => None,
        };
        let next_seq = self
            .mr_search_req_seq
            .get(&project_type)
            .copied()
            .unwrap_or(0)
            .wrapping_add(1)
            .max(1);
        self.mr_search_req_seq.insert(project_type, next_seq);
        let next_epoch = self
            .modrinth_page(project_type)
            .scroll_reset_epoch
            .wrapping_add(1);
        *self.modrinth_page_mut(project_type) = SearchPagination {
            total_hits: 0,
            loading_more: false,
            exhausted: false,
            query: query.clone(),
            mc_version: mc_version.clone(),
            loader: loader_for_type,
            scroll_reset_epoch: next_epoch,
        };
        self.modrinth_loading = true;
        self.modrinth_error = None;
        self.bridge.send(CoreCommand::SearchModrinth {
            request_id: next_seq,
            query,
            project_type,
            mc_version,
            loader: loader_for_type,
            offset: 0,
            append: false,
        });
        cx.notify();
    }

    /// 触底加载 Modrinth 下一页。
    pub fn load_more_modrinth(
        &mut self,
        project_type: ModrinthProjectType,
        cx: &mut Context<Self>,
    ) {
        if self.modrinth_loading {
            return;
        }
        let current_len = self.modrinth_hits(project_type).len();
        let (query, mc_version, loader) = {
            let page = self.modrinth_page_mut(project_type);
            if page.loading_more || page.exhausted || current_len == 0 {
                return;
            }
            page.loading_more = true;
            (page.query.clone(), page.mc_version.clone(), page.loader)
        };
        let request_id = self
            .mr_search_req_seq
            .get(&project_type)
            .copied()
            .unwrap_or(1);
        self.bridge.send(CoreCommand::SearchModrinth {
            request_id,
            query,
            project_type,
            mc_version,
            loader,
            offset: current_len,
            append: true,
        });
        cx.notify();
    }

    /// 发起 CurseForge 模组首页检索（走 MCIM 免 Key 国内高速镜像，无需硬编码 API Key）。
    pub fn search_curseforge(
        &mut self,
        query: String,
        mc_version: Option<String>,
        loader: Option<LoaderKind>,
        cx: &mut Context<Self>,
    ) {
        self.cf_search_req_seq = self.cf_search_req_seq.wrapping_add(1).max(1);
        let request_id = self.cf_search_req_seq;
        let next_epoch = self.curseforge_mod_page.scroll_reset_epoch.wrapping_add(1);
        self.curseforge_mod_page = SearchPagination {
            total_hits: 0,
            loading_more: false,
            exhausted: false,
            query: query.clone(),
            mc_version: mc_version.clone(),
            loader,
            scroll_reset_epoch: next_epoch,
        };
        self.curseforge_loading = true;
        self.curseforge_error = None;
        self.bridge.send(CoreCommand::SearchCurseForge {
            request_id,
            api_key: runtime_curseforge_fallback_api_key(),
            query,
            mc_version,
            loader,
            offset: 0,
            append: false,
        });
        cx.notify();
    }

    /// 触底加载 CurseForge 模组下一页。
    pub fn load_more_curseforge(&mut self, cx: &mut Context<Self>) {
        if self.curseforge_loading {
            return;
        }
        let current_len = self.curseforge_mod_hits.len();
        if self.curseforge_mod_page.loading_more
            || self.curseforge_mod_page.exhausted
            || current_len == 0
        {
            return;
        }
        self.curseforge_mod_page.loading_more = true;
        let query = self.curseforge_mod_page.query.clone();
        let mc_version = self.curseforge_mod_page.mc_version.clone();
        let loader = self.curseforge_mod_page.loader;
        self.bridge.send(CoreCommand::SearchCurseForge {
            request_id: self.cf_search_req_seq.max(1),
            api_key: runtime_curseforge_fallback_api_key(),
            query,
            mc_version,
            loader,
            offset: current_len,
            append: true,
        });
        cx.notify();
    }

    /// 打开 Modrinth 项目详情页并启动流式版本拉取。
    pub fn open_modrinth_detail(
        &mut self,
        project_type: ModrinthProjectType,
        hit: ModrinthSearchHit,
        preferred_loader: Option<LoaderKind>,
        preferred_mc_version: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let project_id = hit.project_id.clone();
        let icon_url = hit.icon_url.clone();
        let preferred_loader = match project_type {
            ModrinthProjectType::Mod | ModrinthProjectType::Modpack => preferred_loader,
            ModrinthProjectType::ResourcePack | ModrinthProjectType::Shader => None,
        };
        let known_mc_versions =
            sort_known_mc_versions_for_stream(&hit.versions, preferred_mc_version.as_deref());
        self.mr_detail_req_seq = self.mr_detail_req_seq.wrapping_add(1);
        let request_id = self.mr_detail_req_seq;
        let default_group = match project_type {
            ModrinthProjectType::ResourcePack | ModrinthProjectType::Shader => "all".to_string(),
            ModrinthProjectType::Mod | ModrinthProjectType::Modpack => preferred_loader
                .filter(|l| *l != LoaderKind::Vanilla)
                .map(|l| l.slug().to_string())
                .unwrap_or_else(|| "all".to_string()),
        };

        self.modrinth_project_detail = Some(ModrinthProjectDetailState {
            project_type,
            hit,
            versions: Vec::new(),
            loading: true,
            error: None,
            request_id,
            loading_more_versions: false,
            loaded_batches: 0,
            total_batches: 0,
            preferred_loader,
            preferred_mc_version,
            selected_loader_group: default_group,
            expanded_mc_groups: HashSet::new(),
            user_interacted: false,
            dep_meta: HashMap::new(),
            dep_meta_inflight: HashSet::new(),
            dep_meta_loading: false,
            selected_dep_ids: HashSet::new(),
            initialized_dep_ids: HashSet::new(),
        });
        if let Some(url) = icon_url {
            self.enqueue_remote_icons(std::iter::once(url));
        }
        self.bridge.send(CoreCommand::FetchModrinthProjectVersions {
            project_id,
            request_id,
            known_mc_versions,
        });
        cx.notify();
    }

    pub fn close_modrinth_detail(&mut self, cx: &mut Context<Self>) {
        self.modrinth_project_detail = None;
        self.bridge.send(CoreCommand::CancelModrinthVersionsFetch);
        cx.notify();
    }

    pub fn select_modrinth_loader_group(&mut self, slug: String, cx: &mut Context<Self>) {
        if let Some(detail) = &mut self.modrinth_project_detail {
            detail.user_interacted = true;
            detail.selected_loader_group = slug;
            detail.expanded_mc_groups = compute_modrinth_default_expanded(
                &detail.versions,
                &detail.selected_loader_group,
                detail.preferred_mc_version.as_deref(),
            );
            cx.notify();
        }
    }

    pub fn toggle_modrinth_mc_group(&mut self, mc_ver: String, cx: &mut Context<Self>) {
        if let Some(detail) = &mut self.modrinth_project_detail {
            detail.user_interacted = true;
            if !detail.expanded_mc_groups.remove(&mc_ver) {
                detail.expanded_mc_groups.insert(mc_ver);
            }
            cx.notify();
        }
    }

    pub fn retry_modrinth_detail(&mut self, project_id: String, cx: &mut Context<Self>) {
        let mut dispatch: Option<(u64, Vec<String>)> = None;
        if let Some(detail) = &mut self.modrinth_project_detail
            && detail.hit.project_id == project_id
        {
            self.mr_detail_req_seq = self.mr_detail_req_seq.wrapping_add(1);
            let request_id = self.mr_detail_req_seq;
            detail.request_id = request_id;
            detail.loading = true;
            detail.error = None;
            detail.loading_more_versions = false;
            detail.loaded_batches = 0;
            detail.total_batches = 0;
            detail.versions.clear();
            detail.user_interacted = false;
            detail.dep_meta.clear();
            detail.dep_meta_inflight.clear();
            detail.dep_meta_loading = false;
            detail.selected_dep_ids.clear();
            detail.initialized_dep_ids.clear();
            let known_mc = sort_known_mc_versions_for_stream(
                &detail.hit.versions,
                detail.preferred_mc_version.as_deref(),
            );
            dispatch = Some((request_id, known_mc));
        }
        if let Some((request_id, known_mc_versions)) = dispatch {
            self.bridge.send(CoreCommand::FetchModrinthProjectVersions {
                project_id,
                request_id,
                known_mc_versions,
            });
        }
        cx.notify();
    }

    /// 打开 CurseForge 模组详情页并启动流式分页拉取（MCIM 免 Key 主镜像 + 按需官方降级）。
    pub fn open_curseforge_detail(
        &mut self,
        hit: CurseForgeModHit,
        preferred_loader: Option<LoaderKind>,
        preferred_mc_version: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let api_key = runtime_curseforge_fallback_api_key().unwrap_or_default();
        let mod_id = hit.id;
        let icon_url = hit.icon_url.clone();
        self.cf_detail_req_seq = self.cf_detail_req_seq.wrapping_add(1);
        let request_id = self.cf_detail_req_seq;
        let default_group = preferred_loader
            .filter(|l| *l != LoaderKind::Vanilla)
            .map(|l| l.slug().to_string())
            .unwrap_or_else(|| "all".to_string());

        self.curseforge_mod_detail = Some(CurseForgeModDetailState {
            hit,
            files: Vec::new(),
            loading: true,
            error: None,
            request_id,
            total_files_count: 0,
            loading_all_files: false,
            preferred_loader,
            preferred_mc_version: preferred_mc_version.clone(),
            selected_loader_group: default_group,
            expanded_mc_groups: HashSet::new(),
            user_interacted: false,
            dep_meta: HashMap::new(),
            dep_meta_inflight: HashSet::new(),
            dep_meta_loading: false,
            selected_dep_ids: HashSet::new(),
            initialized_dep_ids: HashSet::new(),
        });
        if let Some(url) = icon_url {
            self.enqueue_remote_icons(std::iter::once(url));
        }
        self.bridge.send(CoreCommand::FetchCurseForgeFiles {
            api_key,
            mod_id,
            request_id,
            preferred_mc_version,
            preferred_loader,
        });
        cx.notify();
    }

    pub fn close_curseforge_detail(&mut self, cx: &mut Context<Self>) {
        self.curseforge_mod_detail = None;
        self.bridge.send(CoreCommand::CancelCurseForgeFilesFetch);
        cx.notify();
    }

    pub fn toggle_curseforge_mc_group(&mut self, mc_ver: String, cx: &mut Context<Self>) {
        if let Some(detail) = &mut self.curseforge_mod_detail {
            detail.user_interacted = true;
            if !detail.expanded_mc_groups.remove(&mc_ver) {
                detail.expanded_mc_groups.insert(mc_ver);
            }
            cx.notify();
        }
    }

    pub fn select_curseforge_loader_group(&mut self, slug: String, cx: &mut Context<Self>) {
        if let Some(detail) = &mut self.curseforge_mod_detail {
            detail.user_interacted = true;
            detail.selected_loader_group = slug;
            detail.expanded_mc_groups = compute_curseforge_default_expanded(
                &detail.files,
                &detail.selected_loader_group,
                detail.preferred_mc_version.as_deref(),
            );
            cx.notify();
        }
    }

    pub fn reload_curseforge_detail(&mut self, cx: &mut Context<Self>) {
        let api_key = runtime_curseforge_fallback_api_key().unwrap_or_default();
        let Some(detail) = &mut self.curseforge_mod_detail else {
            return;
        };
        self.cf_detail_req_seq = self.cf_detail_req_seq.wrapping_add(1);
        let request_id = self.cf_detail_req_seq;
        let mod_id = detail.hit.id;
        let preferred_mc_version = detail.preferred_mc_version.clone();
        let preferred_loader = detail.preferred_loader;
        detail.request_id = request_id;
        detail.loading = true;
        detail.loading_all_files = false;
        detail.error = None;
        detail.files.clear();
        detail.total_files_count = 0;
        detail.user_interacted = false;
        detail.dep_meta.clear();
        detail.dep_meta_inflight.clear();
        detail.dep_meta_loading = false;
        detail.selected_dep_ids.clear();
        detail.initialized_dep_ids.clear();
        self.bridge.send(CoreCommand::FetchCurseForgeFiles {
            api_key,
            mod_id,
            request_id,
            preferred_mc_version,
            preferred_loader,
        });
        cx.notify();
    }

    pub fn toggle_mod_detail_dep(
        &mut self,
        source: ModDownloadSource,
        dep_id: String,
        cx: &mut Context<Self>,
    ) {
        let selected_set = match source {
            ModDownloadSource::Modrinth => self
                .modrinth_project_detail
                .as_mut()
                .map(|d| &mut d.selected_dep_ids),
            ModDownloadSource::CurseForge => self
                .curseforge_mod_detail
                .as_mut()
                .map(|d| &mut d.selected_dep_ids),
        };
        if let Some(set) = selected_set
            && !set.remove(&dep_id)
        {
            set.insert(dep_id);
        }
        cx.notify();
    }

    pub fn set_mod_detail_deps_for_scope(
        &mut self,
        source: ModDownloadSource,
        scope_ids: Vec<String>,
        select_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let selected_set = match source {
            ModDownloadSource::Modrinth => self
                .modrinth_project_detail
                .as_mut()
                .map(|d| &mut d.selected_dep_ids),
            ModDownloadSource::CurseForge => self
                .curseforge_mod_detail
                .as_mut()
                .map(|d| &mut d.selected_dep_ids),
        };
        if let Some(set) = selected_set {
            for id in scope_ids {
                set.remove(&id);
            }
            for id in select_ids {
                set.insert(id);
            }
        }
        cx.notify();
    }

    /// 将尚未进入内存缓存的远程图标 URL 批量排入后台异步下载与磁盘缓存队列（UI 线程零文件 I/O）。
    pub fn enqueue_remote_icons(&mut self, urls: impl IntoIterator<Item = String>) {
        let cache_dir = default_icon_cache_dir();
        let mut to_fetch = Vec::new();
        for url in urls {
            let trimmed = url.trim();
            if trimmed.is_empty()
                || self.mod_icon_cache.contains_key(trimmed)
                || self.mod_icon_inflight.contains(trimmed)
            {
                continue;
            }
            self.mod_icon_inflight.insert(trimmed.to_string());
            to_fetch.push(trimmed.to_string());
        }
        if !to_fetch.is_empty() {
            self.bridge.send(CoreCommand::FetchRemoteIcons {
                urls: to_fetch,
                cache_dir,
            });
        }
    }

    // ========================================================================
    // CoreEvent 响应处理（由 AppStore 分发调用）
    // ========================================================================

    pub fn on_manifest_loaded(&mut self, manifest: VersionManifest, cx: &mut Context<Self>) {
        self.manifest_loading = false;
        self.manifest_error = None;
        self.version_manifest = Some(manifest);
        self.manifest_revision = self.manifest_revision.wrapping_add(1);
        cx.emit(DownloadSignal::ManifestUpdated);
        cx.notify();
    }

    pub fn on_manifest_failed(&mut self, err: &str, cx: &mut Context<Self>) {
        self.manifest_loading = false;
        self.manifest_error = Some(brief_ui_error(err, "拉取版本清单失败，请检查网络设置"));
        cx.notify();
    }

    pub fn on_loader_versions_loaded(
        &mut self,
        mc_version: &str,
        loader_kind: LoaderKind,
        versions: Vec<LoaderVersionOption>,
        cx: &mut Context<Self>,
    ) {
        if self.loader_fetch.mc_version == mc_version
            && self.loader_fetch.loader_kind == loader_kind
        {
            self.loader_fetch.loading = false;
            self.loader_fetch.error = None;
            self.loader_fetch.available_loaders = versions;
            self.loader_fetch.revision = self.loader_fetch.revision.wrapping_add(1);
            cx.emit(DownloadSignal::LoaderVersionsUpdated);
            cx.notify();
        }
    }

    pub fn on_loader_versions_failed(
        &mut self,
        mc_version: &str,
        loader_kind: LoaderKind,
        ui_err: String,
        cx: &mut Context<Self>,
    ) {
        if self.loader_fetch.mc_version == mc_version
            && self.loader_fetch.loader_kind == loader_kind
        {
            self.loader_fetch.loading = false;
            self.loader_fetch.error = Some(ui_err);
            self.loader_fetch.revision = self.loader_fetch.revision.wrapping_add(1);
            cx.notify();
        }
    }

    pub fn on_download_updated(
        &mut self,
        snapshot: Option<DownloadTaskSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if let Some(snap) = &snapshot
            && let Some(task) = &mut self.install_task
            && task.is_active()
        {
            task.stage = snap.stage.clone();
            task.percent = snap.percent;
            task.speed_bps = snap.speed_bps;
            task.done_files = snap.done_files;
            task.total_files = snap.total_files;
            task.can_pause = snap.can_pause;
            task.phase = if snap.paused && snap.can_pause {
                InstallTaskPhase::Paused
            } else {
                InstallTaskPhase::Running
            };
        }
        self.active_download = snapshot;
        cx.notify();
    }

    pub fn on_install_completed(
        &mut self,
        game_dir: &Path,
        instance_name: &str,
        restricted_mods: Vec<RestrictedModInfo>,
        warnings: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let restricted_count = restricted_mods.len();
        let inst_dir = game_dir.join("versions").join(instance_name);
        self.active_download = None;
        if let Some(task) = &mut self.install_task {
            task.stage = if restricted_count > 0 {
                format!(
                    "「{instance_name}」导入完成，但有 {restricted_count} 个受限 Mod 需手动下载补齐"
                )
            } else {
                format!("「{instance_name}」安装完成，可立即前往主页启动")
            };
            task.percent = 100;
            task.speed_bps = 0;
            task.phase = InstallTaskPhase::Completed;
            task.instance_dir = Some(inst_dir);
            task.restricted_mods = restricted_mods;
            task.import_warnings = warnings;
        }
        cx.notify();
    }

    pub fn on_install_cancelled(&mut self, instance_name: &str, cx: &mut Context<Self>) {
        self.active_download = None;
        if let Some(task) = &mut self.install_task {
            task.stage = format!("已取消「{instance_name}」的下载安装任务");
            task.speed_bps = 0;
            task.phase = InstallTaskPhase::Cancelled;
        }
        cx.notify();
    }

    pub fn on_install_failed(&mut self, ui_err: String, cx: &mut Context<Self>) {
        self.active_download = None;
        if let Some(task) = &mut self.install_task {
            task.stage = "安装过程中遇到错误".to_string();
            task.speed_bps = 0;
            task.phase = InstallTaskPhase::Failed(ui_err);
        }
        cx.notify();
    }

    pub fn clear_active_download_on_game_stop(&mut self, cx: &mut Context<Self>) {
        if self.active_download.take().is_some() {
            cx.notify();
        }
    }

    pub fn on_modrinth_search_loaded(
        &mut self,
        request_id: u64,
        project_type: ModrinthProjectType,
        hits: Vec<ModrinthSearchHit>,
        total_hits: usize,
        append: bool,
        cx: &mut Context<Self>,
    ) {
        if self
            .mr_search_req_seq
            .get(&project_type)
            .copied()
            .is_some_and(|latest| latest != request_id)
        {
            return;
        }
        if !append {
            self.modrinth_loading = false;
            self.modrinth_error = None;
        }
        let icon_urls: Vec<String> = hits
            .iter()
            .filter_map(|h| h.icon_url.clone())
            .filter(|u| !u.trim().is_empty())
            .collect();
        let batch_empty = hits.is_empty();
        let list = match project_type {
            ModrinthProjectType::Mod => &mut self.modrinth_mod_hits,
            ModrinthProjectType::Modpack => &mut self.modrinth_pack_hits,
            ModrinthProjectType::ResourcePack => &mut self.modrinth_rp_hits,
            ModrinthProjectType::Shader => &mut self.modrinth_shader_hits,
        };
        if append {
            let mut existing: HashSet<String> = list.iter().map(|h| h.project_id.clone()).collect();
            for h in hits {
                if existing.insert(h.project_id.clone()) {
                    list.push(h);
                }
            }
        } else {
            *list = hits;
        }
        let loaded_len = list.len();
        let page = self.modrinth_page_mut(project_type);
        page.loading_more = false;
        page.total_hits = total_hits.max(loaded_len);
        page.exhausted = batch_empty || (total_hits > 0 && loaded_len >= total_hits);
        if !append {
            page.scroll_reset_epoch = page.scroll_reset_epoch.wrapping_add(1);
        }
        self.enqueue_remote_icons(icon_urls);
        cx.notify();
    }

    pub fn on_modrinth_search_failed(
        &mut self,
        request_id: u64,
        project_type: ModrinthProjectType,
        error: &str,
        append: bool,
        cx: &mut Context<Self>,
    ) {
        if self
            .mr_search_req_seq
            .get(&project_type)
            .copied()
            .is_some_and(|latest| latest != request_id)
        {
            return;
        }
        if append {
            self.modrinth_page_mut(project_type).loading_more = false;
        } else {
            self.modrinth_loading = false;
            self.modrinth_error = Some(brief_ui_error(error, "检索失败，请检查网络连接后重试"));
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_modrinth_versions_loaded(
        &mut self,
        project_id: &str,
        request_id: u64,
        versions: Vec<ModrinthVersion>,
        append: bool,
        loaded_batches: usize,
        total_batches: usize,
        finished: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(detail) = &mut self.modrinth_project_detail
            && detail.hit.project_id == project_id
            && detail.request_id == request_id
        {
            detail.loaded_batches = loaded_batches;
            detail.total_batches = total_batches;
            detail.loading_more_versions = !finished;

            if append {
                let mut existing: HashSet<String> =
                    detail.versions.iter().map(|v| v.id.clone()).collect();
                for v in versions {
                    if existing.insert(v.id.clone()) {
                        detail.versions.push(v);
                    }
                }
                detail
                    .versions
                    .sort_by(|a, b| b.date_published.cmp(&a.date_published));
                if !detail.user_interacted {
                    if matches!(
                        detail.project_type,
                        ModrinthProjectType::Mod | ModrinthProjectType::Modpack
                    ) && let Some(pref_loader) = detail
                        .preferred_loader
                        .filter(|l| *l != LoaderKind::Vanilla)
                        .map(|l| l.slug().to_string())
                        && !detail
                            .selected_loader_group
                            .eq_ignore_ascii_case(&pref_loader)
                        && detail.versions.iter().any(|v| {
                            v.loaders
                                .iter()
                                .any(|l| l.eq_ignore_ascii_case(&pref_loader))
                        })
                    {
                        detail.selected_loader_group = pref_loader;
                    }
                    detail.expanded_mc_groups = compute_modrinth_default_expanded(
                        &detail.versions,
                        &detail.selected_loader_group,
                        detail.preferred_mc_version.as_deref(),
                    );
                }
            } else {
                detail.loading = false;
                detail.error = None;
                let chosen_group = match detail.project_type {
                    ModrinthProjectType::ResourcePack | ModrinthProjectType::Shader => {
                        "all".to_string()
                    }
                    ModrinthProjectType::Mod | ModrinthProjectType::Modpack => {
                        let preferred = detail
                            .preferred_loader
                            .filter(|l| *l != LoaderKind::Vanilla)
                            .map(|l| l.slug().to_string());
                        preferred
                            .filter(|p| {
                                versions
                                    .iter()
                                    .any(|v| v.loaders.iter().any(|l| l.eq_ignore_ascii_case(p)))
                            })
                            .or_else(|| {
                                ["fabric", "neoforge", "forge", "quilt"]
                                    .into_iter()
                                    .find(|&slug| {
                                        versions.iter().any(|v| {
                                            v.loaders.iter().any(|l| l.eq_ignore_ascii_case(slug))
                                        })
                                    })
                                    .map(String::from)
                            })
                            .or_else(|| {
                                versions
                                    .iter()
                                    .flat_map(|v| v.loaders.iter())
                                    .next()
                                    .map(|s| s.to_ascii_lowercase())
                            })
                            .unwrap_or_else(|| "all".to_string())
                    }
                };
                detail.selected_loader_group = chosen_group;
                detail.versions = versions;
                detail.expanded_mc_groups = compute_modrinth_default_expanded(
                    &detail.versions,
                    &detail.selected_loader_group,
                    detail.preferred_mc_version.as_deref(),
                );
            }
        }
        self.sync_modrinth_detail_dependencies();
        cx.notify();
    }

    pub fn on_modrinth_versions_failed(
        &mut self,
        project_id: &str,
        request_id: u64,
        error: &str,
        append: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(detail) = &mut self.modrinth_project_detail
            && detail.hit.project_id == project_id
            && detail.request_id == request_id
        {
            detail.loading_more_versions = false;
            if !append {
                detail.loading = false;
                detail.error = Some(brief_ui_error(error, "拉取版本列表失败，请稍后重试"));
            }
        }
        cx.notify();
    }

    pub fn on_curseforge_search_loaded(
        &mut self,
        request_id: u64,
        hits: Vec<CurseForgeModHit>,
        total_count: usize,
        append: bool,
        cx: &mut Context<Self>,
    ) {
        if self.cf_search_req_seq != 0 && self.cf_search_req_seq != request_id {
            return;
        }
        if !append {
            self.curseforge_loading = false;
            self.curseforge_error = None;
        }
        let icon_urls: Vec<String> = hits
            .iter()
            .filter_map(|h| h.icon_url.clone())
            .filter(|u| !u.trim().is_empty())
            .collect();
        let batch_empty = hits.is_empty();
        if append {
            let mut existing: HashSet<u64> =
                self.curseforge_mod_hits.iter().map(|h| h.id).collect();
            for h in hits {
                if existing.insert(h.id) {
                    self.curseforge_mod_hits.push(h);
                }
            }
        } else {
            self.curseforge_mod_hits = hits;
        }
        let loaded_len = self.curseforge_mod_hits.len();
        let page = &mut self.curseforge_mod_page;
        page.loading_more = false;
        page.total_hits = total_count.max(loaded_len);
        page.exhausted = batch_empty || (total_count > 0 && loaded_len >= total_count);
        if !append {
            page.scroll_reset_epoch = page.scroll_reset_epoch.wrapping_add(1);
        }
        self.enqueue_remote_icons(icon_urls);
        cx.notify();
    }

    pub fn on_curseforge_search_failed(
        &mut self,
        request_id: u64,
        error: &str,
        append: bool,
        cx: &mut Context<Self>,
    ) {
        if self.cf_search_req_seq != 0 && self.cf_search_req_seq != request_id {
            return;
        }
        if append {
            self.curseforge_mod_page.loading_more = false;
        } else {
            self.curseforge_loading = false;
            self.curseforge_error = Some(brief_ui_error(error, "模组检索失败，请检查网络后重试"));
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_curseforge_files_loaded(
        &mut self,
        mod_id: u64,
        request_id: u64,
        files: Vec<CurseForgeFile>,
        total_count: usize,
        append: bool,
        finished: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(detail) = &mut self.curseforge_mod_detail
            && detail.hit.id == mod_id
            && detail.request_id == request_id
        {
            detail.total_files_count = total_count.max(detail.files.len());
            detail.loading_all_files = !finished;
            if append {
                let mut existing_ids: HashSet<u64> = detail.files.iter().map(|f| f.id).collect();
                for f in files {
                    if existing_ids.insert(f.id) {
                        detail.files.push(f);
                    }
                }
                detail.files.sort_by(|a, b| b.file_date.cmp(&a.file_date));
                detail.total_files_count = detail.total_files_count.max(detail.files.len());
                if !detail.user_interacted {
                    if let Some(pref_loader) = detail
                        .preferred_loader
                        .filter(|l| *l != LoaderKind::Vanilla)
                        .map(|l| l.slug().to_string())
                        && !detail
                            .selected_loader_group
                            .eq_ignore_ascii_case(&pref_loader)
                        && detail.files.iter().any(|f| {
                            f.loaders()
                                .iter()
                                .any(|l| l.eq_ignore_ascii_case(&pref_loader))
                        })
                    {
                        detail.selected_loader_group = pref_loader;
                    }
                    detail.expanded_mc_groups = compute_curseforge_default_expanded(
                        &detail.files,
                        &detail.selected_loader_group,
                        detail.preferred_mc_version.as_deref(),
                    );
                }
            } else {
                detail.loading = false;
                detail.error = None;
                detail.files = files;
                detail.total_files_count = total_count.max(detail.files.len());
                let mut available_loaders: Vec<String> = Vec::new();
                for f in &detail.files {
                    for l in f.loaders() {
                        if !available_loaders.iter().any(|x| x.eq_ignore_ascii_case(&l)) {
                            available_loaders.push(l);
                        }
                    }
                }
                for l in &detail.hit.loaders {
                    if !available_loaders.iter().any(|x| x.eq_ignore_ascii_case(l)) {
                        available_loaders.push(l.to_ascii_lowercase());
                    }
                }
                let preferred = detail
                    .preferred_loader
                    .filter(|l| *l != LoaderKind::Vanilla)
                    .map(|l| l.slug().to_string());
                let chosen = preferred
                    .filter(|p| available_loaders.iter().any(|l| l.eq_ignore_ascii_case(p)))
                    .or_else(|| {
                        ["fabric", "neoforge", "forge", "quilt"]
                            .into_iter()
                            .find(|&slug| {
                                available_loaders
                                    .iter()
                                    .any(|l| l.eq_ignore_ascii_case(slug))
                            })
                            .map(String::from)
                    })
                    .or_else(|| available_loaders.into_iter().next())
                    .unwrap_or_else(|| "all".to_string());
                detail.selected_loader_group = chosen;
                detail.expanded_mc_groups = compute_curseforge_default_expanded(
                    &detail.files,
                    &detail.selected_loader_group,
                    detail.preferred_mc_version.as_deref(),
                );
            }
        }
        self.sync_curseforge_detail_dependencies();
        cx.notify();
    }

    pub fn on_curseforge_files_failed(
        &mut self,
        mod_id: u64,
        request_id: u64,
        error: &str,
        append: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(detail) = &mut self.curseforge_mod_detail
            && detail.hit.id == mod_id
            && detail.request_id == request_id
        {
            detail.loading_all_files = false;
            if !append {
                detail.loading = false;
                detail.error = Some(brief_ui_error(error, "拉取版本列表失败，请稍后重试"));
            }
        }
        cx.notify();
    }

    pub fn on_remote_icon_cached(&mut self, url: String, path: PathBuf, cx: &mut Context<Self>) {
        self.mod_icon_inflight.remove(&url);
        self.mod_icon_cache.insert(url, path);
        cx.notify();
    }

    pub fn on_mod_dependencies_meta_loaded(
        &mut self,
        source: ModDownloadSource,
        request_id: u64,
        items: Vec<DetailDependencyMeta>,
        cx: &mut Context<Self>,
    ) {
        let mut icon_urls = Vec::new();
        match source {
            ModDownloadSource::Modrinth => {
                if let Some(detail) = &mut self.modrinth_project_detail
                    && detail.request_id == request_id
                {
                    detail.dep_meta_loading = false;
                    for item in items {
                        if let Some(url) = item
                            .icon_url
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            icon_urls.push(url.to_string());
                        }
                        detail.dep_meta.insert(item.id.clone(), item);
                    }
                }
            }
            ModDownloadSource::CurseForge => {
                if let Some(detail) = &mut self.curseforge_mod_detail
                    && detail.request_id == request_id
                {
                    detail.dep_meta_loading = false;
                    for item in items {
                        if let Some(url) = item
                            .icon_url
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            icon_urls.push(url.to_string());
                        }
                        detail.dep_meta.insert(item.id.clone(), item);
                    }
                }
            }
        }
        self.enqueue_remote_icons(icon_urls);
        cx.notify();
    }

    fn sync_modrinth_detail_dependencies(&mut self) {
        let Some(detail) = &mut self.modrinth_project_detail else {
            return;
        };
        if detail.project_type != ModrinthProjectType::Mod {
            return;
        }
        let self_pid = detail.hit.project_id.clone();
        let request_id = detail.request_id;
        let mut dep_required: HashMap<String, bool> = HashMap::new();
        for v in &detail.versions {
            for dep in &v.dependencies {
                let is_req = dep.dependency_type.eq_ignore_ascii_case("required");
                let is_opt = dep.dependency_type.eq_ignore_ascii_case("optional");
                if !is_req && !is_opt {
                    continue;
                }
                let Some(pid) = dep
                    .project_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != self_pid)
                else {
                    continue;
                };
                let entry = dep_required.entry(pid.to_string()).or_insert(false);
                if is_req {
                    *entry = true;
                }
            }
        }
        let mut missing_ids = Vec::new();
        for (pid, is_req) in dep_required {
            if detail.initialized_dep_ids.insert(pid.clone()) && is_req {
                detail.selected_dep_ids.insert(pid.clone());
            }
            if !detail.dep_meta.contains_key(&pid) && detail.dep_meta_inflight.insert(pid.clone()) {
                missing_ids.push(pid);
            }
        }
        if !missing_ids.is_empty() {
            detail.dep_meta_loading = true;
            self.bridge.send(CoreCommand::FetchModDependenciesMeta {
                source: ModDownloadSource::Modrinth,
                request_id,
                api_key: None,
                dep_ids: missing_ids,
            });
        }
    }

    fn sync_curseforge_detail_dependencies(&mut self) {
        let api_key = runtime_curseforge_fallback_api_key();
        let Some(detail) = &mut self.curseforge_mod_detail else {
            return;
        };
        let self_mod_id = detail.hit.id;
        let request_id = detail.request_id;
        let mut dep_required: HashMap<String, bool> = HashMap::new();
        for f in &detail.files {
            for dep in &f.dependencies {
                if dep.mod_id == 0 || dep.mod_id == self_mod_id {
                    continue;
                }
                if !dep.is_required() && !dep.is_optional() {
                    continue;
                }
                let entry = dep_required.entry(dep.mod_id.to_string()).or_insert(false);
                if dep.is_required() {
                    *entry = true;
                }
            }
        }
        let mut missing_ids = Vec::new();
        for (id_str, is_req) in dep_required {
            if detail.initialized_dep_ids.insert(id_str.clone()) && is_req {
                detail.selected_dep_ids.insert(id_str.clone());
            }
            if !detail.dep_meta.contains_key(&id_str)
                && detail.dep_meta_inflight.insert(id_str.clone())
            {
                missing_ids.push(id_str);
            }
        }
        if !missing_ids.is_empty() {
            detail.dep_meta_loading = true;
            self.bridge.send(CoreCommand::FetchModDependenciesMeta {
                source: ModDownloadSource::CurseForge,
                request_id,
                api_key,
                dep_ids: missing_ids,
            });
        }
    }
}

/// 将 Modrinth 搜索结果携带的已知游戏版本去重并按「预选优先 + 最新倒序」排列。
fn sort_known_mc_versions_for_stream(
    raw_versions: &[String],
    preferred_mc: Option<&str>,
) -> Vec<String> {
    let mut list: Vec<String> = Vec::new();
    for v in raw_versions {
        let trimmed = v.trim();
        if !trimmed.is_empty() && !list.iter().any(|x| x.eq_ignore_ascii_case(trimmed)) {
            list.push(trimmed.to_string());
        }
    }
    list.sort_by(|a, b| compare_mc_version_desc(a, b, preferred_mc));
    list
}

/// 计算 Modrinth 详情页在指定加载器分组下默认展开的游戏版本分组集合。
fn compute_modrinth_default_expanded(
    versions: &[ModrinthVersion],
    loader_group: &str,
    preferred_mc: Option<&str>,
) -> HashSet<String> {
    let mut group_names: Vec<String> = Vec::new();
    for v in versions {
        let loader_ok = loader_group == "all"
            || v.loaders
                .iter()
                .any(|l| l.eq_ignore_ascii_case(loader_group));
        if !loader_ok {
            continue;
        }
        if v.game_versions.is_empty() {
            if !group_names.iter().any(|g| g == UNKNOWN_MC_VERSION_GROUP) {
                group_names.push(UNKNOWN_MC_VERSION_GROUP.to_string());
            }
        } else {
            for gv in &v.game_versions {
                if !group_names.iter().any(|g| g == gv) {
                    group_names.push(gv.clone());
                }
            }
        }
    }
    group_names.sort_by(|a, b| compare_mc_version_desc(a, b, preferred_mc));
    default_expanded_mc_groups(&group_names, preferred_mc)
}

/// 计算 CurseForge 详情页在指定加载器分组下默认展开的游戏版本分组集合。
fn compute_curseforge_default_expanded(
    files: &[CurseForgeFile],
    loader_group: &str,
    preferred_mc: Option<&str>,
) -> HashSet<String> {
    let mut group_names: Vec<String> = Vec::new();
    for f in files {
        let loader_ok = loader_group == "all"
            || f.loaders()
                .iter()
                .any(|l| l.eq_ignore_ascii_case(loader_group));
        if !loader_ok {
            continue;
        }
        let mc_vers = f.mc_versions();
        if mc_vers.is_empty() {
            if !group_names.iter().any(|g| g == UNKNOWN_MC_VERSION_GROUP) {
                group_names.push(UNKNOWN_MC_VERSION_GROUP.to_string());
            }
        } else {
            for gv in mc_vers {
                if !group_names.iter().any(|g| g == &gv) {
                    group_names.push(gv);
                }
            }
        }
    }
    group_names.sort_by(|a, b| compare_mc_version_desc(a, b, preferred_mc));
    default_expanded_mc_groups(&group_names, preferred_mc)
}
