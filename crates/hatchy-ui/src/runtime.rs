//! 后台 Tokio Runtime 与 GPUI 异步事件通道桥接层（Phase 5 全功能版）。
//!
//! 新增能力：
//! - 微软登录后头像改为后台非阻塞下载（`MsAvatarUpdated`）
//! - 游戏目录实时扫描 `versions/`（`ScanGameDir`）
//! - 加载器版本查询与三步安装（支持暂停 / 继续 / 取消控制）
//! - Modrinth 模组/整合包搜索、自动前置安装与 `.mrpack` 导入

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use hatchy_core::auth::{
    AUTH_CALLBACK_TIMEOUT, Account, AccountType, CapeTextureData, MicrosoftOAuthStartInfo,
    MinecraftCapeInfo, MinecraftProfile, SkinTextureData, StoredYggdrasilSecret,
    YggdrasilAuthSession, YggdrasilProfile, authenticate_yggdrasil, begin_microsoft_oauth,
    build_authlib_jvm_args, complete_minecraft_auth, complete_minecraft_auth_for_refresh,
    download_mojang_texture_bytes, exchange_microsoft_code, fetch_minecraft_profile,
    fetch_player_avatar_png, hide_active_minecraft_cape, is_http_unauthorized_error,
    is_valid_png_file, refresh_microsoft_token, render_cape_card_preview_png,
    resolve_yggdrasil_api_root, save_avatar_from_skin_bytes, set_active_minecraft_cape,
    texture_url_cache_key, upload_minecraft_skin, validate_or_refresh_yggdrasil, write_file_atomic,
};
use hatchy_core::download::{
    DownloadControl, DownloadEvent, HttpClient, MirrorSource, build_http_client, install_version,
    test_http_proxy,
};
use hatchy_core::instance::{
    LocalModMetadata, ModFileEntry, ScannedVersion, VersionSettings,
    apply_shared_resource_links_to_version, inspect_local_mod_jars_streaming,
    merge_mod_meta_disk_cache, scan_game_dir_versions,
};
use hatchy_core::java::{
    AdoptiumMirrorSource, AdoptiumReleaseCatalog, JavaInstallation, discover_java_installations,
    download_temurin_jre_with_options, fetch_available_adoptium_releases, probe_java_executable,
};
use hatchy_core::launch::{
    GameEvent, GameHandle, GameLogStream, LaunchOptions, prepare_launch, spawn_game,
};
use hatchy_core::loader::{
    LoaderKind, LoaderVersionOption, install_instance_with_loader, list_loader_versions,
};
use hatchy_core::meta::{VersionManifest, fetch_version_manifest};
use hatchy_core::multiplayer::{
    ActiveMultiplayerSession, ActiveRoomSummary, HostGuardMetrics, HostRoomParams, JoinRoomParams,
    LanWorldInfo, spawn_lan_discovery_listener,
};
use hatchy_core::platform::{
    CurseForgeFile, CurseForgeModHit, DEFAULT_SEARCH_PAGE_SIZE, LocalModUpdateInfo,
    MCMOD_CACHE_MAX_AGE_SECS, McmodDatabase, ModUpdateStreamEvent, ModUpdateTarget,
    ModpackImportOptions, ModpackPreview, ModpackStageEvent, ModrinthProjectType,
    ModrinthSearchHit, ModrinthVersion, RestrictedModInfo, apply_local_mod_update_target,
    check_local_mods_updates_dual_streaming, download_curseforge_file_with_dependencies,
    fetch_cached_remote_icon, fetch_curseforge_mods_by_ids, fetch_project_meta_map,
    fetch_project_slug_title_map, import_modpack, import_mrpack, inspect_modpack,
    install_mod_version_with_dependencies, install_mod_with_dependencies, is_mcmod_cache_stale,
    list_curseforge_mod_files_page, list_project_versions, list_project_versions_filtered,
    load_cached_mcmod_database, lookup_local_mods_remote_meta_dual, refresh_mcmod_database,
    runtime_curseforge_fallback_api_key, search_curseforge_mods_page, search_modrinth_page,
};
use hatchy_core::updater::{
    AvailableUpdate, DEFAULT_UPDATE_MANIFEST_URLS, UpdateDownloadProgress, check_for_update,
    download_and_stage_update,
};
use hatchy_storage::{
    DownloadMirror, delete_refresh_token, delete_yggdrasil_token, load_refresh_token,
    load_yggdrasil_token, save_refresh_token, save_yggdrasil_token, unix_now_secs,
};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::state::{DetailDependencyMeta, ModDownloadSource};

/// UI 发往后台 Tokio 核心引擎的异步指令。
#[derive(Debug, Clone)]
pub enum CoreCommand {
    InstallServer {
        root: PathBuf,
        name: String,
        settings: hatchy_core::server::Settings,
        agreed: bool,
        mirror: hatchy_core::download::MirrorSource,
        java: Option<PathBuf>,
    },
    /// 暂停正在进行的服务端核心下载
    PauseServerInstall,
    /// 恢复已暂停的服务端核心下载
    ResumeServerInstall,
    /// 取消正在进行的服务端下载与安装并清理临时目录
    CancelServerInstall,
    /// 查询指定游戏版本与服务端核心可用的构建/版本列表（供新建服务器向导使用）
    FetchServerCoreVersions {
        request_id: u64,
        mc_version: String,
        core: hatchy_core::server::Core,
        mirror: hatchy_core::download::MirrorSource,
    },
    StartServer {
        instance: hatchy_core::server::Instance,
        java: Option<PathBuf>,
        commands: Receiver<crate::server_runtime::Control>,
    },
    /// 扫描本机全部可用 Java 运行时
    ScanJava,
    /// 探测用户手动浏览选择的单个 Java 可执行文件（写入全局设置）
    ProbeJavaPath(PathBuf),
    /// 探测用户为当前独立管理版本手动浏览选择的 Java 可执行文件（仅写入该版本独立设置）
    ProbeVersionJavaPath(PathBuf),
    /// 校验并自动补全指定版本缺失或损坏的核心文件、Libraries、Assets 与 Natives
    VerifyVersionIntegrity {
        game_dir: PathBuf,
        version_name: String,
        mirror: DownloadMirror,
        concurrency: usize,
    },
    /// 实时扫描指定游戏目录的 `versions/` 文件夹
    ScanGameDir { game_dir: PathBuf },
    /// 拉取可下载的 Minecraft 官方/镜像版本总清单
    FetchVersionManifest { mirror: DownloadMirror },
    /// 拉取目标 MC 版本对应的模组加载器版本列表
    FetchLoaderVersions {
        mc_version: String,
        loader_kind: LoaderKind,
    },
    /// 三步向导最终执行：安装原版或带加载器的自定义命名实例（支持暂停/继续/取消）
    InstallWithLoader {
        game_dir: PathBuf,
        mc_version: String,
        loader_kind: LoaderKind,
        loader_version: Option<String>,
        instance_name: String,
        mirror: DownloadMirror,
        concurrency: usize,
    },
    /// 暂停当前下载安装任务
    PauseDownload,
    /// 继续当前下载安装任务
    ResumeDownload,
    /// 取消当前下载安装任务
    CancelDownload,
    /// Modrinth 分页搜索模组或资源（携带递增序号，用于自动取消上一次未完成请求并丢弃过期回包）
    SearchModrinth {
        request_id: u64,
        query: String,
        project_type: ModrinthProjectType,
        mc_version: Option<String>,
        loader: Option<LoaderKind>,
        offset: usize,
        append: bool,
    },
    /// 后台静默预热 Modrinth 四类热门首页（模组/整合包/资源包/光影包）至内存 TTL 缓存，实现切标签秒开
    PrewarmModSearchLists,
    /// 动态分批流式拉取 Modrinth 项目的全部发布版本（首屏先拉最新/预选版本秒开，后台逐批补齐剩余历史版本）
    FetchModrinthProjectVersions {
        project_id: String,
        request_id: u64,
        /// 已按「外部预选优先 + 最新倒序」排列的已知游戏版本列表
        known_mc_versions: Vec<String>,
    },
    /// 离开 Modrinth 项目详情页时中止仍在进行的后台分批拉取
    CancelModrinthVersionsFetch,
    /// 精确下载用户在模组详情页选定的某个 Release 版本（按勾选前置集合递归下载匹配前置）
    InstallModrinthModVersion {
        version: ModrinthVersion,
        title: String,
        preferred_mc_version: Option<String>,
        preferred_loader: Option<LoaderKind>,
        /// 用户勾选需要随主模组一并递归下载的前置项目 ID 集合（空集合表示仅下载主模组）
        selected_dep_project_ids: HashSet<String>,
        mods_dir: PathBuf,
        /// 可选主模组中文译名（开启 `[中文名]原文件名` 且命中词库时传入）
        root_zh_name: Option<String>,
        /// 用户在另存为对话框中最终确认的主文件名（优先于默认命名规则）
        root_custom_filename: Option<String>,
        /// 若启用前置模组中文重命名则传入 MC 百科词库快照
        mcmod_db_for_deps: Option<Arc<McmodDatabase>>,
    },
    /// 自动从 Adoptium（官方源或国内镜像源）下载并解压缺失的 Eclipse Temurin 运行时
    DownloadAutoJava {
        major_version: u32,
        mirror: AdoptiumMirrorSource,
        runtimes_dir: PathBuf,
    },
    /// 取消正在进行的 Adoptium JRE 下载任务
    CancelAutoJavaDownload,
    /// 后台查询 Adoptium 全量可下载 Java 主版本清单
    FetchAdoptiumReleases,
    /// 下载 Modrinth 模组至用户选择的保存目录（可选是否递归下载 required 前置依赖）
    InstallModrinthMod {
        project_id: String,
        title: String,
        mc_version: Option<String>,
        loader: Option<LoaderKind>,
        include_dependencies: bool,
        mods_dir: PathBuf,
    },
    /// 从 Modrinth 下载整合包 `.mrpack` 并一键导入为独立实例（自动选最新）
    InstallModrinthModpack {
        project_id: String,
        title: String,
        game_dir: PathBuf,
        mirror: DownloadMirror,
        concurrency: usize,
    },
    /// 从 Modrinth 整合包详情页导入用户选定的精确 Release 版本 `.mrpack`
    InstallModrinthModpackVersion {
        version: ModrinthVersion,
        title: String,
        game_dir: PathBuf,
        mirror: DownloadMirror,
        concurrency: usize,
    },
    /// 后台异步解析本地 Mod `.jar` 元数据并提取缓存内置图标（不阻塞 UI 线程）
    InspectLocalModMetadata {
        paths: Vec<PathBuf>,
        icon_cache_dir: PathBuf,
    },
    /// 并发在 Modrinth（SHA1）与 CurseForge（MurmurHash2 指纹）双源流式反查本地 Mod 更新
    CheckLocalModUpdates {
        request_id: u64,
        version_dir: PathBuf,
        mods: Vec<ModFileEntry>,
        mc_version: String,
        loader_kind: LoaderKind,
    },
    /// 执行单条或批量本地 Mod 双源更新替换（保留 `.disabled` 启停状态）
    UpdateLocalMods {
        game_dir: PathBuf,
        version_dir: PathBuf,
        items: Vec<(PathBuf, ModUpdateTarget)>,
        /// 是否启用 `[中文名]原文件名` 重命名
        rename_with_zh: bool,
        /// MC 百科词库快照（用于查询目标更新模组的中文译名）
        mcmod_db: Option<Arc<McmodDatabase>>,
    },
    /// 探测本地 `.mrpack` / `.zip` 整合包结构与元数据（供导入前预览确认弹窗展示）
    InspectLocalModpack { pack_path: PathBuf },
    /// 从本地 `.mrpack` / `.zip` 整合包文件统一导入为独立实例
    ImportLocalModpack {
        pack_path: PathBuf,
        game_dir: PathBuf,
        custom_instance_name: String,
        mc_version_override: Option<String>,
        loader_kind_override: Option<LoaderKind>,
        loader_version_override: Option<String>,
        mirror: DownloadMirror,
        concurrency: usize,
    },
    /// 发起微软 OAuth 2.0 浏览器回调正版登录流程
    StartMicrosoftLogin { avatars_dir: PathBuf },
    /// 取消进行中的微软浏览器授权等待并释放本地监听端口
    CancelMicrosoftLogin,
    /// 自动从系统钥匙串读取 Refresh Token 执行静默续期
    SilentRefreshMicrosoft {
        account_uuid: String,
        avatars_dir: PathBuf,
    },
    /// 直接从 Mojang 官方皮肤文件拉取并在本地绘制单/双层正版头像 PNG
    FetchMicrosoftAvatar {
        uuid: String,
        skin_url: Option<String>,
        avatars_dir: PathBuf,
    },
    /// 清除已删除账号的系统钥匙串 Refresh Token
    DeleteMicrosoftCredential { account_uuid: String },
    /// 测试全局 HTTP/HTTPS 网络代理连通性
    TestHttpProxy { proxy_url: Option<String> },
    /// Authlib-Injector 外置皮肤站登录
    AuthenticateYggdrasil {
        server_url: String,
        username: String,
        password: String,
    },
    /// 多角色外置账号选择具体角色并保存凭据到系统钥匙串
    SelectYggdrasilProfile {
        session: YggdrasilAuthSession,
        profile: YggdrasilProfile,
    },
    /// 启动器启动或启动游戏前静默校验/刷新外置皮肤站令牌
    SilentRefreshYggdrasil {
        account_id: String,
        username: String,
        uuid: String,
        api_root: String,
        server_name: String,
    },
    /// 删除外置皮肤站账号的系统钥匙串凭据
    DeleteYggdrasilCredential { account_id: String },
    /// CurseForge 分页模组检索（默认经由 MCIM 免 Key 镜像，仅按需降级官方源）
    SearchCurseForge {
        request_id: u64,
        api_key: Option<String>,
        query: String,
        mc_version: Option<String>,
        loader: Option<LoaderKind>,
        offset: usize,
        append: bool,
    },
    /// 打开 CurseForge 模组详情页时逐页动态流式拉取该模组的全部发布文件（所有游戏版本与加载器）
    FetchCurseForgeFiles {
        api_key: String,
        mod_id: u64,
        request_id: u64,
        preferred_mc_version: Option<String>,
        preferred_loader: Option<LoaderKind>,
    },
    /// 离开 CurseForge 模组详情页时中止仍在进行的后台分页拉取
    CancelCurseForgeFilesFetch,
    /// 后台并发下载并缓存远程模组/资源图标
    FetchRemoteIcons {
        urls: Vec<String>,
        cache_dir: PathBuf,
    },
    /// 下载指定的 CurseForge 模组文件（按勾选前置集合递归下载匹配前置）
    DownloadCurseForgeFile {
        api_key: String,
        file: CurseForgeFile,
        title: String,
        preferred_mc_version: Option<String>,
        preferred_loader: Option<LoaderKind>,
        /// 用户勾选需要随主模组一并递归下载的前置模组 ID 集合（空集合表示仅下载主模组）
        selected_dep_mod_ids: HashSet<u64>,
        dest_dir: PathBuf,
        /// 可选中文译名（开启 `[中文名]原文件名` 且命中词库时传入）
        zh_name: Option<String>,
        /// 用户在另存为对话框中最终确认的保存文件名（优先于默认命名规则）
        custom_filename: Option<String>,
        /// 若启用前置模组中文重命名则传入 MC 百科词库快照
        mcmod_db_for_deps: Option<Arc<McmodDatabase>>,
    },
    /// 批量拉取模组详情页前置模组的名称、slug 与图标（Modrinth / CurseForge 统一指令）
    FetchModDependenciesMeta {
        source: ModDownloadSource,
        request_id: u64,
        /// CurseForge 查询需要 API Key；Modrinth 留空
        api_key: Option<String>,
        dep_ids: Vec<String>,
    },
    /// 初始化加载并按需联网刷新 MC 百科开源映射词库
    SyncMcmodDatabase {
        cache_dir: PathBuf,
        force_refresh: bool,
    },
    /// 启动时加载本地 Schema，并向 `dl.cdn.hatchy.top` / `dl.hatchy.top` 检查 `.meta.json` 版本按需更新
    SyncServerPropertiesSchema { schemas_dir: PathBuf },
    /// 同步全局共享资源目录策略给后台引擎（用于新版本安装、整合包导入与启动兜底自动建立 Junction）
    UpdateSharedResourcePolicy {
        enabled: bool,
        shared_dirs: BTreeMap<String, PathBuf>,
    },
    /// 校验资源并启动游戏
    LaunchGame {
        mc_dir: PathBuf,
        game_dir: PathBuf,
        version_name: String,
        account: Account,
        authlib_server_url: Option<String>,
        authlib_cache_dir: Option<PathBuf>,
        java_path: Option<PathBuf>,
        memory_mb: u32,
        mirror: DownloadMirror,
        concurrency: usize,
    },
    /// 停止当前运行中的游戏进程（发送窗口关闭信号，超时自动兜底强杀）
    StopGame,
    /// 立即强制终止当前运行中的游戏进程
    ForceStopGame,
    /// 拉取微软正版玩家完整皮肤与披风档案，并并发下载缓存 3D 预览所需纹理（同时基于官方皮肤本地刷新头像）
    FetchWardrobeProfile {
        request_id: u64,
        uuid: String,
        access_token: String,
        /// 若刚完成静默续期且已有新鲜档案，可直接复用以避免重复调用 `/minecraft/profile`
        prefetched_profile: Option<MinecraftProfile>,
        avatars_dir: PathBuf,
        cache_dir: PathBuf,
    },
    /// 上传/同步皮肤 PNG 与手臂模型至微软正版账号（同时刷新头像缓存与 3D 纹理）
    UploadMinecraftSkin {
        request_id: u64,
        uuid: String,
        access_token: String,
        variant: String,
        png_bytes: Vec<u8>,
        filename: String,
        avatars_dir: PathBuf,
        cache_dir: PathBuf,
    },
    /// 装备或隐藏微软正版披风（`cape_id = Some(id)` 装备，`None` 隐藏）
    SetMinecraftCape {
        request_id: u64,
        uuid: String,
        access_token: String,
        cape_id: Option<String>,
        cache_dir: PathBuf,
    },
    /// 检查启动器新版本（双源拉取静态 `latest.json`）
    CheckAppUpdate {
        manual: bool,
        current_version: String,
    },
    /// 下载、SHA-256 校验并安全解压启动器更新包到 `.hatchy/updates/`
    DownloadAppUpdate {
        update: AvailableUpdate,
        updates_dir: PathBuf,
    },
    /// 取消正在进行的启动器更新包下载
    CancelAppUpdate,
    /// 启动本地 Minecraft 局域网世界 UDP 4445 自动监听
    StartLanDiscovery,
    /// 停止本地局域网监听
    StopLanDiscovery,
    /// 房主创建联机房间（SLP 探活 → 守卫 → Worker 信令 → EasyTier 沙箱子进程）
    HostMultiplayerRoom { params: HostRoomParams },
    /// 访客凭 6 位房间码加入联机房间
    JoinMultiplayerRoom { params: JoinRoomParams },
    /// 房主关闭房间 / 访客退出房间并终止 EasyTier 子进程
    LeaveMultiplayerRoom,
    /// 房主踢出并拉黑指定访客虚拟 IP
    KickMultiplayerPeer { guest_ip: std::net::Ipv4Addr },
}

/// 后台下载进度快照（供标题栏胶囊与下载安装详情页共享展示）。
#[derive(Debug, Clone)]
pub struct DownloadTaskSnapshot {
    pub instance_name: String,
    pub stage: String,
    pub percent: u8,
    pub speed_bps: u64,
    pub done_files: usize,
    pub total_files: usize,
    pub paused: bool,
    /// 当前阶段是否支持暂停（外部安装器/处理器、解压覆盖与写盘阶段为 `false`）
    pub can_pause: bool,
}

impl DownloadTaskSnapshot {
    pub fn pill_text(&self) -> String {
        if self.paused && self.can_pause {
            format!("已暂停 {} · {}%", self.instance_name, self.percent)
        } else if self.speed_bps > 0 {
            format!(
                "下载 {} · {}% · {}",
                self.instance_name,
                self.percent,
                format_speed(self.speed_bps)
            )
        } else {
            format!("安装 {} · {}%", self.instance_name, self.percent)
        }
    }
}

/// 后台核心引擎推回 GPUI 主线程的结构化事件。
#[derive(Debug, Clone)]
pub enum CoreEvent {
    ServerInstallProgress(hatchy_core::server::ServerInstallProgress),
    ServerInstallCancelled,
    ServerInstalled(Result<(), String>),
    ServerCoreVersionsLoaded {
        request_id: u64,
        mc_version: String,
        core: hatchy_core::server::Core,
        versions: Vec<hatchy_core::server::CoreVersionOption>,
    },
    ServerCoreVersionsFailed {
        request_id: u64,
        mc_version: String,
        core: hatchy_core::server::Core,
        error: String,
    },
    Server(PathBuf, crate::server_runtime::Event),
    JavaDiscovered(Vec<JavaInstallation>),
    JavaProbed(Result<JavaInstallation, String>),
    VersionJavaProbed(Result<JavaInstallation, String>),
    VersionIntegrityChecked {
        version_name: String,
        result: Result<(usize, usize, usize), String>,
    },
    GameDirScanned {
        game_dir: PathBuf,
        versions: Vec<ScannedVersion>,
    },
    ManifestLoaded(VersionManifest),
    ManifestFailed(String),
    LoaderVersionsLoaded {
        mc_version: String,
        loader_kind: LoaderKind,
        versions: Vec<LoaderVersionOption>,
    },
    LoaderVersionsFailed {
        mc_version: String,
        loader_kind: LoaderKind,
        error: String,
    },
    DownloadUpdated(Option<DownloadTaskSnapshot>),
    InstallCompleted {
        game_dir: PathBuf,
        instance_name: String,
        downloaded_files: usize,
        skipped_files: usize,
        /// CurseForge 等整合包中无法自动下载、需手动补齐的受限 Mod 清单
        restricted_mods: Vec<RestrictedModInfo>,
        /// 导入完成后的非致命提示信息
        warnings: Vec<String>,
    },
    /// 本地整合包预览探测完成（成功返回摘要，失败返回明确中文错误）
    LocalModpackInspected {
        pack_path: PathBuf,
        result: Result<ModpackPreview, String>,
    },
    InstallCancelled {
        instance_name: String,
    },
    InstallFailed {
        instance_name: String,
        error: String,
    },
    ModrinthSearchLoaded {
        request_id: u64,
        project_type: ModrinthProjectType,
        hits: Vec<ModrinthSearchHit>,
        total_hits: usize,
        append: bool,
    },
    ModrinthSearchFailed {
        request_id: u64,
        project_type: ModrinthProjectType,
        error: String,
        append: bool,
    },
    ModrinthProjectVersionsLoaded {
        project_id: String,
        request_id: u64,
        versions: Vec<ModrinthVersion>,
        append: bool,
        loaded_batches: usize,
        total_batches: usize,
        finished: bool,
    },
    ModrinthProjectVersionsFailed {
        project_id: String,
        request_id: u64,
        error: String,
        append: bool,
    },
    JavaDownloadProgress {
        major: u32,
        stage: String,
        percent: u8,
    },
    JavaDownloadCompleted(Result<JavaInstallation, String>),
    /// 用户主动取消了 Adoptium JRE 下载
    JavaDownloadCancelled,
    /// Adoptium 全量可下载 Java 主版本清单拉取完成
    AdoptiumReleasesLoaded(AdoptiumReleaseCatalog),
    ModrinthModInstalled {
        title: String,
        files: Vec<String>,
    },
    ModrinthModFailed {
        title: String,
        error: String,
    },
    LocalModMetadataLoaded {
        metadata: HashMap<PathBuf, LocalModMetadata>,
    },
    /// 双源 Mod 更新检查流式增量到达（每完成一小批或单个补查项立即刷新 UI）
    LocalModUpdatesBatch {
        request_id: u64,
        version_dir: PathBuf,
        updates: HashMap<PathBuf, LocalModUpdateInfo>,
        checked_done: usize,
        total: usize,
    },
    /// 双源 Mod 更新检查全部结束（`error` 为 `Some` 表示双源均失败）
    LocalModUpdatesFinished {
        request_id: u64,
        version_dir: PathBuf,
        error: Option<String>,
    },
    LocalModsUpdated {
        game_dir: PathBuf,
        version_dir: PathBuf,
        updated_count: usize,
        failed: Vec<String>,
    },
    MsAuthBrowserReady(MicrosoftOAuthStartInfo),
    MsAuthExchanging,
    MsAuthCancelled,
    MsAuthSucceeded {
        account: Account,
        expires_at: i64,
        skin_url: Option<String>,
        /// 认证同步拿到的完整 Mojang 档案（供衣柜页直接复用）
        profile: MinecraftProfile,
        silent: bool,
    },
    MsAvatarUpdated {
        uuid: String,
        avatar_path: PathBuf,
    },
    MsAvatarFailed {
        uuid: String,
        error: String,
    },
    MsAuthFailed {
        account_uuid: Option<String>,
        silent: bool,
        error: String,
    },
    ProxyTested(Result<u128, String>),
    YggdrasilChooseProfile(YggdrasilAuthSession),
    YggdrasilAuthSucceeded {
        account: Account,
        account_id: String,
        api_root: String,
        server_name: String,
        silent: bool,
    },
    YggdrasilAuthFailed {
        silent: bool,
        error: String,
    },
    CurseForgeSearchLoaded {
        request_id: u64,
        hits: Vec<CurseForgeModHit>,
        total_count: usize,
        append: bool,
    },
    CurseForgeSearchFailed {
        request_id: u64,
        error: String,
        append: bool,
    },
    CurseForgeFilesLoaded {
        mod_id: u64,
        request_id: u64,
        files: Vec<CurseForgeFile>,
        total_count: usize,
        /// `false` 为首页到达，`true` 为后续分页增量合并
        append: bool,
        /// 是否已拉取完该模组的全部发布文件
        finished: bool,
    },
    CurseForgeFilesFailed {
        mod_id: u64,
        request_id: u64,
        error: String,
        append: bool,
    },
    /// 远程模组/资源图标缓存完成通知
    RemoteIconCached {
        url: String,
        path: PathBuf,
    },
    /// 模组详情页前置模组元信息批量查询完成
    ModDependenciesMetaLoaded {
        source: ModDownloadSource,
        request_id: u64,
        items: Vec<DetailDependencyMeta>,
    },
    /// MC 百科开源映射词库加载或联网刷新完成
    McmodDatabaseLoaded {
        db: Arc<McmodDatabase>,
        from_network: bool,
        manual: bool,
    },
    /// MC 百科开源映射词库同步失败
    McmodDatabaseFailed {
        error: String,
        manual: bool,
    },
    /// `server.properties` 动态元数据 Schema 加载或远程热更新完成
    ServerPropertiesSchemaLoaded {
        catalog: Arc<hatchy_core::server::properties::ServerPropertiesCatalog>,
        from_network: bool,
    },
    LaunchStageChanged {
        stage: String,
        progress: f32,
    },
    GameStarted {
        pid: u32,
        mc_dir: PathBuf,
        version_name: String,
        account_uuid: String,
        account_name: String,
        started_at: i64,
    },
    /// 游戏运行中每 60 秒触发一次的游玩时长心跳（用于 SQLite 防丢增量落盘）
    GamePlaytimeTick {
        elapsed_secs: u64,
    },
    GameLogLine {
        is_stderr: bool,
        line: String,
    },
    GameExited {
        exit_code: Option<i32>,
        elapsed_secs: u64,
        /// 是否由用户通过启动器主动停止，为 `true` 时不判定为游戏崩溃
        user_stopped: bool,
    },
    LaunchFailed(String),
    /// 正版皮肤与披风档案及首屏核心 3D 预览纹理拉取/修改完成
    WardrobeProfileLoaded {
        request_id: u64,
        uuid: String,
        profile: MinecraftProfile,
        skin_texture: Option<Arc<SkinTextureData>>,
        /// 当前云端激活皮肤的原始 PNG 字节（便于仅切换手臂模型后一键同步到云端）
        skin_png_bytes: Option<Vec<u8>>,
        cape_texture: Option<Arc<CapeTextureData>>,
        /// `cape_id -> 本地缓存的披风正面卡片预览 PNG 路径`
        cape_previews: HashMap<String, PathBuf>,
        /// 操作成功时的可选提示文案（静默刷新为 `None`）
        notice: Option<String>,
        /// 当关键贴图（激活皮肤或激活披风）在重试后仍未下载成功时的温和提示
        texture_warning: Option<String>,
    },
    /// 阶段二：后台并发补齐的其余已拥有披风卡片预览图增量到达
    WardrobeCapePreviewsUpdated {
        request_id: u64,
        uuid: String,
        cape_previews: HashMap<String, PathBuf>,
        failed_count: usize,
    },
    /// 皮肤或披风拉取/修改失败
    WardrobeActionFailed {
        request_id: u64,
        uuid: String,
        error: String,
        /// 是否为 HTTP 401 未授权（供 UI 层触发单次静默续期自动恢复）
        is_unauthorized: bool,
    },
    /// 启动器自动更新检查完成
    AppUpdateChecked {
        manual: bool,
        update: Option<AvailableUpdate>,
    },
    /// 启动器自动更新检查失败
    AppUpdateCheckFailed {
        manual: bool,
        error: String,
    },
    /// 启动器更新包下载/校验实时进度
    AppUpdateDownloadProgress {
        version: String,
        progress: UpdateDownloadProgress,
    },
    /// 启动器更新包已通过 SHA-256 校验并安全解压就绪
    AppUpdateReady {
        update: AvailableUpdate,
        stage_dir: PathBuf,
        stage_exe: PathBuf,
    },
    /// 用户主动取消启动器更新下载
    AppUpdateDownloadCancelled {
        update: AvailableUpdate,
    },
    /// 启动器更新包下载、校验或解压失败
    AppUpdateDownloadFailed {
        update: AvailableUpdate,
        error: String,
    },
    /// 本地 Minecraft 局域网世界扫描结果更新
    LanWorldsUpdated(Vec<LanWorldInfo>),
    /// 联机房间已成功建立（房主或访客）
    MultiplayerConnected(ActiveRoomSummary),
    /// 房主守卫实时指标更新（在线玩家与非法连接拦截数）
    MultiplayerHostMetricsUpdated(HostGuardMetrics),
    /// 联机会话已断开或主动退出
    MultiplayerDisconnected {
        reason: Option<String>,
    },
    /// 建房或加房失败
    MultiplayerFailed(String),
}

/// GPUI 与后台 Tokio 核心之间的跨线程桥接句柄。
#[derive(Clone)]
pub struct CoreBridge {
    cmd_tx: Sender<CoreCommand>,
}

impl CoreBridge {
    pub fn start() -> (Self, Receiver<CoreEvent>) {
        let (cmd_tx, cmd_rx) = async_channel::unbounded::<CoreCommand>();
        let (event_tx, event_rx) = async_channel::unbounded::<CoreEvent>();

        std::thread::Builder::new()
            .name("hatchy-core-runtime".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        error!(error = %err, "初始化后台 Tokio 运行时失败");
                        return;
                    }
                };

                runtime.block_on(run_command_loop(cmd_rx, event_tx));
            })
            .expect("创建 hatchy-core-runtime 后台线程失败");

        (Self { cmd_tx }, event_rx)
    }

    pub fn send(&self, cmd: CoreCommand) {
        if let Err(err) = self.cmd_tx.send_blocking(cmd) {
            warn!(error = %err, "向核心引擎发送指令失败");
        }
    }
}

/// 后台引擎持有的全局共享资源自动联接策略快照。
#[derive(Debug, Clone, Default)]
struct SharedResourcePolicy {
    enabled: bool,
    dirs: BTreeMap<String, PathBuf>,
}

/// 活跃下载任务控制器 RAII 守卫：创建时注册 `DownloadControl`，离开作用域（含异常早退）时自动清空槽位。
struct ActiveDownloadGuard {
    slot: Arc<Mutex<Option<DownloadControl>>>,
    ctrl: DownloadControl,
}

impl ActiveDownloadGuard {
    fn acquire(slot: &Arc<Mutex<Option<DownloadControl>>>) -> Self {
        let ctrl = DownloadControl::new();
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(ctrl.clone());
        }
        Self {
            slot: Arc::clone(slot),
            ctrl,
        }
    }

    fn control(&self) -> DownloadControl {
        self.ctrl.clone()
    }
}

impl Drop for ActiveDownloadGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }
}

/// 若全局已开启「新版本自动建立资源链接」，则对目标版本隔离目录执行无损自动 Junction 联接。
fn maybe_auto_link_version(
    policy_slot: &Arc<RwLock<SharedResourcePolicy>>,
    version_dir: &std::path::Path,
) {
    let policy = match policy_slot.read() {
        Ok(g) => g.clone(),
        Err(_) => return,
    };
    if !policy.enabled || policy.dirs.is_empty() {
        return;
    }
    let summary = apply_shared_resource_links_to_version(version_dir, &policy.dirs);
    if summary.linked > 0 {
        info!(
            version_dir = %version_dir.display(),
            linked = summary.linked,
            skipped = summary.skipped,
            "已为新版本自动建立共享资源 Junction 联接"
        );
    }
}

async fn run_command_loop(cmd_rx: Receiver<CoreCommand>, event_tx: Sender<CoreEvent>) {
    // 后台周期性清理过期启动器日志（每 6 小时检查一次，删除超过 7 天的历史日志）
    tokio::spawn(hatchy_core::logging::run_periodic_log_cleanup(
        hatchy_core::logging::default_launcher_logs_dir(),
    ));

    let active_game: Arc<Mutex<Option<GameHandle>>> = Arc::new(Mutex::new(None));
    let active_download_ctrl: Arc<Mutex<Option<DownloadControl>>> = Arc::new(Mutex::new(None));
    let active_java_dl_ctrl: Arc<Mutex<Option<DownloadControl>>> = Arc::new(Mutex::new(None));
    let active_server_install_ctrl: Arc<Mutex<Option<DownloadControl>>> =
        Arc::new(Mutex::new(None));
    let active_update_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
    type ActiveMsLoginCancel = Arc<Mutex<Option<(u64, tokio::sync::watch::Sender<bool>)>>>;
    let active_ms_login_cancel: ActiveMsLoginCancel = Arc::new(Mutex::new(None));
    let active_ms_login_seq = Arc::new(AtomicU64::new(0));
    let active_mp_session: Arc<tokio::sync::Mutex<Option<ActiveMultiplayerSession>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let active_lan_stop: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>> =
        Arc::new(Mutex::new(None));
    let active_mp_poll_stop: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>> =
        Arc::new(Mutex::new(None));
    let active_mr_detail_req = Arc::new(AtomicU64::new(0));
    let active_cf_detail_req = Arc::new(AtomicU64::new(0));
    // 搜索在途任务取消句柄与递增序号：发起新检索时立即 Abort 上一次未完成的请求
    let mut active_mr_search_tasks: HashMap<ModrinthProjectType, tokio::task::AbortHandle> =
        HashMap::new();
    let active_mr_search_seq: Arc<Mutex<HashMap<ModrinthProjectType, u64>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut active_cf_search_task: Option<tokio::task::AbortHandle> = None;
    let active_cf_search_seq = Arc::new(AtomicU64::new(0));
    let shared_policy: Arc<RwLock<SharedResourcePolicy>> =
        Arc::new(RwLock::new(SharedResourcePolicy::default()));

    while let Ok(cmd) = cmd_rx.recv().await {
        match cmd {
            CoreCommand::InstallServer {
                root,
                name,
                settings,
                agreed,
                mirror,
                java,
            } => {
                let tx = event_tx.clone();
                let ctrl_slot = Arc::clone(&active_server_install_ctrl);
                tokio::spawn(async move {
                    let guard = ActiveDownloadGuard::acquire(&ctrl_slot);
                    let control = guard.control();
                    let (prog_tx, mut prog_rx) = tokio::sync::mpsc::unbounded_channel::<
                        hatchy_core::server::ServerInstallProgress,
                    >();
                    let tx_prog = tx.clone();
                    let forwarder = tokio::spawn(async move {
                        while let Some(progress) = prog_rx.recv().await {
                            let _ = tx_prog
                                .send(CoreEvent::ServerInstallProgress(progress))
                                .await;
                        }
                    });
                    let result = hatchy_core::server::install_with_progress(
                        root,
                        name,
                        settings,
                        agreed,
                        mirror,
                        java,
                        Some(control),
                        Some(prog_tx),
                    )
                    .await;
                    let _ = forwarder.await;
                    drop(guard);
                    match result {
                        Ok(()) => {
                            let _ = tx.send(CoreEvent::ServerInstalled(Ok(()))).await;
                        }
                        Err(e)
                            if e.downcast_ref::<hatchy_core::server::ServerInstallCancelled>()
                                .is_some() =>
                        {
                            let _ = tx.send(CoreEvent::ServerInstallCancelled).await;
                        }
                        Err(e) => {
                            let _ = tx
                                .send(CoreEvent::ServerInstalled(Err(format!("{e:#}"))))
                                .await;
                        }
                    }
                });
            }
            CoreCommand::PauseServerInstall => {
                if let Ok(guard) = active_server_install_ctrl.lock()
                    && let Some(ctrl) = guard.as_ref()
                {
                    ctrl.pause();
                }
            }
            CoreCommand::ResumeServerInstall => {
                if let Ok(guard) = active_server_install_ctrl.lock()
                    && let Some(ctrl) = guard.as_ref()
                {
                    ctrl.resume();
                }
            }
            CoreCommand::CancelServerInstall => {
                if let Ok(guard) = active_server_install_ctrl.lock()
                    && let Some(ctrl) = guard.as_ref()
                {
                    ctrl.cancel();
                }
            }
            CoreCommand::FetchServerCoreVersions {
                request_id,
                mc_version,
                core,
                mirror,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    match hatchy_core::server::list_core_versions(core, &mc_version, mirror).await {
                        Ok(versions) => {
                            let _ = tx
                                .send(CoreEvent::ServerCoreVersionsLoaded {
                                    request_id,
                                    mc_version,
                                    core,
                                    versions,
                                })
                                .await;
                        }
                        Err(e) => {
                            let _ = tx
                                .send(CoreEvent::ServerCoreVersionsFailed {
                                    request_id,
                                    mc_version,
                                    core,
                                    error: format!("{e:#}"),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::StartServer {
                instance,
                java,
                commands,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(crate::server_runtime::run(instance, java, commands, tx));
            }
            CoreCommand::ScanJava => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let list = discover_java_installations(None).await;
                    info!(count = list.len(), "后台 Java 扫描完成");
                    let _ = tx.send(CoreEvent::JavaDiscovered(list)).await;
                });
            }
            CoreCommand::ProbeJavaPath(path) => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = probe_java_executable(&path)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx.send(CoreEvent::JavaProbed(res)).await;
                });
            }
            CoreCommand::ProbeVersionJavaPath(path) => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = probe_java_executable(&path)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx.send(CoreEvent::VersionJavaProbed(res)).await;
                });
            }
            CoreCommand::VerifyVersionIntegrity {
                game_dir,
                version_name,
                mirror,
                concurrency,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        let client = build_http_client()?;
                        let source = to_mirror_source(mirror);
                        let (dl_tx, dl_rx) = mpsc::unbounded_channel::<DownloadEvent>();
                        let dummy_ctrl = DownloadControl::new();
                        let bridge = spawn_download_progress_bridge(
                            version_name.clone(),
                            format!("校验补全 {version_name} 文件..."),
                            dl_rx,
                            dummy_ctrl,
                            tx.clone(),
                            false,
                        );
                        let report = install_version(
                            &client,
                            &source,
                            &game_dir,
                            &version_name,
                            concurrency,
                            Some(dl_tx),
                        )
                        .await?;
                        let _ = bridge.await;
                        Ok::<_, anyhow::Error>((
                            report.download_summary.downloaded_files,
                            report.download_summary.skipped_files,
                            report.extracted_natives,
                        ))
                    }
                    .await
                    .map_err(|e| e.to_string());

                    let _ = tx.send(CoreEvent::DownloadUpdated(None)).await;
                    let _ = tx
                        .send(CoreEvent::VersionIntegrityChecked {
                            version_name,
                            result: res,
                        })
                        .await;
                });
            }
            CoreCommand::ScanGameDir { game_dir } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let dir_clone = game_dir.clone();
                    let versions =
                        tokio::task::spawn_blocking(move || scan_game_dir_versions(&dir_clone))
                            .await
                            .unwrap_or_default();
                    info!(
                        dir = %game_dir.display(),
                        count = versions.len(),
                        "实时扫描游戏目录 versions/ 完成"
                    );
                    let _ = tx
                        .send(CoreEvent::GameDirScanned { game_dir, versions })
                        .await;
                });
            }
            CoreCommand::FetchVersionManifest { mirror } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let source = to_mirror_source(mirror);
                    match build_http_client() {
                        Ok(client) => match fetch_version_manifest(&client, &source).await {
                            Ok(manifest) => {
                                let _ = tx.send(CoreEvent::ManifestLoaded(manifest)).await;
                            }
                            Err(err) => {
                                let _ = tx.send(CoreEvent::ManifestFailed(err.to_string())).await;
                            }
                        },
                        Err(err) => {
                            let _ = tx.send(CoreEvent::ManifestFailed(err.to_string())).await;
                        }
                    }
                });
            }
            CoreCommand::FetchLoaderVersions {
                mc_version,
                loader_kind,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    match build_http_client() {
                        Ok(client) => {
                            match list_loader_versions(&client, &mc_version, loader_kind).await {
                                Ok(versions) => {
                                    let _ = tx
                                        .send(CoreEvent::LoaderVersionsLoaded {
                                            mc_version,
                                            loader_kind,
                                            versions,
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = tx
                                        .send(CoreEvent::LoaderVersionsFailed {
                                            mc_version,
                                            loader_kind,
                                            error: err.to_string(),
                                        })
                                        .await;
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::LoaderVersionsFailed {
                                    mc_version,
                                    loader_kind,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::InstallWithLoader {
                game_dir,
                mc_version,
                loader_kind,
                loader_version,
                instance_name,
                mirror,
                concurrency,
            } => {
                let dl_guard = ActiveDownloadGuard::acquire(&active_download_ctrl);
                let tx = event_tx.clone();
                let policy_slot = shared_policy.clone();
                tokio::spawn(async move {
                    let res = execute_loader_install(
                        game_dir.clone(),
                        mc_version,
                        loader_kind,
                        loader_version,
                        instance_name.clone(),
                        mirror,
                        concurrency,
                        dl_guard.control(),
                        tx.clone(),
                    )
                    .await;

                    drop(dl_guard);
                    let _ = tx.send(CoreEvent::DownloadUpdated(None)).await;

                    match res {
                        Ok((downloaded, skipped)) => {
                            // 钩子 1：新安装核心/加载器完成后，立即按全局规则自动建立空/缺失资源的 Junction 链接
                            let ver_dir = game_dir.join("versions").join(&instance_name);
                            maybe_auto_link_version(&policy_slot, &ver_dir);
                            // 先重扫目录确保版本及最新链接统计进入全局映射，再发完成事件激活新版本
                            let versions = scan_game_dir_versions(&game_dir);
                            let _ = tx
                                .send(CoreEvent::GameDirScanned {
                                    game_dir: game_dir.clone(),
                                    versions,
                                })
                                .await;
                            let _ = tx
                                .send(CoreEvent::InstallCompleted {
                                    game_dir,
                                    instance_name,
                                    downloaded_files: downloaded,
                                    skipped_files: skipped,
                                    restricted_mods: Vec::new(),
                                    warnings: Vec::new(),
                                })
                                .await;
                        }
                        Err(err)
                            if err
                                .downcast_ref::<hatchy_core::CoreError>()
                                .is_some_and(|e| {
                                    matches!(e, hatchy_core::CoreError::Cancelled)
                                }) =>
                        {
                            let versions = scan_game_dir_versions(&game_dir);
                            let _ = tx
                                .send(CoreEvent::GameDirScanned { game_dir, versions })
                                .await;
                            let _ = tx.send(CoreEvent::InstallCancelled { instance_name }).await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::InstallFailed {
                                    instance_name,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::PauseDownload => {
                if let Ok(guard) = active_download_ctrl.lock()
                    && let Some(ctrl) = guard.as_ref()
                {
                    ctrl.pause();
                }
            }
            CoreCommand::ResumeDownload => {
                if let Ok(guard) = active_download_ctrl.lock()
                    && let Some(ctrl) = guard.as_ref()
                {
                    ctrl.resume();
                }
            }
            CoreCommand::CancelDownload => {
                if let Ok(guard) = active_download_ctrl.lock()
                    && let Some(ctrl) = guard.as_ref()
                {
                    ctrl.cancel();
                }
            }
            CoreCommand::SearchModrinth {
                request_id,
                query,
                project_type,
                mc_version,
                loader,
                offset,
                append,
            } => {
                if !append {
                    if let Some(prev) = active_mr_search_tasks.remove(&project_type) {
                        prev.abort();
                    }
                    if let Ok(mut seq_map) = active_mr_search_seq.lock() {
                        seq_map.insert(project_type, request_id);
                    }
                }
                let tx = event_tx.clone();
                let seq_guard = Arc::clone(&active_mr_search_seq);
                let handle = tokio::spawn(async move {
                    let res = async {
                        let client = build_http_client()?;
                        search_modrinth_page(
                            &client,
                            &query,
                            project_type,
                            mc_version.as_deref(),
                            loader,
                            offset,
                            DEFAULT_SEARCH_PAGE_SIZE,
                        )
                        .await
                    }
                    .await;
                    let is_latest = seq_guard
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&project_type).copied())
                        .is_none_or(|cur| cur == request_id);
                    if !is_latest {
                        return;
                    }
                    match res {
                        Ok((hits, total_hits)) => {
                            let _ = tx
                                .send(CoreEvent::ModrinthSearchLoaded {
                                    request_id,
                                    project_type,
                                    hits,
                                    total_hits,
                                    append,
                                })
                                .await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::ModrinthSearchFailed {
                                    request_id,
                                    project_type,
                                    error: err.to_string(),
                                    append,
                                })
                                .await;
                        }
                    }
                });
                if !append {
                    active_mr_search_tasks.insert(project_type, handle.abort_handle());
                }
            }
            CoreCommand::PrewarmModSearchLists => {
                tokio::spawn(async move {
                    let Ok(client) = build_http_client() else {
                        return;
                    };
                    // 并发静默预热四类热门第 1 页至全局 ModSearchService 10 分钟内存 TTL 缓存
                    // （已命中缓存的分类会自动零开销跳过；利用同一 HTTP/2 连接池极速完成）
                    let types = [
                        ModrinthProjectType::Mod,
                        ModrinthProjectType::Modpack,
                        ModrinthProjectType::ResourcePack,
                        ModrinthProjectType::Shader,
                    ];
                    let mut set = tokio::task::JoinSet::new();
                    for project_type in types {
                        let c = client.clone();
                        set.spawn(async move {
                            let _ = search_modrinth_page(
                                &c,
                                "",
                                project_type,
                                None,
                                None,
                                0,
                                DEFAULT_SEARCH_PAGE_SIZE,
                            )
                            .await;
                        });
                    }
                    while set.join_next().await.is_some() {}
                });
            }
            CoreCommand::CancelModrinthVersionsFetch => {
                active_mr_detail_req.store(0, Ordering::SeqCst);
            }
            CoreCommand::FetchModrinthProjectVersions {
                project_id,
                request_id,
                known_mc_versions,
            } => {
                active_mr_detail_req.store(request_id, Ordering::SeqCst);
                let tx = event_tx.clone();
                let req_guard = Arc::clone(&active_mr_detail_req);
                tokio::spawn(async move {
                    let client = match build_http_client() {
                        Ok(c) => c,
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::ModrinthProjectVersionsFailed {
                                    project_id,
                                    request_id,
                                    error: err.to_string(),
                                    append: false,
                                })
                                .await;
                            return;
                        }
                    };

                    // 无法拆分游戏版本时回退单次全量拉取
                    if known_mc_versions.len() <= 2 {
                        match list_project_versions(&client, &project_id, None, None).await {
                            Ok(versions) => {
                                if req_guard.load(Ordering::SeqCst) == request_id {
                                    let _ = tx
                                        .send(CoreEvent::ModrinthProjectVersionsLoaded {
                                            project_id,
                                            request_id,
                                            versions,
                                            append: false,
                                            loaded_batches: 1,
                                            total_batches: 1,
                                            finished: true,
                                        })
                                        .await;
                                }
                            }
                            Err(err) => {
                                let _ = tx
                                    .send(CoreEvent::ModrinthProjectVersionsFailed {
                                        project_id,
                                        request_id,
                                        error: err.to_string(),
                                        append: false,
                                    })
                                    .await;
                            }
                        }
                        return;
                    }

                    // 切分动态批次：第 1 批仅拉前 2 个游戏版本（预选版本/最新正式版）秒开首屏，其余每 4 个版本 1 批流式补齐
                    let first_batch = known_mc_versions[..2].to_vec();
                    let rest_batches: Vec<Vec<String>> = known_mc_versions[2..]
                        .chunks(4)
                        .map(|c| c.to_vec())
                        .collect();
                    let total_batches = 1 + rest_batches.len();

                    match list_project_versions_filtered(&client, &project_id, &first_batch, None)
                        .await
                    {
                        Ok(first_vers) => {
                            if req_guard.load(Ordering::SeqCst) != request_id {
                                return;
                            }
                            let _ = tx
                                .send(CoreEvent::ModrinthProjectVersionsLoaded {
                                    project_id: project_id.clone(),
                                    request_id,
                                    versions: first_vers,
                                    append: false,
                                    loaded_batches: 1,
                                    total_batches,
                                    finished: rest_batches.is_empty(),
                                })
                                .await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::ModrinthProjectVersionsFailed {
                                    project_id,
                                    request_id,
                                    error: err.to_string(),
                                    append: false,
                                })
                                .await;
                            return;
                        }
                    }

                    if rest_batches.is_empty() {
                        return;
                    }

                    let sem = Arc::new(tokio::sync::Semaphore::new(3));
                    let mut set = tokio::task::JoinSet::new();
                    for (batch_idx, batch) in rest_batches.into_iter().enumerate() {
                        let client = client.clone();
                        let pid = project_id.clone();
                        let sem = Arc::clone(&sem);
                        let guard = Arc::clone(&req_guard);
                        set.spawn(async move {
                            let Ok(_permit) = sem.acquire_owned().await else {
                                return (batch_idx, Vec::new());
                            };
                            if guard.load(Ordering::SeqCst) != request_id {
                                return (batch_idx, Vec::new());
                            }
                            let res =
                                match list_project_versions_filtered(&client, &pid, &batch, None)
                                    .await
                                {
                                    Ok(v) => v,
                                    Err(_) => {
                                        tokio::time::sleep(Duration::from_millis(500)).await;
                                        if guard.load(Ordering::SeqCst) != request_id {
                                            return (batch_idx, Vec::new());
                                        }
                                        list_project_versions_filtered(&client, &pid, &batch, None)
                                            .await
                                            .unwrap_or_default()
                                    }
                                };
                            (batch_idx, res)
                        });
                    }

                    // 保持 3 并发拉取速度，但按版本批次顺序（新 → 旧）缓冲依次推送至 UI，避免旧版本抢先到达后被新版本插队
                    let mut completed = 1usize;
                    let mut next_emit_idx = 0usize;
                    let mut pending_batches: std::collections::BTreeMap<
                        usize,
                        Vec<ModrinthVersion>,
                    > = std::collections::BTreeMap::new();
                    while let Some(joined) = set.join_next().await {
                        if req_guard.load(Ordering::SeqCst) != request_id {
                            set.abort_all();
                            return;
                        }
                        if let Ok((batch_idx, versions)) = joined {
                            pending_batches.insert(batch_idx, versions);
                        }
                        while let Some(versions) = pending_batches.remove(&next_emit_idx) {
                            next_emit_idx += 1;
                            completed += 1;
                            let finished = completed >= total_batches;
                            let _ = tx
                                .send(CoreEvent::ModrinthProjectVersionsLoaded {
                                    project_id: project_id.clone(),
                                    request_id,
                                    versions,
                                    append: true,
                                    loaded_batches: completed,
                                    total_batches,
                                    finished,
                                })
                                .await;
                        }
                    }
                    // 兜底冲刷可能因异常任务遗留的尾批，确保最终必发 finished = true
                    while let Some((_, versions)) = pending_batches.pop_first() {
                        completed += 1;
                        let finished = pending_batches.is_empty();
                        let _ = tx
                            .send(CoreEvent::ModrinthProjectVersionsLoaded {
                                project_id: project_id.clone(),
                                request_id,
                                versions,
                                append: true,
                                loaded_batches: completed.min(total_batches),
                                total_batches,
                                finished,
                            })
                            .await;
                    }
                    if completed < total_batches {
                        let _ = tx
                            .send(CoreEvent::ModrinthProjectVersionsLoaded {
                                project_id: project_id.clone(),
                                request_id,
                                versions: Vec::new(),
                                append: true,
                                loaded_batches: total_batches,
                                total_batches,
                                finished: true,
                            })
                            .await;
                    }
                });
            }
            CoreCommand::InstallModrinthModVersion {
                version,
                title,
                preferred_mc_version,
                preferred_loader,
                selected_dep_project_ids,
                mods_dir,
                root_zh_name,
                root_custom_filename,
                mcmod_db_for_deps,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let dep_filter =
                        (!selected_dep_project_ids.is_empty()).then_some(&selected_dep_project_ids);
                    match build_http_client() {
                        Ok(client) => match install_mod_version_with_dependencies(
                            &client,
                            &version,
                            preferred_mc_version.as_deref(),
                            preferred_loader,
                            dep_filter,
                            &mods_dir,
                            None,
                            root_zh_name.as_deref(),
                            root_custom_filename.as_deref(),
                            mcmod_db_for_deps.as_deref(),
                        )
                        .await
                        {
                            Ok(files) => {
                                let _ = tx
                                    .send(CoreEvent::ModrinthModInstalled { title, files })
                                    .await;
                            }
                            Err(err) => {
                                let _ = tx
                                    .send(CoreEvent::ModrinthModFailed {
                                        title,
                                        error: err.to_string(),
                                    })
                                    .await;
                            }
                        },
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::ModrinthModFailed {
                                    title,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::DownloadAutoJava {
                major_version,
                mirror,
                runtimes_dir,
            } => {
                let tx = event_tx.clone();
                let ctrl_slot = Arc::clone(&active_java_dl_ctrl);
                tokio::spawn(async move {
                    let guard = ActiveDownloadGuard::acquire(&ctrl_slot);
                    let control = guard.control();
                    let res = match build_http_client() {
                        Ok(client) => {
                            let tx_prog = tx.clone();
                            download_temurin_jre_with_options(
                                &client,
                                major_version,
                                mirror,
                                &runtimes_dir,
                                Some(control),
                                move |stage, percent| {
                                    let _ = tx_prog.try_send(CoreEvent::JavaDownloadProgress {
                                        major: major_version,
                                        stage: stage.to_string(),
                                        percent,
                                    });
                                },
                            )
                            .await
                        }
                        Err(err) => Err(err),
                    };
                    drop(guard);
                    match res {
                        Ok(info) => {
                            let _ = tx.send(CoreEvent::JavaDownloadCompleted(Ok(info))).await;
                        }
                        Err(hatchy_core::CoreError::Cancelled) => {
                            let _ = tx.send(CoreEvent::JavaDownloadCancelled).await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::JavaDownloadCompleted(Err(err.to_string())))
                                .await;
                        }
                    }
                });
            }
            CoreCommand::CancelAutoJavaDownload => {
                if let Ok(guard) = active_java_dl_ctrl.lock()
                    && let Some(ctrl) = guard.as_ref()
                {
                    ctrl.cancel();
                }
            }
            CoreCommand::FetchAdoptiumReleases => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    if let Ok(client) = build_http_client()
                        && let Ok(catalog) = fetch_available_adoptium_releases(&client).await
                    {
                        let _ = tx.send(CoreEvent::AdoptiumReleasesLoaded(catalog)).await;
                    }
                });
            }
            CoreCommand::InstallModrinthMod {
                project_id,
                title,
                mc_version,
                loader,
                include_dependencies,
                mods_dir,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    match build_http_client() {
                        Ok(client) => match install_mod_with_dependencies(
                            &client,
                            &project_id,
                            mc_version.as_deref(),
                            loader,
                            include_dependencies,
                            &mods_dir,
                            None,
                        )
                        .await
                        {
                            Ok(files) => {
                                let _ = tx
                                    .send(CoreEvent::ModrinthModInstalled { title, files })
                                    .await;
                            }
                            Err(err) => {
                                let _ = tx
                                    .send(CoreEvent::ModrinthModFailed {
                                        title,
                                        error: err.to_string(),
                                    })
                                    .await;
                            }
                        },
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::ModrinthModFailed {
                                    title,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::InstallModrinthModpack {
                project_id,
                title,
                game_dir,
                mirror,
                concurrency,
            } => {
                let dl_guard = ActiveDownloadGuard::acquire(&active_download_ctrl);
                let tx = event_tx.clone();
                let policy_slot = shared_policy.clone();
                tokio::spawn(async move {
                    let res = execute_online_mrpack_install(
                        &project_id,
                        &title,
                        &game_dir,
                        mirror,
                        concurrency,
                        dl_guard.control(),
                        tx.clone(),
                    )
                    .await;
                    drop(dl_guard);
                    let _ = tx.send(CoreEvent::DownloadUpdated(None)).await;
                    match res {
                        Ok(inst_name) => {
                            // 钩子 2a：在线整合包导入完成后，仅对整合包未自带文件的空/缺失资源目录自动建立 Junction
                            let ver_dir = game_dir.join("versions").join(&inst_name);
                            maybe_auto_link_version(&policy_slot, &ver_dir);
                            let versions = scan_game_dir_versions(&game_dir);
                            let _ = tx
                                .send(CoreEvent::GameDirScanned {
                                    game_dir: game_dir.clone(),
                                    versions,
                                })
                                .await;
                            let _ = tx
                                .send(CoreEvent::InstallCompleted {
                                    game_dir,
                                    instance_name: inst_name,
                                    downloaded_files: 0,
                                    skipped_files: 0,
                                    restricted_mods: Vec::new(),
                                    warnings: Vec::new(),
                                })
                                .await;
                        }
                        Err(err)
                            if err
                                .downcast_ref::<hatchy_core::CoreError>()
                                .is_some_and(|e| {
                                    matches!(e, hatchy_core::CoreError::Cancelled)
                                }) =>
                        {
                            let versions = scan_game_dir_versions(&game_dir);
                            let _ = tx
                                .send(CoreEvent::GameDirScanned { game_dir, versions })
                                .await;
                            let _ = tx
                                .send(CoreEvent::InstallCancelled {
                                    instance_name: title,
                                })
                                .await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::InstallFailed {
                                    instance_name: title,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::InstallModrinthModpackVersion {
                version,
                title,
                game_dir,
                mirror,
                concurrency,
            } => {
                let dl_guard = ActiveDownloadGuard::acquire(&active_download_ctrl);
                let tx = event_tx.clone();
                let policy_slot = shared_policy.clone();
                tokio::spawn(async move {
                    let res = execute_mrpack_version_install(
                        &version,
                        &title,
                        &game_dir,
                        mirror,
                        concurrency,
                        dl_guard.control(),
                        tx.clone(),
                    )
                    .await;
                    drop(dl_guard);
                    let _ = tx.send(CoreEvent::DownloadUpdated(None)).await;
                    match res {
                        Ok(inst_name) => {
                            // 钩子 2b：指定版本整合包导入完成后，仅对空/缺失资源目录自动建立 Junction
                            let ver_dir = game_dir.join("versions").join(&inst_name);
                            maybe_auto_link_version(&policy_slot, &ver_dir);
                            let versions = scan_game_dir_versions(&game_dir);
                            let _ = tx
                                .send(CoreEvent::GameDirScanned {
                                    game_dir: game_dir.clone(),
                                    versions,
                                })
                                .await;
                            let _ = tx
                                .send(CoreEvent::InstallCompleted {
                                    game_dir,
                                    instance_name: inst_name,
                                    downloaded_files: 0,
                                    skipped_files: 0,
                                    restricted_mods: Vec::new(),
                                    warnings: Vec::new(),
                                })
                                .await;
                        }
                        Err(err)
                            if err
                                .downcast_ref::<hatchy_core::CoreError>()
                                .is_some_and(|e| {
                                    matches!(e, hatchy_core::CoreError::Cancelled)
                                }) =>
                        {
                            let versions = scan_game_dir_versions(&game_dir);
                            let _ = tx
                                .send(CoreEvent::GameDirScanned { game_dir, versions })
                                .await;
                            let _ = tx
                                .send(CoreEvent::InstallCancelled {
                                    instance_name: title,
                                })
                                .await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::InstallFailed {
                                    instance_name: title,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::InspectLocalModMetadata {
                paths,
                icon_cache_dir,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    // 1. 磁盘索引命中首包秒回 + 多线程分批流式推送本地 JAR 元数据与内嵌图标
                    let (batch_tx, mut batch_rx) =
                        mpsc::unbounded_channel::<HashMap<PathBuf, LocalModMetadata>>();
                    let tx_stream = tx.clone();
                    let forwarder = tokio::spawn(async move {
                        while let Some(batch) = batch_rx.recv().await {
                            if !batch.is_empty() {
                                let _ = tx_stream
                                    .send(CoreEvent::LocalModMetadataLoaded { metadata: batch })
                                    .await;
                            }
                        }
                    });

                    let cache_dir_scan = icon_cache_dir.clone();
                    let all_local = tokio::task::spawn_blocking(move || {
                        inspect_local_mod_jars_streaming(&paths, &cache_dir_scan, |batch| {
                            let _ = batch_tx.send(batch);
                        })
                    })
                    .await
                    .unwrap_or_default();
                    let _ = forwarder.await;

                    // 2. 对无内嵌图标且尚未记录远程图标的 Mod，后台静默走 Modrinth + CurseForge 双源反查补齐
                    let missing_icon_paths: Vec<PathBuf> = all_local
                        .iter()
                        .filter(|(_, m)| m.icon_path.is_none() && m.remote_icon_url.is_none())
                        .map(|(p, _)| p.clone())
                        .collect();
                    if missing_icon_paths.is_empty() {
                        return;
                    }

                    let Ok(client) = build_http_client() else {
                        return;
                    };
                    let cf_key = runtime_curseforge_fallback_api_key().unwrap_or_default();
                    let remote_metas =
                        lookup_local_mods_remote_meta_dual(&client, &cf_key, &missing_icon_paths)
                            .await;
                    if remote_metas.is_empty() {
                        return;
                    }

                    let mut enriched = HashMap::new();
                    for (path, remote) in remote_metas {
                        let mut meta = all_local.get(&path).cloned().unwrap_or_default();
                        let mut updated = false;
                        if let Some(url) = remote
                            .icon_url
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            meta.remote_icon_url = Some(url.to_string());
                            updated = true;
                        }
                        if !remote.slug.trim().is_empty() {
                            meta.modrinth_slug = Some(remote.slug.trim().to_string());
                            updated = true;
                        }
                        if meta.display_name.is_none() && !remote.title.trim().is_empty() {
                            meta.display_name = Some(remote.title.trim().to_string());
                            updated = true;
                        }
                        if updated {
                            enriched.insert(path, meta);
                        }
                    }

                    if !enriched.is_empty() {
                        let _ = tx
                            .send(CoreEvent::LocalModMetadataLoaded {
                                metadata: enriched.clone(),
                            })
                            .await;
                        // 将远程反查结果写回持久化磁盘索引，下次打开零网络开销直接复用
                        let cache_dir_persist = icon_cache_dir.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            merge_mod_meta_disk_cache(&cache_dir_persist, &enriched);
                        })
                        .await;
                    }
                });
            }
            CoreCommand::CheckLocalModUpdates {
                request_id,
                version_dir,
                mods,
                mc_version,
                loader_kind,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let cf_key = runtime_curseforge_fallback_api_key().unwrap_or_default();
                    let client = match build_http_client() {
                        Ok(c) => c,
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::LocalModUpdatesFinished {
                                    request_id,
                                    version_dir,
                                    error: Some(err.to_string()),
                                })
                                .await;
                            return;
                        }
                    };

                    let (stream_tx, mut stream_rx) =
                        mpsc::unbounded_channel::<ModUpdateStreamEvent>();
                    let tx_forward = tx.clone();
                    let dir_forward = version_dir.clone();
                    let forwarder = tokio::spawn(async move {
                        while let Some(ev) = stream_rx.recv().await {
                            let _ = tx_forward
                                .send(CoreEvent::LocalModUpdatesBatch {
                                    request_id,
                                    version_dir: dir_forward.clone(),
                                    updates: ev.updates,
                                    checked_done: ev.checked_done,
                                    total: ev.total,
                                })
                                .await;
                        }
                    });

                    let res = check_local_mods_updates_dual_streaming(
                        &client,
                        &cf_key,
                        &mods,
                        &mc_version,
                        loader_kind,
                        stream_tx,
                    )
                    .await;
                    let _ = forwarder.await;

                    let _ = tx
                        .send(CoreEvent::LocalModUpdatesFinished {
                            request_id,
                            version_dir,
                            error: res.err().map(|e| e.to_string()),
                        })
                        .await;
                });
            }
            CoreCommand::UpdateLocalMods {
                game_dir,
                version_dir,
                items,
                rename_with_zh,
                mcmod_db,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let client = match build_http_client() {
                        Ok(c) => c,
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::LocalModsUpdated {
                                    game_dir,
                                    version_dir,
                                    updated_count: 0,
                                    failed: vec![err.to_string()],
                                })
                                .await;
                            return;
                        }
                    };
                    // 若开启中文译名前缀，先批量获取待更新 Modrinth 项目的 slug/title 查表匹配中文译名
                    let project_meta = if rename_with_zh && mcmod_db.is_some() {
                        let pids: Vec<String> = items
                            .iter()
                            .filter_map(|(_, target)| match target {
                                ModUpdateTarget::Modrinth(ver) => Some(ver.project_id.clone()),
                                ModUpdateTarget::CurseForge { .. } => None,
                            })
                            .collect::<std::collections::HashSet<_>>()
                            .into_iter()
                            .collect();
                        if pids.is_empty() {
                            HashMap::new()
                        } else {
                            fetch_project_slug_title_map(&client, &pids).await
                        }
                    } else {
                        HashMap::new()
                    };

                    let mut updated_count = 0usize;
                    let mut failed = Vec::new();
                    for (old_path, target) in items {
                        let zh_name = if rename_with_zh {
                            mcmod_db.as_deref().and_then(|db| match &target {
                                ModUpdateTarget::Modrinth(ver) => {
                                    let (slug, title) = project_meta.get(&ver.project_id)?;
                                    db.lookup_modrinth_mod(slug, title)
                                        .and_then(|e| e.localized_zh_name())
                                }
                                ModUpdateTarget::CurseForge {
                                    mod_slug, mod_name, ..
                                } => db
                                    .lookup_curseforge_mod(mod_slug, mod_name)
                                    .and_then(|e| e.localized_zh_name()),
                            })
                        } else {
                            None
                        };
                        match apply_local_mod_update_target(
                            &client,
                            &old_path,
                            &target,
                            zh_name,
                            rename_with_zh,
                        )
                        .await
                        {
                            Ok(_) => updated_count += 1,
                            Err(err) => {
                                let name = old_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("mod");
                                failed.push(format!("{name}: {err}"));
                            }
                        }
                    }
                    let versions = scan_game_dir_versions(&game_dir);
                    let _ = tx
                        .send(CoreEvent::GameDirScanned {
                            game_dir: game_dir.clone(),
                            versions,
                        })
                        .await;
                    let _ = tx
                        .send(CoreEvent::LocalModsUpdated {
                            game_dir,
                            version_dir,
                            updated_count,
                            failed,
                        })
                        .await;
                });
            }
            CoreCommand::InspectLocalModpack { pack_path } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let path_for_parse = pack_path.clone();
                    let result =
                        tokio::task::spawn_blocking(move || inspect_modpack(&path_for_parse))
                            .await
                            .map_err(|e| format!("解析整合包后台任务异常：{e}"))
                            .and_then(|res| res.map_err(|e| e.to_string()));
                    let _ = tx
                        .send(CoreEvent::LocalModpackInspected { pack_path, result })
                        .await;
                });
            }
            CoreCommand::ImportLocalModpack {
                pack_path,
                game_dir,
                custom_instance_name,
                mc_version_override,
                loader_kind_override,
                loader_version_override,
                mirror,
                concurrency,
            } => {
                let dl_guard = ActiveDownloadGuard::acquire(&active_download_ctrl);
                let tx = event_tx.clone();
                let policy_slot = shared_policy.clone();
                tokio::spawn(async move {
                    let display_name = if custom_instance_name.trim().is_empty() {
                        pack_path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("整合包")
                            .to_string()
                    } else {
                        custom_instance_name.trim().to_string()
                    };

                    let client = match build_http_client() {
                        Ok(c) => c,
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::InstallFailed {
                                    instance_name: display_name,
                                    error: err.to_string(),
                                })
                                .await;
                            return;
                        }
                    };
                    let source = to_mirror_source(mirror);
                    let (dl_tx, dl_rx) = mpsc::unbounded_channel();
                    let (stage_tx, stage_rx) = mpsc::unbounded_channel();
                    let ctrl = dl_guard.control();
                    let bridge = spawn_modpack_progress_bridge(
                        display_name.clone(),
                        dl_rx,
                        stage_rx,
                        ctrl.clone(),
                        tx.clone(),
                    );
                    let options = ModpackImportOptions {
                        custom_instance_name: (!custom_instance_name.trim().is_empty())
                            .then_some(custom_instance_name),
                        mc_version_override,
                        loader_kind_override,
                        loader_version_override,
                        curseforge_api_key: runtime_curseforge_fallback_api_key(),
                        concurrency,
                    };
                    let res = import_modpack(
                        &client,
                        &source,
                        &pack_path,
                        &game_dir,
                        options,
                        Some(ctrl),
                        Some(dl_tx),
                        Some(stage_tx),
                    )
                    .await;
                    let _ = bridge.await;
                    drop(dl_guard);
                    let _ = tx.send(CoreEvent::DownloadUpdated(None)).await;

                    match res {
                        Ok(report) => {
                            // 钩子 2c：本地整合包导入完成后，自动为未自带文件的空/缺失资源目录建立 Junction
                            maybe_auto_link_version(&policy_slot, &report.instance_dir);
                            let versions = scan_game_dir_versions(&game_dir);
                            let _ = tx
                                .send(CoreEvent::GameDirScanned {
                                    game_dir: game_dir.clone(),
                                    versions,
                                })
                                .await;
                            let _ = tx
                                .send(CoreEvent::InstallCompleted {
                                    game_dir,
                                    instance_name: report.instance_name,
                                    downloaded_files: report.downloaded_files,
                                    skipped_files: report.skipped_files,
                                    restricted_mods: report.restricted_mods,
                                    warnings: report.warnings,
                                })
                                .await;
                        }
                        Err(hatchy_core::CoreError::Cancelled) => {
                            let versions = scan_game_dir_versions(&game_dir);
                            let _ = tx
                                .send(CoreEvent::GameDirScanned { game_dir, versions })
                                .await;
                            let _ = tx
                                .send(CoreEvent::InstallCancelled {
                                    instance_name: display_name,
                                })
                                .await;
                        }
                        Err(err) => {
                            let versions = scan_game_dir_versions(&game_dir);
                            let _ = tx
                                .send(CoreEvent::GameDirScanned { game_dir, versions })
                                .await;
                            let _ = tx
                                .send(CoreEvent::InstallFailed {
                                    instance_name: display_name,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::StartMicrosoftLogin { avatars_dir } => {
                let seq = active_ms_login_seq.fetch_add(1, Ordering::SeqCst) + 1;
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                if let Ok(mut guard) = active_ms_login_cancel.lock()
                    && let Some((_, prev_tx)) = guard.replace((seq, cancel_tx))
                {
                    let _ = prev_tx.send(true);
                }

                let tx = event_tx.clone();
                let cancel_slot = Arc::clone(&active_ms_login_cancel);
                let seq_counter = Arc::clone(&active_ms_login_seq);
                tokio::spawn(async move {
                    let res = execute_ms_browser_login(avatars_dir, cancel_rx, tx.clone()).await;

                    if let Ok(mut guard) = cancel_slot.lock()
                        && guard.as_ref().is_some_and(|(cur_seq, _)| *cur_seq == seq)
                    {
                        *guard = None;
                    }

                    if let Err(err) = res {
                        // 若已被用户新发起的一轮登录取代，静默退出避免覆盖新状态
                        if seq_counter.load(Ordering::SeqCst) != seq {
                            return;
                        }
                        if matches!(
                            err.downcast_ref::<hatchy_core::CoreError>(),
                            Some(hatchy_core::CoreError::Cancelled)
                        ) {
                            let _ = tx.send(CoreEvent::MsAuthCancelled).await;
                        } else {
                            warn!(error = %err, "微软浏览器回调登录失败");
                            let _ = tx
                                .send(CoreEvent::MsAuthFailed {
                                    account_uuid: None,
                                    silent: false,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::CancelMicrosoftLogin => {
                if let Ok(mut guard) = active_ms_login_cancel.lock()
                    && let Some((_, cancel_tx)) = guard.take()
                {
                    let _ = cancel_tx.send(true);
                }
            }
            CoreCommand::SilentRefreshMicrosoft {
                account_uuid,
                avatars_dir,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let uuid_for_err = account_uuid.clone();
                    if let Err(err) =
                        execute_ms_silent_refresh(account_uuid, avatars_dir, tx.clone()).await
                    {
                        warn!(uuid = %uuid_for_err, error = %err, "微软令牌自动静默续期失败");
                        let _ = tx
                            .send(CoreEvent::MsAuthFailed {
                                account_uuid: Some(uuid_for_err),
                                silent: true,
                                error: err.to_string(),
                            })
                            .await;
                    }
                });
            }
            CoreCommand::FetchMicrosoftAvatar {
                uuid,
                skin_url,
                avatars_dir,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    match build_http_client() {
                        Ok(client) => {
                            match fetch_player_avatar_png(
                                &client,
                                &uuid,
                                skin_url.as_deref(),
                                &avatars_dir,
                            )
                            .await
                            {
                                Ok(avatar_path) => {
                                    let _ = tx
                                        .send(CoreEvent::MsAvatarUpdated { uuid, avatar_path })
                                        .await;
                                }
                                Err(err) => {
                                    warn!(uuid = %uuid, error = %err, "独立拉取微软正版头像失败");
                                    let _ = tx
                                        .send(CoreEvent::MsAvatarFailed {
                                            uuid,
                                            error: err.to_string(),
                                        })
                                        .await;
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::MsAvatarFailed {
                                    uuid,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::DeleteMicrosoftCredential { account_uuid } => {
                tokio::task::spawn_blocking(move || {
                    let _ = delete_refresh_token(&account_uuid);
                });
            }
            CoreCommand::TestHttpProxy { proxy_url } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = test_http_proxy(proxy_url.as_deref())
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx.send(CoreEvent::ProxyTested(res)).await;
                });
            }
            CoreCommand::AuthenticateYggdrasil {
                server_url,
                username,
                password,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        let client = build_http_client()?;
                        let session =
                            authenticate_yggdrasil(&client, &server_url, &username, &password)
                                .await?;
                        if let Some(prof) = session.selected_profile.clone() {
                            finalize_yggdrasil_profile(session, prof, false, tx.clone()).await?;
                        } else if session.available_profiles.len() == 1 {
                            let prof = session.available_profiles[0].clone();
                            finalize_yggdrasil_profile(session, prof, false, tx.clone()).await?;
                        } else {
                            let _ = tx.send(CoreEvent::YggdrasilChooseProfile(session)).await;
                        }
                        Ok::<_, anyhow::Error>(())
                    }
                    .await;
                    if let Err(err) = res {
                        let _ = tx
                            .send(CoreEvent::YggdrasilAuthFailed {
                                silent: false,
                                error: err.to_string(),
                            })
                            .await;
                    }
                });
            }
            CoreCommand::SelectYggdrasilProfile { session, profile } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    if let Err(err) =
                        finalize_yggdrasil_profile(session, profile, false, tx.clone()).await
                    {
                        let _ = tx
                            .send(CoreEvent::YggdrasilAuthFailed {
                                silent: false,
                                error: err.to_string(),
                            })
                            .await;
                    }
                });
            }
            CoreCommand::SilentRefreshYggdrasil {
                account_id,
                username,
                uuid,
                api_root,
                server_name,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        let id_read = account_id.clone();
                        let saved =
                            tokio::task::spawn_blocking(move || load_yggdrasil_token(&id_read))
                                .await??;
                        let Some(raw) = saved else {
                            anyhow::bail!("系统钥匙串中未找到外置登录令牌，请重新登录");
                        };
                        let secret = StoredYggdrasilSecret::from_json(&raw)?;
                        let client = build_http_client()?;
                        let (new_access, new_client, new_prof) = validate_or_refresh_yggdrasil(
                            &client,
                            &api_root,
                            &secret.access_token,
                            &secret.client_token,
                            None,
                        )
                        .await?;
                        let updated_secret = StoredYggdrasilSecret {
                            access_token: new_access.clone(),
                            client_token: new_client,
                            api_root: api_root.clone(),
                        };
                        let payload = updated_secret.to_json()?;
                        let id_write = account_id.clone();
                        tokio::task::spawn_blocking(move || {
                            save_yggdrasil_token(&id_write, &payload)
                        })
                        .await??;

                        let final_name = new_prof
                            .as_ref()
                            .map(|p| p.name.clone())
                            .unwrap_or(username);
                        let account = Account {
                            username: final_name,
                            uuid,
                            access_token: new_access,
                            account_type: AccountType::AuthlibInjector,
                        };
                        let _ = tx
                            .send(CoreEvent::YggdrasilAuthSucceeded {
                                account,
                                account_id,
                                api_root,
                                server_name,
                                silent: true,
                            })
                            .await;
                        Ok::<_, anyhow::Error>(())
                    }
                    .await;
                    if let Err(err) = res {
                        let _ = tx
                            .send(CoreEvent::YggdrasilAuthFailed {
                                silent: true,
                                error: err.to_string(),
                            })
                            .await;
                    }
                });
            }
            CoreCommand::DeleteYggdrasilCredential { account_id } => {
                tokio::task::spawn_blocking(move || {
                    let _ = delete_yggdrasil_token(&account_id);
                });
            }
            CoreCommand::SearchCurseForge {
                request_id,
                api_key,
                query,
                mc_version,
                loader,
                offset,
                append,
            } => {
                if !append {
                    if let Some(prev) = active_cf_search_task.take() {
                        prev.abort();
                    }
                    active_cf_search_seq.store(request_id, Ordering::SeqCst);
                }
                let tx = event_tx.clone();
                let seq_guard = Arc::clone(&active_cf_search_seq);
                let handle = tokio::spawn(async move {
                    let res = async {
                        let client = build_http_client()?;
                        search_curseforge_mods_page(
                            &client,
                            api_key.as_deref().unwrap_or(""),
                            &query,
                            mc_version.as_deref(),
                            loader,
                            offset,
                            DEFAULT_SEARCH_PAGE_SIZE,
                        )
                        .await
                    }
                    .await;
                    if seq_guard.load(Ordering::SeqCst) != request_id {
                        return;
                    }
                    match res {
                        Ok((hits, total_count)) => {
                            let _ = tx
                                .send(CoreEvent::CurseForgeSearchLoaded {
                                    request_id,
                                    hits,
                                    total_count,
                                    append,
                                })
                                .await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::CurseForgeSearchFailed {
                                    request_id,
                                    error: err.to_string(),
                                    append,
                                })
                                .await;
                        }
                    }
                });
                if !append {
                    active_cf_search_task = Some(handle.abort_handle());
                }
            }
            CoreCommand::CancelCurseForgeFilesFetch => {
                active_cf_detail_req.store(0, Ordering::SeqCst);
            }
            CoreCommand::FetchCurseForgeFiles {
                api_key,
                mod_id,
                request_id,
                preferred_mc_version,
                preferred_loader,
            } => {
                active_cf_detail_req.store(request_id, Ordering::SeqCst);
                let tx = event_tx.clone();
                let req_guard = Arc::clone(&active_cf_detail_req);
                tokio::spawn(async move {
                    let client = match build_http_client() {
                        Ok(c) => c,
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::CurseForgeFilesFailed {
                                    mod_id,
                                    request_id,
                                    error: err.to_string(),
                                    append: false,
                                })
                                .await;
                            return;
                        }
                    };

                    // 1. 若外部预选了 MC 版本或加载器，与全量第 1 页并发竞速：谁先返回先秒开首屏，另一路紧随补齐
                    let has_pref_filter = preferred_mc_version.is_some()
                        || preferred_loader.is_some_and(|l| l != LoaderKind::Vanilla);
                    let mut first_sent = false;
                    let mut total_count = 0usize;
                    let mut first_all_empty = false;

                    if has_pref_filter {
                        let mut head_set = tokio::task::JoinSet::new();
                        {
                            let client = client.clone();
                            let api_key = api_key.clone();
                            let pref_mc = preferred_mc_version.clone();
                            head_set.spawn(async move {
                                let res = list_curseforge_mod_files_page(
                                    &client,
                                    &api_key,
                                    mod_id,
                                    pref_mc.as_deref(),
                                    preferred_loader,
                                    0,
                                    50,
                                )
                                .await;
                                (true, res)
                            });
                        }
                        {
                            let client = client.clone();
                            let api_key = api_key.clone();
                            head_set.spawn(async move {
                                let res = list_curseforge_mod_files_page(
                                    &client, &api_key, mod_id, None, None, 0, 50,
                                )
                                .await;
                                (false, res)
                            });
                        }

                        let mut last_err: Option<String> = None;
                        while let Some(joined) = head_set.join_next().await {
                            if req_guard.load(Ordering::SeqCst) != request_id {
                                head_set.abort_all();
                                return;
                            }
                            if let Ok((is_pref, res)) = joined {
                                match res {
                                    Ok((files, count)) => {
                                        if !is_pref {
                                            total_count = count;
                                            first_all_empty = files.is_empty();
                                        } else if total_count == 0 {
                                            total_count = count;
                                        }
                                        let is_append = first_sent;
                                        first_sent = true;
                                        let _ = tx
                                            .send(CoreEvent::CurseForgeFilesLoaded {
                                                mod_id,
                                                request_id,
                                                files,
                                                total_count,
                                                append: is_append,
                                                finished: false,
                                            })
                                            .await;
                                    }
                                    Err(err) => {
                                        last_err = Some(err.to_string());
                                    }
                                }
                            }
                        }

                        if !first_sent {
                            let _ = tx
                                .send(CoreEvent::CurseForgeFilesFailed {
                                    mod_id,
                                    request_id,
                                    error: last_err
                                        .unwrap_or_else(|| "拉取文件列表失败".to_string()),
                                    append: false,
                                })
                                .await;
                            return;
                        }
                    } else {
                        match list_curseforge_mod_files_page(
                            &client, &api_key, mod_id, None, None, 0, 50,
                        )
                        .await
                        {
                            Ok((files, count)) => {
                                if req_guard.load(Ordering::SeqCst) != request_id {
                                    return;
                                }
                                total_count = count;
                                first_all_empty = files.is_empty();
                                let has_more = total_count > 50 && !first_all_empty;
                                let _ = tx
                                    .send(CoreEvent::CurseForgeFilesLoaded {
                                        mod_id,
                                        request_id,
                                        files,
                                        total_count,
                                        append: false,
                                        finished: !has_more,
                                    })
                                    .await;
                                if !has_more {
                                    return;
                                }
                            }
                            Err(err) => {
                                let _ = tx
                                    .send(CoreEvent::CurseForgeFilesFailed {
                                        mod_id,
                                        request_id,
                                        error: err.to_string(),
                                        append: false,
                                    })
                                    .await;
                                return;
                            }
                        }
                    }

                    let remaining_offsets: Vec<usize> = if total_count > 50 && !first_all_empty {
                        (50..total_count.min(10_000)).step_by(50).collect()
                    } else {
                        Vec::new()
                    };
                    if remaining_offsets.is_empty() {
                        let _ = tx
                            .send(CoreEvent::CurseForgeFilesLoaded {
                                mod_id,
                                request_id,
                                files: Vec::new(),
                                total_count,
                                append: true,
                                finished: true,
                            })
                            .await;
                        return;
                    }

                    // 2. 4 并发逐页拉取，按页码顺序缓冲依次推送 UI，最大程度减少旧页抢先到达造成的前排插队
                    let sem = Arc::new(tokio::sync::Semaphore::new(4));
                    let total_pages = remaining_offsets.len();
                    let mut set = tokio::task::JoinSet::new();
                    for (page_idx, offset) in remaining_offsets.into_iter().enumerate() {
                        let client = client.clone();
                        let api_key = api_key.clone();
                        let sem = Arc::clone(&sem);
                        let guard = Arc::clone(&req_guard);
                        set.spawn(async move {
                            let Ok(_permit) = sem.acquire_owned().await else {
                                return (page_idx, Vec::new());
                            };
                            if guard.load(Ordering::SeqCst) != request_id {
                                return (page_idx, Vec::new());
                            }
                            let files = match list_curseforge_mod_files_page(
                                &client, &api_key, mod_id, None, None, offset, 50,
                            )
                            .await
                            {
                                Ok((files, _)) => files,
                                Err(_) => {
                                    tokio::time::sleep(Duration::from_millis(650)).await;
                                    if guard.load(Ordering::SeqCst) != request_id {
                                        return (page_idx, Vec::new());
                                    }
                                    list_curseforge_mod_files_page(
                                        &client, &api_key, mod_id, None, None, offset, 50,
                                    )
                                    .await
                                    .map(|(files, _)| files)
                                    .unwrap_or_default()
                                }
                            };
                            (page_idx, files)
                        });
                    }

                    let mut done_pages = 0usize;
                    let mut next_emit_idx = 0usize;
                    let mut pending_pages: std::collections::BTreeMap<usize, Vec<CurseForgeFile>> =
                        std::collections::BTreeMap::new();
                    while let Some(joined) = set.join_next().await {
                        if req_guard.load(Ordering::SeqCst) != request_id {
                            set.abort_all();
                            return;
                        }
                        if let Ok((page_idx, page_files)) = joined {
                            pending_pages.insert(page_idx, page_files);
                        }
                        while let Some(page_files) = pending_pages.remove(&next_emit_idx) {
                            next_emit_idx += 1;
                            done_pages += 1;
                            let finished = done_pages >= total_pages;
                            let _ = tx
                                .send(CoreEvent::CurseForgeFilesLoaded {
                                    mod_id,
                                    request_id,
                                    files: page_files,
                                    total_count,
                                    append: true,
                                    finished,
                                })
                                .await;
                        }
                    }
                    while let Some((_, page_files)) = pending_pages.pop_first() {
                        done_pages += 1;
                        let finished = pending_pages.is_empty();
                        let _ = tx
                            .send(CoreEvent::CurseForgeFilesLoaded {
                                mod_id,
                                request_id,
                                files: page_files,
                                total_count,
                                append: true,
                                finished,
                            })
                            .await;
                    }
                    if done_pages < total_pages {
                        let _ = tx
                            .send(CoreEvent::CurseForgeFilesLoaded {
                                mod_id,
                                request_id,
                                files: Vec::new(),
                                total_count,
                                append: true,
                                finished: true,
                            })
                            .await;
                    }
                });
            }
            CoreCommand::FetchRemoteIcons { urls, cache_dir } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let Ok(client) = build_http_client() else {
                        return;
                    };
                    let sem = Arc::new(tokio::sync::Semaphore::new(8));
                    let mut set = tokio::task::JoinSet::new();
                    for url in urls {
                        let client = client.clone();
                        let cache_dir = cache_dir.clone();
                        let tx = tx.clone();
                        let sem = Arc::clone(&sem);
                        set.spawn(async move {
                            let Ok(_permit) = sem.acquire_owned().await else {
                                return;
                            };
                            if let Ok(path) =
                                fetch_cached_remote_icon(&client, &url, &cache_dir).await
                            {
                                let _ = tx.send(CoreEvent::RemoteIconCached { url, path }).await;
                            }
                        });
                    }
                    while set.join_next().await.is_some() {}
                });
            }
            CoreCommand::DownloadCurseForgeFile {
                api_key,
                file,
                title,
                preferred_mc_version,
                preferred_loader,
                selected_dep_mod_ids,
                dest_dir,
                zh_name,
                custom_filename,
                mcmod_db_for_deps,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        let client = build_http_client()?;
                        download_curseforge_file_with_dependencies(
                            &client,
                            &api_key,
                            &file,
                            preferred_mc_version.as_deref(),
                            preferred_loader,
                            &selected_dep_mod_ids,
                            &dest_dir,
                            zh_name.as_deref(),
                            custom_filename.as_deref(),
                            mcmod_db_for_deps.as_deref(),
                        )
                        .await
                    }
                    .await;
                    match res {
                        Ok(files) => {
                            let _ = tx
                                .send(CoreEvent::ModrinthModInstalled { title, files })
                                .await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(CoreEvent::ModrinthModFailed {
                                    title,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::FetchModDependenciesMeta {
                source,
                request_id,
                api_key,
                dep_ids,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let items = match build_http_client() {
                        Ok(client) => match source {
                            ModDownloadSource::Modrinth => {
                                fetch_project_meta_map(&client, &dep_ids)
                                    .await
                                    .into_values()
                                    .map(|m| DetailDependencyMeta {
                                        id: m.id,
                                        slug: m.slug,
                                        name: m.title,
                                        icon_url: m.icon_url,
                                    })
                                    .collect()
                            }
                            ModDownloadSource::CurseForge => {
                                let key = api_key.as_deref().unwrap_or("");
                                let ids: Vec<u64> = dep_ids
                                    .iter()
                                    .filter_map(|s| s.parse::<u64>().ok())
                                    .collect();
                                fetch_curseforge_mods_by_ids(&client, key, &ids)
                                    .await
                                    .into_values()
                                    .map(|m| DetailDependencyMeta {
                                        id: m.id.to_string(),
                                        slug: m.slug,
                                        name: m.name,
                                        icon_url: m.icon_url,
                                    })
                                    .collect()
                            }
                        },
                        Err(_) => Vec::new(),
                    };
                    let _ = tx
                        .send(CoreEvent::ModDependenciesMetaLoaded {
                            source,
                            request_id,
                            items,
                        })
                        .await;
                });
            }
            CoreCommand::SyncMcmodDatabase {
                cache_dir,
                force_refresh,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    // 1. 若本地已有缓存，先秒级加载内存索引让 UI 立即生效
                    let cache_for_read = cache_dir.clone();
                    let cached = tokio::task::spawn_blocking(move || {
                        let db = load_cached_mcmod_database(&cache_for_read);
                        let stale = is_mcmod_cache_stale(&cache_for_read, MCMOD_CACHE_MAX_AGE_SECS);
                        (db, stale)
                    })
                    .await
                    .unwrap_or((None, true));

                    let (cached_db, is_stale) = cached;
                    if let Some(db) = cached_db {
                        let _ = tx
                            .send(CoreEvent::McmodDatabaseLoaded {
                                db: Arc::new(db),
                                from_network: false,
                                manual: false,
                            })
                            .await;
                    }

                    // 2. 缓存缺失、过期或用户手动刷新时，从多镜像源后台更新
                    if force_refresh || is_stale {
                        let res = async {
                            let client = build_http_client()?;
                            refresh_mcmod_database(&client, &cache_dir).await
                        }
                        .await;
                        match res {
                            Ok(db) => {
                                let _ = tx
                                    .send(CoreEvent::McmodDatabaseLoaded {
                                        db: Arc::new(db),
                                        from_network: true,
                                        manual: force_refresh,
                                    })
                                    .await;
                            }
                            Err(err) => {
                                warn!(error = %err, "同步 MC 百科开源映射词库失败");
                                let _ = tx
                                    .send(CoreEvent::McmodDatabaseFailed {
                                        error: err.to_string(),
                                        manual: force_refresh,
                                    })
                                    .await;
                            }
                        }
                    }
                });
            }
            CoreCommand::SyncServerPropertiesSchema { schemas_dir } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    // 1. 立即加载本地有效 Schema（内嵌基准 + 本地缓存 + 用户覆盖），零阻塞秒生效
                    let local_dir = schemas_dir.clone();
                    if let Ok(local_catalog) = tokio::task::spawn_blocking(move || {
                        hatchy_core::server::properties::load_effective_catalog(&local_dir)
                    })
                    .await
                    {
                        let _ = tx
                            .send(CoreEvent::ServerPropertiesSchemaLoaded {
                                catalog: Arc::new(local_catalog),
                                from_network: false,
                            })
                            .await;
                    }

                    // 2. 启动时静默检查远端 .meta.json 版本清单：有更新才下载并原子落盘，无更新沿用当前本地配置
                    match hatchy_core::server::properties::check_and_update_remote_schema(
                        &schemas_dir,
                    )
                    .await
                    {
                        Ok(hatchy_core::server::properties::SchemaUpdateCheckOutcome::Updated(
                            remote_catalog,
                        )) => {
                            let _ = tx
                                .send(CoreEvent::ServerPropertiesSchemaLoaded {
                                    catalog: Arc::new(remote_catalog),
                                    from_network: true,
                                })
                                .await;
                        }
                        Ok(hatchy_core::server::properties::SchemaUpdateCheckOutcome::UpToDate) => {
                        }
                        Err(err) => {
                            warn!(
                                error = %err,
                                "启动检查远程 server.properties Schema 版本失败，继续沿用本地/内嵌版本"
                            );
                        }
                    }
                });
            }
            CoreCommand::UpdateSharedResourcePolicy {
                enabled,
                shared_dirs,
            } => {
                if let Ok(mut guard) = shared_policy.write() {
                    guard.enabled = enabled;
                    guard.dirs = shared_dirs;
                }
            }
            CoreCommand::LaunchGame {
                mc_dir,
                game_dir,
                version_name,
                account,
                authlib_server_url,
                authlib_cache_dir,
                java_path,
                memory_mb,
                mirror,
                concurrency,
            } => {
                let tx = event_tx.clone();
                let game_slot = active_game.clone();
                let policy_slot = shared_policy.clone();
                tokio::spawn(async move {
                    // 钩子 3：游戏启动前兜底自动建立 Junction（兼容外部启动器安装的新版本，尊重单版本解链排除标记）
                    maybe_auto_link_version(&policy_slot, &game_dir);
                    if let Err(err) = execute_launch_flow(
                        mc_dir,
                        game_dir,
                        version_name,
                        account,
                        authlib_server_url,
                        authlib_cache_dir,
                        java_path,
                        memory_mb,
                        mirror,
                        concurrency,
                        tx.clone(),
                        game_slot,
                    )
                    .await
                    {
                        error!(error = %err, "游戏启动失败");
                        let _ = tx.send(CoreEvent::DownloadUpdated(None)).await;
                        let _ = tx.send(CoreEvent::LaunchFailed(err.to_string())).await;
                    }
                });
            }
            CoreCommand::StopGame => {
                if let Ok(guard) = active_game.lock()
                    && let Some(handle) = guard.as_ref()
                {
                    handle.stop();
                }
            }
            CoreCommand::ForceStopGame => {
                if let Ok(guard) = active_game.lock()
                    && let Some(handle) = guard.as_ref()
                {
                    handle.force_kill();
                }
            }
            CoreCommand::FetchWardrobeProfile {
                request_id,
                uuid,
                access_token,
                prefetched_profile,
                avatars_dir,
                cache_dir,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        let client = build_http_client()?;
                        let profile = match prefetched_profile {
                            Some(cached) => cached,
                            None => fetch_minecraft_profile(&client, &access_token).await?,
                        };
                        let primary =
                            load_wardrobe_primary_textures(&client, &profile, &cache_dir, None)
                                .await;
                        anyhow::Ok((client, profile, primary))
                    }
                    .await;
                    match res {
                        Ok((client, profile, primary)) => {
                            if let Some(ref skin_bytes) = primary.skin_png_bytes {
                                let uuid_av = uuid.clone();
                                let bytes_av = skin_bytes.clone();
                                let tx_av = tx.clone();
                                tokio::spawn(async move {
                                    if let Ok(avatar_path) = save_avatar_from_skin_bytes(
                                        &uuid_av,
                                        &bytes_av,
                                        &avatars_dir,
                                    )
                                    .await
                                    {
                                        let _ = tx_av
                                            .send(CoreEvent::MsAvatarUpdated {
                                                uuid: uuid_av,
                                                avatar_path,
                                            })
                                            .await;
                                    }
                                });
                            }
                            let pending_capes = primary.pending_capes;
                            let _ = tx
                                .send(CoreEvent::WardrobeProfileLoaded {
                                    request_id,
                                    uuid: uuid.clone(),
                                    profile,
                                    skin_texture: primary.skin_texture,
                                    skin_png_bytes: primary.skin_png_bytes,
                                    cape_texture: primary.cape_texture,
                                    cape_previews: primary.cape_previews,
                                    notice: None,
                                    texture_warning: primary.texture_warning,
                                })
                                .await;

                            // 阶段二：后台并发补全其余未命中本地缓存的披风预览卡片
                            if !pending_capes.is_empty() {
                                let (more_previews, failed_count) = load_remaining_cape_previews(
                                    &client,
                                    pending_capes,
                                    &cache_dir,
                                )
                                .await;
                                if !more_previews.is_empty() || failed_count > 0 {
                                    let _ = tx
                                        .send(CoreEvent::WardrobeCapePreviewsUpdated {
                                            request_id,
                                            uuid,
                                            cape_previews: more_previews,
                                            failed_count,
                                        })
                                        .await;
                                }
                            }
                        }
                        Err(err) => {
                            let err_str = err.to_string();
                            let is_unauthorized = is_http_unauthorized_error(&err_str);
                            warn!(
                                uuid = %uuid,
                                request_id,
                                is_unauthorized,
                                error = %err_str,
                                "拉取正版皮肤与披风档案失败"
                            );
                            let _ = tx
                                .send(CoreEvent::WardrobeActionFailed {
                                    request_id,
                                    uuid,
                                    error: err_str,
                                    is_unauthorized,
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::UploadMinecraftSkin {
                request_id,
                uuid,
                access_token,
                variant,
                png_bytes,
                filename,
                avatars_dir,
                cache_dir,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        let client = build_http_client()?;
                        let profile = upload_minecraft_skin(
                            &client,
                            &access_token,
                            &variant,
                            &png_bytes,
                            &filename,
                        )
                        .await?;
                        // 直接将刚上传的皮肤字节写入 URL 对应缓存，避免紧接着再次联网下载
                        if let Some(active_skin) = profile.active_skin() {
                            let skin_path = skin_cache_path(&cache_dir, &active_skin.url);
                            let _ = write_file_atomic(&skin_path, &png_bytes).await;
                        }
                        let primary = load_wardrobe_primary_textures(
                            &client,
                            &profile,
                            &cache_dir,
                            Some(png_bytes.clone()),
                        )
                        .await;

                        // 上传皮肤成功后直接基于当前皮肤 PNG 在本地重绘单/双层头像（零多余网络请求）
                        if let Some(ref skin_bytes) = primary.skin_png_bytes {
                            let uuid_av = uuid.clone();
                            let bytes_av = skin_bytes.clone();
                            let tx_av = tx.clone();
                            tokio::spawn(async move {
                                if let Ok(avatar_path) =
                                    save_avatar_from_skin_bytes(&uuid_av, &bytes_av, &avatars_dir)
                                        .await
                                {
                                    let _ = tx_av
                                        .send(CoreEvent::MsAvatarUpdated {
                                            uuid: uuid_av,
                                            avatar_path,
                                        })
                                        .await;
                                }
                            });
                        }
                        anyhow::Ok((client, profile, primary))
                    }
                    .await;
                    match res {
                        Ok((client, profile, primary)) => {
                            let pending_capes = primary.pending_capes;
                            let _ = tx
                                .send(CoreEvent::WardrobeProfileLoaded {
                                    request_id,
                                    uuid: uuid.clone(),
                                    profile,
                                    skin_texture: primary.skin_texture,
                                    skin_png_bytes: primary.skin_png_bytes,
                                    cape_texture: primary.cape_texture,
                                    cape_previews: primary.cape_previews,
                                    notice: Some("皮肤与手臂模型已同步至 Mojang 云端".to_string()),
                                    texture_warning: primary.texture_warning,
                                })
                                .await;

                            if !pending_capes.is_empty() {
                                let (more_previews, failed_count) = load_remaining_cape_previews(
                                    &client,
                                    pending_capes,
                                    &cache_dir,
                                )
                                .await;
                                if !more_previews.is_empty() || failed_count > 0 {
                                    let _ = tx
                                        .send(CoreEvent::WardrobeCapePreviewsUpdated {
                                            request_id,
                                            uuid,
                                            cape_previews: more_previews,
                                            failed_count,
                                        })
                                        .await;
                                }
                            }
                        }
                        Err(err) => {
                            let err_str = err.to_string();
                            let is_unauthorized = is_http_unauthorized_error(&err_str);
                            warn!(
                                uuid = %uuid,
                                request_id,
                                is_unauthorized,
                                error = %err_str,
                                "同步正版皮肤失败"
                            );
                            let _ = tx
                                .send(CoreEvent::WardrobeActionFailed {
                                    request_id,
                                    uuid,
                                    error: err_str,
                                    is_unauthorized,
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::SetMinecraftCape {
                request_id,
                uuid,
                access_token,
                cape_id,
                cache_dir,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        let client = build_http_client()?;
                        let (profile, msg) = match &cape_id {
                            Some(cid) => {
                                let p =
                                    set_active_minecraft_cape(&client, &access_token, cid).await?;
                                let alias = p
                                    .active_cape()
                                    .map(|c| c.alias.clone())
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "选定披风".to_string());
                                (p, format!("已佩戴披风「{alias}」"))
                            }
                            None => {
                                let p = hide_active_minecraft_cape(&client, &access_token).await?;
                                (p, "已隐藏当前披风".to_string())
                            }
                        };
                        let primary =
                            load_wardrobe_primary_textures(&client, &profile, &cache_dir, None)
                                .await;
                        anyhow::Ok((client, profile, primary, msg))
                    }
                    .await;
                    match res {
                        Ok((client, profile, primary, msg)) => {
                            let pending_capes = primary.pending_capes;
                            let _ = tx
                                .send(CoreEvent::WardrobeProfileLoaded {
                                    request_id,
                                    uuid: uuid.clone(),
                                    profile,
                                    skin_texture: primary.skin_texture,
                                    skin_png_bytes: primary.skin_png_bytes,
                                    cape_texture: primary.cape_texture,
                                    cape_previews: primary.cape_previews,
                                    notice: Some(msg),
                                    texture_warning: primary.texture_warning,
                                })
                                .await;

                            if !pending_capes.is_empty() {
                                let (more_previews, failed_count) = load_remaining_cape_previews(
                                    &client,
                                    pending_capes,
                                    &cache_dir,
                                )
                                .await;
                                if !more_previews.is_empty() || failed_count > 0 {
                                    let _ = tx
                                        .send(CoreEvent::WardrobeCapePreviewsUpdated {
                                            request_id,
                                            uuid,
                                            cape_previews: more_previews,
                                            failed_count,
                                        })
                                        .await;
                                }
                            }
                        }
                        Err(err) => {
                            let err_str = err.to_string();
                            let is_unauthorized = is_http_unauthorized_error(&err_str);
                            warn!(
                                uuid = %uuid,
                                request_id,
                                is_unauthorized,
                                error = %err_str,
                                "切换正版披风失败"
                            );
                            let _ = tx
                                .send(CoreEvent::WardrobeActionFailed {
                                    request_id,
                                    uuid,
                                    error: err_str,
                                    is_unauthorized,
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::CheckAppUpdate {
                manual,
                current_version,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        let client = build_http_client()?;
                        check_for_update(&client, &current_version, DEFAULT_UPDATE_MANIFEST_URLS)
                            .await
                    }
                    .await;

                    match res {
                        Ok(update) => {
                            info!(
                                manual,
                                found_version = update.as_ref().map(|u| u.version.as_str()),
                                "启动器更新检查完成"
                            );
                            let _ = tx
                                .send(CoreEvent::AppUpdateChecked { manual, update })
                                .await;
                        }
                        Err(err) => {
                            warn!(manual, error = %err, "启动器更新检查失败");
                            let _ = tx
                                .send(CoreEvent::AppUpdateCheckFailed {
                                    manual,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::DownloadAppUpdate {
                update,
                updates_dir,
            } => {
                let tx = event_tx.clone();
                let cancel_slot = Arc::clone(&active_update_cancel);
                let cancel_flag = Arc::new(AtomicBool::new(false));
                if let Ok(mut guard) = cancel_slot.lock()
                    && let Some(prev) = guard.replace(Arc::clone(&cancel_flag))
                {
                    prev.store(true, Ordering::Relaxed);
                }
                tokio::spawn(async move {
                    let version_for_cb = update.version.clone();
                    let tx_progress = tx.clone();
                    let res = async {
                        let client = build_http_client()?;
                        download_and_stage_update(
                            &client,
                            &update,
                            &updates_dir,
                            &cancel_flag,
                            move |progress| {
                                let _ =
                                    tx_progress.try_send(CoreEvent::AppUpdateDownloadProgress {
                                        version: version_for_cb.clone(),
                                        progress,
                                    });
                            },
                        )
                        .await
                    }
                    .await;

                    if let Ok(mut guard) = cancel_slot.lock()
                        && guard
                            .as_ref()
                            .is_some_and(|cur| Arc::ptr_eq(cur, &cancel_flag))
                    {
                        *guard = None;
                    }

                    match res {
                        Ok(staged) => {
                            info!(
                                version = %staged.version,
                                stage_dir = %staged.stage_dir.display(),
                                "启动器更新包下载校验并解压就绪"
                            );
                            let _ = tx
                                .send(CoreEvent::AppUpdateReady {
                                    update,
                                    stage_dir: staged.stage_dir,
                                    stage_exe: staged.stage_exe,
                                })
                                .await;
                        }
                        Err(hatchy_core::CoreError::Cancelled) => {
                            info!(version = %update.version, "用户取消了启动器更新下载");
                            let _ = tx
                                .send(CoreEvent::AppUpdateDownloadCancelled { update })
                                .await;
                        }
                        Err(err) => {
                            warn!(version = %update.version, error = %err, "启动器更新包下载或校验失败");
                            let _ = tx
                                .send(CoreEvent::AppUpdateDownloadFailed {
                                    update,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            CoreCommand::CancelAppUpdate => {
                if let Ok(mut guard) = active_update_cancel.lock()
                    && let Some(flag) = guard.take()
                {
                    flag.store(true, Ordering::Relaxed);
                    info!("已收到取消启动器更新下载请求");
                }
            }
            CoreCommand::StartLanDiscovery => {
                let already_running = active_lan_stop.lock().map(|g| g.is_some()).unwrap_or(false);
                if !already_running {
                    match spawn_lan_discovery_listener() {
                        Ok((stop_tx, mut worlds_rx)) => {
                            if let Ok(mut g) = active_lan_stop.lock() {
                                *g = Some(stop_tx);
                            }
                            let tx = event_tx.clone();
                            tokio::spawn(async move {
                                while let Some(worlds) = worlds_rx.recv().await {
                                    if tx.send(CoreEvent::LanWorldsUpdated(worlds)).await.is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            warn!("启动本地局域网 UDP 4445 监听失败: {e}");
                        }
                    }
                }
            }
            CoreCommand::StopLanDiscovery => {
                if let Ok(mut g) = active_lan_stop.lock()
                    && let Some(stop_tx) = g.take()
                {
                    let _ = stop_tx.send(true);
                }
            }
            CoreCommand::HostMultiplayerRoom { params } => {
                let tx = event_tx.clone();
                let session_slot = Arc::clone(&active_mp_session);
                let poll_slot = Arc::clone(&active_mp_poll_stop);
                tokio::spawn(async move {
                    if let Some(prev) = session_slot.lock().await.take() {
                        prev.shutdown().await;
                    }
                    if let Ok(mut pg) = poll_slot.lock()
                        && let Some(st) = pg.take()
                    {
                        let _ = st.send(true);
                    }
                    match ActiveMultiplayerSession::start_host(params).await {
                        Ok(session) => {
                            let summary = session.summary.clone();
                            *session_slot.lock().await = Some(session);
                            let _ = tx.send(CoreEvent::MultiplayerConnected(summary)).await;
                            spawn_mp_health_poller(session_slot, poll_slot, tx);
                        }
                        Err(e) => {
                            let _ = tx.send(CoreEvent::MultiplayerFailed(e.to_string())).await;
                        }
                    }
                });
            }
            CoreCommand::JoinMultiplayerRoom { params } => {
                let tx = event_tx.clone();
                let session_slot = Arc::clone(&active_mp_session);
                let poll_slot = Arc::clone(&active_mp_poll_stop);
                tokio::spawn(async move {
                    if let Some(prev) = session_slot.lock().await.take() {
                        prev.shutdown().await;
                    }
                    if let Ok(mut pg) = poll_slot.lock()
                        && let Some(st) = pg.take()
                    {
                        let _ = st.send(true);
                    }
                    match ActiveMultiplayerSession::start_guest(params).await {
                        Ok(session) => {
                            let summary = session.summary.clone();
                            *session_slot.lock().await = Some(session);
                            let _ = tx.send(CoreEvent::MultiplayerConnected(summary)).await;
                            spawn_mp_health_poller(session_slot, poll_slot, tx);
                        }
                        Err(e) => {
                            let _ = tx.send(CoreEvent::MultiplayerFailed(e.to_string())).await;
                        }
                    }
                });
            }
            CoreCommand::LeaveMultiplayerRoom => {
                let tx = event_tx.clone();
                let session_slot = Arc::clone(&active_mp_session);
                let poll_slot = Arc::clone(&active_mp_poll_stop);
                tokio::spawn(async move {
                    if let Ok(mut pg) = poll_slot.lock()
                        && let Some(st) = pg.take()
                    {
                        let _ = st.send(true);
                    }
                    if let Some(session) = session_slot.lock().await.take() {
                        session.shutdown().await;
                    }
                    let _ = tx
                        .send(CoreEvent::MultiplayerDisconnected { reason: None })
                        .await;
                });
            }
            CoreCommand::KickMultiplayerPeer { guest_ip } => {
                let tx = event_tx.clone();
                let session_slot = Arc::clone(&active_mp_session);
                tokio::spawn(async move {
                    let metrics = {
                        let guard = session_slot.lock().await;
                        if let Some(session) = guard.as_ref() {
                            session.kick_peer(guest_ip);
                            session.host_metrics()
                        } else {
                            None
                        }
                    };
                    if let Some(m) = metrics {
                        let _ = tx.send(CoreEvent::MultiplayerHostMetricsUpdated(m)).await;
                    }
                });
            }
        }
    }

    // 后台事件循环结束（应用退出）时确保注销房间并终止 EasyTier 子进程
    if let Some(session) = active_mp_session.lock().await.take() {
        session.shutdown().await;
    }
}

/// 联机会话运行期间每 2 秒轮询 EasyTier 子进程健康状态、房主守卫实时指标，
/// 在房主模式下持续检测本机 Minecraft 端口是否仍然存活（连续 3 次探测失败则自动关闭联机房间），
/// 在访客模式下实时监听房主关房广播、被踢通知与心跳/节点离线事件并自动清理退出。
fn spawn_mp_health_poller(
    session_slot: Arc<tokio::sync::Mutex<Option<ActiveMultiplayerSession>>>,
    poll_slot: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    tx: Sender<CoreEvent>,
) {
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    if let Ok(mut g) = poll_slot.lock() {
        *g = Some(stop_tx);
    }
    tokio::spawn(async move {
        let mut guest_disconnect_rx = {
            let guard = session_slot.lock().await;
            guard.as_ref().and_then(|s| s.guest_disconnect_receiver())
        };
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.tick().await;
        let mut consecutive_mc_port_failures: u8 = 0;
        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                guest_evt = async {
                    match guest_disconnect_rx.as_mut() {
                        Some(rx) => {
                            let initial = rx.borrow().clone();
                            if let Some(reason) = initial {
                                return Some(reason);
                            }
                            while rx.changed().await.is_ok() {
                                let updated = rx.borrow().clone();
                                if let Some(reason) = updated {
                                    return Some(reason);
                                }
                            }
                            None
                        }
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(reason) = guest_evt {
                        let msg = reason.into_message();
                        warn!("访客端检测到房间已结束，自动清理并退出: {msg}");
                        let exited = session_slot.lock().await.take();
                        if let Some(s) = exited {
                            s.shutdown().await;
                        }
                        let _ = tx
                            .send(CoreEvent::MultiplayerDisconnected { reason: Some(msg) })
                            .await;
                        break;
                    } else {
                        // 接收端关闭（例如访客主动退出），停止监听该分支避免空转
                        guest_disconnect_rx = None;
                    }
                }
                _ = tick.tick() => {
                    let host_mc_port = {
                        let mut guard = session_slot.lock().await;
                        let Some(session) = guard.as_mut() else {
                            break;
                        };
                        if let Some(reason) = session.guest_disconnect_reason() {
                            let msg = reason.into_message();
                            let exited = guard.take();
                            drop(guard);
                            if let Some(s) = exited {
                                s.shutdown().await;
                            }
                            let _ = tx
                                .send(CoreEvent::MultiplayerDisconnected { reason: Some(msg) })
                                .await;
                            break;
                        }
                        if let Some(err_reason) = session.check_process_health() {
                            let exited = guard.take();
                            drop(guard);
                            if let Some(s) = exited {
                                s.shutdown().await;
                            }
                            let _ = tx
                                .send(CoreEvent::MultiplayerDisconnected {
                                    reason: Some(err_reason),
                                })
                                .await;
                            break;
                        }
                        if let Some(metrics) = session.host_metrics() {
                            let _ = tx.send(CoreEvent::MultiplayerHostMetricsUpdated(metrics)).await;
                        }
                        session.host_local_mc_port()
                    };

                    // 房主模式：确认本地 Minecraft 局域网端口仍然开放；若游戏已退出或关闭局域网则自动关房并广播通知访客
                    if let Some(mc_port) = host_mc_port {
                        let alive = tokio::time::timeout(
                            Duration::from_millis(800),
                            tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, mc_port)),
                        )
                        .await
                        .is_ok_and(|res| res.is_ok());

                        if alive {
                            consecutive_mc_port_failures = 0;
                        } else {
                            consecutive_mc_port_failures = consecutive_mc_port_failures.saturating_add(1);
                            if consecutive_mc_port_failures >= 3 {
                                warn!("检测到本地 Minecraft 端口 {mc_port} 已关闭，自动关闭联机房间");
                                let exited = session_slot.lock().await.take();
                                if let Some(s) = exited {
                                    s.shutdown_with_reason("房主已关闭游戏世界，房间已自动关闭")
                                        .await;
                                }
                                let _ = tx
                                    .send(CoreEvent::MultiplayerDisconnected {
                                        reason: Some(format!(
                                            "检测到本地 Minecraft 世界（端口 {mc_port}）已关闭，联机房间已自动关闭"
                                        )),
                                    })
                                    .await;
                                break;
                            }
                        }
                    }
                }
            }
        }
    });
}

/// 衣柜首屏核心纹理加载结果（激活皮肤 + 激活披风 + 已命中本地缓存的披风卡片 + 待后台补齐的披风列表）。
struct WardrobePrimaryTextures {
    skin_texture: Option<Arc<SkinTextureData>>,
    skin_png_bytes: Option<Vec<u8>>,
    cape_texture: Option<Arc<CapeTextureData>>,
    cape_previews: HashMap<String, PathBuf>,
    pending_capes: Vec<MinecraftCapeInfo>,
    texture_warning: Option<String>,
}

fn skin_cache_path(cache_dir: &Path, skin_url: &str) -> PathBuf {
    let key = texture_url_cache_key(skin_url);
    cache_dir.join(format!("skin_{key}.png"))
}

fn cape_cache_paths(cache_dir: &Path, cape_id: &str) -> (PathBuf, PathBuf) {
    let safe_id: String = cape_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    (
        cache_dir.join(format!("cape_raw_{safe_id}.png")),
        cache_dir.join(format!("cape_card_{safe_id}.png")),
    )
}

/// 读取或联网下载当前激活皮肤（优先命中本地原子缓存；坏缓存自动删除并重下）。
async fn load_or_fetch_skin_texture(
    client: &HttpClient,
    skin_url: &str,
    cache_dir: &Path,
) -> Option<(Arc<SkinTextureData>, Vec<u8>)> {
    let cache_path = skin_cache_path(cache_dir, skin_url);
    if is_valid_png_file(&cache_path)
        && let Ok(bytes) = tokio::fs::read(&cache_path).await
    {
        if let Ok(tex) = SkinTextureData::from_png_bytes(&bytes) {
            return Some((Arc::new(tex), bytes));
        }
        // 本地缓存无法解码则删除损坏文件并回退联网重下
        let _ = tokio::fs::remove_file(&cache_path).await;
    }

    let bytes = download_mojang_texture_bytes(client, skin_url).await?;
    let tex = SkinTextureData::from_png_bytes(&bytes).ok()?;
    let _ = write_file_atomic(&cache_path, &bytes).await;
    Some((Arc::new(tex), bytes))
}

/// 读取或联网下载单款披风原始 PNG 并确保正面卡片预览 PNG 落盘就绪（坏缓存自动修复）。
async fn load_or_fetch_cape_assets(
    client: &HttpClient,
    cape: &MinecraftCapeInfo,
    cache_dir: &Path,
    need_3d_texture: bool,
) -> (Option<Arc<CapeTextureData>>, Option<PathBuf>) {
    let (raw_path, preview_path) = cape_cache_paths(cache_dir, &cape.id);

    // 尝试从本地原始缓存读取并验证解码
    let mut cached_bytes: Option<Vec<u8>> = None;
    let mut parsed_3d: Option<CapeTextureData> = None;
    if is_valid_png_file(&raw_path)
        && let Ok(bytes) = tokio::fs::read(&raw_path).await
    {
        match CapeTextureData::from_png_bytes(&bytes) {
            Ok(parsed) => {
                cached_bytes = Some(bytes);
                if need_3d_texture {
                    parsed_3d = Some(parsed);
                }
            }
            Err(_) => {
                let _ = tokio::fs::remove_file(&raw_path).await;
                let _ = tokio::fs::remove_file(&preview_path).await;
            }
        }
    }

    let raw_bytes = match cached_bytes {
        Some(bytes) => Some(bytes),
        None => match download_mojang_texture_bytes(client, &cape.url).await {
            Some(bytes) => match CapeTextureData::from_png_bytes(&bytes) {
                Ok(parsed) => {
                    let _ = write_file_atomic(&raw_path, &bytes).await;
                    if need_3d_texture {
                        parsed_3d = Some(parsed);
                    }
                    Some(bytes)
                }
                Err(err) => {
                    warn!(cape_id = %cape.id, error = %err, "下载的披风贴图解码失败");
                    None
                }
            },
            None => None,
        },
    };

    let preview_ok = if is_valid_png_file(&preview_path) {
        Some(preview_path)
    } else if let Some(ref bytes) = raw_bytes {
        match render_cape_card_preview_png(bytes) {
            Ok(card_png) if write_file_atomic(&preview_path, &card_png).await.is_ok() => {
                Some(preview_path)
            }
            _ => None,
        }
    } else {
        None
    };

    (parsed_3d.map(Arc::new), preview_ok)
}

/// 阶段一：并发加载当前激活皮肤 + 当前激活披风，并立即收集所有已命中本地缓存的披风卡片，
/// 其余未缓存披风返回 `pending_capes` 交由阶段二后台并发补齐，不阻塞 3D 舞台首屏呈现。
async fn load_wardrobe_primary_textures(
    client: &HttpClient,
    profile: &MinecraftProfile,
    cache_dir: &Path,
    override_skin_png: Option<Vec<u8>>,
) -> WardrobePrimaryTextures {
    let _ = tokio::fs::create_dir_all(cache_dir).await;

    let active_skin = profile.active_skin().cloned();
    let active_cape = profile.active_cape().cloned();

    let skin_fut = async {
        if let Some(local_bytes) = override_skin_png
            && let Ok(tex) = SkinTextureData::from_png_bytes(&local_bytes)
        {
            return (Some(Arc::new(tex)), Some(local_bytes), false);
        }
        match active_skin.as_ref() {
            Some(skin_info) => {
                match load_or_fetch_skin_texture(client, &skin_info.url, cache_dir).await {
                    Some((tex, bytes)) => (Some(tex), Some(bytes), false),
                    None => (None, None, true),
                }
            }
            None => (None, None, false),
        }
    };

    let active_cape_fut = async {
        match active_cape.as_ref() {
            Some(cape_info) => {
                let (tex, preview) =
                    load_or_fetch_cape_assets(client, cape_info, cache_dir, true).await;
                let failed = tex.is_none();
                (tex, preview.map(|p| (cape_info.id.clone(), p)), failed)
            }
            None => (None, None, false),
        }
    };

    let (
        (skin_texture, skin_png_bytes, skin_failed),
        (cape_texture, active_preview, active_cape_failed),
    ) = tokio::join!(skin_fut, active_cape_fut);

    let mut cape_previews = HashMap::new();
    if let Some((cid, path)) = active_preview {
        cape_previews.insert(cid, path);
    }

    // 扫描其余已拥有披风：命中本地卡片缓存的立刻展示，未命中的推入阶段二并发下载队列
    let active_cape_id = active_cape.as_ref().map(|c| c.id.as_str());
    let mut pending_capes = Vec::new();
    for cape in &profile.capes {
        if active_cape_id == Some(cape.id.as_str()) {
            continue;
        }
        let (raw_path, preview_path) = cape_cache_paths(cache_dir, &cape.id);
        if is_valid_png_file(&preview_path) && is_valid_png_file(&raw_path) {
            cape_previews.insert(cape.id.clone(), preview_path);
        } else {
            pending_capes.push(cape.clone());
        }
    }

    let texture_warning = match (skin_failed, active_cape_failed) {
        (true, true) => {
            Some("当前云端皮肤与披风纹理拉取失败，可点击右上角「刷新云端档案」重试".to_string())
        }
        (true, false) => {
            Some("当前云端皮肤拉取失败（暂显示默认皮肤），可点击右上角刷新重试".to_string())
        }
        (false, true) => Some("当前佩戴的披风纹理拉取失败，可点击右上角刷新重试".to_string()),
        (false, false) => None,
    };

    WardrobePrimaryTextures {
        skin_texture,
        skin_png_bytes,
        cape_texture,
        cape_previews,
        pending_capes,
        texture_warning,
    }
}

/// 阶段二：有界并发（最多 4 路）下载并生成其余未缓存披风卡片预览图。
async fn load_remaining_cape_previews(
    client: &HttpClient,
    capes: Vec<MinecraftCapeInfo>,
    cache_dir: &Path,
) -> (HashMap<String, PathBuf>, usize) {
    let semaphore = Arc::new(tokio::sync::Semaphore::new(4));
    let mut join_set = tokio::task::JoinSet::new();
    for cape in capes {
        let sem = Arc::clone(&semaphore);
        let client = client.clone();
        let cache_dir = cache_dir.to_path_buf();
        join_set.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return (cape.id, None);
            };
            let (_, preview) = load_or_fetch_cape_assets(&client, &cape, &cache_dir, false).await;
            (cape.id, preview)
        });
    }

    let mut previews = HashMap::new();
    let mut failed_count = 0usize;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok((cape_id, Some(path))) => {
                previews.insert(cape_id, path);
            }
            Ok((_, None)) | Err(_) => {
                failed_count += 1;
            }
        }
    }
    (previews, failed_count)
}

/// 优先利用衣柜皮肤缓存绘制正版头像；未命中缓存时下载后顺手落盘皮肤缓存，避免进入衣柜页重复下载。
async fn refresh_avatar_with_skin_cache(
    client: &HttpClient,
    uuid: &str,
    skin_url: Option<&str>,
    avatars_dir: &Path,
) -> anyhow::Result<PathBuf> {
    if let Some(url) = skin_url.map(str::trim).filter(|s| !s.is_empty())
        && let Some(data_dir) = avatars_dir.parent()
    {
        let cache_dir = data_dir.join("wardrobe-cache");
        let cache_path = skin_cache_path(&cache_dir, url);
        if is_valid_png_file(&cache_path)
            && let Ok(bytes) = tokio::fs::read(&cache_path).await
            && let Ok(avatar_path) = save_avatar_from_skin_bytes(uuid, &bytes, avatars_dir).await
        {
            return Ok(avatar_path);
        }
        if let Some(bytes) = download_mojang_texture_bytes(client, url).await {
            let _ = write_file_atomic(&cache_path, &bytes).await;
            let avatar_path = save_avatar_from_skin_bytes(uuid, &bytes, avatars_dir).await?;
            return Ok(avatar_path);
        }
    }
    let path = fetch_player_avatar_png(client, uuid, skin_url, avatars_dir).await?;
    Ok(path)
}

async fn execute_ms_browser_login(
    avatars_dir: PathBuf,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
    event_tx: Sender<CoreEvent>,
) -> anyhow::Result<()> {
    let auth_session = begin_microsoft_oauth().await?;
    let _ = event_tx
        .send(CoreEvent::MsAuthBrowserReady(auth_session.start_info()))
        .await;

    let (code, code_verifier) = auth_session
        .wait_for_callback(AUTH_CALLBACK_TIMEOUT, cancel_rx)
        .await?;

    let _ = event_tx.send(CoreEvent::MsAuthExchanging).await;

    let client = build_http_client()?;
    let ms_token = exchange_microsoft_code(&client, &code, &code_verifier).await?;
    let session = complete_minecraft_auth(&client, ms_token).await?;

    if let Some(rt_for_kr) = session.refresh_token.clone() {
        let uuid_for_kr = session.account.uuid.clone();
        tokio::task::spawn_blocking(move || save_refresh_token(&uuid_for_kr, &rt_for_kr)).await??;
    }

    let expires_at = unix_now_secs().saturating_add(session.mc_expires_in.max(3600) as i64);
    let uuid_avatar = session.account.uuid.clone();
    let skin_url_avatar = session.skin_url.clone();

    // 立即通知 UI 登录成功，不被头像网络下载阻塞！
    let _ = event_tx
        .send(CoreEvent::MsAuthSucceeded {
            account: session.account,
            expires_at,
            skin_url: session.skin_url,
            profile: session.profile,
            silent: false,
        })
        .await;

    // 后台非阻塞直连 Mojang 官方获取皮肤文件并在本地绘制单/双层头像（同步复用/写入衣柜皮肤缓存）
    let tx_avatar = event_tx.clone();
    tokio::spawn(async move {
        match refresh_avatar_with_skin_cache(
            &client,
            &uuid_avatar,
            skin_url_avatar.as_deref(),
            &avatars_dir,
        )
        .await
        {
            Ok(avatar_path) => {
                let _ = tx_avatar
                    .send(CoreEvent::MsAvatarUpdated {
                        uuid: uuid_avatar,
                        avatar_path,
                    })
                    .await;
            }
            Err(err) => {
                warn!(uuid = %uuid_avatar, error = %err, "登录后下载正版头像失败");
                let _ = tx_avatar
                    .send(CoreEvent::MsAvatarFailed {
                        uuid: uuid_avatar,
                        error: err.to_string(),
                    })
                    .await;
            }
        }
    });

    Ok(())
}

async fn execute_ms_silent_refresh(
    account_uuid: String,
    avatars_dir: PathBuf,
    event_tx: Sender<CoreEvent>,
) -> anyhow::Result<()> {
    let uuid_read = account_uuid.clone();
    let saved_rt = tokio::task::spawn_blocking(move || load_refresh_token(&uuid_read)).await??;
    let Some(refresh_token) = saved_rt else {
        anyhow::bail!("系统钥匙串中未找到 Refresh Token，请重新登录微软账号");
    };

    let client = build_http_client()?;
    let ms_token = refresh_microsoft_token(&client, &refresh_token).await?;
    // 静默续期跳过冗余 entitlements 校验，直接换取 MC Token 并带回完整 Profile（skins + capes）
    let session = complete_minecraft_auth_for_refresh(&client, ms_token).await?;

    // 当刷新响应包含新 refresh_token 时，覆盖更新系统钥匙串中保存的凭据
    if let Some(rt_write) = session.refresh_token.clone() {
        let uuid_write = session.account.uuid.clone();
        tokio::task::spawn_blocking(move || save_refresh_token(&uuid_write, &rt_write)).await??;
    }

    let expires_at = unix_now_secs().saturating_add(session.mc_expires_in.max(3600) as i64);
    let uuid_avatar = session.account.uuid.clone();
    let skin_url_avatar = session.skin_url.clone();

    let _ = event_tx
        .send(CoreEvent::MsAuthSucceeded {
            account: session.account,
            expires_at,
            skin_url: session.skin_url,
            profile: session.profile,
            silent: true,
        })
        .await;

    let tx_avatar = event_tx.clone();
    tokio::spawn(async move {
        match refresh_avatar_with_skin_cache(
            &client,
            &uuid_avatar,
            skin_url_avatar.as_deref(),
            &avatars_dir,
        )
        .await
        {
            Ok(avatar_path) => {
                let _ = tx_avatar
                    .send(CoreEvent::MsAvatarUpdated {
                        uuid: uuid_avatar,
                        avatar_path,
                    })
                    .await;
            }
            Err(err) => {
                warn!(uuid = %uuid_avatar, error = %err, "静默续期后下载正版头像失败");
                let _ = tx_avatar
                    .send(CoreEvent::MsAvatarFailed {
                        uuid: uuid_avatar,
                        error: err.to_string(),
                    })
                    .await;
            }
        }
    });

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_loader_install(
    game_dir: PathBuf,
    mc_version: String,
    loader_kind: LoaderKind,
    loader_version: Option<String>,
    instance_name: String,
    mirror: DownloadMirror,
    concurrency: usize,
    control: DownloadControl,
    event_tx: Sender<CoreEvent>,
) -> anyhow::Result<(usize, usize)> {
    tokio::fs::create_dir_all(&game_dir).await?;
    let client = build_http_client()?;
    let source = to_mirror_source(mirror);
    let (dl_tx, dl_rx) = mpsc::unbounded_channel::<DownloadEvent>();

    let stage_hint = if loader_kind == LoaderKind::Vanilla {
        format!("正在安装原版 {mc_version} 核心与资源...")
    } else {
        format!(
            "正在配置 {} 并补全 {mc_version} 核心与依赖...",
            loader_kind.display_name()
        )
    };

    let _ = event_tx
        .send(CoreEvent::DownloadUpdated(Some(DownloadTaskSnapshot {
            instance_name: instance_name.clone(),
            stage: stage_hint.clone(),
            percent: 2,
            speed_bps: 0,
            done_files: 0,
            total_files: 0,
            paused: false,
            can_pause: true,
        })))
        .await;

    let bridge_task = spawn_download_progress_bridge(
        instance_name.clone(),
        stage_hint,
        dl_rx,
        control.clone(),
        event_tx.clone(),
        false,
    );

    let report = install_instance_with_loader(
        &client,
        &source,
        &game_dir,
        &mc_version,
        loader_kind,
        loader_version.as_deref(),
        &instance_name,
        concurrency,
        Some(control),
        Some(dl_tx),
    )
    .await?;

    let _ = bridge_task.await;
    Ok((
        report.download_summary.downloaded_files,
        report.download_summary.skipped_files,
    ))
}

async fn execute_online_mrpack_install(
    project_id: &str,
    title: &str,
    game_dir: &std::path::Path,
    mirror: DownloadMirror,
    concurrency: usize,
    control: DownloadControl,
    event_tx: Sender<CoreEvent>,
) -> anyhow::Result<String> {
    let client = build_http_client()?;
    let versions = list_project_versions(&client, project_id, None, None).await?;
    let latest = versions
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("未找到可下载的整合包版本"))?;
    execute_mrpack_version_install(
        &latest,
        title,
        game_dir,
        mirror,
        concurrency,
        control,
        event_tx,
    )
    .await
}

async fn execute_mrpack_version_install(
    version: &ModrinthVersion,
    title: &str,
    game_dir: &std::path::Path,
    mirror: DownloadMirror,
    concurrency: usize,
    control: DownloadControl,
    event_tx: Sender<CoreEvent>,
) -> anyhow::Result<String> {
    let client = build_http_client()?;
    let file = version
        .primary_file()
        .ok_or_else(|| anyhow::anyhow!("整合包缺少 .mrpack 主文件"))?;

    let cache_dir = game_dir.join(".hatchy-installer-cache");
    tokio::fs::create_dir_all(&cache_dir).await?;
    let mrpack_path = cache_dir.join(&file.filename);

    let _ = event_tx
        .send(CoreEvent::DownloadUpdated(Some(DownloadTaskSnapshot {
            instance_name: title.to_string(),
            stage: format!("正在下载整合包 {} ...", file.filename),
            percent: 5,
            speed_bps: 0,
            done_files: 0,
            total_files: 1,
            paused: false,
            can_pause: true,
        })))
        .await;

    let run_res: anyhow::Result<String> = async {
        hatchy_core::platform::download_modrinth_file_to_path(
            &client,
            file,
            &mrpack_path,
            Some(&control),
        )
        .await?;

        let source = to_mirror_source(mirror);
        let (dl_tx, dl_rx) = mpsc::unbounded_channel();
        let bridge = spawn_download_progress_bridge(
            title.to_string(),
            format!("正在安装整合包 {title} 依赖与 Mod..."),
            dl_rx,
            control.clone(),
            event_tx,
            false,
        );

        let inst_name = import_mrpack(
            &client,
            &source,
            &mrpack_path,
            game_dir,
            Some(title),
            concurrency,
            Some(control),
            Some(dl_tx),
        )
        .await?;
        let _ = bridge.await;
        Ok(inst_name)
    }
    .await;

    // 无论导入成功、失败或取消，自动清理 .mrpack 临时缓存目录
    let _ = tokio::fs::remove_dir_all(&cache_dir).await;
    run_res
}

async fn finalize_yggdrasil_profile(
    session: YggdrasilAuthSession,
    profile: YggdrasilProfile,
    silent: bool,
    event_tx: Sender<CoreEvent>,
) -> anyhow::Result<()> {
    let client = build_http_client()?;
    // 若登录阶段尚未绑定 selectedProfile（多角色账号），通过 /authserver/refresh 绑定所选角色
    let (access_token, client_token) = if session
        .selected_profile
        .as_ref()
        .is_some_and(|p| p.id.eq_ignore_ascii_case(&profile.id))
    {
        (session.access_token.clone(), session.client_token.clone())
    } else {
        let (new_at, new_ct, _) = validate_or_refresh_yggdrasil(
            &client,
            &session.api_root,
            &session.access_token,
            &session.client_token,
            Some(&profile),
        )
        .await?;
        (new_at, new_ct)
    };

    let dashed_uuid = profile.dashed_uuid();
    let account_id = format!("yggdrasil-{dashed_uuid}");
    let secret = StoredYggdrasilSecret {
        access_token: access_token.clone(),
        client_token,
        api_root: session.api_root.clone(),
    };
    let payload = secret.to_json()?;
    let id_for_kr = account_id.clone();
    tokio::task::spawn_blocking(move || save_yggdrasil_token(&id_for_kr, &payload)).await??;

    let account = Account {
        username: profile.name,
        uuid: dashed_uuid,
        access_token,
        account_type: AccountType::AuthlibInjector,
    };

    let _ = event_tx
        .send(CoreEvent::YggdrasilAuthSucceeded {
            account,
            account_id,
            api_root: session.api_root,
            server_name: session.server_name,
            silent,
        })
        .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_launch_flow(
    mc_dir: PathBuf,
    game_dir: PathBuf,
    version_name: String,
    account: Account,
    authlib_server_url: Option<String>,
    authlib_cache_dir: Option<PathBuf>,
    java_path: Option<PathBuf>,
    memory_mb: u32,
    mirror: DownloadMirror,
    concurrency: usize,
    event_tx: Sender<CoreEvent>,
    game_slot: Arc<Mutex<Option<GameHandle>>>,
) -> anyhow::Result<()> {
    let _ = event_tx
        .send(CoreEvent::LaunchStageChanged {
            stage: format!("1/3 正在校验 {version_name} 依赖与资源完整性（SHA1）..."),
            progress: 0.12,
        })
        .await;

    let client = build_http_client()?;
    let source = to_mirror_source(mirror);
    let (dl_tx, dl_rx) = mpsc::unbounded_channel::<DownloadEvent>();
    let dummy_ctrl = DownloadControl::new();

    let bridge_task = spawn_download_progress_bridge(
        version_name.clone(),
        format!("校验 {version_name} 资源..."),
        dl_rx,
        dummy_ctrl,
        event_tx.clone(),
        true,
    );

    install_version(
        &client,
        &source,
        &mc_dir,
        &version_name,
        concurrency,
        Some(dl_tx),
    )
    .await?;
    let _ = bridge_task.await;
    let _ = event_tx.send(CoreEvent::DownloadUpdated(None)).await;

    let _ = event_tx
        .send(CoreEvent::LaunchStageChanged {
            stage: "2/3 正在准备严格隔离目录、匹配 Java 与拼装 JVM 参数...".to_string(),
            progress: 0.80,
        })
        .await;

    // 读取单版本独立配置并与全局设置合并（单版本未设置项自动继承全局）
    let ver_settings = VersionSettings::load_or_default(&game_dir);
    let effective_memory = ver_settings.max_memory_mb.unwrap_or(memory_mb);
    let effective_java = ver_settings.resolve_java_path(java_path);
    let window_size = ver_settings.resolved_window_size();
    let fullscreen = ver_settings.fullscreen;
    let mut extra_jvm_args = Vec::new();

    // 若当前使用 Authlib-Injector 外置皮肤站账号，自动准备 authlib-injector.jar 并注入 -javaagent
    if account.account_type == AccountType::AuthlibInjector
        && let Some(api_root) = authlib_server_url
    {
        let _ = event_tx
            .send(CoreEvent::LaunchStageChanged {
                stage: "2/3 正在准备 Authlib-Injector 外置登录组件...".to_string(),
                progress: 0.84,
            })
            .await;
        let cache_dir = authlib_cache_dir.unwrap_or_else(|| mc_dir.join(".hatchy-authlib"));
        let jar_path =
            hatchy_core::auth::ensure_authlib_injector_jar_with_mirror(&client, &cache_dir, source)
                .await?;
        let prefetched = resolve_yggdrasil_api_root(&client, &api_root)
            .await
            .ok()
            .map(|m| m.prefetched_base64);
        extra_jvm_args.extend(build_authlib_jvm_args(
            &jar_path,
            &api_root,
            prefetched.as_deref(),
        ));
    }

    extra_jvm_args.extend(ver_settings.parsed_jvm_args());

    let mc_dir_event = mc_dir.clone();
    let account_uuid_event = account.uuid.clone();
    let account_name_event = account.username.clone();

    let options = LaunchOptions {
        mc_dir,
        game_dir,
        version_id: version_name.clone(),
        account,
        java_path: effective_java,
        max_memory_mb: effective_memory,
        min_memory_mb: None,
        window_size,
        fullscreen,
        extra_jvm_args,
    };

    let prepared = prepare_launch(&options).await?;

    let _ = event_tx
        .send(CoreEvent::LaunchStageChanged {
            stage: format!(
                "3/3 咔嚓！破壳拉起 {version_name}（{}）...",
                prepared.java.display_label()
            ),
            progress: 0.96,
        })
        .await;

    let (handle, mut game_rx) = spawn_game(&prepared)?;
    let pid = handle.pid;
    if let Ok(mut guard) = game_slot.lock() {
        *guard = Some(handle);
    }

    let play_started_instant = Instant::now();
    let play_started_unix = unix_now_secs();
    let _ = event_tx
        .send(CoreEvent::GameStarted {
            pid,
            mc_dir: mc_dir_event,
            version_name: version_name.clone(),
            account_uuid: account_uuid_event,
            account_name: account_name_event,
            started_at: play_started_unix,
        })
        .await;

    // 每 60 秒向 UI 发送一次心跳以增量落盘 SQLite，防止强杀或断电丢失游戏时长
    let mut heartbeat = tokio::time::interval(Duration::from_secs(60));
    heartbeat.tick().await; // 跳过首次立即触发

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                let elapsed_secs = play_started_instant.elapsed().as_secs();
                let _ = event_tx.send(CoreEvent::GamePlaytimeTick { elapsed_secs }).await;
            }
            maybe_ev = game_rx.recv() => {
                let Some(ev) = maybe_ev else {
                    break;
                };
                match ev {
                    GameEvent::Started { .. } => {}
                    GameEvent::Log { stream, line } => {
                        let _ = event_tx
                            .send(CoreEvent::GameLogLine {
                                is_stderr: matches!(stream, GameLogStream::Stderr),
                                line,
                            })
                            .await;
                    }
                    GameEvent::Exited {
                        exit_code,
                        user_stopped,
                    } => {
                        if let Ok(mut guard) = game_slot.lock() {
                            *guard = None;
                        }
                        let elapsed_secs = play_started_instant.elapsed().as_secs();
                        let _ = event_tx
                            .send(CoreEvent::GameExited {
                                exit_code,
                                elapsed_secs,
                                user_stopped,
                            })
                            .await;
                        break;
                    }
                }
            }
        }
    }

    Ok(())
}

fn spawn_download_progress_bridge(
    instance_name: String,
    stage: String,
    mut dl_rx: mpsc::UnboundedReceiver<DownloadEvent>,
    control: DownloadControl,
    ui_tx: Sender<CoreEvent>,
    emit_launch_stage: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stage_text = stage;
        let mut can_pause = true;
        let mut total_files = 1usize;
        let mut done_files = 0usize;
        let mut total_bytes = 0u64;
        let mut processed_bytes = 0u64;
        let mut window_downloaded_bytes = 0u64;
        let mut window_start = Instant::now();
        let mut current_speed_bps = 0u64;
        let mut last_emit = Instant::now();

        while let Some(ev) = dl_rx.recv().await {
            match ev {
                DownloadEvent::Started {
                    total_files: tf,
                    total_bytes: tb,
                } => {
                    can_pause = true;
                    total_files = tf.max(1);
                    total_bytes = tb;
                    let _ = ui_tx
                        .send(CoreEvent::DownloadUpdated(Some(DownloadTaskSnapshot {
                            instance_name: instance_name.clone(),
                            stage: stage_text.clone(),
                            percent: 0,
                            speed_bps: 0,
                            done_files: 0,
                            total_files,
                            paused: control.is_paused(),
                            can_pause: true,
                        })))
                        .await;
                }
                DownloadEvent::StageChanged {
                    stage: next_stage,
                    can_pause: next_can_pause,
                } => {
                    stage_text = next_stage;
                    can_pause = next_can_pause;
                    current_speed_bps = 0;
                    let pct = processed_bytes
                        .saturating_mul(100)
                        .checked_div(total_bytes)
                        .unwrap_or_else(|| {
                            (done_files as u64).saturating_mul(100) / (total_files as u64)
                        })
                        .min(100) as u8;
                    let _ = ui_tx
                        .send(CoreEvent::DownloadUpdated(Some(DownloadTaskSnapshot {
                            instance_name: instance_name.clone(),
                            stage: stage_text.clone(),
                            percent: pct.max(15),
                            speed_bps: 0,
                            done_files,
                            total_files,
                            paused: can_pause && control.is_paused(),
                            can_pause,
                        })))
                        .await;
                    last_emit = Instant::now();
                    continue;
                }
                DownloadEvent::FileSkipped { bytes, .. } => {
                    done_files += 1;
                    processed_bytes = processed_bytes.saturating_add(bytes);
                }
                DownloadEvent::FileProgress {
                    downloaded_delta, ..
                } => {
                    processed_bytes = processed_bytes.saturating_add(downloaded_delta);
                    window_downloaded_bytes =
                        window_downloaded_bytes.saturating_add(downloaded_delta);
                }
                DownloadEvent::FileCompleted { .. } => {
                    done_files += 1;
                }
                DownloadEvent::Finished { .. } => {
                    break;
                }
                _ => {}
            }

            let elapsed = window_start.elapsed().as_secs_f64();
            if elapsed >= 0.4 {
                current_speed_bps = (window_downloaded_bytes as f64 / elapsed) as u64;
                window_downloaded_bytes = 0;
                window_start = Instant::now();
            }

            if last_emit.elapsed().as_millis() >= 120 || done_files >= total_files {
                last_emit = Instant::now();
                let percent = processed_bytes
                    .saturating_mul(100)
                    .checked_div(total_bytes)
                    .unwrap_or_else(|| {
                        (done_files as u64).saturating_mul(100) / (total_files as u64)
                    })
                    .min(100) as u8;

                let paused = can_pause && control.is_paused();
                let speed = if paused { 0 } else { current_speed_bps };

                let _ = ui_tx
                    .send(CoreEvent::DownloadUpdated(Some(DownloadTaskSnapshot {
                        instance_name: instance_name.clone(),
                        stage: stage_text.clone(),
                        percent,
                        speed_bps: speed,
                        done_files,
                        total_files,
                        paused,
                        can_pause,
                    })))
                    .await;

                if emit_launch_stage {
                    let stage_progress = 0.15 + (percent as f32 / 100.0) * 0.55;
                    let speed_str = if speed > 0 {
                        format!(" · {}", format_speed(speed))
                    } else {
                        String::new()
                    };
                    let _ = ui_tx
                        .send(CoreEvent::LaunchStageChanged {
                            stage: format!(
                                "1/3 校验与补全资源 ({done_files}/{total_files} · {percent}%{speed_str})..."
                            ),
                            progress: stage_progress,
                        })
                        .await;
                }
            }
        }
    })
}

/// 整合包多阶段进度桥接器：合并 `ModpackStageEvent` 与底层 `DownloadEvent`，
/// 平滑向 UI 推送阶段说明、百分比、文件计数与实时下载速度。
fn spawn_modpack_progress_bridge(
    instance_name: String,
    mut dl_rx: mpsc::UnboundedReceiver<DownloadEvent>,
    mut stage_rx: mpsc::UnboundedReceiver<ModpackStageEvent>,
    control: DownloadControl,
    ui_tx: Sender<CoreEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stage_text = "正在探测并解析整合包清单...".to_string();
        let mut can_pause = false;
        // 当前下载阶段占总进度的区间 [range_start, range_end]
        let mut range_start: u8 = 5;
        let mut range_end: u8 = 50;
        let mut current_percent: u8 = 2;

        let mut total_files = 0usize;
        let mut done_files = 0usize;
        let mut total_bytes = 0u64;
        let mut processed_bytes = 0u64;
        let mut window_downloaded_bytes = 0u64;
        let mut window_start = Instant::now();
        let mut current_speed_bps = 0u64;
        let mut last_emit = Instant::now();

        let mut dl_open = true;
        let mut stage_open = true;

        while dl_open || stage_open {
            tokio::select! {
                stage_ev = stage_rx.recv(), if stage_open => {
                    let Some(ev) = stage_ev else {
                        stage_open = false;
                        continue;
                    };
                    match ev {
                        ModpackStageEvent::Detecting => {
                            stage_text = "1/5 正在探测整合包格式并解析清单...".to_string();
                            can_pause = false;
                            current_percent = 2;
                        }
                        ModpackStageEvent::InstallingRuntime { mc_version, loader_label } => {
                            stage_text = format!("2/5 正在安装 Minecraft {mc_version} 与 {loader_label}...");
                            can_pause = true;
                            range_start = 5;
                            range_end = 50;
                            current_percent = current_percent.max(5);
                            total_files = 0;
                            done_files = 0;
                            total_bytes = 0;
                            processed_bytes = 0;
                        }
                        ModpackStageEvent::ResolvingCurseForge { total } => {
                            stage_text = format!("3/5 正在通过 CurseForge 查询 {total} 个 Mod 下载信息...");
                            can_pause = true;
                            current_percent = current_percent.max(52);
                            current_speed_bps = 0;
                            done_files = 0;
                            total_files = total;
                        }
                        ModpackStageEvent::DownloadingMods { done, total } => {
                            stage_text = format!("3/5 正在并发下载整合包 Mod 与资源（{done}/{total}）...");
                            can_pause = true;
                            range_start = 55;
                            range_end = 85;
                            done_files = done;
                            total_files = total;
                            let sub_pct = if total > 0 {
                                (done as u64).saturating_mul(100) / (total as u64)
                            } else {
                                100
                            };
                            current_percent = range_start
                                .saturating_add(((sub_pct * u64::from(range_end - range_start)) / 100) as u8)
                                .min(range_end);
                        }
                        ModpackStageEvent::ExtractingOverrides { done, total } => {
                            stage_text = format!("4/5 正在解压覆盖整合包配置与内置文件（{done}/{total}）...");
                            can_pause = false;
                            current_speed_bps = 0;
                            done_files = done;
                            total_files = total;
                            let sub_pct = if total > 0 {
                                (done as u64).saturating_mul(100) / (total as u64)
                            } else {
                                100
                            };
                            current_percent = 85u8
                                .saturating_add(((sub_pct * 11) / 100) as u8)
                                .min(96);
                        }
                        ModpackStageEvent::ApplyingSettings => {
                            stage_text = "5/5 正在写入实例启动配置与内存参数...".to_string();
                            can_pause = false;
                            current_speed_bps = 0;
                            current_percent = current_percent.max(98);
                        }
                        ModpackStageEvent::Completed => {
                            stage_text = "整合包导入完成".to_string();
                            can_pause = false;
                            current_speed_bps = 0;
                            current_percent = 100;
                        }
                    }

                    let paused = can_pause && control.is_paused();
                    let _ = ui_tx
                        .send(CoreEvent::DownloadUpdated(Some(DownloadTaskSnapshot {
                            instance_name: instance_name.clone(),
                            stage: stage_text.clone(),
                            percent: current_percent,
                            speed_bps: if paused { 0 } else { current_speed_bps },
                            done_files,
                            total_files,
                            paused,
                            can_pause,
                        })))
                        .await;
                    last_emit = Instant::now();
                }
                dl_ev = dl_rx.recv(), if dl_open => {
                    let Some(ev) = dl_ev else {
                        dl_open = false;
                        continue;
                    };
                    match ev {
                        DownloadEvent::Started {
                            total_files: tf,
                            total_bytes: tb,
                        } => {
                            can_pause = true;
                            total_files = tf.max(1);
                            done_files = 0;
                            total_bytes = tb;
                            processed_bytes = 0;
                        }
                        DownloadEvent::StageChanged {
                            stage: next_stage,
                            can_pause: next_can_pause,
                        } => {
                            stage_text = next_stage;
                            can_pause = next_can_pause;
                            current_speed_bps = 0;
                            let paused = can_pause && control.is_paused();
                            let _ = ui_tx
                                .send(CoreEvent::DownloadUpdated(Some(DownloadTaskSnapshot {
                                    instance_name: instance_name.clone(),
                                    stage: stage_text.clone(),
                                    percent: current_percent,
                                    speed_bps: 0,
                                    done_files,
                                    total_files,
                                    paused,
                                    can_pause,
                                })))
                                .await;
                            last_emit = Instant::now();
                            continue;
                        }
                        DownloadEvent::FileSkipped { bytes, .. } => {
                            done_files += 1;
                            processed_bytes = processed_bytes.saturating_add(bytes);
                        }
                        DownloadEvent::FileProgress {
                            downloaded_delta, ..
                        } => {
                            processed_bytes = processed_bytes.saturating_add(downloaded_delta);
                            window_downloaded_bytes =
                                window_downloaded_bytes.saturating_add(downloaded_delta);
                        }
                        DownloadEvent::FileCompleted { .. } => {
                            done_files += 1;
                        }
                        DownloadEvent::Finished { .. } => {
                            // 整合包导入可能经历多轮下载调度（先装核心，再下 Mod），不在此 break
                            current_speed_bps = 0;
                        }
                        _ => {}
                    }

                    let elapsed = window_start.elapsed().as_secs_f64();
                    if elapsed >= 0.4 {
                        current_speed_bps = (window_downloaded_bytes as f64 / elapsed) as u64;
                        window_downloaded_bytes = 0;
                        window_start = Instant::now();
                    }

                    if last_emit.elapsed().as_millis() >= 120
                        || (total_files > 0 && done_files >= total_files)
                    {
                        last_emit = Instant::now();
                        let sub_pct = processed_bytes
                            .saturating_mul(100)
                            .checked_div(total_bytes)
                            .unwrap_or_else(|| {
                                if total_files > 0 {
                                    (done_files as u64).saturating_mul(100) / (total_files as u64)
                                } else {
                                    0
                                }
                            })
                            .min(100);
                        let span = u64::from(range_end.saturating_sub(range_start));
                        let mapped = range_start
                            .saturating_add(((sub_pct * span) / 100) as u8)
                            .min(range_end);
                        current_percent = current_percent.max(mapped);

                        let paused = can_pause && control.is_paused();
                        let speed = if paused { 0 } else { current_speed_bps };
                        let _ = ui_tx
                            .send(CoreEvent::DownloadUpdated(Some(DownloadTaskSnapshot {
                                instance_name: instance_name.clone(),
                                stage: stage_text.clone(),
                                percent: current_percent,
                                speed_bps: speed,
                                done_files,
                                total_files,
                                paused,
                                can_pause,
                            })))
                            .await;
                    }
                }
            }
        }
    })
}

fn to_mirror_source(mirror: DownloadMirror) -> MirrorSource {
    match mirror {
        DownloadMirror::Bmclapi => MirrorSource::Bmclapi,
        DownloadMirror::Official => MirrorSource::Official,
    }
}

pub fn format_speed(bps: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let val = bps as f64;
    if val >= MB {
        format!("{:.1} MB/s", val / MB)
    } else if val >= KB {
        format!("{:.0} KB/s", val / KB)
    } else {
        format!("{bps} B/s")
    }
}
