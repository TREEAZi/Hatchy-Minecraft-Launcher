//! 全局 UI 应用状态（动态 `versions/` 扫描、多游戏目录、下载三步向导、自动续期与 Modrinth 生态）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hatchy_core::auth::{
    Account, CapeTextureData, MicrosoftOAuthStartInfo, MinecraftProfile, SkinTextureData,
    YggdrasilAuthSession, ensure_official_default_skins, is_valid_png_file, offline_uuid,
};
use hatchy_core::download::set_global_http_proxy;
use hatchy_core::instance::{
    ModFileEntry, ResourceLinkStatus, ScannedVersion, SharedResourceKind, VersionSettings,
    default_minecraft_dir, detect_default_minecraft_dirs, inspect_resource_link, list_mods,
    scan_game_dir_versions,
};
use hatchy_core::java::{JavaInstallation, required_java_major, select_best_java};
use hatchy_core::launch::CrashDiagnosis;
use hatchy_core::loader::{LoaderKind, LoaderVersionOption};
use hatchy_core::meta::{VersionManifest, VersionSummary, VersionType};
use hatchy_core::multiplayer::{
    ActiveRoomSummary, ExtraPortProtocol, ExtraPortSpec, HostGuardMetrics, LanWorldInfo,
};
use hatchy_core::platform::{
    CurseForgeFile, CurseForgeModHit, LocalModUpdateInfo, McmodDatabase, ModpackPreview,
    ModrinthProjectType, ModrinthSearchHit, ModrinthVersion, RestrictedModInfo,
};
use hatchy_core::system::{SystemMemoryInfo, query_system_memory};
use hatchy_core::updater::AvailableUpdate;
use hatchy_storage::{
    AccountStore, AppConfig, CustomThemeSpec, PlaytimeDashboardSnapshot, PlaytimeRange,
    PlaytimeRepository, SavedSkinEntry, SkinLibraryRepository, SkinModelVariant, StoredAccount,
    StoredAccountKind, ThemeMode, scan_custom_themes, unix_now_secs,
};
use tracing::warn;

use crate::runtime::DownloadTaskSnapshot;
use crate::theme::{HatchyColors, HatchyPalette};

pub const MAX_LOG_LINES: usize = 5000;

/// 单版本「存档与资源」页某类目录的磁盘状态快照（避免 120fps 动画帧内反复执行磁盘 I/O）。
#[derive(Debug, Clone)]
pub struct ResourceDirSnapshot {
    pub status: ResourceLinkStatus,
    pub linked_entry_count: Option<usize>,
}

/// 单版本「存档与资源」页离线缓存快照。
#[derive(Debug, Clone, Default)]
pub struct VersionContentSnapshot {
    pub version_dir: PathBuf,
    pub dirs: HashMap<SharedResourceKind, ResourceDirSnapshot>,
    pub saves_list: Vec<String>,
    pub other_version_labels: HashMap<(PathBuf, SharedResourceKind), String>,
}

/// 左侧导航栏主页面路由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppRoute {
    #[default]
    Home,
    Multiplayer,
    Playtime,
    Wardrobe,
    Instances,
    Download,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    Logs,
    Settings,
}

/// 内置联机页未连接态的功能页签（支持左右滑动切换）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MultiplayerSetupTab {
    /// 创建房间（房主）
    #[default]
    Host,
    /// 加入房间（访客）
    Join,
}

/// 内置联机页运行时状态。
#[derive(Debug, Clone)]
pub struct MultiplayerUiState {
    /// 是否正在建房 / 加房 / 退出中
    pub busy: bool,
    /// 忙碌状态提示文案
    pub busy_label: String,
    /// 当前已连接的房间摘要（为 `None` 表示未联机）
    pub active_room: Option<ActiveRoomSummary>,
    /// 房主守卫实时指标（在线玩家 + 非法连接拦截数）
    pub host_metrics: HostGuardMetrics,
    /// 本地自动扫描到的 Minecraft 局域网世界列表（UDP 4445）
    pub lan_worlds: Vec<LanWorldInfo>,
    /// 房主在列表中点选的局域网世界端口
    pub selected_lan_port: Option<u16>,
    /// 未连接态当前选中的页签（创建房间 / 加入房间）
    pub setup_tab: MultiplayerSetupTab,
    /// 页签切换计数（用于触发方向性左右滑动入场动画）
    pub setup_tab_seq: u64,
    /// 是否展开「高级选项（附加端口，最多 2 个）」
    pub advanced_open: bool,
    /// 房主待生效的附加模组端口列表（最多 2 个）
    pub extra_ports: Vec<ExtraPortSpec>,
    /// 附加端口新增条目的协议切换（TCP / UDP）
    pub extra_port_proto: ExtraPortProtocol,
    /// 开房最大人数（2~16）
    pub max_players: u8,
    /// 最近一次联机错误提示
    pub error: Option<String>,
}

impl Default for MultiplayerUiState {
    fn default() -> Self {
        Self {
            busy: false,
            busy_label: String::new(),
            active_room: None,
            host_metrics: HostGuardMetrics::default(),
            lan_worlds: Vec::new(),
            selected_lan_port: None,
            setup_tab: MultiplayerSetupTab::Host,
            setup_tab_seq: 0,
            advanced_open: false,
            extra_ports: Vec::new(),
            extra_port_proto: ExtraPortProtocol::Udp,
            max_players: 8,
            error: None,
        }
    }
}

/// 当用户在「皮肤与披风」页触发云端操作但正版令牌待续期时，暂存挂起动作以便续期后自动执行。
#[derive(Debug, Clone)]
pub enum PendingWardrobeAction {
    FetchProfile {
        uuid: String,
    },
    UploadSkin {
        uuid: String,
        variant: SkinModelVariant,
        png_bytes: Vec<u8>,
        filename: String,
    },
    SetCape {
        uuid: String,
        cape_id: Option<String>,
    },
}

/// 3D 皮肤与披风管理页运行时状态。
#[derive(Debug, Clone)]
pub struct WardrobeState {
    /// 当前已加载云端档案对应的微软账号 UUID
    pub account_uuid: Option<String>,
    /// Mojang 官方档案（包含当前激活皮肤与所有已拥有披风）
    pub profile: Option<MinecraftProfile>,
    /// 是否正在拉取云端档案
    pub loading: bool,
    /// 是否正在执行皮肤同步或披风切换
    pub busy: bool,
    /// 最近一次拉取或修改的错误信息
    pub error: Option<String>,
    /// 当前在 3D 舞台中展示的皮肤纹理
    pub skin_texture: Arc<SkinTextureData>,
    /// 当前 3D 舞台中展示皮肤对应的原始标准 PNG 字节（供一键「同步当前皮肤与模型到云端」使用）
    pub current_skin_png: Option<Vec<u8>>,
    /// 当前 3D 舞台中展示皮肤的名称标签（如 `"当前云端皮肤"`、`"Steve"` 或自定义皮肤名）
    pub current_skin_label: String,
    /// 纹理变更递增序号（用于驱动 3D 预览缓存失效）
    pub texture_epoch: u64,
    /// 当前在 3D 舞台中展示的披风纹理（`None` 表示不佩戴或未拥有披风）
    pub cape_texture: Option<Arc<CapeTextureData>>,
    /// `cape_id -> 本地缓存的披风正面卡片预览 PNG 路径`
    pub cape_previews: HashMap<String, PathBuf>,
    /// 当前选中的角色手臂模型（Classic 宽臂 / Slim 纤细）
    pub selected_variant: SkinModelVariant,
    /// 若当前 3D 预览的是本地文件夹皮肤库中的某款皮肤，记录其稳定 `id`
    pub previewing_local_skin_id: Option<String>,
}

impl Default for WardrobeState {
    fn default() -> Self {
        let default_tex = SkinTextureData::default_hatchy_skin();
        let default_png = default_tex.to_png_bytes().ok();
        Self {
            account_uuid: None,
            profile: None,
            loading: false,
            busy: false,
            error: None,
            skin_texture: Arc::new(default_tex),
            current_skin_png: default_png,
            current_skin_label: "Steve".to_string(),
            texture_epoch: 1,
            cape_texture: None,
            cape_previews: HashMap::new(),
            selected_variant: SkinModelVariant::Classic,
            previewing_local_skin_id: None,
        }
    }
}

/// 下载中心顶部切换标签页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DownloadTab {
    #[default]
    Core,
    ModrinthMod,
    Modpack,
    ResourcePack,
    Shader,
}

/// 下载中心「游戏核心」版本类型筛选器。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VersionFilter {
    #[default]
    Release,
    Snapshot,
    All,
}

/// 下载中心「游戏核心」三步向导状态机。
#[derive(Debug, Clone, Default)]
pub enum DownloadCoreStep {
    /// Step 1：浏览筛选并选择目标 Minecraft 版本
    #[default]
    SelectVersion,
    /// Step 2：为实例命名并选择模组加载器（Vanilla / Fabric / Quilt / NeoForge / Forge）
    Configure {
        mc_version: String,
        loader_kind: LoaderKind,
        loader_version: Option<String>,
        available_loaders: Vec<LoaderVersionOption>,
        loading_loaders: bool,
        loader_error: Option<String>,
        /// 用户是否已手动编辑过实例名（未手动修改时切换加载器会自动更新命名）
        name_edited_manually: bool,
    },
    /// Step 3：独立下载安装详情页（支持暂停/继续与取消，以及 CurseForge 受限 Mod 手动补齐清单）
    Installing {
        instance_name: String,
        mc_version: String,
        loader_label: String,
        stage: String,
        percent: u8,
        speed_bps: u64,
        done_files: usize,
        total_files: usize,
        paused: bool,
        finished: bool,
        cancelled: bool,
        error: Option<String>,
        /// 安装完成后的实例隔离目录（用于受限 Mod 补齐页快捷打开）
        instance_dir: Option<PathBuf>,
        /// CurseForge 等整合包中无法自动下载、需手动补齐的受限 Mod 清单
        restricted_mods: Vec<RestrictedModInfo>,
        /// 导入完成后的非致命提示信息
        import_warnings: Vec<String>,
    },
}

/// 本地整合包导入前预览确认弹窗状态。
#[derive(Debug, Clone)]
pub struct ModpackImportModalState {
    /// 源整合包文件路径
    pub pack_path: PathBuf,
    /// 自动探测并解析出的整合包摘要
    pub preview: ModpackPreview,
    /// 当前选中的目标 Minecraft 版本号
    pub selected_mc_version: Option<String>,
    /// 当前选中的 Mod 加载器类型
    pub selected_loader_kind: LoaderKind,
    /// 当前选中的 Mod 加载器版本号
    pub selected_loader_version: Option<String>,
    /// 是否展开手动选择 MC 版本 / 加载器面板（通用包未识别时默认展开）
    pub manual_runtime_open: bool,
    /// 当前 MC 版本与加载器类型对应的可用加载器版本列表
    pub available_loaders: Vec<LoaderVersionOption>,
    /// 是否正在后台拉取加载器版本列表
    pub loading_loaders: bool,
    /// 加载器版本拉取失败时的错误提示
    pub loader_error: Option<String>,
}

/// 版本独立管理模式下的左侧子页面标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VersionManageTab {
    #[default]
    Overview,
    Mods,
    Content,
    Settings,
}

/// 模组详情页中展示的单个前置模组元信息（Modrinth / CurseForge 统一模型）。
#[derive(Debug, Clone)]
pub struct DetailDependencyMeta {
    /// 跨源稳定标识：Modrinth 为 `project_id`，CurseForge 为 `mod_id.to_string()`
    pub id: String,
    pub slug: String,
    pub name: String,
    pub icon_url: Option<String>,
}

/// 下载中心 Modrinth 通用项目详情页状态（覆盖模组、整合包、资源包与光影包）。
#[derive(Debug, Clone)]
pub struct ModrinthProjectDetailState {
    pub project_type: ModrinthProjectType,
    pub hit: ModrinthSearchHit,
    pub versions: Vec<ModrinthVersion>,
    pub loading: bool,
    pub error: Option<String>,
    /// 本次打开详情页的递增请求序号（用于丢弃旧回包与取消后台分批拉取）
    pub request_id: u64,
    /// 首屏展示后，后台是否仍在分批动态补齐剩余历史版本
    pub loading_more_versions: bool,
    /// 已完成的动态拉取批次数与总批次数
    pub loaded_batches: usize,
    pub total_batches: usize,
    /// 从外部列表传递进来的预选加载器（若该模组支持则进入详情页自动选中）
    pub preferred_loader: Option<LoaderKind>,
    /// 从外部列表下拉框传递进来的预选游戏版本（用于优先置顶并默认展开）
    pub preferred_mc_version: Option<String>,
    /// 当前选中的 Loader 分组标识（如 `"fabric"` / `"neoforge"` / `"quilt"` / `"forge"` / `"all"`）
    pub selected_loader_group: String,
    /// 当前详情页中已展开的游戏版本分组集合
    pub expanded_mc_groups: HashSet<String>,
    /// 用户是否已手动操作过加载器或展开/折叠分组（为 true 后后台补齐不再改写用户选择）
    pub user_interacted: bool,
    /// 后台批量拉取到的前置模组元信息缓存（`project_id -> DetailDependencyMeta`）
    pub dep_meta: HashMap<String, DetailDependencyMeta>,
    /// 已派发后台查询的前置 ID 集合（防止分批拉取时重复请求）
    pub dep_meta_inflight: HashSet<String>,
    /// 是否正在拉取前置模组名称与图标
    pub dep_meta_loading: bool,
    /// 用户勾选需要随主模组一并递归下载的前置项目 ID 集合
    pub selected_dep_ids: HashSet<String>,
    /// 已完成默认勾选初始化的前置 ID 集合（避免增量分批回包覆盖用户手工取消）
    pub initialized_dep_ids: HashSet<String>,
}

/// Adoptium JRE 自动下载进度快照。
#[derive(Debug, Clone)]
pub struct JavaDownloadProgress {
    pub major: u32,
    pub stage: String,
    pub percent: u8,
}

/// 当用户点击需要游戏目录的操作但当前目录为空时，挂起该意图并弹窗询问用户。
#[derive(Debug, Clone)]
pub enum PendingGameDirAction {
    /// 下载中心 Step 2 点击「开始下载安装」
    StartWizardInstall {
        mc_version: String,
        loader_kind: LoaderKind,
        loader_version: Option<String>,
        instance_name: String,
    },
    /// Modrinth 整合包「一键导入」（自动最新）
    InstallModrinthModpack { project_id: String, title: String },
    /// Modrinth 整合包详情页选择精确 Release 导入
    InstallModrinthModpackVersion {
        version: ModrinthVersion,
        title: String,
    },
    /// 导入本地 `.mrpack` 整合包文件
    ImportLocalMrpack { mrpack_path: PathBuf },
    /// 通用目录配置（如点击「重新扫描」「打开目录」时触发）
    SetupOnly,
}

/// 下载中心「模组」页数据源切换（Modrinth / CurseForge）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModDownloadSource {
    #[default]
    Modrinth,
    CurseForge,
}

/// 模组/资源列表的分页加载状态。
#[derive(Debug, Clone, Default)]
pub struct SearchPagination {
    /// 服务端报告的总匹配条目数
    pub total_hits: usize,
    /// 是否正在拉取下一页（防止触底重复派发）
    pub loading_more: bool,
    /// 是否已加载完全部条目
    pub exhausted: bool,
    /// 最近一次搜索使用的条件（确保自动加载下一页时沿用相同条件）
    pub query: String,
    pub mc_version: Option<String>,
    pub loader: Option<LoaderKind>,
    /// 搜索列表回顶复位序号（发起新检索或首屏结果到达时递增，驱动滚动条回到顶端）
    pub scroll_reset_epoch: u64,
}

/// 下载中心 CurseForge 模组详情页状态。
#[derive(Debug, Clone)]
pub struct CurseForgeModDetailState {
    pub hit: CurseForgeModHit,
    pub files: Vec<CurseForgeFile>,
    pub loading: bool,
    pub error: Option<String>,
    /// 本次打开详情页的递增请求序号（用于丢弃旧请求残余回包与取消后台分页）
    pub request_id: u64,
    /// 服务端返回的该模组全部文件总数
    pub total_files_count: usize,
    /// 首页渲染完成后，后台是否仍在并发拉取剩余历史版本文件
    pub loading_all_files: bool,
    /// 从外部列表传递进来的预选加载器（若该模组支持则进入详情页自动选中）
    pub preferred_loader: Option<LoaderKind>,
    /// 从外部列表下拉框传递进来的预选游戏版本（用于优先置顶并默认展开）
    pub preferred_mc_version: Option<String>,
    /// 当前选中的 Loader 分组标识（如 `"fabric"` / `"neoforge"` / `"forge"` / `"quilt"` / `"all"`）
    pub selected_loader_group: String,
    /// 当前详情页中已展开的游戏版本分组集合
    pub expanded_mc_groups: HashSet<String>,
    /// 用户是否已手动操作过加载器或展开/折叠分组（为 true 后后台补齐不再改写用户选择）
    pub user_interacted: bool,
    /// 后台批量拉取到的前置模组元信息缓存（`mod_id.to_string() -> DetailDependencyMeta`）
    pub dep_meta: HashMap<String, DetailDependencyMeta>,
    /// 已派发后台查询的前置 ID 集合（防止分批拉取时重复请求）
    pub dep_meta_inflight: HashSet<String>,
    /// 是否正在拉取前置模组名称与图标
    pub dep_meta_loading: bool,
    /// 用户勾选需要随主模组一并递归下载的前置模组 ID 集合
    pub selected_dep_ids: HashSet<String>,
    /// 已完成默认勾选初始化的前置 ID 集合（避免增量分页回包覆盖用户手工取消）
    pub initialized_dep_ids: HashSet<String>,
}

/// 账号管理弹窗顶部标签页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AccountModalTab {
    #[default]
    List,
    AddMicrosoft,
    AddYggdrasil,
    AddOffline,
}

/// Authlib-Injector 外置皮肤站登录状态机。
#[derive(Debug, Clone, Default)]
pub enum YggdrasilLoginState {
    #[default]
    Idle,
    Authenticating,
    ChooseProfile(YggdrasilAuthSession),
    Error(String),
}

/// 微软正版登录状态机。
#[derive(Debug, Clone, Default)]
pub enum MicrosoftLoginState {
    #[default]
    Idle,
    /// 正在启动本地回调监听并生成授权链接
    Starting,
    /// 已唤起系统浏览器，等待用户完成授权并回跳本地回调端口
    WaitingBrowser(MicrosoftOAuthStartInfo),
    /// 已收到浏览器授权回调，正在换取令牌与 Minecraft 档案
    Exchanging,
    Error(String),
}

/// 内存中已续期的微软正版会话（带过期时间戳，到期自动静默续期）。
#[derive(Debug, Clone)]
pub struct LiveMicrosoftSession {
    pub account: Account,
    pub expires_at: i64,
}

impl LiveMicrosoftSession {
    /// 距离过期不足 5 分钟则视为需要自动静默续期。
    pub fn needs_refresh(&self) -> bool {
        unix_now_secs().saturating_add(300) >= self.expires_at
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogFilter {
    #[default]
    All,
    Info,
    Warn,
    Error,
}

/// 启动器自动更新状态机。
#[derive(Debug, Clone, Default)]
pub enum AppUpdateState {
    /// 尚未检查或已忽略当前提示
    #[default]
    Idle,
    /// 正在联网检查更新清单
    Checking { manual: bool },
    /// 已确认为最新版本
    UpToDate { checked_at: i64 },
    /// 检测到可下载的新版本
    Available(AvailableUpdate),
    /// 正在下载并校验更新包
    Downloading {
        update: AvailableUpdate,
        downloaded: u64,
        total: Option<u64>,
        speed_bps: u64,
        stage: String,
    },
    /// 更新包已通过 SHA-256 校验并解压就绪，等待重启应用
    ReadyToInstall {
        update: AvailableUpdate,
        stage_dir: PathBuf,
        stage_exe: PathBuf,
    },
    /// 检查或下载阶段发生错误（界面仅展示经 `brief_ui_error` 收口的简短提示）
    Error {
        message: String,
        last_update: Option<AvailableUpdate>,
    },
}

impl AppUpdateState {
    /// 提取当前关联的可用更新详情（若存在）。
    pub fn available_update(&self) -> Option<&AvailableUpdate> {
        match self {
            Self::Available(u)
            | Self::Downloading { update: u, .. }
            | Self::ReadyToInstall { update: u, .. } => Some(u),
            Self::Error {
                last_update: Some(u),
                ..
            } => Some(u),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum HatchLaunchState {
    #[default]
    Idle,
    Launching {
        stage: String,
        progress: f32,
    },
    Running {
        pid: u32,
        version_name: String,
    },
    /// 已请求关闭游戏，等待游戏保存世界并退出（可二次点击强制终止）
    Stopping {
        pid: u32,
        version_name: String,
    },
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub level: LogLevel,
    pub is_stderr: bool,
    pub line: String,
}

impl LogEntry {
    pub fn classify(is_stderr: bool, line: String) -> Self {
        let level = if is_stderr
            || line.contains("/ERROR")
            || line.contains("[ERROR]")
            || line.contains("Exception")
            || line.contains("FATAL")
        {
            LogLevel::Error
        } else if line.contains("/WARN") || line.contains("[WARN]") {
            LogLevel::Warn
        } else {
            LogLevel::Info
        };
        Self {
            level,
            is_stderr,
            line,
        }
    }
}

/// 全局应用状态模型。
#[derive(Debug, Clone)]
pub struct AppState {
    /// 启动器元数据目录（`.hatchy`，存放 `config.toml`、`accounts.toml`、`avatars/`）
    pub data_dir: PathBuf,
    /// 全局持久化配置（含多游戏目录列表与活动目录）
    pub config: AppConfig,
    /// 从 `.hatchy/theme/` 扫描到的有效用户自定义主题列表
    pub custom_themes: Vec<CustomThemeSpec>,
    /// 全部已添加游戏目录实时扫描 `versions/` 得到的版本映射（不依赖 `instances.toml`）
    pub versions_by_dir: HashMap<PathBuf, Vec<ScannedVersion>>,
    /// 多账号持久化容器
    pub account_store: AccountStore,
    /// 内存中有效的微软正版会话（带过期时间，绝不明文落盘）
    pub live_microsoft_sessions: HashMap<String, LiveMicrosoftSession>,
    /// 正在后台静默续期中的微软账号 UUID 集合（防止短时间重复请求撞上 Mojang 429 限流）
    pub ms_refresh_inflight: HashSet<String>,
    /// 内存中有效的外置登录（Authlib-Injector）会话（按 `account_id` 索引）
    pub live_yggdrasil_sessions: HashMap<String, Account>,
    /// 当用户点击启动游戏但正版令牌待续期时，记录挂起意图以便自动续期完成后无缝拉起
    pub pending_launch_after_refresh: bool,
    /// 当前页面路由
    pub active_route: AppRoute,
    /// 下载中心当前标签页
    pub download_tab: DownloadTab,
    /// 下载中心「游戏核心」三步向导状态
    pub download_core_step: DownloadCoreStep,
    /// 下载中心核心版本筛选器
    pub version_filter: VersionFilter,
    /// 下载中心搜索关键字
    pub version_search: String,
    /// 下载中心核心版本列表回顶复位序号（搜索/筛选/刷新时递增）
    pub core_version_scroll_epoch: u64,
    /// 在线版本清单缓存
    pub version_manifest: Option<VersionManifest>,
    pub manifest_loading: bool,
    pub manifest_error: Option<String>,
    /// Modrinth 模组、整合包、资源包与光影包搜索结果缓存与分页状态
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
    /// Modrinth / CurseForge 列表筛选：可选加载器（None 表示不限）
    pub modrinth_filter_loader: Option<LoaderKind>,
    /// Modrinth / CurseForge 列表筛选：下拉框选中的游戏版本（None 表示全部版本）
    pub modrinth_filter_mc_version: Option<String>,
    /// Modrinth 项目独立详情页（Some 时替代对应搜索列表渲染，并隐藏外层下载中心顶栏）
    pub modrinth_project_detail: Option<ModrinthProjectDetailState>,
    /// 模组下载源（Modrinth / CurseForge）与 CurseForge 搜索/分页/详情状态
    pub mod_download_source: ModDownloadSource,
    pub curseforge_mod_hits: Vec<CurseForgeModHit>,
    pub curseforge_mod_page: SearchPagination,
    pub curseforge_loading: bool,
    pub curseforge_error: Option<String>,
    pub curseforge_mod_detail: Option<CurseForgeModDetailState>,
    /// 远程模组/资源图标本地磁盘缓存映射（`url -> 本地图片路径`）
    pub mod_icon_cache: HashMap<String, PathBuf>,
    /// 已派发后台下载的远程图标 URL 集合（防重复请求）
    pub mod_icon_inflight: HashSet<String>,
    /// 是否正在测试网络代理连通性
    pub testing_proxy: bool,
    /// 标题栏与后台实时下载任务快照
    pub active_download: Option<DownloadTaskSnapshot>,
    /// Adoptium 自动下载 JRE 实时进度
    pub java_download: Option<JavaDownloadProgress>,
    /// 最近一次游戏异常退出的自动崩溃诊断结论
    pub last_crash_diagnosis: Option<CrashDiagnosis>,
    /// 当前破壳启动状态
    pub launch_state: HatchLaunchState,
    /// 本机已扫描到的 Java 列表
    pub java_installations: Vec<JavaInstallation>,
    /// 本机实时物理内存快照（总内存与当前已使用内存，用于内存滑条上限与可视化展示）
    pub system_memory: SystemMemoryInfo,
    /// 实时运行日志环形缓冲区
    pub logs: VecDeque<LogEntry>,
    pub log_filter: LogFilter,
    pub toast: Option<String>,
    pub instance_picker_open: bool,
    /// 记录上次因点击外部关闭版本上拉框的时间戳，避免点击触发按钮收起时被同一次 click 重新打开
    pub picker_dismissed_at: Option<std::time::Instant>,
    pub hatch_hovered: bool,
    pub account_modal_open: bool,
    pub account_modal_tab: AccountModalTab,
    pub ms_login_state: MicrosoftLoginState,
    pub yggdrasil_login_state: YggdrasilLoginState,
    /// 版本独立管理上下文：当前正在管理的 `(所属游戏目录, 版本名)`、所处子菜单、返回来源路由、独立配置与本地 Mod 文件列表
    pub managing_version_target: Option<(PathBuf, String)>,
    pub version_manage_tab: VersionManageTab,
    pub version_manage_return_route: AppRoute,
    pub managing_version_settings: VersionSettings,
    /// 版本管理「删除此版本」二次确认展开标志
    pub confirming_delete_version: bool,
    /// 是否正在后台执行游戏文件完整性校验
    pub verifying_integrity: bool,
    pub current_mod_files: Vec<ModFileEntry>,
    /// 当前管理版本通过 Modrinth SHA1 查得的 Mod 来源信息与更新状态缓存
    pub local_mod_updates: HashMap<PathBuf, LocalModUpdateInfo>,
    pub checking_mod_updates: bool,
    pub updating_local_mods: bool,
    /// 当点击按钮检测到游戏目录为空时弹出的确认弹窗及挂起操作
    pub empty_game_dir_prompt: Option<PendingGameDirAction>,
    /// 正在后台探测解析中的本地整合包路径（防重入）
    pub inspecting_modpack_path: Option<PathBuf>,
    /// 本地整合包导入前预览确认弹窗状态
    pub modpack_import_modal: Option<ModpackImportModalState>,
    /// 最近一次预览弹窗状态快照（供 `modal_presence` 离场动画期间保持内容可见）
    pub last_modpack_import_modal: Option<ModpackImportModalState>,
    /// MC 百科开源映射词库（驱动中文译名前缀重命名与详情页 MC 百科直达按钮）
    pub mcmod_db: Option<Arc<McmodDatabase>>,
    /// 是否正在后台同步/刷新 MC 百科映射词库
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub mcmod_syncing: bool,
    /// 最近一次同步 MC 百科词库失败时的错误信息
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub mcmod_error: Option<String>,
    /// 版本「存档与资源」页当前展开了链接目标选择面板的资源目录类型
    pub active_resource_link_picker: Option<SharedResourceKind>,
    /// 版本「存档与资源」页磁盘状态快照（避免动画帧内频繁调用 Win32/NTFS 磁盘 I/O 导致掉帧）
    pub version_content_snapshot: Option<VersionContentSnapshot>,
    /// 最近一次展示的轻提示文本（供 Toast 退场动画期间保持文本可见）
    pub last_toast_text: String,
    /// 最近一次空游戏目录弹窗的动作上下文（供弹窗退场动画期间保留提示文案）
    pub last_empty_dir_action: Option<PendingGameDirAction>,
    /// 游戏时间统计页 SQLite 仪表板快照
    pub playtime_dashboard: PlaytimeDashboardSnapshot,
    /// 游戏时间统计页当前选中的时间范围
    pub playtime_range: PlaytimeRange,
    /// 热力图当前选中的日期（`YYYY-MM-DD`，`None` 时默认展示今日或最高单日）
    pub playtime_selected_date: Option<String>,
    /// 游戏时间页「清空全部记录」二次确认状态
    pub confirming_clear_playtime: bool,
    /// 当前运行中游戏对应的 SQLite `playtime_sessions.id`
    pub active_playtime_session_id: Option<i64>,
    /// 当前运行中游戏的本地单调起始时刻（用于游戏时间页实时秒表展示）
    pub active_playtime_started: Option<std::time::Instant>,
    /// 3D 皮肤与披风管理页状态
    pub wardrobe: WardrobeState,
    /// 正版令牌静默续期后待自动续执行的皮肤/披风动作
    pub pending_wardrobe_action: Option<PendingWardrobeAction>,
    /// SQLite 本地皮肤收藏库条目列表
    pub saved_skins: Vec<SavedSkinEntry>,
    /// 启动器自动更新状态机
    pub app_update_state: AppUpdateState,
    /// 全局自动更新详情弹窗是否可见
    pub update_modal_open: bool,
    /// 内置联机模块 UI 状态
    pub multiplayer: MultiplayerUiState,
}

impl AppState {
    /// 从磁盘加载配置与账号，并按跨平台规则自动探测默认 Minecraft 游戏目录。
    pub fn load_from_disk() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let data_dir = cwd.join(".hatchy");

        let config_path = data_dir.join("config.toml");
        let mut config = AppConfig::load_or_default(&config_path).unwrap_or_else(|err| {
            warn!(error = %err, "读取 config.toml 失败，使用默认配置");
            AppConfig::default()
        });
        // 启动伊始即将持久化代理同步写入全局 HTTP 代理槽位
        let _ = set_global_http_proxy(config.proxy_url.clone());

        // 仅当用户尚未添加任何游戏目录时，探测启动器当前路径与系统默认游戏目录（存在则自动加入，不存在则留空引导用户添加）
        if config.game_dirs.is_empty() {
            let detected = detect_default_minecraft_dirs();
            if !detected.is_empty() {
                config.active_game_dir = detected.first().cloned();
                config.game_dirs = detected;
                let _ = config.save(&config_path);
            }
        }

        // 校验 active_game_dir 仍在列表中
        if let Some(active) = &config.active_game_dir
            && !config.game_dirs.contains(active)
        {
            config.active_game_dir = config.game_dirs.first().cloned();
        } else if config.active_game_dir.is_none() && !config.game_dirs.is_empty() {
            config.active_game_dir = config.game_dirs.first().cloned();
        }

        // 启动时同步初扫所有已添加游戏目录的 versions/，完整缓存各目录版本列表
        let mut versions_by_dir = HashMap::new();
        for dir in &config.game_dirs {
            let list = scan_game_dir_versions(dir);
            versions_by_dir.insert(dir.clone(), list);
        }

        // 加载多账号列表，并清理历史损坏或非 PNG 的头像缓存路径，避免 GPUI 加载坏图渲染为空白
        let accounts_path = data_dir.join("accounts.toml");
        let mut account_store =
            AccountStore::load_or_default(&accounts_path).unwrap_or_else(|err| {
                warn!(error = %err, "读取 accounts.toml 失败，使用默认离线账号");
                AccountStore::default()
            });

        let mut cleaned_bad_avatar = false;
        for acc in &mut account_store.accounts {
            if let Some(path) = acc.avatar_path.clone()
                && !is_valid_png_file(&path)
            {
                let _ = std::fs::remove_file(&path);
                acc.avatar_path = None;
                cleaned_bad_avatar = true;
            }
        }
        if cleaned_bad_avatar {
            let _ = account_store.save(&accounts_path);
        }

        if account_store.accounts.is_empty() {
            let username = if config.player_name.trim().is_empty() {
                "Player".to_string()
            } else {
                config.player_name.clone()
            };
            let uuid = offline_uuid(&username);
            account_store.upsert(
                StoredAccount {
                    id: format!("offline-{uuid}"),
                    username,
                    uuid,
                    kind: StoredAccountKind::Offline,
                    skin_url: None,
                    avatar_path: None,
                    auth_server_url: None,
                    auth_server_name: None,
                },
                true,
            );
            let _ = account_store.save(&accounts_path);
        }

        let mut logs = VecDeque::with_capacity(256);
        logs.push_back(LogEntry::classify(
            false,
            format!(
                "[Hatchy/INFO] 初始化核心引擎 hatchy-core v{}",
                hatchy_core::core_version()
            ),
        ));
        let total_scanned: usize = config
            .game_dirs
            .iter()
            .map(|d| versions_by_dir.get(d).map_or(0, Vec::len))
            .sum();
        if !config.game_dirs.is_empty() {
            logs.push_back(LogEntry::classify(
                false,
                format!(
                    "[Hatchy/INFO] 已扫描 {} 个游戏目录，共发现 {} 个版本",
                    config.game_dirs.len(),
                    total_scanned
                ),
            ));
        } else {
            logs.push_back(LogEntry::classify(
                false,
                "[Hatchy/INFO] 未检测到默认游戏目录，可在「实例管理」手动添加".to_string(),
            ));
        }

        let db_path = data_dir.join("hatchy.db");
        let playtime_repo = PlaytimeRepository::new(db_path);
        if let Err(err) = playtime_repo.reconcile_unfinished_sessions() {
            warn!(error = %err, "修复上次未封口的游戏时间会话失败");
        }
        let playtime_range = PlaytimeRange::Last30Days;
        let playtime_dashboard = playtime_repo
            .query_dashboard(playtime_range)
            .unwrap_or_else(|err| {
                warn!(error = %err, "读取 SQLite 游戏时间统计快照失败");
                PlaytimeDashboardSnapshot::default()
            });

        // 皮肤改由 `.hatchy/skins/` 文件夹管理：自动初始化 9 款官方默认皮肤（优先从本机 MC 客户端 JAR 提取原版 PNG）
        let skins_dir = data_dir.join("skins");
        let skin_repo = SkinLibraryRepository::new(skins_dir);
        let mut client_jars: Vec<PathBuf> = versions_by_dir
            .values()
            .flat_map(|list| list.iter())
            .filter_map(|ver| {
                let jar = ver.version_dir.join(format!("{}.jar", ver.name));
                if jar.is_file() {
                    Some(jar)
                } else {
                    let mc_jar = ver.version_dir.join(format!("{}.jar", ver.mc_version));
                    mc_jar.is_file().then_some(mc_jar)
                }
            })
            .collect();
        // 优先检查版本号较新的 JAR（1.19.3+ 含全套 9 款默认皮肤）
        client_jars.sort_by(|a, b| b.cmp(a));
        ensure_official_default_skins(&skin_repo.defaults_dir(), &client_jars);
        let saved_skins = skin_repo.list_all().unwrap_or_else(|err| {
            warn!(error = %err, "读取本地皮肤文件夹失败");
            Vec::new()
        });

        let mut init_wardrobe = WardrobeState::default();
        if let Some(steve) = saved_skins.iter().find(|s| s.id == "default:steve")
            && let Ok(bytes) = std::fs::read(&steve.file_path)
            && let Ok(tex) = SkinTextureData::from_png_bytes(&bytes)
        {
            init_wardrobe.skin_texture = Arc::new(tex);
            init_wardrobe.current_skin_png = Some(bytes);
            init_wardrobe.current_skin_label = "Steve".to_string();
        }

        // 扫描 `.hatchy/theme/` 下的用户自定义主题配置；若已选自定义主题被移除则回退到内置主题
        let (custom_themes, theme_warnings) = scan_custom_themes(&data_dir.join("theme"));
        for msg in theme_warnings {
            warn!("{msg}");
        }
        if let Some(active_name) = config.custom_theme.as_deref()
            && !custom_themes.iter().any(|t| t.name == active_name)
        {
            warn!(theme = active_name, "已配置的自定义主题文件不存在，已自动回退至内置主题");
            config.custom_theme = None;
            let _ = config.save(&config_path);
        }

        let init_mp_max_players = config.mp_default_max_players.clamp(2, 16);
        let mut state = Self {
            data_dir,
            config,
            custom_themes,
            versions_by_dir,
            account_store,
            live_microsoft_sessions: HashMap::new(),
            ms_refresh_inflight: HashSet::new(),
            live_yggdrasil_sessions: HashMap::new(),
            pending_launch_after_refresh: false,
            active_route: AppRoute::Home,
            download_tab: DownloadTab::Core,
            download_core_step: DownloadCoreStep::SelectVersion,
            version_filter: VersionFilter::Release,
            version_search: String::new(),
            core_version_scroll_epoch: 0,
            version_manifest: None,
            manifest_loading: false,
            manifest_error: None,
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
            modrinth_filter_loader: None,
            modrinth_filter_mc_version: None,
            modrinth_project_detail: None,
            mod_download_source: ModDownloadSource::Modrinth,
            curseforge_mod_hits: Vec::new(),
            curseforge_mod_page: SearchPagination::default(),
            curseforge_loading: false,
            curseforge_error: None,
            curseforge_mod_detail: None,
            mod_icon_cache: HashMap::new(),
            mod_icon_inflight: HashSet::new(),
            testing_proxy: false,
            active_download: None,
            java_download: None,
            last_crash_diagnosis: None,
            launch_state: HatchLaunchState::Idle,
            java_installations: Vec::new(),
            system_memory: query_system_memory(),
            logs,
            log_filter: LogFilter::All,
            toast: None,
            instance_picker_open: false,
            picker_dismissed_at: None,
            hatch_hovered: false,
            account_modal_open: false,
            account_modal_tab: AccountModalTab::List,
            ms_login_state: MicrosoftLoginState::Idle,
            yggdrasil_login_state: YggdrasilLoginState::Idle,
            managing_version_target: None,
            version_manage_tab: VersionManageTab::Overview,
            version_manage_return_route: AppRoute::Instances,
            managing_version_settings: VersionSettings::default(),
            confirming_delete_version: false,
            verifying_integrity: false,
            current_mod_files: Vec::new(),
            local_mod_updates: HashMap::new(),
            checking_mod_updates: false,
            updating_local_mods: false,
            empty_game_dir_prompt: None,
            inspecting_modpack_path: None,
            modpack_import_modal: None,
            last_modpack_import_modal: None,
            mcmod_db: None,
            mcmod_syncing: false,
            mcmod_error: None,
            active_resource_link_picker: None,
            version_content_snapshot: None,
            last_toast_text: String::new(),
            last_empty_dir_action: None,
            playtime_dashboard,
            playtime_range,
            playtime_selected_date: None,
            confirming_clear_playtime: false,
            active_playtime_session_id: None,
            active_playtime_started: None,
            wardrobe: init_wardrobe,
            pending_wardrobe_action: None,
            saved_skins,
            app_update_state: AppUpdateState::Idle,
            update_modal_open: false,
            multiplayer: MultiplayerUiState {
                max_players: init_mp_max_players,
                ..MultiplayerUiState::default()
            },
        };
        if state.reconcile_active_version() {
            state.save_config();
        }
        state
    }

    pub fn avatars_dir(&self) -> PathBuf {
        self.data_dir.join("avatars")
    }

    pub fn launcher_logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn updates_dir(&self) -> PathBuf {
        self.data_dir.join("updates")
    }

    pub fn runtimes_dir(&self) -> PathBuf {
        self.data_dir.join("runtime")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("hatchy.db")
    }

    pub fn skins_dir(&self) -> PathBuf {
        self.data_dir.join("skins")
    }

    pub fn themes_dir(&self) -> PathBuf {
        self.data_dir.join("theme")
    }

    pub fn wardrobe_cache_dir(&self) -> PathBuf {
        self.data_dir.join("wardrobe-cache")
    }

    pub fn playtime_repo(&self) -> PlaytimeRepository {
        PlaytimeRepository::new(self.db_path())
    }

    pub fn skin_library_repo(&self) -> SkinLibraryRepository {
        SkinLibraryRepository::new(self.skins_dir())
    }

    /// 返回当前正在运行的游戏会话的实时已游玩秒数（未运行则返回 0）。
    pub fn active_playtime_live_secs(&self) -> u64 {
        self.active_playtime_started
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0)
    }

    pub fn save_config(&self) {
        let path = self.data_dir.join("config.toml");
        if let Err(err) = self.config.save(&path) {
            warn!(error = %err, "保存 config.toml 失败");
        }
    }

    pub fn save_accounts(&self) {
        let path = self.data_dir.join("accounts.toml");
        if let Err(err) = self.account_store.save(&path) {
            warn!(error = %err, "保存 accounts.toml 失败");
        }
    }

    /// 确保存在活动游戏目录；若目录列表为空，则自动创建跨平台默认 `.minecraft` 目录并激活。
    pub fn ensure_active_game_dir_for_download(&mut self) -> std::result::Result<PathBuf, String> {
        if let Some(active) = &self.config.active_game_dir {
            std::fs::create_dir_all(active).map_err(|e| format!("创建游戏目录失败: {e}"))?;
            return Ok(active.clone());
        }

        let default_dir = default_minecraft_dir().unwrap_or_else(|| {
            self.data_dir
                .parent()
                .unwrap_or(&self.data_dir)
                .join(".minecraft")
        });
        std::fs::create_dir_all(&default_dir)
            .map_err(|e| format!("自动创建默认游戏目录失败: {e}"))?;

        if !self.config.game_dirs.contains(&default_dir) {
            self.config.game_dirs.push(default_dir.clone());
        }
        self.config.active_game_dir = Some(default_dir.clone());
        self.save_config();
        Ok(default_dir)
    }

    /// 重新扫描 `.hatchy/theme/` 目录刷新自定义主题列表。
    /// 若当前启用的自定义主题已被删除，则自动回退到内置主题并返回 `true`。
    pub fn refresh_custom_themes(&mut self) -> bool {
        let (themes, warnings) = scan_custom_themes(&self.themes_dir());
        for msg in warnings {
            warn!("{msg}");
        }
        self.custom_themes = themes;

        if let Some(active_name) = self.config.custom_theme.as_deref()
            && !self.custom_themes.iter().any(|t| t.name == active_name)
        {
            self.config.custom_theme = None;
            self.save_config();
            return true;
        }
        false
    }

    /// 获取当前生效的自定义主题规格（若正在使用内置主题则返回 `None`）。
    pub fn active_custom_theme(&self) -> Option<&CustomThemeSpec> {
        let name = self.config.custom_theme.as_deref()?;
        self.custom_themes.iter().find(|t| t.name == name)
    }

    /// 返回当前生效的明暗基底模式（自定义主题按其 `base` 决定，否则为内置 `config.theme`）。
    pub fn effective_theme_mode(&self) -> ThemeMode {
        self.active_custom_theme()
            .map_or(self.config.theme, |spec| spec.base)
    }

    pub const fn palette(&self) -> HatchyPalette {
        HatchyPalette::for_mode(self.config.theme)
    }

    pub fn colors(&self) -> HatchyColors {
        if let Some(spec) = self.active_custom_theme() {
            HatchyColors::from_custom_theme(spec)
        } else {
            HatchyColors::for_mode(self.config.theme)
        }
    }

    pub fn active_account(&self) -> Option<&StoredAccount> {
        self.account_store.active()
    }

    /// 检查微软正版账号是否有未过期的有效令牌。
    pub fn has_valid_ms_token(&self, uuid: &str) -> bool {
        self.live_microsoft_sessions
            .get(uuid)
            .is_some_and(|s| !s.needs_refresh())
    }

    /// 聚合统计全部已添加游戏目录下的所有版本实例总数。
    pub fn total_versions_count(&self) -> usize {
        self.config
            .game_dirs
            .iter()
            .map(|dir| self.versions_by_dir.get(dir).map_or(0, Vec::len))
            .sum()
    }

    /// 获取「实例管理」当前正在浏览的游戏目录下的全部版本切片。
    pub fn active_dir_versions(&self) -> &[ScannedVersion] {
        self.config
            .active_game_dir
            .as_ref()
            .and_then(|dir| self.versions_by_dir.get(dir))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// 按 `config.game_dirs` 顺序聚合返回全部已添加游戏目录中的所有版本实例（供主页版本选择框展示）。
    pub fn all_versions(&self) -> Vec<(PathBuf, &ScannedVersion)> {
        let mut out = Vec::new();
        for dir in &self.config.game_dirs {
            if let Some(list) = self.versions_by_dir.get(dir) {
                for ver in list {
                    out.push((dir.clone(), ver));
                }
            }
        }
        out
    }

    /// 检查指定游戏目录下是否存在指定名称的已扫描版本。
    pub fn version_exists(&self, game_dir: &Path, name: &str) -> bool {
        self.config.game_dirs.iter().any(|d| d == game_dir)
            && self
                .versions_by_dir
                .get(game_dir)
                .is_some_and(|list| list.iter().any(|v| v.name == name))
    }

    /// 校验当前选定要启动的版本 `(active_version_game_dir, active_version_name)` 是否仍有效；
    /// 仅在旧配置迁移补全、当前选定为空、或原版本/目录已被移除时才更新，绝不因切换浏览目录而篡改。
    pub fn reconcile_active_version(&mut self) -> bool {
        if let (Some(dir), Some(name)) = (
            self.config.active_version_game_dir.as_ref(),
            self.config.active_version_name.as_deref(),
        ) && self.version_exists(dir, name)
        {
            return false;
        }

        // 向后兼容旧配置：仅有 active_version_name 时，先在当前浏览目录再在全局目录中补全所属目录
        if let Some(name) = self.config.active_version_name.clone() {
            if let Some(active_dir) = self.config.active_game_dir.clone()
                && self.version_exists(&active_dir, &name)
            {
                self.config.active_version_game_dir = Some(active_dir);
                return true;
            }
            for dir in &self.config.game_dirs {
                if self.version_exists(dir, &name) {
                    self.config.active_version_game_dir = Some(dir.clone());
                    return true;
                }
            }
        }

        // 兜底：从所有已添加游戏目录中按顺序取第一个可用版本（若全部为空则清空）
        let fallback = self.config.game_dirs.iter().find_map(|dir| {
            self.versions_by_dir
                .get(dir)
                .and_then(|list| list.first())
                .map(|ver| (dir.clone(), ver.name.clone()))
        });
        let (next_dir, next_name) = match fallback {
            Some((d, n)) => (Some(d), Some(n)),
            None => (None, None),
        };
        let changed = self.config.active_version_game_dir != next_dir
            || self.config.active_version_name != next_name;
        self.config.active_version_game_dir = next_dir;
        self.config.active_version_name = next_name;
        changed
    }

    /// 获取当前选定要启动的版本及其真实所属的游戏目录（与实例管理浏览目录完全解耦）。
    pub fn current_version_with_dir(&self) -> Option<(PathBuf, &ScannedVersion)> {
        if let (Some(dir), Some(name)) = (
            self.config.active_version_game_dir.as_ref(),
            self.config.active_version_name.as_deref(),
        ) && self.config.game_dirs.iter().any(|d| d == dir)
            && let Some(found) = self
                .versions_by_dir
                .get(dir)
                .and_then(|list| list.iter().find(|v| v.name == name))
        {
            return Some((dir.clone(), found));
        }

        if let Some(name) = self.config.active_version_name.as_deref() {
            for dir in &self.config.game_dirs {
                if let Some(found) = self
                    .versions_by_dir
                    .get(dir)
                    .and_then(|list| list.iter().find(|v| v.name == name))
                {
                    return Some((dir.clone(), found));
                }
            }
        }

        for dir in &self.config.game_dirs {
            if let Some(first) = self.versions_by_dir.get(dir).and_then(|list| list.first()) {
                return Some((dir.clone(), first));
            }
        }
        None
    }

    /// 获取当前选定要启动的扫描版本实例。
    pub fn current_version(&self) -> Option<&ScannedVersion> {
        self.current_version_with_dir().map(|(_, ver)| ver)
    }

    /// 获取当前处于「独立管理模式」的版本信息。
    pub fn managing_version(&self) -> Option<&ScannedVersion> {
        let (dir, name) = self.managing_version_target.as_ref()?;
        self.versions_by_dir
            .get(dir)
            .and_then(|list| list.iter().find(|v| &v.name == name))
    }

    /// 刷新正在管理版本的「存档与资源」磁盘快照（集中一次性探测目录联接与条目数，渲染期零磁盘 I/O）。
    pub fn reload_managed_version_content(&mut self) {
        let Some(ver) = self.managing_version().cloned() else {
            self.version_content_snapshot = None;
            return;
        };

        let mut dirs = HashMap::with_capacity(SharedResourceKind::ALL.len());
        for kind in SharedResourceKind::ALL {
            let dir = ver.version_dir.join(kind.dir_name());
            let status = inspect_resource_link(&dir);
            let linked_entry_count = match &status {
                ResourceLinkStatus::Linked {
                    target_exists: true,
                    ..
                } => Some(
                    std::fs::read_dir(&dir)
                        .map(|rd| rd.flatten().count())
                        .unwrap_or(0),
                ),
                _ => None,
            };
            dirs.insert(
                kind,
                ResourceDirSnapshot {
                    status,
                    linked_entry_count,
                },
            );
        }

        let saves_dir = ver.version_dir.join(SharedResourceKind::Saves.dir_name());
        let saves_list = match dirs.get(&SharedResourceKind::Saves).map(|s| &s.status) {
            Some(ResourceLinkStatus::LocalDir { .. } | ResourceLinkStatus::Linked { .. }) => {
                list_world_save_names(&saves_dir)
            }
            _ => Vec::new(),
        };

        let other_versions: Vec<PathBuf> = self
            .all_versions()
            .into_iter()
            .map(|(_, v)| v.version_dir.clone())
            .filter(|dir| dir != &ver.version_dir)
            .collect();
        let mut other_version_labels = HashMap::new();
        for other_dir in other_versions {
            for kind in SharedResourceKind::ALL {
                let other_sub = other_dir.join(kind.dir_name());
                let label = match inspect_resource_link(&other_sub) {
                    ResourceLinkStatus::Linked {
                        target_exists: true,
                        ..
                    } => {
                        let cnt = std::fs::read_dir(&other_sub)
                            .map(|rd| rd.flatten().count())
                            .unwrap_or(0);
                        format!("已链接（{cnt} 项）")
                    }
                    ResourceLinkStatus::Linked {
                        target_exists: false,
                        ..
                    } => "目标缺失".to_string(),
                    ResourceLinkStatus::LocalDir { entry_count } if entry_count > 0 => {
                        format!("{entry_count} 项")
                    }
                    ResourceLinkStatus::LocalDir { .. } => "空目录".to_string(),
                    ResourceLinkStatus::Missing => "未创建（自动新建）".to_string(),
                };
                other_version_labels.insert((other_dir.clone(), kind), label);
            }
        }

        self.version_content_snapshot = Some(VersionContentSnapshot {
            version_dir: ver.version_dir,
            dirs,
            saves_list,
            other_version_labels,
        });
    }

    /// 刷新正在管理版本的本地 Mod 文件列表。
    pub fn reload_managed_mods(&mut self) {
        if let Some(ver) = self.managing_version() {
            let dir = ver.version_dir.clone();
            self.current_mod_files = list_mods(&dir);
        } else {
            self.current_mod_files.clear();
        }
    }

    /// 从磁盘重新加载当前正在管理版本的独立配置（`hatchy-version.toml`）。
    pub fn reload_managed_version_settings(&mut self) {
        if let Some(ver) = self.managing_version() {
            let dir = ver.version_dir.clone();
            self.managing_version_settings = VersionSettings::load_or_default(&dir);
        } else {
            self.managing_version_settings = VersionSettings::default();
        }
    }

    /// 刷新本机物理总内存与当前已使用内存快照。
    pub fn refresh_system_memory(&mut self) {
        self.system_memory = query_system_memory();
    }

    /// 获取当前选定版本生效的最大内存（单版本覆写优先，未覆写继承全局）。
    pub fn effective_current_memory_mb(&self) -> u32 {
        if let Some(ver) = self.current_version() {
            let cfg = VersionSettings::load_or_default(&ver.version_dir);
            if let Some(mb) = cfg.max_memory_mb {
                return mb;
            }
        }
        self.config.max_memory_mb
    }

    /// 获取当前选定版本经「单版本策略 + 全局设置」合并后实际生效的手动指定 Java 路径；
    /// 若返回 `None` 表示按当前 MC 版本自动匹配本机最佳 Java。
    pub fn effective_manual_java_path(&self) -> Option<PathBuf> {
        let global = self.config.default_java_path.clone();
        if let Some(ver) = self.current_version() {
            let ver_cfg = VersionSettings::load_or_default(&ver.version_dir);
            return ver_cfg.resolve_java_path(global);
        }
        global
    }

    pub fn resolved_java(&self) -> Option<&JavaInstallation> {
        if let Some(manual) = self.effective_manual_java_path()
            && let Some(found) = self.java_installations.iter().find(|j| j.path == manual)
        {
            return Some(found);
        }

        let ver = self
            .current_version()
            .map(|v| v.mc_version.as_str())
            .unwrap_or("1.21.4");
        let required = required_java_major(ver, None);
        select_best_java(&self.java_installations, required)
    }

    pub fn push_log(&mut self, is_stderr: bool, line: impl Into<String>) {
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs
            .push_back(LogEntry::classify(is_stderr, line.into()));
    }

    pub fn filtered_logs(&self) -> Vec<LogEntry> {
        self.logs
            .iter()
            .filter(|entry| match self.log_filter {
                LogFilter::All => true,
                LogFilter::Info => entry.level == LogLevel::Info,
                LogFilter::Warn => entry.level == LogLevel::Warn,
                LogFilter::Error => entry.level == LogLevel::Error,
            })
            .cloned()
            .collect()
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

    pub fn filtered_manifest_versions(&self) -> Vec<VersionSummary> {
        let Some(manifest) = &self.version_manifest else {
            return Vec::new();
        };
        let kw = self.version_search.trim().to_ascii_lowercase();
        manifest
            .versions
            .iter()
            .filter(|v| match self.version_filter {
                VersionFilter::Release => v.version_type == VersionType::Release,
                VersionFilter::Snapshot => v.version_type == VersionType::Snapshot,
                VersionFilter::All => true,
            })
            .filter(|v| kw.is_empty() || v.id.to_ascii_lowercase().contains(&kw))
            .cloned()
            .collect()
    }
}

pub use hatchy_core::meta::{
    ALL_MC_VERSIONS_LABEL, UNKNOWN_MC_VERSION_GROUP, build_mc_version_dropdown_items,
    compare_mc_version_desc, default_expanded_mc_groups,
};

/// 扫描 `saves/` 目录下含 `level.dat` 的有效世界存档名称列表（已排序）。
fn list_world_save_names(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter(|e| e.path().is_dir() && e.path().join("level.dat").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mc_version_desc_sorting_places_newer_and_preferred_first() {
        let mut vers = vec![
            "1.20.1".to_string(),
            "1.21.4".to_string(),
            "1.21.11".to_string(),
            "24w33a".to_string(),
            "1.21".to_string(),
            UNKNOWN_MC_VERSION_GROUP.to_string(),
        ];
        vers.sort_by(|a, b| compare_mc_version_desc(a, b, Some("1.20.1")));
        assert_eq!(
            vers,
            vec!["1.20.1", "1.21.11", "1.21.4", "1.21", "24w33a", "其他版本"]
        );

        let expanded = default_expanded_mc_groups(&vers, None);
        assert_eq!(expanded.len(), 1);
        assert!(expanded.contains("1.20.1"));
    }
}
