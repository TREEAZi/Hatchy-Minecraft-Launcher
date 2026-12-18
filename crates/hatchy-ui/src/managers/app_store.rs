//! 全局核心业务状态与后台事件调度中心 `AppStore`。
//!
//! 架构职责：
//! - 持有全部跨页面共享的长期业务状态（持久化配置、游戏目录、多账号会话、游戏运行态、运行日志、自动更新、MC 百科词库与全局弹窗数据）；
//! - 持有 `CoreBridge` 与全部后台异步 `Task<()>`（CoreEvent 消费循环、2s 系统内存采集、Toast 定时器、启动更新检查与系统文件对话框任务）；
//! - 持有 4 个独立领域 Manager 实体（`DownloadManager`、`MultiplayerManager`、`WardrobeManager`、`ServerManager`）并统一分发 `CoreEvent`；
//! - 通过 `EventEmitter<AppStoreSignal>` 向根组件 `HatchyApp` 发出跨窗口/弹窗/路由控制信号，绝不反向持有或借用任何页面视图。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, EventEmitter, PathPromptOptions, SharedString,
    Task, Window,
};
use hatchy_core::auth::{
    Account, YggdrasilAuthSession, YggdrasilProfile, normalize_mojang_upload_skin_png, offline_uuid,
};
use hatchy_core::brief_ui_error;
use hatchy_core::download::{MirrorSource, set_global_http_proxy, validate_proxy_url};
use hatchy_core::instance::{
    ExistingDirStrategy, ResourceLinkStatus, SharedResourceKind, VersionSettings,
    create_resource_junction, delete_mod, delete_version_instance, inspect_resource_link,
    remove_resource_junction, rename_version_instance, scan_game_dir_versions, toggle_mod_enabled,
};
use hatchy_core::launch::diagnose_crash;
use hatchy_core::loader::LoaderKind;
use hatchy_core::platform::{
    CurseForgeFile, ModUpdateSource, ModUpdateTarget, ModpackPreview, ModrinthVersion,
    format_mod_filename_with_zh,
};
use hatchy_core::server;
use hatchy_core::system::SystemMemoryInfo;
use hatchy_core::updater::{NormalStartupNotice, normalize_version_str, spawn_self_updater};
use hatchy_storage::{
    DownloadMirror, IconPack, NewPlaytimeSession, PlaytimeRange, StoredAccount, StoredAccountKind,
    ThemeMode, unix_now_secs,
};
use tracing::info;

use crate::managers::{DownloadManager, MultiplayerManager, ServerManager, WardrobeManager};
use crate::runtime::{CoreBridge, CoreCommand, CoreEvent};
use crate::state::{
    AccountModalTab, AppState, AppUpdateState, HatchLaunchState, JavaDownloadProgress,
    LiveMicrosoftSession, LogFilter, MicrosoftLoginState, ModpackImportModalState,
    PendingGameDirAction, PendingWardrobeAction, UNKNOWN_MC_VERSION_GROUP, YggdrasilLoginState,
};
use crate::theme::{apply_hatchy_theme_colors, sync_hatchy_theme_surface_colors};
use crate::wallpaper::{
    clear_wallpaper_cache_in, is_supported_wallpaper_extension, process_and_cache_wallpaper_in,
};

/// `AppStore` 发往根组件 `HatchyApp` 的异步控制信号（在根组件的事件订阅中安全处理，不触碰 `render()`）。
#[derive(Debug, Clone)]
pub enum AppStoreSignal {
    /// 需要切到下载中心页面（例如确认导入整合包或启动向导安装后）
    NavigateToDownload,
    /// 版本清单刷新完成（供全局整合包预览弹窗同步 MC 版本下拉选项）
    ManifestUpdated,
    /// 本地整合包预览弹窗刚刚打开（供根组件初始化弹窗输入框与下拉框）
    ModpackModalOpened,
    /// 本地整合包预览弹窗加载器版本列表已更新（供根组件刷新加载器下拉框）
    ModpackLoaderListUpdated,
    /// 图标组已切换，需要同步系统托盘图标
    IconPackChanged(IconPack),
    /// 单版本自定义 Java 探测成功，通知当前版本管理页持久化
    VersionJavaProbed(PathBuf),
    /// 某个正在管理的版本所属目录被移除或版本被删除，通知根组件退出管理态
    ManagingVersionInvalidated,
    /// 切换到了微软正版账号且当前正在皮肤页时触发刷新
    ActiveAccountChanged { kind: StoredAccountKind },
    /// Adoptium 全量可下载 Java 主版本清单已更新（供设置页同步全版本下拉选项）
    AdoptiumReleasesUpdated,
}

/// 全局核心业务状态与后台任务中枢。
pub struct AppStore {
    pub bridge: CoreBridge,
    pub download: Entity<DownloadManager>,
    pub multiplayer: Entity<MultiplayerManager>,
    pub wardrobe: Entity<WardrobeManager>,
    pub servers: Entity<ServerManager>,
    pub state: AppState,
    pub font_family: Option<&'static str>,
    toast_seq: u64,
    /// 每次新增日志行递增，供 `LogsPage` 观察实现平滑滚底
    pub log_append_epoch: u64,
    /// 每次实时物理内存刷新递增，供设置页/版本设置页在非拖动时同步滑块上限
    pub memory_refresh_epoch: u64,
    /// 每次本地版本目录重新扫描或 Mod 变更时递增，供版本管理页按需刷新本地 Mod 与磁盘快照
    pub versions_revision: u64,
    /// 每次单版本 Mod 更新检测/批量更新完成时递增，携带对应版本目录
    pub local_mod_updates_version_dir: Option<PathBuf>,
    /// 流式检查 Mod 更新递增请求序号，防止旧任务延迟回包覆盖新请求
    mod_update_check_seq: u64,
    /// 本地 Mod `.jar` 元数据与内置图标常驻缓存（`mod_path -> LocalModMetadata`）
    pub local_mod_meta_cache:
        std::collections::HashMap<PathBuf, hatchy_core::instance::LocalModMetadata>,
    /// 正在后台解析中的本地 Mod 路径集合，防止重复扫描
    local_mod_meta_inflight: std::collections::HashSet<PathBuf>,
    /// 长期后台异步任务集合（CoreEvent 循环、2s 内存采样、冷启动任务），随 `AppStore` 存活
    _bg_tasks: Vec<Task<()>>,
    /// Toast 自动隐藏定时器任务
    _toast_task: Option<Task<()>>,
    /// 系统文件/文件夹选择器异步任务（托管于 Manager 而非短命 Page View）
    _dialog_task: Option<Task<()>>,
    /// 壁纸后台预处理任务递增序号（用于丢弃过期的并发处理结果）
    wallpaper_job_seq: u64,
    /// 后台线程池壁纸预处理异步任务
    _wallpaper_task: Option<Task<()>>,
    /// 壁纸滑块松手后的防抖落盘任务
    _wallpaper_save_task: Option<Task<()>>,
}

impl EventEmitter<AppStoreSignal> for AppStore {}

impl AppStore {
    /// 创建全局 `AppStore` 及全部领域 Manager，并启动后台 `CoreBridge` 事件消费与初始化扫描。
    pub fn new(
        font_family: Option<&'static str>,
        startup_notice: NormalStartupNotice,
        cx: &mut Context<Self>,
    ) -> Self {
        let (bridge, event_rx) = CoreBridge::start();
        let (state, init_wardrobe, saved_skins) = AppState::load_from_disk();

        let download = cx.new(|_| DownloadManager::new(bridge.clone()));
        let multiplayer = cx.new(|_| MultiplayerManager::new(bridge.clone()));
        let wardrobe = cx.new(|_| WardrobeManager::new(init_wardrobe, saved_skins));
        let servers = cx.new(|_| ServerManager::new(bridge.clone()));

        // 后台初始任务：Java 扫描、全部已添加游戏目录实时扫描、版本清单拉取、自动续期、MC 百科词库
        bridge.send(CoreCommand::ScanJava);
        bridge.send(CoreCommand::UpdateSharedResourcePolicy {
            enabled: state.config.auto_link_shared_resources,
            shared_dirs: state.config.shared_resource_dirs.clone(),
        });
        for dir in &state.config.game_dirs {
            bridge.send(CoreCommand::ScanGameDir {
                game_dir: dir.clone(),
            });
        }
        bridge.send(CoreCommand::FetchVersionManifest {
            mirror: state.config.download_mirror,
        });

        let mut state = state;
        for acc in &state.account_store.accounts {
            if acc.kind == StoredAccountKind::Microsoft {
                if acc.avatar_path.is_none() {
                    bridge.send(CoreCommand::FetchMicrosoftAvatar {
                        uuid: acc.uuid.clone(),
                        skin_url: acc.skin_url.clone(),
                        avatars_dir: state.avatars_dir(),
                    });
                }
                if state.ms_refresh_inflight.insert(acc.uuid.clone()) {
                    bridge.send(CoreCommand::SilentRefreshMicrosoft {
                        account_uuid: acc.uuid.clone(),
                        avatars_dir: state.avatars_dir(),
                    });
                }
            }
        }
        for acc in &state.account_store.accounts {
            if acc.kind == StoredAccountKind::AuthlibInjector
                && let Some(api_root) = &acc.auth_server_url
            {
                bridge.send(CoreCommand::SilentRefreshYggdrasil {
                    account_id: acc.id.clone(),
                    username: acc.username.clone(),
                    uuid: acc.uuid.clone(),
                    api_root: api_root.clone(),
                    server_name: acc
                        .auth_server_name
                        .clone()
                        .unwrap_or_else(|| "外置皮肤站".to_string()),
                });
            }
        }

        state.mcmod_syncing = true;
        bridge.send(CoreCommand::SyncMcmodDatabase {
            cache_dir: state.data_dir.join("mcmod"),
            force_refresh: false,
        });
        bridge.send(CoreCommand::SyncServerPropertiesSchema {
            schemas_dir: state.schemas_dir(),
        });

        let mut bg_tasks = Vec::new();

        // 1. 后台 Tokio CoreEvent 消费任务（由 AppStore 长期持有）
        bg_tasks.push(cx.spawn(async move |this, cx| {
            while let Ok(event) = event_rx.recv().await {
                let updated = this.update(cx, |store, cx| {
                    store.handle_core_event(event, cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        }));

        // 2. 每 2 秒在后台采集实时物理内存占用
        bg_tasks.push(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let fresh = cx
                    .background_executor()
                    .spawn(async { hatchy_core::system::query_system_memory() })
                    .await;
                let updated = this.update(cx, |store, cx| {
                    store.apply_live_system_memory(fresh, cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        }));

        // 3. 更新自举启动反馈
        if startup_notice.updated_from.is_some() || startup_notice.update_failed.is_some() {
            let updated_from = startup_notice.updated_from.clone();
            let update_failed = startup_notice.update_failed.clone();
            bg_tasks.push(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(350))
                    .await;
                let _ = this.update(cx, |store, cx| {
                    if let Some(old_ver) = updated_from {
                        let cur_ver = env!("CARGO_PKG_VERSION");
                        let msg = format!("已成功更新至 Hatchy v{cur_ver}（原 v{old_ver}）");
                        store.state.push_log(false, format!("[Updater/INFO] {msg}"));
                        store.show_toast(msg, cx);
                    } else if let Some(reason) = update_failed {
                        store.state.push_log(
                            true,
                            format!("[Updater/ERROR] 自动更新失败已回滚：{reason}"),
                        );
                        let ui_err = brief_ui_error(
                            &reason,
                            "自动更新失败，已保留原版本，请查看日志或手动下载",
                        );
                        store.show_toast(ui_err, cx);
                    }
                });
            }));
        }

        // 4. 拖放文件冷启动自动解析整合包
        if !startup_notice.open_paths.is_empty() {
            let open_paths = startup_notice.open_paths.clone();
            bg_tasks.push(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let _ = this.update(cx, |store, cx| {
                    store.handle_external_modpack_paths(&open_paths, cx);
                });
            }));
        }

        // 5. 启动时后台静默检查一次更新
        if state.config.auto_check_update {
            bg_tasks.push(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let _ = this.update(cx, |store, cx| {
                    store.check_for_app_update(false, cx);
                });
            }));
        }

        Self {
            bridge,
            download,
            multiplayer,
            wardrobe,
            servers,
            state,
            font_family,
            toast_seq: 0,
            log_append_epoch: 0,
            memory_refresh_epoch: 0,
            versions_revision: 0,
            local_mod_updates_version_dir: None,
            mod_update_check_seq: 0,
            local_mod_meta_cache: std::collections::HashMap::new(),
            local_mod_meta_inflight: std::collections::HashSet::new(),
            _bg_tasks: bg_tasks,
            _toast_task: None,
            _dialog_task: None,
            wallpaper_job_seq: 0,
            _wallpaper_task: None,
            _wallpaper_save_task: None,
        }
    }

    /// 获取开服根目录（用户自定义优先，否则默认 `./servers`）。
    pub fn server_root(&self) -> anyhow::Result<PathBuf> {
        self.state
            .config
            .server_root
            .clone()
            .map(Ok)
            .unwrap_or_else(server::default_root)
    }

    /// 当前配置的下载镜像对应的 `MirrorSource`。
    pub fn server_mirror(&self) -> MirrorSource {
        match self.state.config.download_mirror {
            DownloadMirror::Bmclapi => MirrorSource::Bmclapi,
            _ => MirrorSource::Official,
        }
    }

    /// 浏览并设置一键开服总根目录（文件对话框任务托管于 `AppStore`）。
    pub fn choose_server_root(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("选择服务器总根目录")),
        });
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |store, cx| {
                    let srv_busy = {
                        let srv = store.servers.read(cx);
                        srv.busy() || srv.is_installing()
                    };
                    if srv_busy {
                        store.servers.update(cx, |srv, cx| {
                            srv.set_error("请先停止正在运行的实例并等待安装完成", cx);
                        });
                        return;
                    }
                    let mut config = store.state.config.clone();
                    config.server_root = Some(path);
                    match config.save(&store.state.data_dir.join("config.toml")) {
                        Ok(()) => {
                            store.state.config = config;
                            let root = store.server_root();
                            store.servers.update(cx, |srv, cx| {
                                srv.clear_error(cx);
                                srv.refresh_servers(root, cx);
                            });
                            store.show_toast("服务器总根目录已更新", cx);
                        }
                        Err(e) => {
                            store
                                .servers
                                .update(cx, |srv, cx| srv.set_error(e.to_string(), cx));
                        }
                    }
                });
            }
        }));
    }

    /// 重置一键开服总根目录为默认路径。
    pub fn reset_server_root(&mut self, cx: &mut Context<Self>) -> anyhow::Result<()> {
        let srv_busy = {
            let srv = self.servers.read(cx);
            srv.busy() || srv.is_installing()
        };
        anyhow::ensure!(!srv_busy, "请先停止正在运行的实例并等待安装完成");
        let mut config = self.state.config.clone();
        config.server_root = None;
        config.save(&self.state.data_dir.join("config.toml"))?;
        self.state.config = config;
        let root = self.server_root();
        self.servers.update(cx, |srv, cx| {
            srv.clear_error(cx);
            srv.refresh_servers(root, cx);
        });
        self.show_toast("已重置为默认服务器目录", cx);
        Ok(())
    }

    /// 切换「服务端就绪后自动开启 EasyTier 联机」开关。
    pub fn toggle_server_auto_share(&mut self, cx: &mut Context<Self>) {
        let mut config = self.state.config.clone();
        config.server_auto_share = !config.server_auto_share;
        if let Err(e) = config.save(&self.state.data_dir.join("config.toml")) {
            self.servers.update(cx, |srv, cx| {
                srv.set_error(format!("保存设置失败：{e}"), cx);
            });
        } else {
            self.state.config = config;
            cx.notify();
        }
    }

    /// 托盘「完全退出」前安全通知游戏、服务端与联机会话退出。
    pub fn prepare_quit(&mut self, cx: &mut Context<Self>) -> (bool, bool) {
        let mut need_wait_game = self.servers.update(cx, |srv, _| srv.stop_all());
        let mut need_wait_mp = false;
        match &self.state.launch_state {
            HatchLaunchState::Running { pid, version_name } => {
                let pid = *pid;
                let version_name = version_name.clone();
                self.state.launch_state = HatchLaunchState::Stopping { pid, version_name };
                self.bridge.send(CoreCommand::StopGame);
                need_wait_game = true;
                cx.notify();
            }
            HatchLaunchState::Stopping { .. } => {
                need_wait_game = true;
            }
            HatchLaunchState::Launching { .. } | HatchLaunchState::Idle => {}
        }
        if self.multiplayer.read(cx).active_room.is_some() {
            self.bridge.send(CoreCommand::LeaveMultiplayerRoom);
            need_wait_mp = true;
        }
        (need_wait_game, need_wait_mp)
    }

    /// 返回游戏、联机与服务端进程是否均已安全结束。
    pub fn is_quit_ready(&self, cx: &gpui_kit::App) -> bool {
        let game_busy = matches!(
            self.state.launch_state,
            HatchLaunchState::Running { .. } | HatchLaunchState::Stopping { .. }
        );
        let mp_busy = self.multiplayer.read(cx).active_room.is_some();
        let srv_busy = self.servers.read(cx).busy();
        !game_busy && !mp_busy && !srv_busy
    }

    fn apply_live_system_memory(&mut self, fresh: SystemMemoryInfo, cx: &mut Context<Self>) {
        let changed = self.state.system_memory.total_mb != fresh.total_mb
            || self.state.system_memory.used_mb != fresh.used_mb;
        if !changed {
            return;
        }
        self.state.system_memory = fresh;
        self.memory_refresh_epoch = self.memory_refresh_epoch.wrapping_add(1);
        cx.notify();
    }

    // ========================================================================
    // 后台 CoreEvent 统一路由分发
    // ========================================================================

    fn handle_core_event(&mut self, event: CoreEvent, cx: &mut Context<Self>) {
        match event {
            CoreEvent::Server(path, srv_ev) => {
                let auto_share = self.state.config.server_auto_share;
                let max_players = self.state.config.mp_default_max_players;
                let signaling_url = self.state.config.mp_signaling_url.clone();
                let runtime_dir = self.state.runtimes_dir();
                let became_ready = self
                    .servers
                    .update(cx, |srv, cx| srv.on_server_event(path.clone(), srv_ev, cx));
                if became_ready && auto_share {
                    let _ = self.servers.update(cx, |srv, cx| {
                        let inst = srv.items.iter().find(|i| i.path == path).cloned();
                        let (room_name, password, extra_ports) = if let Some(inst) = inst {
                            (
                                inst.name,
                                inst.settings
                                    .easytier_password
                                    .filter(|s| !s.trim().is_empty()),
                                inst.settings.easytier_extra_ports,
                            )
                        } else {
                            ("Minecraft Server".to_string(), None, Vec::new())
                        };
                        srv.share_server(
                            &path,
                            room_name,
                            password,
                            extra_ports,
                            max_players,
                            signaling_url,
                            runtime_dir,
                            cx,
                        )
                    });
                }
            }
            CoreEvent::ServerInstallProgress(progress) => {
                self.servers.update(cx, |srv, cx| {
                    srv.on_server_install_progress(progress, cx);
                });
            }
            CoreEvent::ServerInstallCancelled => {
                self.servers.update(cx, |srv, cx| {
                    srv.on_server_install_cancelled(cx);
                });
                self.show_toast("已取消服务端下载安装", cx);
            }
            CoreEvent::ServerInstalled(result) => {
                let root = self.server_root();
                let ok = result.is_ok();
                let err_msg = result.as_ref().err().cloned();
                self.servers.update(cx, |srv, cx| {
                    srv.on_server_installed(result, root, cx);
                });
                if ok {
                    self.show_toast("新服务器安装完成，可在服务器列表中启动", cx);
                } else if let Some(err) = err_msg {
                    self.show_toast(brief_ui_error(&err, "服务器安装失败，请查看错误详情"), cx);
                }
            }
            CoreEvent::ServerCoreVersionsLoaded {
                request_id,
                mc_version,
                core,
                versions,
            } => {
                self.servers.update(cx, |srv, cx| {
                    srv.on_core_versions_loaded(request_id, mc_version, core, versions, cx);
                });
            }
            CoreEvent::ServerCoreVersionsFailed {
                request_id,
                mc_version,
                core,
                error,
            } => {
                self.servers.update(cx, |srv, cx| {
                    srv.on_core_versions_failed(request_id, mc_version, core, error, cx);
                });
            }
            CoreEvent::JavaDiscovered(list) => {
                if let Some(first) = list.first() {
                    self.state.push_log(
                        false,
                        format!(
                            "[Hatchy/INFO] 扫描到 {} 个本机 Java，首选：{}",
                            list.len(),
                            first.display_label()
                        ),
                    );
                } else {
                    self.state
                        .push_log(true, "[Hatchy/WARN] 本机未检测到可用 Java 运行时");
                }
                self.state.java_installations = list;
                cx.notify();
            }
            CoreEvent::JavaProbed(res) => match res {
                Ok(info) => {
                    let path = info.path.clone();
                    let label = info.display_label();
                    if !self.state.java_installations.iter().any(|j| j.path == path) {
                        self.state.java_installations.insert(0, info);
                    }
                    self.state.config.default_java_path = Some(path);
                    self.state.save_config();
                    self.show_toast(format!("已验证并指定 Java：{label}"), cx);
                }
                Err(err) => {
                    self.state
                        .push_log(true, format!("[Java/WARN] 探测 Java 失败：{err}"));
                    self.show_toast(
                        brief_ui_error(&err, "所选文件不是有效的 Java 可执行文件"),
                        cx,
                    );
                }
            },
            CoreEvent::VersionJavaProbed(res) => match res {
                Ok(info) => {
                    let path = info.path.clone();
                    let label = info.display_label();
                    if !self.state.java_installations.iter().any(|j| j.path == path) {
                        self.state.java_installations.insert(0, info);
                    }
                    cx.emit(AppStoreSignal::VersionJavaProbed(path));
                    self.show_toast(format!("已为当前版本独立指定 Java：{label}"), cx);
                }
                Err(err) => {
                    self.state
                        .push_log(true, format!("[Java/WARN] 探测 Java 失败：{err}"));
                    self.show_toast(
                        brief_ui_error(&err, "所选文件不是有效的 Java 可执行文件"),
                        cx,
                    );
                }
            },
            CoreEvent::VersionIntegrityChecked {
                version_name,
                result,
            } => {
                self.state.verifying_integrity = false;
                match result {
                    Ok((downloaded, skipped, natives)) => {
                        let msg = if downloaded == 0 {
                            format!(
                                "「{version_name}」文件完整无缺（已校验 {skipped} 个文件，Natives {natives} 个）"
                            )
                        } else {
                            format!(
                                "「{version_name}」校验补全完成：补下 {downloaded} 个缺失/损坏文件，跳过 {skipped} 个完整文件"
                            )
                        };
                        self.state
                            .push_log(false, format!("[Integrity/INFO] {msg}"));
                        self.show_toast(msg, cx);
                    }
                    Err(err) => {
                        self.state.push_log(
                            true,
                            format!("[Integrity/ERROR] 「{version_name}」完整性校验失败：{err}"),
                        );
                        self.show_toast(
                            brief_ui_error(&err, "完整性校验失败，请检查网络或磁盘权限"),
                            cx,
                        );
                    }
                }
            }
            CoreEvent::GameDirScanned { game_dir, versions } => {
                if !self.state.config.game_dirs.contains(&game_dir) {
                    return;
                }
                let count = versions.len();
                self.state
                    .versions_by_dir
                    .insert(game_dir.clone(), versions);
                if self.state.config.active_game_dir.as_ref() == Some(&game_dir) {
                    self.state.push_log(
                        false,
                        format!(
                            "[Hatchy/INFO] 目录 {} 扫描完成，共发现 {count} 个版本",
                            game_dir.display()
                        ),
                    );
                }
                if self.state.reconcile_active_version() {
                    self.state.save_config();
                }
                self.versions_revision = self.versions_revision.wrapping_add(1);
                cx.notify();
            }
            CoreEvent::ManifestLoaded(manifest) => {
                self.state.push_log(
                    false,
                    format!(
                        "[Hatchy/INFO] 版本清单加载完成：共 {} 个版本，最新正式版 {}",
                        manifest.versions.len(),
                        manifest.latest.release
                    ),
                );
                self.download
                    .update(cx, |dl, cx| dl.on_manifest_loaded(manifest, cx));
                cx.emit(AppStoreSignal::ManifestUpdated);
                if self.state.modpack_import_modal.is_some() {
                    cx.emit(AppStoreSignal::ModpackModalOpened);
                }
                cx.notify();
            }
            CoreEvent::ManifestFailed(err) => {
                self.state
                    .push_log(true, format!("[Hatchy/WARN] 拉取版本清单失败：{err}"));
                self.download
                    .update(cx, |dl, cx| dl.on_manifest_failed(&err, cx));
                cx.notify();
            }
            CoreEvent::LoaderVersionsLoaded {
                mc_version,
                loader_kind,
                versions,
            } => {
                if let Some(modal) = &mut self.state.modpack_import_modal
                    && modal.selected_mc_version.as_deref() == Some(mc_version.as_str())
                    && modal.selected_loader_kind == loader_kind
                {
                    modal.loading_loaders = false;
                    modal.loader_error = None;
                    if modal.selected_loader_version.is_none() {
                        modal.selected_loader_version = versions
                            .iter()
                            .find(|v| v.stable)
                            .or_else(|| versions.first())
                            .map(|v| v.version.clone());
                    }
                    modal.available_loaders = versions.clone();
                    cx.emit(AppStoreSignal::ModpackLoaderListUpdated);
                }
                self.download.update(cx, |dl, cx| {
                    dl.on_loader_versions_loaded(&mc_version, loader_kind, versions, cx);
                });
                cx.notify();
            }
            CoreEvent::LoaderVersionsFailed {
                mc_version,
                loader_kind,
                error,
            } => {
                let ui_err = brief_ui_error(&error, "加载器版本获取失败，请稍后重试");
                if let Some(modal) = &mut self.state.modpack_import_modal
                    && modal.selected_mc_version.as_deref() == Some(mc_version.as_str())
                    && modal.selected_loader_kind == loader_kind
                {
                    modal.loading_loaders = false;
                    modal.loader_error = Some(ui_err.clone());
                }
                self.download.update(cx, |dl, cx| {
                    dl.on_loader_versions_failed(&mc_version, loader_kind, ui_err, cx);
                });
                self.state.push_log(
                    true,
                    format!(
                        "[Loader/WARN] 获取 {} ({mc_version}) 版本失败：{error}",
                        loader_kind.display_name()
                    ),
                );
                cx.notify();
            }
            CoreEvent::DownloadUpdated(snapshot) => {
                self.download
                    .update(cx, |dl, cx| dl.on_download_updated(snapshot, cx));
            }
            CoreEvent::LocalModpackInspected { pack_path, result } => {
                self.state.inspecting_modpack_path = None;
                match result {
                    Ok(preview) => {
                        let mirror = self.state.config.download_mirror;
                        let need_manifest = {
                            let dl = self.download.read(cx);
                            dl.version_manifest.is_none() && !dl.manifest_loading
                        };
                        if need_manifest {
                            self.download
                                .update(cx, |dl, cx| dl.refresh_version_manifest(mirror, cx));
                        }
                        self.open_modpack_import_modal(pack_path, preview, cx);
                    }
                    Err(err) => {
                        self.state.push_log(
                            true,
                            format!(
                                "[Modpack/ERROR] 解析整合包 {} 失败：{err}",
                                pack_path.display()
                            ),
                        );
                        self.show_toast(
                            brief_ui_error(&err, "未能解析该整合包文件，请检查压缩包结构"),
                            cx,
                        );
                    }
                }
            }
            CoreEvent::InstallCompleted {
                game_dir,
                instance_name,
                downloaded_files,
                skipped_files,
                restricted_mods,
                warnings,
            } => {
                let restricted_count = restricted_mods.len();
                self.download.update(cx, |dl, cx| {
                    dl.on_install_completed(
                        &game_dir,
                        &instance_name,
                        restricted_mods,
                        warnings,
                        cx,
                    );
                });
                self.state.config.active_version_game_dir = Some(game_dir);
                self.state.config.active_version_name = Some(instance_name.clone());
                self.state.save_config();
                self.state.push_log(
                    false,
                    format!(
                        "[Hatchy/INFO] 实例「{instance_name}」安装完成（下载 {downloaded_files} / 跳过 {skipped_files} / 受限 Mod {restricted_count}）"
                    ),
                );
                let toast_msg = if restricted_count > 0 {
                    format!(
                        "「{instance_name}」导入完成，另有 {restricted_count} 个受限 Mod 需在下载中心手动补齐"
                    )
                } else {
                    format!("实例「{instance_name}」安装完成！")
                };
                self.show_toast(toast_msg, cx);
            }
            CoreEvent::InstallCancelled { instance_name } => {
                self.download
                    .update(cx, |dl, cx| dl.on_install_cancelled(&instance_name, cx));
                self.state.push_log(
                    false,
                    format!("[Hatchy/INFO] 用户已取消下载安装：{instance_name}"),
                );
                self.show_toast(format!("已取消下载「{instance_name}」"), cx);
            }
            CoreEvent::InstallFailed {
                instance_name,
                error,
            } => {
                let ui_err = brief_ui_error(&error, "安装失败，请检查网络或磁盘权限后重试");
                self.download
                    .update(cx, |dl, cx| dl.on_install_failed(ui_err.clone(), cx));
                self.state.push_log(
                    true,
                    format!("[Hatchy/ERROR] 安装「{instance_name}」失败：{error}"),
                );
                self.show_toast(format!("安装「{instance_name}」失败：{ui_err}"), cx);
            }
            CoreEvent::ModrinthSearchLoaded {
                request_id,
                project_type,
                hits,
                total_hits,
                append,
            } => {
                self.download.update(cx, |dl, cx| {
                    dl.on_modrinth_search_loaded(
                        request_id,
                        project_type,
                        hits,
                        total_hits,
                        append,
                        cx,
                    );
                });
            }
            CoreEvent::ModrinthSearchFailed {
                request_id,
                project_type,
                error,
                append,
            } => {
                self.state.push_log(
                    true,
                    if append {
                        format!("[Modrinth/WARN] 加载下一页失败：{error}")
                    } else {
                        format!("[Modrinth/WARN] 检索失败：{error}")
                    },
                );
                self.download.update(cx, |dl, cx| {
                    dl.on_modrinth_search_failed(request_id, project_type, &error, append, cx);
                });
            }
            CoreEvent::ModrinthProjectVersionsLoaded {
                project_id,
                request_id,
                versions,
                append,
                loaded_batches,
                total_batches,
                finished,
            } => {
                self.download.update(cx, |dl, cx| {
                    dl.on_modrinth_versions_loaded(
                        &project_id,
                        request_id,
                        versions,
                        append,
                        loaded_batches,
                        total_batches,
                        finished,
                        cx,
                    );
                });
            }
            CoreEvent::ModrinthProjectVersionsFailed {
                project_id,
                request_id,
                error,
                append,
            } => {
                self.state.push_log(
                    true,
                    format!("[Modrinth/WARN] 拉取项目版本列表失败：{error}"),
                );
                self.download.update(cx, |dl, cx| {
                    dl.on_modrinth_versions_failed(&project_id, request_id, &error, append, cx);
                });
            }
            CoreEvent::JavaDownloadProgress {
                major,
                stage,
                percent,
            } => {
                self.state.java_download = Some(JavaDownloadProgress {
                    major,
                    stage,
                    percent,
                });
                cx.notify();
            }
            CoreEvent::JavaDownloadCompleted(res) => {
                self.state.java_download = None;
                match res {
                    Ok(info) => {
                        let label = info.display_label();
                        if !self
                            .state
                            .java_installations
                            .iter()
                            .any(|j| j.path == info.path)
                        {
                            self.state.java_installations.insert(0, info);
                        }
                        self.state.push_log(
                            false,
                            format!("[Java/INFO] Adoptium 自动下载安装完成：{label}"),
                        );
                        self.show_toast(format!("已自动安装并识别 {label}"), cx);
                    }
                    Err(err) => {
                        self.state.push_log(
                            true,
                            format!("[Java/ERROR] 自动下载 Adoptium JRE 失败：{err}"),
                        );
                        self.show_toast(brief_ui_error(&err, "自动下载 Java 失败，请稍后重试"), cx);
                    }
                }
            }
            CoreEvent::JavaDownloadCancelled => {
                self.state.java_download = None;
                self.state.push_log(
                    false,
                    "[Java/INFO] 已取消 Adoptium JRE 下载任务".to_string(),
                );
                self.show_toast("已取消 Java 下载", cx);
            }
            CoreEvent::AdoptiumReleasesLoaded(catalog) => {
                if self.state.adoptium_releases != catalog {
                    self.state.adoptium_releases = catalog;
                    cx.emit(AppStoreSignal::AdoptiumReleasesUpdated);
                    cx.notify();
                }
            }
            CoreEvent::ModrinthModInstalled { title, files } => {
                let count = files.len();
                self.state.push_log(
                    false,
                    format!(
                        "[Modrinth/INFO] 已下载模组「{title}」（共 {count} 个文件）：{}",
                        files.join(", ")
                    ),
                );
                for dir in &self.state.config.game_dirs {
                    self.bridge.send(CoreCommand::ScanGameDir {
                        game_dir: dir.clone(),
                    });
                }
                let toast_msg = if count == 1 {
                    format!("已下载：{}", files[0])
                } else {
                    format!("已下载「{title}」（共 {count} 个文件）")
                };
                self.show_toast(toast_msg, cx);
            }
            CoreEvent::ModrinthModFailed { title, error } => {
                self.state.push_log(
                    true,
                    format!("[Modrinth/ERROR] 下载「{title}」失败：{error}"),
                );
                self.show_toast(
                    brief_ui_error(&error, &format!("下载「{title}」失败，请稍后重试")),
                    cx,
                );
            }
            CoreEvent::LocalModMetadataLoaded { metadata } => {
                let mut remote_icon_urls = Vec::new();
                for (path, meta) in metadata {
                    self.local_mod_meta_inflight.remove(&path);
                    if meta.icon_path.is_none()
                        && let Some(url) = meta
                            .remote_icon_url
                            .as_deref()
                            .map(str::trim)
                            .filter(|u| !u.is_empty())
                    {
                        remote_icon_urls.push(url.to_string());
                    }
                    self.local_mod_meta_cache.insert(path, meta);
                }
                if !remote_icon_urls.is_empty() {
                    self.download
                        .update(cx, |dl, _| dl.enqueue_remote_icons(remote_icon_urls));
                }
                cx.notify();
            }
            CoreEvent::LocalModUpdatesBatch {
                request_id,
                version_dir,
                updates,
                checked_done,
                total,
            } => {
                if request_id != self.mod_update_check_seq {
                    return;
                }
                self.local_mod_updates_version_dir = Some(version_dir);
                self.state.mod_update_check_progress = Some((checked_done, total));
                if !updates.is_empty() {
                    let remote_icon_urls: Vec<String> = updates
                        .values()
                        .filter_map(|info| info.icon_url.clone())
                        .collect();
                    if !remote_icon_urls.is_empty() {
                        self.download
                            .update(cx, |dl, _| dl.enqueue_remote_icons(remote_icon_urls));
                    }
                    self.state.local_mod_updates.extend(updates);
                }
                cx.notify();
            }
            CoreEvent::LocalModUpdatesFinished {
                request_id,
                version_dir,
                error,
            } => {
                if request_id != self.mod_update_check_seq {
                    return;
                }
                self.state.checking_mod_updates = false;
                self.state.mod_update_check_progress = None;
                match error {
                    None => {
                        self.local_mod_updates_version_dir = Some(version_dir);
                        let map = &self.state.local_mod_updates;
                        let recognized = map.len();
                        let updatable = map.values().filter(|info| info.has_update()).count();
                        let mr_count = map
                            .values()
                            .filter(|info| info.source == ModUpdateSource::Modrinth)
                            .count();
                        let cf_count = map
                            .values()
                            .filter(|info| info.source == ModUpdateSource::CurseForge)
                            .count();
                        let source_detail = match (mr_count, cf_count) {
                            (m, c) if m > 0 && c > 0 => {
                                format!("（Modrinth {m} · CurseForge {c}）")
                            }
                            (m, 0) if m > 0 => "（Modrinth）".to_string(),
                            (0, c) if c > 0 => "（CurseForge）".to_string(),
                            _ => String::new(),
                        };
                        let msg = if recognized == 0 {
                            "未在 Modrinth / CurseForge 匹配到当前目录中的 Mod 文件".to_string()
                        } else if updatable == 0 {
                            format!("已识别 {recognized} 个模组{source_detail}，全部均为最新版本")
                        } else {
                            format!(
                                "已识别 {recognized} 个模组{source_detail}，发现 {updatable} 个可更新版本"
                            )
                        };
                        self.state.push_log(false, format!("[Mods/INFO] {msg}"));
                        self.show_toast(msg, cx);
                    }
                    Some(err) => {
                        self.state
                            .push_log(true, format!("[Mods/WARN] 检查本地 Mod 更新失败：{err}"));
                        self.show_toast(brief_ui_error(&err, "检查 Mod 更新失败，请稍后重试"), cx);
                    }
                }
            }
            CoreEvent::LocalModsUpdated {
                version_dir,
                updated_count,
                failed,
                ..
            } => {
                self.state.updating_local_mods = false;
                if self.local_mod_updates_version_dir.as_ref() == Some(&version_dir) {
                    self.state.local_mod_updates.clear();
                }
                self.versions_revision = self.versions_revision.wrapping_add(1);
                if failed.is_empty() {
                    let msg = format!("成功更新 {updated_count} 个本地 Mod（已保留原启停状态）");
                    self.state.push_log(false, format!("[Modrinth/INFO] {msg}"));
                    self.show_toast(msg, cx);
                } else {
                    let msg = format!(
                        "更新完成：成功 {updated_count} 个，失败 {} 个（{}）",
                        failed.len(),
                        failed[0]
                    );
                    self.state.push_log(true, format!("[Modrinth/WARN] {msg}"));
                    self.show_toast(msg, cx);
                }
            }
            CoreEvent::MsAuthBrowserReady(info) => {
                let url = info.authorize_url.clone();
                let port = info.callback_port;
                self.state.ms_login_state = MicrosoftLoginState::WaitingBrowser(info);
                self.open_external_url(&url, cx);
                self.state.push_log(
                    false,
                    format!(
                        "[Auth/INFO] 本地微软回调监听已就绪 (127.0.0.1:{port})，已打开浏览器等待授权"
                    ),
                );
                self.show_toast("已打开浏览器，请在网页中完成微软授权", cx);
            }
            CoreEvent::MsAuthExchanging => {
                self.state.ms_login_state = MicrosoftLoginState::Exchanging;
                self.state.push_log(
                    false,
                    "[Auth/INFO] 已收到微软浏览器授权回调，正在换取令牌并拉取 Minecraft 档案..."
                        .to_string(),
                );
                cx.notify();
            }
            CoreEvent::MsAuthCancelled => {
                if !matches!(self.state.ms_login_state, MicrosoftLoginState::Idle) {
                    self.state.ms_login_state = MicrosoftLoginState::Idle;
                    cx.notify();
                }
            }
            CoreEvent::MsAuthSucceeded {
                account,
                expires_at,
                skin_url,
                profile,
                silent,
            } => {
                let username = account.username.clone();
                let uuid = account.uuid.clone();
                let prev_avatar = self
                    .state
                    .account_store
                    .accounts
                    .iter()
                    .find(|a| a.uuid == uuid)
                    .and_then(|a| a.avatar_path.clone());

                self.state.ms_refresh_inflight.remove(&uuid);
                self.state.live_microsoft_sessions.insert(
                    uuid.clone(),
                    LiveMicrosoftSession {
                        account,
                        expires_at,
                        cached_profile: Some(profile),
                        profile_fetched_at: unix_now_secs(),
                    },
                );

                self.state.account_store.upsert(
                    StoredAccount {
                        id: uuid.clone(),
                        username: username.clone(),
                        uuid: uuid.clone(),
                        kind: StoredAccountKind::Microsoft,
                        skin_url,
                        avatar_path: prev_avatar,
                        auth_server_url: None,
                        auth_server_name: None,
                    },
                    !silent,
                );
                self.state.save_accounts();
                self.state.ms_login_state = MicrosoftLoginState::Idle;

                // 仅当挂起的衣柜操作属于刚刚续期成功的这个微软账号时才消费并继续执行（避免多账号串号）
                let pending_wardrobe = self.wardrobe.update(cx, |w, _| {
                    if w.pending_action
                        .as_ref()
                        .is_some_and(|act| act.uuid() == uuid)
                    {
                        w.pending_action.take()
                    } else {
                        None
                    }
                });
                if let Some(pending) = pending_wardrobe {
                    self.dispatch_wardrobe_action(pending, cx);
                }

                if silent {
                    self.state.push_log(
                        false,
                        format!("[Auth/INFO] 微软正版账号「{username}」已自动静默续期"),
                    );
                    if self.state.pending_launch_after_refresh {
                        self.state.pending_launch_after_refresh = false;
                        self.launch_current_version_now(cx);
                        return;
                    }
                    cx.notify();
                } else {
                    self.state.account_modal_tab = AccountModalTab::List;
                    self.state.push_log(
                        false,
                        format!("[Auth/INFO] 微软正版登录成功：{username}（凭据已存入系统钥匙串）"),
                    );
                    self.show_toast(format!("欢迎回来，正版玩家 {username}！"), cx);
                }
            }
            CoreEvent::MsAvatarUpdated { uuid, avatar_path } => {
                if let Some(acc) = self
                    .state
                    .account_store
                    .accounts
                    .iter_mut()
                    .find(|a| a.uuid == uuid)
                {
                    let name = acc.username.clone();
                    acc.avatar_path = Some(avatar_path);
                    self.state.save_accounts();
                    self.state.push_log(
                        false,
                        format!("[Auth/INFO] 已更新正版玩家「{name}」头像缓存"),
                    );
                    cx.notify();
                }
            }
            CoreEvent::MsAvatarFailed { uuid, error } => {
                let label = self
                    .state
                    .account_store
                    .accounts
                    .iter()
                    .find(|a| a.uuid == uuid)
                    .map(|a| a.username.clone())
                    .unwrap_or(uuid);
                self.state.push_log(
                    true,
                    format!("[Auth/WARN] 拉取正版玩家「{label}」头像失败：{error}"),
                );
                cx.notify();
            }
            CoreEvent::MsAuthFailed {
                account_uuid,
                silent,
                error,
            } => {
                if let Some(ref failed_uuid) = account_uuid {
                    self.state.ms_refresh_inflight.remove(failed_uuid);
                } else {
                    self.state.ms_refresh_inflight.clear();
                }
                let ui_err = brief_ui_error(&error, "正版登录状态已过期，请重新登录微软账号");
                if silent {
                    self.state
                        .push_log(true, format!("[Auth/WARN] 微软自动静默续期失败：{error}"));
                    self.wardrobe.update(cx, |w, cx| {
                        w.on_silent_refresh_failed(account_uuid.as_deref(), ui_err.clone(), cx);
                    });
                    let matches_active = account_uuid.as_deref().is_none_or(|u| {
                        self.state.active_account().is_some_and(|acc| acc.uuid == u)
                    });
                    if self.state.pending_launch_after_refresh && matches_active {
                        self.state.pending_launch_after_refresh = false;
                        self.state.launch_state = HatchLaunchState::Idle;
                        self.show_toast(ui_err, cx);
                    } else {
                        cx.notify();
                    }
                } else {
                    self.state.ms_login_state = MicrosoftLoginState::Error(ui_err.clone());
                    self.state
                        .push_log(true, format!("[Auth/ERROR] 微软正版登录失败：{error}"));
                    self.show_toast(ui_err, cx);
                }
            }
            CoreEvent::ProxyTested(res) => {
                self.state.testing_proxy = false;
                match res {
                    Ok(ms) => {
                        self.state.push_log(
                            false,
                            format!("[Network/INFO] 代理/网络连通性测试成功（延迟 {ms} ms）"),
                        );
                        self.show_toast(format!("网络连通正常！Modrinth API 响应 {ms} ms"), cx);
                    }
                    Err(err) => {
                        self.state
                            .push_log(true, format!("[Network/WARN] 网络连通性测试失败：{err}"));
                        self.show_toast(
                            brief_ui_error(&err, "网络连通性测试失败，请检查代理配置"),
                            cx,
                        );
                    }
                }
            }
            CoreEvent::YggdrasilChooseProfile(session) => {
                self.state.yggdrasil_login_state = YggdrasilLoginState::ChooseProfile(session);
                self.show_toast("皮肤站登录成功，请选择要添加的游戏角色", cx);
            }
            CoreEvent::YggdrasilAuthSucceeded {
                account,
                account_id,
                api_root,
                server_name,
                silent,
            } => {
                let username = account.username.clone();
                let uuid = account.uuid.clone();
                self.state
                    .live_yggdrasil_sessions
                    .insert(account_id.clone(), account);
                self.state.account_store.upsert(
                    StoredAccount {
                        id: account_id,
                        username: username.clone(),
                        uuid,
                        kind: StoredAccountKind::AuthlibInjector,
                        skin_url: None,
                        avatar_path: None,
                        auth_server_url: Some(api_root),
                        auth_server_name: Some(server_name.clone()),
                    },
                    !silent,
                );
                self.state.save_accounts();
                self.state.yggdrasil_login_state = YggdrasilLoginState::Idle;

                if silent {
                    self.state.push_log(
                        false,
                        format!(
                            "[Auth/INFO] 外置皮肤站账号「{username}」（{server_name}）令牌已就绪"
                        ),
                    );
                    if self.state.pending_launch_after_refresh {
                        self.state.pending_launch_after_refresh = false;
                        self.launch_current_version_now(cx);
                        return;
                    }
                    cx.notify();
                } else {
                    self.state.account_modal_tab = AccountModalTab::List;
                    self.state.push_log(
                        false,
                        format!(
                            "[Auth/INFO] 外置皮肤站登录成功：{username}（{server_name}，令牌已存入系统钥匙串）"
                        ),
                    );
                    self.show_toast(
                        format!("欢迎回来，外置玩家 {username}（{server_name}）！"),
                        cx,
                    );
                }
            }
            CoreEvent::YggdrasilAuthFailed { silent, error } => {
                let ui_err = brief_ui_error(&error, "外置账号认证失败，请检查账号或皮肤站地址");
                if silent {
                    self.state.push_log(
                        true,
                        format!("[Auth/WARN] 外置皮肤站静默校验/刷新失败：{error}"),
                    );
                    if self.state.pending_launch_after_refresh {
                        self.state.pending_launch_after_refresh = false;
                        self.state.launch_state = HatchLaunchState::Idle;
                        self.show_toast(ui_err, cx);
                    } else {
                        cx.notify();
                    }
                } else {
                    self.state.yggdrasil_login_state = YggdrasilLoginState::Error(ui_err.clone());
                    self.state
                        .push_log(true, format!("[Auth/ERROR] 外置皮肤站登录失败：{error}"));
                    self.show_toast(ui_err, cx);
                }
            }
            CoreEvent::CurseForgeSearchLoaded {
                request_id,
                hits,
                total_count,
                append,
            } => {
                self.download.update(cx, |dl, cx| {
                    dl.on_curseforge_search_loaded(request_id, hits, total_count, append, cx);
                });
            }
            CoreEvent::CurseForgeSearchFailed {
                request_id,
                error,
                append,
            } => {
                self.state.push_log(
                    true,
                    if append {
                        format!("[CurseForge/WARN] 加载下一页模组失败：{error}")
                    } else {
                        format!("[CurseForge/WARN] 模组检索失败：{error}")
                    },
                );
                self.download.update(cx, |dl, cx| {
                    dl.on_curseforge_search_failed(request_id, &error, append, cx);
                });
            }
            CoreEvent::CurseForgeFilesLoaded {
                mod_id,
                request_id,
                files,
                total_count,
                append,
                finished,
            } => {
                self.download.update(cx, |dl, cx| {
                    dl.on_curseforge_files_loaded(
                        mod_id,
                        request_id,
                        files,
                        total_count,
                        append,
                        finished,
                        cx,
                    );
                });
            }
            CoreEvent::CurseForgeFilesFailed {
                mod_id,
                request_id,
                error,
                append,
            } => {
                self.state.push_log(
                    true,
                    format!("[CurseForge/WARN] 拉取模组文件列表失败：{error}"),
                );
                self.download.update(cx, |dl, cx| {
                    dl.on_curseforge_files_failed(mod_id, request_id, &error, append, cx);
                });
            }
            CoreEvent::RemoteIconCached { url, path } => {
                self.download
                    .update(cx, |dl, cx| dl.on_remote_icon_cached(url, path, cx));
            }
            CoreEvent::ModDependenciesMetaLoaded {
                source,
                request_id,
                items,
            } => {
                self.download.update(cx, |dl, cx| {
                    dl.on_mod_dependencies_meta_loaded(source, request_id, items, cx);
                });
            }
            CoreEvent::ServerPropertiesSchemaLoaded {
                catalog,
                from_network,
            } => {
                let count = catalog.properties.len();
                let updated = catalog.updated_at.clone();
                self.servers.update(cx, |srv, cx| {
                    srv.on_properties_schema_loaded(catalog, cx);
                });
                if from_network {
                    self.state.push_log(
                        false,
                        format!(
                            "[ServerSchema/INFO] 服务器配置 Schema 已远程热更新（{count} 项 · {updated}）"
                        ),
                    );
                }
            }
            CoreEvent::McmodDatabaseLoaded {
                db,
                from_network,
                manual,
            } => {
                let mods = db.mod_count();
                let packs = db.modpack_count();
                self.state.mcmod_db = Some(db);
                self.state.mcmod_error = None;
                if from_network || !manual {
                    self.state.mcmod_syncing = false;
                }
                self.state.push_log(
                    false,
                    format!(
                        "[MCMod/INFO] MC 百科词库{}（{mods} 个模组 / {packs} 个整合包）",
                        if from_network {
                            "已联网更新"
                        } else {
                            "已从本地缓存加载"
                        }
                    ),
                );
                if manual {
                    self.show_toast(
                        format!("MC 百科词库已更新（{mods} 个模组 / {packs} 个整合包）"),
                        cx,
                    );
                } else {
                    cx.notify();
                }
            }
            CoreEvent::McmodDatabaseFailed { error, manual } => {
                let ui_err = brief_ui_error(&error, "MC 百科词库更新失败，请稍后重试");
                self.state.mcmod_syncing = false;
                self.state.mcmod_error = Some(ui_err.clone());
                self.state
                    .push_log(true, format!("[MCMod/WARN] 同步 MC 百科词库失败：{error}"));
                if manual {
                    self.show_toast(ui_err, cx);
                } else {
                    cx.notify();
                }
            }
            CoreEvent::LaunchStageChanged { stage, progress } => {
                self.state.push_log(false, format!("[Launch/INFO] {stage}"));
                self.state.launch_state = HatchLaunchState::Launching { stage, progress };
                cx.notify();
            }
            CoreEvent::GameStarted {
                pid,
                mc_dir,
                version_name,
                account_uuid,
                account_name,
                started_at,
            } => {
                self.state.last_crash_diagnosis = None;
                self.state.launch_state = HatchLaunchState::Running {
                    pid,
                    version_name: version_name.clone(),
                };
                let (mc_version, loader_label) = self
                    .state
                    .versions_by_dir
                    .get(&mc_dir)
                    .and_then(|list| list.iter().find(|v| v.name == version_name))
                    .map(|v| (v.mc_version.clone(), v.loader_display()))
                    .unwrap_or_else(|| (String::new(), String::new()));
                match self
                    .state
                    .playtime_repo()
                    .begin_session(&NewPlaytimeSession {
                        game_dir: &mc_dir,
                        version_name: &version_name,
                        mc_version: &mc_version,
                        loader_label: &loader_label,
                        account_uuid: &account_uuid,
                        account_name: &account_name,
                        started_at,
                    }) {
                    Ok(session_id) => {
                        self.state.active_playtime_session_id = Some(session_id);
                        self.state.active_playtime_started = Some(std::time::Instant::now());
                        self.refresh_playtime_dashboard_silent(PlaytimeRange::Last30Days);
                    }
                    Err(err) => {
                        self.state.push_log(
                            true,
                            format!("[Playtime/WARN] 写入 SQLite 游玩会话失败：{err}"),
                        );
                    }
                }
                self.state.push_log(
                    false,
                    format!("[Hatchy/INFO] 破壳成功！{version_name} 已拉起 (PID {pid})"),
                );
                self.show_toast(format!("破壳成功！已拉起 {version_name}"), cx);
            }
            CoreEvent::GamePlaytimeTick { elapsed_secs } => {
                if let Some(session_id) = self.state.active_playtime_session_id {
                    if let Err(err) = self.state.playtime_repo().checkpoint_session(
                        session_id,
                        unix_now_secs(),
                        elapsed_secs,
                    ) {
                        self.state.push_log(
                            true,
                            format!("[Playtime/WARN] 游玩时长心跳写入 SQLite 失败：{err}"),
                        );
                    } else {
                        cx.notify();
                    }
                }
            }
            CoreEvent::GameLogLine { is_stderr, line } => {
                self.state.push_log(is_stderr, line);
                self.log_append_epoch = self.log_append_epoch.wrapping_add(1);
                cx.notify();
            }
            CoreEvent::GameExited {
                exit_code,
                elapsed_secs,
                user_stopped,
            } => {
                self.state.launch_state = HatchLaunchState::Idle;
                self.download
                    .update(cx, |dl, cx| dl.clear_active_download_on_game_stop(cx));
                self.state.active_playtime_started = None;
                let recorded_exit_code = if user_stopped && exit_code != Some(0) {
                    None
                } else {
                    exit_code
                };
                if let Some(session_id) = self.state.active_playtime_session_id.take() {
                    if let Err(err) = self.state.playtime_repo().finish_session(
                        session_id,
                        unix_now_secs(),
                        elapsed_secs,
                        recorded_exit_code,
                    ) {
                        self.state.push_log(
                            true,
                            format!("[Playtime/WARN] 封口 SQLite 游玩会话失败：{err}"),
                        );
                    }
                }
                if user_stopped {
                    self.state.last_crash_diagnosis = None;
                    self.state.push_log(
                        false,
                        format!("[Hatchy/INFO] 已手动停止游戏进程 (exit code: {exit_code:?})"),
                    );
                    self.show_toast("已停止游戏", cx);
                } else {
                    match exit_code {
                        Some(0) => {
                            self.state.last_crash_diagnosis = None;
                            self.state
                                .push_log(false, "[Hatchy/INFO] 游戏进程已正常退出 (exit code: 0)");
                            self.show_toast("游戏进程已正常结束", cx);
                        }
                        code => {
                            self.state.push_log(
                                true,
                                format!("[Hatchy/ERROR] 游戏进程异常退出 (exit code: {code:?})"),
                            );
                            let recent_lines: Vec<String> = self
                                .state
                                .logs
                                .iter()
                                .rev()
                                .take(300)
                                .map(|e| e.line.clone())
                                .collect::<Vec<_>>()
                                .into_iter()
                                .rev()
                                .collect();
                            let diag = diagnose_crash(code, &recent_lines);
                            let toast_msg = match &diag {
                                Some(d) => {
                                    format!("崩溃诊断：{}（前往「运行日志」查看修复建议）", d.title)
                                }
                                None => "游戏进程异常退出，请前往「运行日志」查看详情".to_string(),
                            };
                            self.state.last_crash_diagnosis = diag;
                            self.show_toast(toast_msg, cx);
                        }
                    }
                }
            }
            CoreEvent::LaunchFailed(err) => {
                self.state.launch_state = HatchLaunchState::Idle;
                self.download
                    .update(cx, |dl, cx| dl.clear_active_download_on_game_stop(cx));
                self.state
                    .push_log(true, format!("[Hatchy/ERROR] 启动失败：{err}"));
                self.show_toast(
                    brief_ui_error(&err, "游戏启动失败，请检查 Java 或版本完整性"),
                    cx,
                );
            }
            CoreEvent::WardrobeProfileLoaded {
                request_id,
                uuid,
                profile,
                skin_texture,
                skin_png_bytes,
                cape_texture,
                cape_previews,
                notice,
                texture_warning,
            } => {
                if let Some(active_skin) = profile.active_skin()
                    && let Some(acc) = self
                        .state
                        .account_store
                        .accounts
                        .iter_mut()
                        .find(|a| a.uuid == uuid)
                {
                    acc.skin_url = Some(active_skin.url.clone());
                    self.state.save_accounts();
                }
                if let Some(live) = self.state.live_microsoft_sessions.get_mut(&uuid) {
                    live.cached_profile = Some(profile.clone());
                    live.profile_fetched_at = unix_now_secs();
                }
                let is_active_account = self
                    .state
                    .active_account()
                    .is_some_and(|acc| acc.uuid == uuid);
                if !is_active_account {
                    return;
                }
                let accepted = self.wardrobe.update(cx, |w, cx| {
                    w.on_profile_loaded(
                        request_id,
                        uuid,
                        profile,
                        skin_texture,
                        skin_png_bytes,
                        cape_texture,
                        cape_previews,
                        texture_warning.clone(),
                        cx,
                    )
                });
                if !accepted {
                    return;
                }
                if let Some(warn_msg) = texture_warning {
                    self.state
                        .push_log(true, format!("[Wardrobe/WARN] {warn_msg}"));
                }
                if let Some(msg) = notice {
                    self.state.push_log(false, format!("[Wardrobe/INFO] {msg}"));
                    self.show_toast(msg, cx);
                } else {
                    cx.notify();
                }
            }
            CoreEvent::WardrobeCapePreviewsUpdated {
                request_id,
                uuid,
                cape_previews,
                failed_count,
            } => {
                if self
                    .state
                    .active_account()
                    .is_none_or(|acc| acc.uuid != uuid)
                {
                    return;
                }
                self.wardrobe.update(cx, |w, cx| {
                    w.on_cape_previews_updated(request_id, &uuid, cape_previews, failed_count, cx);
                });
                if failed_count > 0 {
                    self.state.push_log(
                        true,
                        format!(
                            "[Wardrobe/WARN] 后台有 {failed_count} 款披风预览图拉取失败，可刷新重试"
                        ),
                    );
                }
            }
            CoreEvent::WardrobeActionFailed {
                request_id,
                uuid,
                error,
                is_unauthorized,
            } => {
                if self
                    .state
                    .active_account()
                    .is_none_or(|acc| acc.uuid != uuid)
                {
                    return;
                }
                // 收到 HTTP 401 且本次操作尚未自动续期重试过时：清除失效会话，触发一次静默续期并自动重放
                if is_unauthorized {
                    let retry_action = self.wardrobe.update(cx, |w, _| {
                        if request_id != w.active_request_id {
                            return None;
                        }
                        if let Some(act) = w.inflight_action.take()
                            && !act.retried_after_401()
                            && act.uuid() == uuid
                        {
                            return Some(act.into_retried_after_401());
                        }
                        None
                    });
                    if let Some(action) = retry_action {
                        self.state.live_microsoft_sessions.remove(&uuid);
                        self.state.push_log(
                            true,
                            "[Wardrobe/WARN] 正版访问令牌已提前失效 (HTTP 401)，正在自动静默续期并重试...".to_string(),
                        );
                        self.dispatch_wardrobe_action(action, cx);
                        return;
                    }
                }
                let ui_err = brief_ui_error(&error, "皮肤或披风同步失败，请稍后重试");
                let accepted = self.wardrobe.update(cx, |w, cx| {
                    w.on_action_failed(request_id, ui_err.clone(), cx)
                });
                if !accepted {
                    return;
                }
                self.state
                    .push_log(true, format!("[Wardrobe/ERROR] 皮肤/披风操作失败：{error}"));
                self.show_toast(ui_err, cx);
            }
            CoreEvent::AppUpdateChecked { manual, update } => {
                let now = unix_now_secs();
                self.state.config.last_update_check_at = Some(now);
                self.state.save_config();
                match update {
                    Some(info) => {
                        let is_skipped = !manual
                            && self
                                .state
                                .config
                                .skipped_update_version
                                .as_deref()
                                .is_some_and(|s| {
                                    normalize_version_str(s).eq_ignore_ascii_case(&info.version)
                                });
                        if is_skipped {
                            self.state.app_update_state = AppUpdateState::Idle;
                            self.state.push_log(
                                false,
                                format!("[Updater/INFO] 已跳过新版本 v{}", info.version),
                            );
                            cx.notify();
                        } else {
                            let ver = info.version.clone();
                            self.state.app_update_state = AppUpdateState::Available(info);
                            self.state.push_log(
                                false,
                                format!("[Updater/INFO] 检测到新版本 Hatchy v{ver}"),
                            );
                            if manual {
                                self.state.update_modal_open = true;
                                cx.notify();
                            } else {
                                self.show_toast(
                                    format!("发现 Hatchy 新版本 v{ver}，可点击标题栏更新提示查看"),
                                    cx,
                                );
                            }
                        }
                    }
                    None => {
                        self.state.app_update_state = AppUpdateState::UpToDate { checked_at: now };
                        if manual {
                            self.show_toast(
                                format!(
                                    "当前版本 Hatchy v{} 已是最新版本",
                                    env!("CARGO_PKG_VERSION")
                                ),
                                cx,
                            );
                        } else {
                            cx.notify();
                        }
                    }
                }
            }
            CoreEvent::AppUpdateCheckFailed { manual, error } => {
                self.state
                    .push_log(true, format!("[Updater/ERROR] 检查更新失败：{error}"));
                let ui_err = brief_ui_error(&error, "检查更新失败，请检查网络或代理设置");
                if manual {
                    let prev_update = self.state.app_update_state.available_update().cloned();
                    self.state.app_update_state = AppUpdateState::Error {
                        message: ui_err.clone(),
                        last_update: prev_update,
                    };
                    self.show_toast(ui_err, cx);
                } else {
                    if matches!(self.state.app_update_state, AppUpdateState::Checking { .. }) {
                        self.state.app_update_state = AppUpdateState::Idle;
                    }
                    cx.notify();
                }
            }
            CoreEvent::AppUpdateDownloadProgress { version, progress } => {
                if let AppUpdateState::Downloading {
                    update,
                    downloaded,
                    total,
                    speed_bps,
                    stage,
                } = &mut self.state.app_update_state
                    && update.version == version
                {
                    *downloaded = progress.downloaded;
                    *total = progress.total;
                    *speed_bps = progress.speed_bps;
                    *stage = progress.stage;
                    cx.notify();
                }
            }
            CoreEvent::AppUpdateReady {
                update,
                stage_dir,
                stage_exe,
            } => {
                let ver = update.version.clone();
                self.state.app_update_state = AppUpdateState::ReadyToInstall {
                    update,
                    stage_dir,
                    stage_exe,
                };
                self.state.push_log(
                    false,
                    format!("[Updater/INFO] Hatchy v{ver} 更新包已通过 SHA-256 校验并解压就绪"),
                );
                let game_active = !matches!(self.state.launch_state, HatchLaunchState::Idle);
                let bg_download_active = self.download.read(cx).is_installing_busy()
                    || self.state.java_download.is_some();
                if game_active {
                    self.show_toast(
                        format!("Hatchy v{ver} 更新包已就绪，请退出游戏后再点击重启更新"),
                        cx,
                    );
                } else if bg_download_active {
                    self.show_toast(
                        format!("Hatchy v{ver} 更新包已就绪，请等待当前下载完成后再重启更新"),
                        cx,
                    );
                } else {
                    self.restart_and_apply_update(cx);
                }
            }
            CoreEvent::AppUpdateDownloadCancelled { update } => {
                let ver = update.version.clone();
                self.state.app_update_state = AppUpdateState::Available(update);
                self.state
                    .push_log(false, format!("[Updater/INFO] 已取消下载 Hatchy v{ver}"));
                self.show_toast("已取消更新包下载", cx);
            }
            CoreEvent::AppUpdateDownloadFailed { update, error } => {
                self.state.push_log(
                    true,
                    format!("[Updater/ERROR] 下载或校验更新包失败：{error}"),
                );
                let ui_err = brief_ui_error(&error, "下载或校验更新包失败，请稍后重试");
                self.state.app_update_state = AppUpdateState::Error {
                    message: ui_err.clone(),
                    last_update: Some(update),
                };
                self.show_toast(ui_err, cx);
            }
            CoreEvent::LanWorldsUpdated(worlds) => {
                self.multiplayer
                    .update(cx, |mp, cx| mp.on_lan_worlds_updated(worlds, cx));
            }
            CoreEvent::MultiplayerConnected(summary) => {
                let code = summary.room_code.clone();
                self.multiplayer
                    .update(cx, |mp, cx| mp.on_connected(summary, cx));
                self.state.push_log(
                    false,
                    format!("[Multiplayer/INFO] 联机会话已就绪，房间码：{code}"),
                );
                self.show_toast("联机房间已就绪", cx);
            }
            CoreEvent::MultiplayerHostMetricsUpdated(metrics) => {
                self.multiplayer
                    .update(cx, |mp, cx| mp.on_host_metrics_updated(metrics, cx));
            }
            CoreEvent::MultiplayerDisconnected { reason } => {
                let toast_msg = reason.clone();
                if let Some(msg) = &reason {
                    self.state
                        .push_log(true, format!("[Multiplayer/WARN] 联机断开：{msg}"));
                }
                self.multiplayer
                    .update(cx, |mp, cx| mp.on_disconnected(reason, cx));
                match toast_msg {
                    Some(msg) => self.show_toast(msg, cx),
                    None => self.show_toast("已退出联机房间", cx),
                }
            }
            CoreEvent::MultiplayerFailed(err) => {
                self.state
                    .push_log(true, format!("[Multiplayer/ERROR] {err}"));
                self.multiplayer.update(cx, |mp, cx| mp.on_failed(err, cx));
            }
        }
    }

    // ========================================================================
    // 自动更新
    // ========================================================================

    pub fn check_for_app_update(&mut self, manual: bool, cx: &mut Context<Self>) {
        if matches!(
            self.state.app_update_state,
            AppUpdateState::Checking { .. } | AppUpdateState::Downloading { .. }
        ) {
            if manual {
                self.show_toast("当前正在检查或下载更新，请稍候", cx);
            }
            return;
        }
        if manual
            && matches!(
                self.state.app_update_state,
                AppUpdateState::ReadyToInstall { .. }
            )
        {
            self.state.update_modal_open = true;
            cx.notify();
            return;
        }
        self.state.app_update_state = AppUpdateState::Checking { manual };
        self.bridge.send(CoreCommand::CheckAppUpdate {
            manual,
            current_version: env!("CARGO_PKG_VERSION").to_string(),
        });
        cx.notify();
    }

    pub fn toggle_auto_check_update(&mut self, cx: &mut Context<Self>) {
        self.state.config.auto_check_update = !self.state.config.auto_check_update;
        self.state.save_config();
        let enabled = self.state.config.auto_check_update;
        self.show_toast(
            if enabled {
                "已开启启动时自动检查更新"
            } else {
                "已关闭启动时自动检查更新"
            },
            cx,
        );
    }

    pub fn open_update_modal(&mut self, cx: &mut Context<Self>) {
        if self.state.app_update_state.available_update().is_some() {
            self.state.update_modal_open = true;
            cx.notify();
        }
    }

    pub fn close_update_modal(&mut self, cx: &mut Context<Self>) {
        self.state.update_modal_open = false;
        cx.notify();
    }

    pub fn start_app_update_download(&mut self, cx: &mut Context<Self>) {
        let Some(update) = self.state.app_update_state.available_update().cloned() else {
            return;
        };
        if matches!(
            self.state.app_update_state,
            AppUpdateState::Downloading { .. } | AppUpdateState::ReadyToInstall { .. }
        ) {
            return;
        }
        let total = (update.size > 0).then_some(update.size);
        let updates_dir = self.state.updates_dir();
        self.state.app_update_state = AppUpdateState::Downloading {
            update: update.clone(),
            downloaded: 0,
            total,
            speed_bps: 0,
            stage: "正在准备下载更新包...".to_string(),
        };
        self.bridge.send(CoreCommand::DownloadAppUpdate {
            update,
            updates_dir,
        });
        cx.notify();
    }

    pub fn cancel_app_update_download(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.state.app_update_state,
            AppUpdateState::Downloading { .. }
        ) {
            self.bridge.send(CoreCommand::CancelAppUpdate);
            cx.notify();
        }
    }

    pub fn skip_available_update_version(&mut self, cx: &mut Context<Self>) {
        let Some(update) = self.state.app_update_state.available_update().cloned() else {
            return;
        };
        let ver = update.version;
        self.state.config.skipped_update_version = Some(ver.clone());
        self.state.save_config();
        self.state.update_modal_open = false;
        self.state.app_update_state = AppUpdateState::Idle;
        self.show_toast(format!("已跳过 v{ver}，后续可在设置页手动检查更新"), cx);
    }

    pub fn restart_and_apply_update(&mut self, cx: &mut Context<Self>) {
        let AppUpdateState::ReadyToInstall {
            update,
            stage_dir,
            stage_exe,
        } = self.state.app_update_state.clone()
        else {
            return;
        };
        if !matches!(self.state.launch_state, HatchLaunchState::Idle) {
            self.show_toast("更新包已就绪，请退出游戏后再点击重启更新", cx);
            return;
        }
        if self.servers.read(cx).busy() || self.servers.read(cx).is_installing() {
            self.show_toast("请等待服务端安装完成并停止运行中的服务器后再更新", cx);
            return;
        }
        if self.download.read(cx).is_installing_busy() || self.state.java_download.is_some() {
            self.show_toast("当前有正在进行的下载任务，请等待完成后再重启更新", cx);
            return;
        }
        match spawn_self_updater(&stage_dir, &stage_exe, env!("CARGO_PKG_VERSION")) {
            Ok(()) => {
                info!(
                    target_version = %update.version,
                    "自举更新器已启动，正在关闭旧版主窗口..."
                );
                cx.quit();
            }
            Err(err) => {
                self.state
                    .push_log(true, format!("[Updater/ERROR] 启动自举更新失败：{err:#}"));
                let ui_err = brief_ui_error(
                    &err.to_string(),
                    "当前目录无写入权限或无法拉起更新程序，请手动下载替换",
                );
                self.show_toast(ui_err, cx);
            }
        }
    }

    // ========================================================================
    // 账号管理
    // ========================================================================

    pub fn open_account_modal(&mut self, tab: AccountModalTab, cx: &mut Context<Self>) {
        self.state.account_modal_open = true;
        self.state.account_modal_tab = tab;
        cx.notify();
    }

    pub fn close_account_modal(&mut self, cx: &mut Context<Self>) {
        self.state.account_modal_open = false;
        cx.notify();
    }

    pub fn set_account_modal_tab(&mut self, tab: AccountModalTab, cx: &mut Context<Self>) {
        self.state.account_modal_tab = tab;
        cx.notify();
    }

    pub fn select_account(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(acc) = self
            .state
            .account_store
            .accounts
            .iter()
            .find(|a| a.id == id)
        {
            let name = acc.username.clone();
            let kind = acc.kind;
            let uuid = acc.uuid.clone();
            let api_root = acc.auth_server_url.clone();
            let server_name = acc
                .auth_server_name
                .clone()
                .unwrap_or_else(|| "外置皮肤站".to_string());
            self.state.account_store.active_account_id = Some(id.to_string());
            self.state.save_accounts();
            self.wardrobe
                .update(cx, |w, cx| w.reset_for_account_switch(cx));

            if kind == StoredAccountKind::Microsoft && !self.state.has_valid_ms_token(&uuid) {
                self.request_ms_silent_refresh(uuid);
            } else if kind == StoredAccountKind::AuthlibInjector
                && !self.state.live_yggdrasil_sessions.contains_key(id)
                && let Some(root) = api_root
            {
                self.bridge.send(CoreCommand::SilentRefreshYggdrasil {
                    account_id: id.to_string(),
                    username: name.clone(),
                    uuid,
                    api_root: root,
                    server_name,
                });
            }
            cx.emit(AppStoreSignal::ActiveAccountChanged { kind });
            self.show_toast(format!("已切换当前账号：{name}"), cx);
        }
    }

    pub fn reorder_account(
        &mut self,
        dragged_id: &str,
        target_index: usize,
        cx: &mut Context<Self>,
    ) {
        if self.state.account_store.reorder(dragged_id, target_index) {
            self.state.save_accounts();
            cx.notify();
        }
    }

    pub fn remove_account(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.state.account_store.accounts.len() <= 1 {
            self.show_toast("至少需要保留一个账号，无法全部删除", cx);
            return;
        }
        if let Some(removed) = self.state.account_store.remove(id) {
            self.state.save_accounts();
            self.state.live_microsoft_sessions.remove(&removed.uuid);
            self.state.live_yggdrasil_sessions.remove(&removed.id);
            if removed.kind == StoredAccountKind::Microsoft {
                self.bridge.send(CoreCommand::DeleteMicrosoftCredential {
                    account_uuid: removed.uuid,
                });
            } else if removed.kind == StoredAccountKind::AuthlibInjector {
                self.bridge.send(CoreCommand::DeleteYggdrasilCredential {
                    account_id: removed.id,
                });
            }
            self.show_toast(format!("已移除账号：{}", removed.username), cx);
        }
    }

    pub fn add_offline_account_by_name(
        &mut self,
        username: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let username = username.trim().to_string();
        if username.is_empty() {
            self.show_toast("请输入有效的离线玩家名", cx);
            return false;
        }
        let uuid = offline_uuid(&username);
        self.state.account_store.upsert(
            StoredAccount {
                id: format!("offline-{uuid}"),
                username: username.clone(),
                uuid,
                kind: StoredAccountKind::Offline,
                skin_url: None,
                avatar_path: None,
                auth_server_url: None,
                auth_server_name: None,
            },
            true,
        );
        self.state.save_accounts();
        self.state.account_modal_tab = AccountModalTab::List;
        self.show_toast(format!("已添加并切换至离线账号：{username}"), cx);
        true
    }

    pub fn start_microsoft_login(&mut self, cx: &mut Context<Self>) {
        self.state.ms_login_state = MicrosoftLoginState::Starting;
        self.bridge.send(CoreCommand::StartMicrosoftLogin {
            avatars_dir: self.state.avatars_dir(),
        });
        cx.notify();
    }

    pub fn cancel_microsoft_login(&mut self, cx: &mut Context<Self>) {
        self.bridge.send(CoreCommand::CancelMicrosoftLogin);
        self.state.ms_login_state = MicrosoftLoginState::Idle;
        self.state
            .push_log(false, "[Auth/INFO] 已取消微软正版浏览器登录".to_string());
        self.show_toast("已取消微软正版登录", cx);
    }

    pub fn start_yggdrasil_login_creds(
        &mut self,
        server_url: String,
        username: String,
        password: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let server_url = server_url.trim().to_string();
        let username = username.trim().to_string();
        if server_url.is_empty() || username.is_empty() || password.is_empty() {
            self.show_toast("请完整填写皮肤站地址、账号与密码", cx);
            return false;
        }
        self.state.yggdrasil_login_state = YggdrasilLoginState::Authenticating;
        self.bridge.send(CoreCommand::AuthenticateYggdrasil {
            server_url,
            username,
            password,
        });
        cx.notify();
        true
    }

    pub fn select_yggdrasil_profile(
        &mut self,
        session: YggdrasilAuthSession,
        profile: YggdrasilProfile,
        cx: &mut Context<Self>,
    ) {
        self.state.yggdrasil_login_state = YggdrasilLoginState::Authenticating;
        self.bridge
            .send(CoreCommand::SelectYggdrasilProfile { session, profile });
        cx.notify();
    }

    // ========================================================================
    // 多游戏目录与版本管理操作
    // ========================================================================

    pub fn rescan_active_game_dir(&mut self, cx: &mut Context<Self>) {
        if let Some(dir) = &self.state.config.active_game_dir {
            self.bridge.send(CoreCommand::ScanGameDir {
                game_dir: dir.clone(),
            });
            self.show_toast("正在重新扫描游戏目录 versions/ ...", cx);
        } else {
            self.prompt_empty_game_dir(PendingGameDirAction::SetupOnly, cx);
        }
    }

    pub fn prompt_empty_game_dir(&mut self, action: PendingGameDirAction, cx: &mut Context<Self>) {
        self.state.last_empty_dir_action = Some(action.clone());
        self.state.empty_game_dir_prompt = Some(action);
        cx.notify();
    }

    pub fn dismiss_empty_game_dir_prompt(&mut self, cx: &mut Context<Self>) {
        self.state.empty_game_dir_prompt = None;
        cx.notify();
    }

    pub fn confirm_prompt_create_default_game_dir(&mut self, cx: &mut Context<Self>) {
        let pending = self.state.empty_game_dir_prompt.take();
        match self.state.ensure_active_game_dir_for_download() {
            Ok(dir) => {
                self.state.push_log(
                    false,
                    format!(
                        "[Hatchy/INFO] 已创建并激活系统默认游戏目录：{}",
                        dir.display()
                    ),
                );
                self.bridge.send(CoreCommand::ScanGameDir {
                    game_dir: dir.clone(),
                });
                if let Some(action) = pending {
                    self.resume_pending_game_dir_action(action, dir, cx);
                } else {
                    self.show_toast(format!("已创建并激活默认目录：{}", dir.display()), cx);
                }
            }
            Err(err) => self.show_toast(err, cx),
        }
    }

    pub fn confirm_prompt_browse_game_dir(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("选择目录")),
        });
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                let _ = this.update(cx, |store, cx| {
                    let pending = store.state.empty_game_dir_prompt.take();
                    store.add_and_activate_game_dir(selected.clone(), cx);
                    if let Some(action) = pending {
                        store.resume_pending_game_dir_action(action, selected, cx);
                    }
                });
            }
        }));
    }

    fn resume_pending_game_dir_action(
        &mut self,
        action: PendingGameDirAction,
        game_dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let mirror = self.state.config.download_mirror;
        let concurrency = self.state.config.download_concurrency;
        match action {
            PendingGameDirAction::StartWizardInstall {
                mc_version,
                loader_kind,
                loader_version,
                instance_name,
            } => {
                self.download.update(cx, |dl, cx| {
                    dl.start_wizard_install(
                        game_dir,
                        mc_version,
                        loader_kind,
                        loader_version,
                        instance_name.clone(),
                        mirror,
                        concurrency,
                        cx,
                    );
                });
                cx.emit(AppStoreSignal::NavigateToDownload);
                self.show_toast(format!("开始下载安装「{instance_name}」"), cx);
            }
            PendingGameDirAction::InstallModrinthModpack { project_id, title } => {
                self.download.update(cx, |dl, cx| {
                    dl.start_modrinth_modpack_install(
                        game_dir,
                        project_id,
                        title.clone(),
                        mirror,
                        concurrency,
                        cx,
                    );
                });
                cx.emit(AppStoreSignal::NavigateToDownload);
                self.show_toast(format!("开始一键导入 Modrinth 整合包「{title}」"), cx);
            }
            PendingGameDirAction::InstallModrinthModpackVersion { version, title } => {
                self.download.update(cx, |dl, cx| {
                    dl.start_modrinth_modpack_version_install(
                        game_dir,
                        version,
                        title.clone(),
                        mirror,
                        concurrency,
                        cx,
                    );
                });
                cx.emit(AppStoreSignal::NavigateToDownload);
                self.show_toast(format!("开始导入整合包「{title}」"), cx);
            }
            PendingGameDirAction::ImportLocalMrpack { mrpack_path } => {
                self.execute_local_mrpack_in_dir(game_dir, mrpack_path, cx);
            }
            PendingGameDirAction::SetupOnly => {
                self.show_toast(format!("已就绪游戏目录：{}", game_dir.display()), cx);
            }
        }
    }

    pub fn browse_add_game_dir(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("选择目录")),
        });
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                let _ = this.update(cx, |store, cx| {
                    store.add_and_activate_game_dir(selected, cx);
                });
            }
        }));
    }

    pub fn add_and_activate_game_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if !self.state.config.game_dirs.contains(&dir) {
            self.state.config.game_dirs.push(dir.clone());
        }
        self.state.config.active_game_dir = Some(dir.clone());
        self.state.save_config();
        self.bridge.send(CoreCommand::ScanGameDir {
            game_dir: dir.clone(),
        });
        self.show_toast(format!("已添加并浏览游戏目录：{}", dir.display()), cx);
    }

    pub fn switch_active_game_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if self.state.config.active_game_dir.as_ref() == Some(&dir) {
            return;
        }
        self.state.config.active_game_dir = Some(dir.clone());
        self.state.save_config();
        self.bridge.send(CoreCommand::ScanGameDir {
            game_dir: dir.clone(),
        });
        self.show_toast(format!("已切换浏览目录：{}", dir.display()), cx);
    }

    pub fn remove_game_dir(&mut self, dir: &Path, cx: &mut Context<Self>) {
        self.state.config.game_dirs.retain(|d| d != dir);
        self.state.versions_by_dir.remove(dir);
        if self.state.config.active_game_dir.as_deref() == Some(dir) {
            self.state.config.active_game_dir = self.state.config.game_dirs.first().cloned();
            if let Some(next_dir) = &self.state.config.active_game_dir {
                self.bridge.send(CoreCommand::ScanGameDir {
                    game_dir: next_dir.clone(),
                });
            }
        }
        self.state.reconcile_active_version();
        self.state.save_config();
        self.versions_revision = self.versions_revision.wrapping_add(1);
        cx.emit(AppStoreSignal::ManagingVersionInvalidated);
        self.show_toast("已从列表移除该游戏目录（不会删除磁盘文件）", cx);
    }

    pub fn select_version(&mut self, game_dir: PathBuf, name: &str, cx: &mut Context<Self>) {
        if self.state.version_exists(&game_dir, name) {
            self.state.config.active_version_game_dir = Some(game_dir);
            self.state.config.active_version_name = Some(name.to_string());
            self.state.save_config();
            self.show_toast(format!("当前活动版本已切换为：{name}"), cx);
        }
    }

    pub fn browse_version_java_executable(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("选择文件")),
        });
        let bridge = self.bridge.clone();
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                bridge.send(CoreCommand::ProbeVersionJavaPath(selected));
                let _ = this.update(cx, |store, cx| {
                    store.show_toast("正在校验所选独立 Java 可执行文件...", cx);
                });
            }
        }));
    }

    pub fn rename_version(
        &mut self,
        game_dir: &Path,
        old_name: &str,
        new_raw: &str,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        match rename_version_instance(game_dir, old_name, new_raw) {
            Ok(new_name) => {
                if self.state.config.active_version_game_dir.as_deref() == Some(game_dir)
                    && self.state.config.active_version_name.as_deref() == Some(old_name)
                {
                    self.state.config.active_version_name = Some(new_name.clone());
                    self.state.save_config();
                }
                let refreshed = scan_game_dir_versions(game_dir);
                self.state
                    .versions_by_dir
                    .insert(game_dir.to_path_buf(), refreshed);
                self.versions_revision = self.versions_revision.wrapping_add(1);
                self.bridge.send(CoreCommand::ScanGameDir {
                    game_dir: game_dir.to_path_buf(),
                });
                self.show_toast(format!("版本已重命名为：{new_name}"), cx);
                Some(new_name)
            }
            Err(err) => {
                self.show_error_toast("重命名失败，请检查名称或文件占用", err, cx);
                None
            }
        }
    }

    pub fn verify_version_integrity(
        &mut self,
        game_dir: PathBuf,
        version_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.state.verifying_integrity || self.download.read(cx).is_installing_busy() {
            self.show_toast("当前已有下载或校验任务进行中，请稍候", cx);
            return;
        }
        self.state.verifying_integrity = true;
        self.bridge.send(CoreCommand::VerifyVersionIntegrity {
            game_dir,
            version_name: version_name.clone(),
            mirror: self.state.config.download_mirror,
            concurrency: self.state.config.download_concurrency,
        });
        self.show_toast(
            format!("开始校验「{version_name}」核心与资源文件完整性..."),
            cx,
        );
    }

    pub fn delete_version(
        &mut self,
        game_dir: &Path,
        version_name: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        match delete_version_instance(game_dir, version_name) {
            Ok(()) => {
                let refreshed = scan_game_dir_versions(game_dir);
                self.state
                    .versions_by_dir
                    .insert(game_dir.to_path_buf(), refreshed);
                self.state.reconcile_active_version();
                self.state.save_config();
                self.versions_revision = self.versions_revision.wrapping_add(1);
                self.bridge.send(CoreCommand::ScanGameDir {
                    game_dir: game_dir.to_path_buf(),
                });
                self.show_toast(format!("已永久删除版本「{version_name}」"), cx);
                true
            }
            Err(err) => {
                self.show_error_toast("删除版本失败，请关闭占用程序后重试", err, cx);
                false
            }
        }
    }

    pub fn toggle_local_mod(
        &mut self,
        game_dir: &Path,
        mod_path: &Path,
        cx: &mut Context<Self>,
    ) -> bool {
        match toggle_mod_enabled(mod_path) {
            Ok(new_path) => {
                // 启停重命名时同步迁移本地元数据与更新缓存键，避免图标与 MC 百科按钮闪烁
                if let Some(meta) = self.local_mod_meta_cache.remove(mod_path) {
                    self.local_mod_meta_cache.insert(new_path.clone(), meta);
                }
                if let Some(mut upd) = self.state.local_mod_updates.remove(mod_path) {
                    upd.file_path = new_path.clone();
                    self.state.local_mod_updates.insert(new_path.clone(), upd);
                }
                let is_now_enabled = new_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".jar"));
                self.versions_revision = self.versions_revision.wrapping_add(1);
                self.bridge.send(CoreCommand::ScanGameDir {
                    game_dir: game_dir.to_path_buf(),
                });
                self.show_toast(
                    if is_now_enabled {
                        "已启用该 Mod"
                    } else {
                        "已禁用该 Mod（重命名为 .jar.disabled）"
                    },
                    cx,
                );
                true
            }
            Err(err) => {
                self.show_error_toast("切换 Mod 状态失败，请检查文件权限", err, cx);
                false
            }
        }
    }

    pub fn delete_local_mod(
        &mut self,
        game_dir: &Path,
        mod_path: &Path,
        cx: &mut Context<Self>,
    ) -> bool {
        match delete_mod(mod_path) {
            Ok(()) => {
                self.local_mod_meta_cache.remove(mod_path);
                self.local_mod_meta_inflight.remove(mod_path);
                self.state.local_mod_updates.remove(mod_path);
                self.versions_revision = self.versions_revision.wrapping_add(1);
                self.bridge.send(CoreCommand::ScanGameDir {
                    game_dir: game_dir.to_path_buf(),
                });
                self.show_toast("已删除该 Mod 文件", cx);
                true
            }
            Err(err) => {
                self.show_error_toast("删除 Mod 失败，请检查文件是否被占用", err, cx);
                false
            }
        }
    }

    /// 增量将尚未解析元数据的本地 Mod 路径派发给后台线程提取 `modid`、名称与内置图标。
    pub fn request_local_mod_metadata(&mut self, mods: &[hatchy_core::instance::ModFileEntry]) {
        let mut to_inspect = Vec::new();
        for entry in mods {
            if !self.local_mod_meta_cache.contains_key(&entry.path)
                && self.local_mod_meta_inflight.insert(entry.path.clone())
            {
                to_inspect.push(entry.path.clone());
            }
        }
        if !to_inspect.is_empty() {
            self.bridge.send(CoreCommand::InspectLocalModMetadata {
                paths: to_inspect,
                icon_cache_dir: hatchy_core::instance::default_mod_icon_cache_dir(),
            });
        }
    }

    pub fn check_local_mods_updates(
        &mut self,
        version_dir: PathBuf,
        mods: Vec<hatchy_core::instance::ModFileEntry>,
        mc_version: String,
        loader_kind: LoaderKind,
        cx: &mut Context<Self>,
    ) {
        if self.state.checking_mod_updates {
            self.show_toast("正在检查 Mod 更新，请稍候...", cx);
            return;
        }
        if mods.is_empty() {
            self.show_toast("当前版本 mods/ 目录为空，无需检查", cx);
            return;
        }
        self.mod_update_check_seq = self.mod_update_check_seq.wrapping_add(1);
        let request_id = self.mod_update_check_seq;
        let total = mods.len();
        self.state.checking_mod_updates = true;
        self.state.mod_update_check_progress = Some((0, total));
        self.local_mod_updates_version_dir = Some(version_dir.clone());
        self.state.local_mod_updates.clear();
        self.bridge.send(CoreCommand::CheckLocalModUpdates {
            request_id,
            version_dir,
            mods,
            mc_version,
            loader_kind,
        });
        self.show_toast(
            format!("开始并发流式检查 {total} 个 Mod（Modrinth + CurseForge）..."),
            cx,
        );
    }

    pub fn update_local_mods(
        &mut self,
        game_dir: PathBuf,
        version_dir: PathBuf,
        items: Vec<(PathBuf, ModUpdateTarget)>,
        toast: String,
        cx: &mut Context<Self>,
    ) {
        if self.state.updating_local_mods {
            self.show_toast("已有 Mod 更新任务正在执行，请稍候...", cx);
            return;
        }
        if items.is_empty() {
            self.show_toast("当前没有待更新的 Mod", cx);
            return;
        }
        let rename_with_zh = self.state.config.rename_mod_with_zh_name;
        let mcmod_db = self.state.mcmod_db.clone();
        self.state.updating_local_mods = true;
        self.bridge.send(CoreCommand::UpdateLocalMods {
            game_dir,
            version_dir,
            items,
            rename_with_zh,
            mcmod_db,
        });
        self.show_toast(toast, cx);
    }

    // ========================================================================
    // 跨版本资源 Junction 与全局共享资源策略
    // ========================================================================

    pub fn sync_shared_resource_policy_to_runtime(&self) {
        self.bridge.send(CoreCommand::UpdateSharedResourcePolicy {
            enabled: self.state.config.auto_link_shared_resources,
            shared_dirs: self.state.config.shared_resource_dirs.clone(),
        });
    }

    pub fn link_version_resource_to(
        &mut self,
        game_dir: &Path,
        version_dir: &Path,
        kind: SharedResourceKind,
        target_dir: PathBuf,
        cx: &mut Context<Self>,
    ) -> bool {
        let link_path = version_dir.join(kind.dir_name());
        if let ResourceLinkStatus::LocalDir { entry_count } = inspect_resource_link(&link_path)
            && entry_count > 0
        {
            self.show_toast(
                format!(
                    "「{}」目录内已有 {entry_count} 个项目，暂不允许直接创建链接，请先手动清空或移走后再试",
                    kind.display_zh()
                ),
                cx,
            );
            return false;
        }
        match create_resource_junction(
            &link_path,
            &target_dir,
            ExistingDirStrategy::AbortIfNonEmpty,
        ) {
            Ok(report) => {
                if kind.supports_global_sharing() {
                    let mut cfg = VersionSettings::load_or_default(version_dir);
                    cfg.clear_shared_resource_opt_out(kind.dir_name());
                    let _ = cfg.save(version_dir);
                }
                if kind == SharedResourceKind::Mods
                    && self.local_mod_updates_version_dir.as_deref() == Some(version_dir)
                {
                    self.state.local_mod_updates.clear();
                }
                let refreshed = scan_game_dir_versions(game_dir);
                self.state
                    .versions_by_dir
                    .insert(game_dir.to_path_buf(), refreshed);
                self.versions_revision = self.versions_revision.wrapping_add(1);
                self.bridge.send(CoreCommand::ScanGameDir {
                    game_dir: game_dir.to_path_buf(),
                });
                let msg = format!(
                    "已将「{}」链接至 {}",
                    kind.display_zh(),
                    report.target_path.display()
                );
                self.state.push_log(false, format!("[Junction/INFO] {msg}"));
                self.show_toast(msg, cx);
                true
            }
            Err(err) => {
                self.state.push_log(
                    true,
                    format!("[Junction/ERROR] 链接「{}」失败：{err}", kind.display_zh()),
                );
                self.show_error_toast("链接目录失败，请检查目录权限", err, cx);
                false
            }
        }
    }

    pub fn browse_and_link_version_resource(
        &mut self,
        game_dir: PathBuf,
        version_dir: PathBuf,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("选择目录")),
        });
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected_dir) = paths.into_iter().next()
            {
                let _ = this.update(cx, |store, cx| {
                    store.link_version_resource_to(&game_dir, &version_dir, kind, selected_dir, cx);
                });
            }
        }));
    }

    pub fn unlink_version_resource(
        &mut self,
        game_dir: &Path,
        version_dir: &Path,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) -> bool {
        let link_path = version_dir.join(kind.dir_name());
        match remove_resource_junction(&link_path, true) {
            Ok(()) => {
                if kind.supports_global_sharing() {
                    let mut cfg = VersionSettings::load_or_default(version_dir);
                    cfg.opt_out_shared_resource(kind.dir_name());
                    let _ = cfg.save(version_dir);
                }
                if kind == SharedResourceKind::Mods
                    && self.local_mod_updates_version_dir.as_deref() == Some(version_dir)
                {
                    self.state.local_mod_updates.clear();
                }
                let refreshed = scan_game_dir_versions(game_dir);
                self.state
                    .versions_by_dir
                    .insert(game_dir.to_path_buf(), refreshed);
                self.versions_revision = self.versions_revision.wrapping_add(1);
                self.bridge.send(CoreCommand::ScanGameDir {
                    game_dir: game_dir.to_path_buf(),
                });
                let msg = format!(
                    "已安全解除「{}」的链接（源目录文件完好保留，已恢复独立空目录）",
                    kind.display_zh()
                );
                self.state.push_log(false, format!("[Junction/INFO] {msg}"));
                self.show_toast(msg, cx);
                true
            }
            Err(err) => {
                self.state.push_log(
                    true,
                    format!(
                        "[Junction/ERROR] 解除「{}」链接失败：{err}",
                        kind.display_zh()
                    ),
                );
                self.show_error_toast("解除链接失败，请检查目录权限", err, cx);
                false
            }
        }
    }

    pub fn toggle_auto_link_shared_resources(&mut self, cx: &mut Context<Self>) {
        self.state.config.auto_link_shared_resources =
            !self.state.config.auto_link_shared_resources;
        let enabled = self.state.config.auto_link_shared_resources;
        self.state.save_config();
        self.sync_shared_resource_policy_to_runtime();
        self.show_toast(
            if enabled {
                "已开启：新安装版本与启动时将自动链接已配置的共享资源目录"
            } else {
                "已关闭新版本自动链接（现有已建立的 Junction 链接不受影响）"
            },
            cx,
        );
    }

    pub fn browse_shared_resource_dir(&mut self, kind: SharedResourceKind, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("选择目录")),
        });
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected_dir) = paths.into_iter().next()
            {
                let _ = this.update(cx, |store, cx| {
                    store
                        .state
                        .config
                        .shared_resource_dirs
                        .insert(kind.dir_name().to_string(), selected_dir.clone());
                    store.state.save_config();
                    store.sync_shared_resource_policy_to_runtime();
                    store.show_toast(
                        format!(
                            "已设置「{}」全局共享目录：{}",
                            kind.display_zh(),
                            selected_dir.display()
                        ),
                        cx,
                    );
                });
            }
        }));
    }

    pub fn use_game_dir_as_shared_resource(
        &mut self,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) {
        let Some(base_dir) = self
            .state
            .config
            .active_game_dir
            .clone()
            .or_else(|| self.state.config.game_dirs.first().cloned())
        else {
            self.show_toast("请先在「实例管理」添加一个游戏目录", cx);
            return;
        };
        let target_dir = base_dir.join(kind.dir_name());
        if let Err(err) = std::fs::create_dir_all(&target_dir) {
            self.show_error_toast("创建公共目录失败，请检查磁盘权限", err, cx);
            return;
        }
        self.state
            .config
            .shared_resource_dirs
            .insert(kind.dir_name().to_string(), target_dir.clone());
        self.state.save_config();
        self.sync_shared_resource_policy_to_runtime();
        self.show_toast(
            format!(
                "已将游戏根目录公共文件夹设为「{}」共享源：{}",
                kind.display_zh(),
                target_dir.display()
            ),
            cx,
        );
    }

    pub fn clear_shared_resource_dir(&mut self, kind: SharedResourceKind, cx: &mut Context<Self>) {
        if self
            .state
            .config
            .shared_resource_dirs
            .remove(kind.dir_name())
            .is_some()
        {
            self.state.save_config();
            self.sync_shared_resource_policy_to_runtime();
            self.show_toast(
                format!(
                    "已取消「{}」的全局共享源配置（现有版本链接不受影响）",
                    kind.display_zh()
                ),
                cx,
            );
        }
    }

    // ========================================================================
    // 模组/资源文件另存为与本地整合包导入
    // ========================================================================

    pub fn resolve_default_download_dir(&self, subdir: &str) -> PathBuf {
        if let Some(ver) = self.state.current_version() {
            let dir = ver.version_dir.join(subdir);
            if dir.is_dir() {
                return dir;
            }
            return ver.version_dir.clone();
        }
        if let Some(active_dir) = &self.state.config.active_game_dir {
            return active_dir.clone();
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    pub fn browse_download_modrinth_asset_version(
        &mut self,
        version: ModrinthVersion,
        title: String,
        subdir: &'static str,
        cx: &mut Context<Self>,
    ) {
        let default_dir = self.resolve_default_download_dir(subdir);
        let ver_num = version.version_number.clone();
        let suggested_name = version
            .primary_file()
            .map(|f| f.filename.clone())
            .unwrap_or_else(|| format!("{title}-{ver_num}.zip"));
        let receiver = cx.prompt_for_new_path(&default_dir, Some(&suggested_name));
        let bridge = self.bridge.clone();
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(chosen_path))) = receiver.await {
                let target_dir = chosen_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| default_dir.clone());
                let custom_filename = chosen_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let display_name = custom_filename
                    .clone()
                    .unwrap_or_else(|| suggested_name.clone());
                bridge.send(CoreCommand::InstallModrinthModVersion {
                    version,
                    title: title.clone(),
                    preferred_mc_version: None,
                    preferred_loader: None,
                    selected_dep_project_ids: HashSet::new(),
                    mods_dir: target_dir.clone(),
                    root_zh_name: None,
                    root_custom_filename: custom_filename,
                    mcmod_db_for_deps: None,
                });
                let _ = this.update(cx, |store, cx| {
                    store.show_toast(
                        format!("开始下载「{display_name}」至 {}", target_dir.display()),
                        cx,
                    );
                });
            }
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn browse_download_modrinth_version(
        &mut self,
        version: ModrinthVersion,
        title: String,
        slug: String,
        selected_loader: Option<LoaderKind>,
        group_mc_version: Option<String>,
        filter_mc_version: Option<String>,
        selected_dep_project_ids: HashSet<String>,
        cx: &mut Context<Self>,
    ) {
        let mc_hint = group_mc_version
            .filter(|s| !s.trim().is_empty() && s != UNKNOWN_MC_VERSION_GROUP)
            .or(filter_mc_version);
        let preferred_mc_version = if let Some(mc) = mc_hint {
            version
                .game_versions
                .iter()
                .find(|g| g.eq_ignore_ascii_case(&mc))
                .cloned()
                .or_else(|| version.game_versions.first().cloned())
        } else {
            version.game_versions.first().cloned()
        };
        let has_selected_deps_for_version = !selected_dep_project_ids.is_empty()
            && version.dependencies.iter().any(|dep| {
                let supported = dep.dependency_type.eq_ignore_ascii_case("required")
                    || dep.dependency_type.eq_ignore_ascii_case("optional");
                supported
                    && dep
                        .project_id
                        .as_ref()
                        .is_some_and(|pid| selected_dep_project_ids.contains(pid))
            });
        let ver_num = version.version_number.clone();
        let rename_with_zh = self.state.config.rename_mod_with_zh_name;
        let root_zh_name = if rename_with_zh {
            self.state
                .mcmod_db
                .as_deref()
                .and_then(|db| db.lookup_modrinth_mod(&slug, &title))
                .and_then(|entry| entry.localized_zh_name())
                .map(str::to_string)
        } else {
            None
        };
        let mcmod_db_for_deps = if rename_with_zh {
            self.state.mcmod_db.clone()
        } else {
            None
        };
        let default_dir = self.resolve_default_download_dir("mods");
        let orig_filename = version
            .primary_file()
            .map(|f| f.filename.clone())
            .unwrap_or_else(|| format!("{title}-{ver_num}.jar"));
        let suggested_name = format_mod_filename_with_zh(root_zh_name.as_deref(), &orig_filename);
        let receiver = cx.prompt_for_new_path(&default_dir, Some(&suggested_name));
        let bridge = self.bridge.clone();
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(chosen_path))) = receiver.await {
                let target_dir = chosen_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| default_dir.clone());
                let custom_filename = chosen_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let display_name = custom_filename
                    .clone()
                    .unwrap_or_else(|| suggested_name.clone());
                bridge.send(CoreCommand::InstallModrinthModVersion {
                    version,
                    title: title.clone(),
                    preferred_mc_version,
                    preferred_loader: selected_loader,
                    selected_dep_project_ids,
                    mods_dir: target_dir.clone(),
                    root_zh_name,
                    root_custom_filename: custom_filename,
                    mcmod_db_for_deps,
                });
                let _ = this.update(cx, |store, cx| {
                    let msg = if has_selected_deps_for_version {
                        format!(
                            "开始下载「{display_name}」（含所选前置）至 {}",
                            target_dir.display()
                        )
                    } else {
                        format!("开始下载「{display_name}」至 {}", target_dir.display())
                    };
                    store.show_toast(msg, cx);
                });
            }
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn browse_download_curseforge_file(
        &mut self,
        file: CurseForgeFile,
        title: String,
        slug: String,
        selected_loader: Option<LoaderKind>,
        group_mc_version: Option<String>,
        filter_mc_version: Option<String>,
        selected_dep_mod_ids: HashSet<u64>,
        cx: &mut Context<Self>,
    ) {
        let api_key =
            hatchy_core::platform::runtime_curseforge_fallback_api_key().unwrap_or_default();
        let mc_hint = group_mc_version
            .filter(|s| !s.trim().is_empty() && s != UNKNOWN_MC_VERSION_GROUP)
            .or(filter_mc_version);
        let file_mc_vers = file.mc_versions();
        let preferred_mc_version = if let Some(mc) = mc_hint {
            file_mc_vers
                .iter()
                .find(|g| g.eq_ignore_ascii_case(&mc))
                .cloned()
                .or_else(|| file_mc_vers.first().cloned())
        } else {
            file_mc_vers.first().cloned()
        };
        let has_selected_deps = !selected_dep_mod_ids.is_empty()
            && file.dependencies.iter().any(|dep| {
                (dep.is_required() || dep.is_optional())
                    && selected_dep_mod_ids.contains(&dep.mod_id)
            });
        let rename_with_zh = self.state.config.rename_mod_with_zh_name;
        let zh_name = if rename_with_zh {
            self.state
                .mcmod_db
                .as_deref()
                .and_then(|db| db.lookup_curseforge_mod(&slug, &title))
                .and_then(|entry| entry.localized_zh_name())
                .map(str::to_string)
        } else {
            None
        };
        let mcmod_db_for_deps = if rename_with_zh {
            self.state.mcmod_db.clone()
        } else {
            None
        };
        let default_dir = self.resolve_default_download_dir("mods");
        let orig_filename = if file.file_name.trim().is_empty() {
            format!("{title}-{}.jar", file.id)
        } else {
            file.file_name.clone()
        };
        let suggested_name = format_mod_filename_with_zh(zh_name.as_deref(), &orig_filename);
        let receiver = cx.prompt_for_new_path(&default_dir, Some(&suggested_name));
        let bridge = self.bridge.clone();
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(chosen_path))) = receiver.await {
                let target_dir = chosen_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| default_dir.clone());
                let custom_filename = chosen_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let display_name = custom_filename
                    .clone()
                    .unwrap_or_else(|| suggested_name.clone());
                bridge.send(CoreCommand::DownloadCurseForgeFile {
                    api_key,
                    file,
                    title: title.clone(),
                    preferred_mc_version,
                    preferred_loader: selected_loader,
                    selected_dep_mod_ids,
                    dest_dir: target_dir.clone(),
                    zh_name,
                    custom_filename,
                    mcmod_db_for_deps,
                });
                let _ = this.update(cx, |store, cx| {
                    let msg = if has_selected_deps {
                        format!(
                            "开始下载「{display_name}」（含所选前置）至 {}",
                            target_dir.display()
                        )
                    } else {
                        format!("开始下载「{display_name}」至 {}", target_dir.display())
                    };
                    store.show_toast(msg, cx);
                });
            }
        }));
    }

    /// 后台按需刷新一次 Adoptium 全量可下载 Java 主版本清单。
    pub fn ensure_adoptium_releases_loaded(&mut self) {
        if !self.state.adoptium_releases_fetched {
            self.state.adoptium_releases_fetched = true;
            self.bridge.send(CoreCommand::FetchAdoptiumReleases);
        }
    }

    pub fn download_auto_java(
        &mut self,
        major_version: u32,
        mirror: hatchy_core::java::AdoptiumMirrorSource,
        cx: &mut Context<Self>,
    ) {
        if self.state.java_download.is_some() {
            self.show_toast("当前已有 Java 下载任务进行中，请稍候", cx);
            return;
        }
        let runtimes_dir = self.state.data_dir.join("runtimes");
        self.state.java_download = Some(JavaDownloadProgress {
            major: major_version,
            stage: format!(
                "正在准备从{}下载 Java {major_version}...",
                mirror.display_name()
            ),
            percent: 2,
        });
        self.bridge.send(CoreCommand::DownloadAutoJava {
            major_version,
            mirror,
            runtimes_dir,
        });
        self.show_toast(
            format!("开始从{}下载 Java {major_version}", mirror.display_name()),
            cx,
        );
    }

    /// 取消当前正在进行的 Adoptium JRE 下载任务。
    pub fn cancel_auto_java_download(&mut self, cx: &mut Context<Self>) {
        if self.state.java_download.is_none() {
            return;
        }
        self.bridge.send(CoreCommand::CancelAutoJavaDownload);
        if let Some(prog) = &mut self.state.java_download {
            prog.stage = "正在取消下载...".to_string();
        }
        self.show_toast("正在取消 Java 下载...", cx);
    }

    pub fn modpack_install_blocker(&self, cx: &gpui_kit::App) -> Option<String> {
        if self.state.inspecting_modpack_path.is_some() {
            return Some("正在解析整合包清单，请稍候...".to_string());
        }
        let dl = self.download.read(cx);
        if let Some(snap) = &dl.active_download {
            return Some(format!(
                "当前正在执行「{}」，暂无法安装整合包，请等待当前任务完成",
                snap.instance_name
            ));
        }
        if dl.is_installing_busy() {
            return Some("当前已有安装任务正在准备中，请稍候再试".to_string());
        }
        if self.state.verifying_integrity {
            return Some("当前正在校验游戏文件完整性，请等待校验完成后再安装整合包".to_string());
        }
        if matches!(
            self.state.app_update_state,
            AppUpdateState::Downloading { .. }
        ) {
            return Some("当前正在更新启动器，请等待更新完成后再安装整合包".to_string());
        }
        None
    }

    pub fn handle_external_modpack_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let modpacks: Vec<PathBuf> = paths
            .iter()
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("mrpack") || ext.eq_ignore_ascii_case("zip")
                    })
            })
            .cloned()
            .collect();
        if modpacks.is_empty() {
            self.show_toast("暂仅支持拖入 .mrpack 或 .zip 格式的整合包文件", cx);
            return;
        }
        if let Some(reason) = self.modpack_install_blocker(cx) {
            self.state
                .push_log(false, format!("[Modpack/WARN] 已拦截整合包导入：{reason}"));
            self.show_toast(reason, cx);
            return;
        }
        let extra_count = modpacks.len().saturating_sub(1);
        let target = modpacks.into_iter().next().unwrap();
        if extra_count > 0 {
            self.state.push_log(
                false,
                format!(
                    "[Modpack/INFO] 检测到一次拖入 {} 个整合包，将优先解析「{}」",
                    extra_count + 1,
                    target.display()
                ),
            );
        }
        self.start_import_local_mrpack(target, cx);
    }

    pub fn browse_import_local_mrpack(&mut self, cx: &mut Context<Self>) {
        if let Some(reason) = self.modpack_install_blocker(cx) {
            self.show_toast(reason, cx);
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("选择整合包 (.mrpack / .zip)")),
        });
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                let _ = this.update(cx, |store, cx| {
                    let supported =
                        selected
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| {
                                ext.eq_ignore_ascii_case("mrpack")
                                    || ext.eq_ignore_ascii_case("zip")
                            });
                    if !supported {
                        store.show_toast("暂仅支持导入 .mrpack 或 .zip 格式的整合包文件", cx);
                        return;
                    }
                    store.start_import_local_mrpack(selected, cx);
                });
            }
        }));
    }

    fn start_import_local_mrpack(&mut self, mrpack_path: PathBuf, cx: &mut Context<Self>) {
        if let Some(reason) = self.modpack_install_blocker(cx) {
            self.show_toast(reason, cx);
            return;
        }
        let Some(game_dir) = self.state.config.active_game_dir.clone() else {
            self.prompt_empty_game_dir(PendingGameDirAction::ImportLocalMrpack { mrpack_path }, cx);
            return;
        };
        self.execute_local_mrpack_in_dir(game_dir, mrpack_path, cx);
    }

    fn execute_local_mrpack_in_dir(
        &mut self,
        _game_dir: PathBuf,
        mrpack_path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.modpack_install_blocker(cx) {
            self.show_toast(reason, cx);
            return;
        }
        self.state.inspecting_modpack_path = Some(mrpack_path.clone());
        self.bridge.send(CoreCommand::InspectLocalModpack {
            pack_path: mrpack_path,
        });
        self.show_toast("正在解析整合包清单...", cx);
    }

    fn open_modpack_import_modal(
        &mut self,
        pack_path: PathBuf,
        preview: ModpackPreview,
        cx: &mut Context<Self>,
    ) {
        let selected_mc_version = preview.mc_version.clone();
        let selected_loader_kind = preview.loader_kind;
        let selected_loader_version = preview.loader_version.clone();
        let need_fetch_loaders = selected_mc_version.is_some()
            && selected_loader_kind != LoaderKind::Vanilla
            && selected_loader_version.is_none();

        let modal = ModpackImportModalState {
            pack_path,
            manual_runtime_open: !preview.runtime_auto_detected,
            preview,
            selected_mc_version: selected_mc_version.clone(),
            selected_loader_kind,
            selected_loader_version,
            available_loaders: Vec::new(),
            loading_loaders: need_fetch_loaders,
            loader_error: None,
        };
        self.state.modpack_import_modal = Some(modal.clone());
        self.state.last_modpack_import_modal = Some(modal);
        cx.emit(AppStoreSignal::ModpackModalOpened);

        if need_fetch_loaders && let Some(mc_ver) = selected_mc_version {
            self.bridge.send(CoreCommand::FetchLoaderVersions {
                mc_version: mc_ver,
                loader_kind: selected_loader_kind,
            });
        }
        cx.notify();
    }

    pub fn dismiss_modpack_import_modal(&mut self, cx: &mut Context<Self>) {
        if let Some(m) = self.state.modpack_import_modal.take() {
            self.state.last_modpack_import_modal = Some(m);
        }
        cx.notify();
    }

    pub fn toggle_modpack_manual_runtime(&mut self, cx: &mut Context<Self>) {
        let mut fetch_args: Option<(String, LoaderKind)> = None;
        if let Some(modal) = &mut self.state.modpack_import_modal {
            modal.manual_runtime_open = !modal.manual_runtime_open;
            if modal.manual_runtime_open
                && modal.selected_loader_kind != LoaderKind::Vanilla
                && modal.available_loaders.is_empty()
                && !modal.loading_loaders
                && let Some(mc_ver) = modal.selected_mc_version.clone()
            {
                modal.loading_loaders = true;
                modal.loader_error = None;
                fetch_args = Some((mc_ver, modal.selected_loader_kind));
            }
        }
        if let Some((mc_version, loader_kind)) = fetch_args {
            self.bridge.send(CoreCommand::FetchLoaderVersions {
                mc_version,
                loader_kind,
            });
        }
        cx.notify();
    }

    pub fn select_modpack_modal_loader_kind(&mut self, kind: LoaderKind, cx: &mut Context<Self>) {
        let mut fetch_mc: Option<String> = None;
        if let Some(modal) = &mut self.state.modpack_import_modal {
            if modal.selected_loader_kind == kind {
                return;
            }
            modal.selected_loader_kind = kind;
            modal.available_loaders.clear();
            modal.loader_error = None;
            if kind == LoaderKind::Vanilla {
                modal.selected_loader_version = None;
                modal.loading_loaders = false;
            } else {
                if kind == modal.preview.loader_kind {
                    modal.selected_loader_version = modal.preview.loader_version.clone();
                } else {
                    modal.selected_loader_version = None;
                }
                if let Some(mc_ver) = modal.selected_mc_version.clone() {
                    modal.loading_loaders = true;
                    fetch_mc = Some(mc_ver);
                } else {
                    modal.loading_loaders = false;
                }
            }
            cx.emit(AppStoreSignal::ModpackLoaderListUpdated);
        }
        if let Some(mc_version) = fetch_mc {
            self.bridge.send(CoreCommand::FetchLoaderVersions {
                mc_version,
                loader_kind: kind,
            });
        }
        cx.notify();
    }

    // ========================================================================
    // 全局设置、主题、代理与 Java
    // ========================================================================

    pub fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = match self.state.effective_theme_mode() {
            ThemeMode::Light => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Light,
        };
        self.set_theme(next, window, cx);
    }

    pub fn set_theme(&mut self, mode: ThemeMode, window: &mut Window, cx: &mut Context<Self>) {
        self.state.config.theme = mode;
        self.state.config.custom_theme = None;
        self.state.save_config();
        apply_hatchy_theme_colors(
            mode,
            self.state.colors(),
            self.font_family,
            Some(window),
            cx,
        );
        let label = match mode {
            ThemeMode::Light => "已切换至：蛋壳浅色主题",
            ThemeMode::Dark => "已切换至：暖巢深色主题",
        };
        self.show_toast(label, cx);
    }

    pub fn set_custom_theme(
        &mut self,
        theme_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.refresh_custom_themes();
        if !self
            .state
            .custom_themes
            .iter()
            .any(|spec| spec.name == theme_name)
        {
            self.state.config.custom_theme = None;
            self.state.save_config();
            apply_hatchy_theme_colors(
                self.state.effective_theme_mode(),
                self.state.colors(),
                self.font_family,
                Some(window),
                cx,
            );
            self.show_toast("自定义主题文件已不存在，已恢复内置主题", cx);
            return;
        }
        self.state.config.custom_theme = Some(theme_name.clone());
        self.state.save_config();
        apply_hatchy_theme_colors(
            self.state.effective_theme_mode(),
            self.state.colors(),
            self.font_family,
            Some(window),
            cx,
        );
        self.show_toast(format!("已切换至自定义主题：{theme_name}"), cx);
    }

    pub fn refresh_custom_themes_on_settings_enter(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.refresh_custom_themes() {
            apply_hatchy_theme_colors(
                self.state.effective_theme_mode(),
                self.state.colors(),
                self.font_family,
                Some(window),
                cx,
            );
        }
        cx.notify();
    }

    pub fn set_icon_pack(&mut self, pack: IconPack, cx: &mut Context<Self>) {
        if self.state.config.icon_pack == pack {
            return;
        }
        self.state.config.icon_pack = pack;
        self.state.save_config();
        cx.emit(AppStoreSignal::IconPackChanged(pack));
        let label = match pack {
            IconPack::New => "已切换至：新版图标组",
            IconPack::Legacy => "已切换至：旧版图标组",
        };
        self.show_toast(label, cx);
    }

    pub fn toggle_reduce_motion(&mut self, cx: &mut Context<Self>) {
        self.state.config.reduce_motion = !self.state.config.reduce_motion;
        let reduced = self.state.config.reduce_motion;
        cx.set_reduce_motion(reduced);
        self.state.save_config();
        self.show_toast(
            if reduced {
                "已开启减弱界面动效（所有过渡动画即时完成）"
            } else {
                "已开启完整 120fps 界面过渡动画"
            },
            cx,
        );
    }

    // ========================================================================
    // 自定义静态壁纸管理（后台线程池双图层预处理 + 滑块实时预览 + 防抖持久化）
    // ========================================================================

    /// 切换自定义壁纸启用开关（未导入有效壁纸时引导先选择图片）。
    pub fn toggle_wallpaper_enabled(&mut self, cx: &mut Context<Self>) {
        if self.state.config.wallpaper.enabled {
            self.state.config.wallpaper.enabled = false;
            self.state.refresh_resolved_wallpaper();
            sync_hatchy_theme_surface_colors(self.state.colors(), cx);
            self.state.save_config();
            self.show_toast("已关闭自定义壁纸背景", cx);
            return;
        }

        if !self.state.has_cached_wallpaper() {
            self.show_toast("请先点击「选择图片」导入一张壁纸", cx);
            return;
        }

        self.state.config.wallpaper.enabled = true;
        self.state.refresh_resolved_wallpaper();
        sync_hatchy_theme_surface_colors(self.state.colors(), cx);
        self.state.save_config();
        self.show_toast("已开启自定义壁纸背景", cx);
    }

    /// 弹出系统文件选择器选择静态图片（PNG / JPG / JPEG / WebP），并在后台线程池异步生成降采样图与离线模糊图。
    pub fn choose_wallpaper_image(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from(
                "选择自定义壁纸图片（支持 PNG / JPG / JPEG / WebP）",
            )),
        });

        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(src_path) = paths.into_iter().next() else {
                return;
            };

            if !is_supported_wallpaper_extension(&src_path) {
                let _ = this.update(cx, |store, cx| {
                    store.show_toast("仅支持 PNG、JPG、JPEG、WebP 格式的图片文件", cx);
                });
                return;
            }

            let _ = this.update(cx, |store, cx| {
                store.wallpaper_job_seq = store.wallpaper_job_seq.wrapping_add(1);
                let job_seq = store.wallpaper_job_seq;
                let base_dir = store.state.wallpaper_base_dir.clone();
                store.state.wallpaper_processing = true;
                cx.notify();

                // 将耗时的解码/降采样/模糊托管到独立任务，避免后续其他对话框覆盖任务句柄
                store._wallpaper_task = Some(cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move { process_and_cache_wallpaper_in(&base_dir, &src_path) })
                        .await;

                    let _ = this.update(cx, |store, cx| {
                        // 若在后台处理期间用户又重新选图或点击了清除壁纸，则丢弃过期结果并清理其刚生成的文件
                        if store.wallpaper_job_seq != job_seq {
                            if let Ok(stale) = result {
                                let _ = std::fs::remove_file(&stale.raw_abs);
                                let _ = std::fs::remove_file(&stale.blur_abs);
                            }
                            return;
                        }

                        store.state.wallpaper_processing = false;
                        match result {
                            Ok(cached) => {
                                store.state.config.wallpaper.enabled = true;
                                store.state.config.wallpaper.raw_path = Some(cached.raw_rel);
                                store.state.config.wallpaper.blur_path = Some(cached.blur_rel);
                                store.state.config.wallpaper.sanitize();
                                store.state.refresh_resolved_wallpaper();
                                sync_hatchy_theme_surface_colors(store.state.colors(), cx);
                                store.state.save_config();
                                store.show_toast("自定义壁纸已应用", cx);
                            }
                            Err(err) => {
                                store.show_error_toast("处理自定义壁纸失败", err, cx);
                            }
                        }
                    });
                }));
            });
        }));
    }

    /// 清除自定义壁纸：删除 `./hatchy` 下全部壁纸缓存文件并恢复默认主题底色。
    pub fn clear_wallpaper(&mut self, cx: &mut Context<Self>) {
        self.wallpaper_job_seq = self.wallpaper_job_seq.wrapping_add(1);
        self._wallpaper_task = None;
        self._wallpaper_save_task = None;
        self.state.wallpaper_processing = false;

        let base_dir = self.state.wallpaper_base_dir.clone();
        let _ = clear_wallpaper_cache_in(&base_dir);

        self.state.config.wallpaper.enabled = false;
        self.state.config.wallpaper.raw_path = None;
        self.state.config.wallpaper.blur_path = None;
        self.state.resolved_wallpaper = None;
        sync_hatchy_theme_surface_colors(self.state.colors(), cx);
        self.state.save_config();
        self.show_toast("已清除壁纸缓存并恢复默认底色", cx);
    }

    /// 拖动「背景模糊度」滑块时仅更新内存并实时刷新预览（不落盘）。
    pub fn preview_wallpaper_blur(&mut self, intensity: f32, cx: &mut Context<Self>) {
        let clamped = if intensity.is_finite() {
            intensity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if (self.state.config.wallpaper.blur_intensity - clamped).abs() > 0.0005 {
            self.state.config.wallpaper.blur_intensity = clamped;
            cx.notify();
        }
    }

    /// 拖动「遮罩浓度」滑块时仅更新内存并实时刷新预览（不落盘）。
    pub fn preview_wallpaper_overlay(&mut self, opacity: f32, cx: &mut Context<Self>) {
        let clamped = if opacity.is_finite() {
            opacity.clamp(0.0, 0.85)
        } else {
            0.45
        };
        if (self.state.config.wallpaper.overlay_opacity - clamped).abs() > 0.0005 {
            self.state.config.wallpaper.overlay_opacity = clamped;
            cx.notify();
        }
    }

    /// 滑块松手后启动防抖持久化任务（250ms 内重复触发自动合并为一次磁盘写入）。
    pub fn commit_wallpaper_sliders_debounced(&mut self, cx: &mut Context<Self>) {
        self._wallpaper_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |store, _| {
                store.state.config.wallpaper.sanitize();
                store.state.save_config();
            });
        }));
    }

    pub fn set_memory_mb(&mut self, mb: u32, silent: bool, cx: &mut Context<Self>) -> u32 {
        let max_mb = self.state.system_memory.allocatable_max_mb();
        let clamped = mb.clamp(1024, max_mb);
        self.state.config.max_memory_mb = clamped;
        self.state.save_config();
        if silent {
            cx.notify();
        } else {
            self.show_toast(format!("最大堆内存已保存：{clamped} MB"), cx);
        }
        clamped
    }

    /// 手动刷新本机实时物理内存，并递增 `memory_refresh_epoch` 通知设置页同步滑块上限。
    pub fn refresh_system_memory_now(&mut self, with_toast: bool, cx: &mut Context<Self>) {
        self.state.refresh_system_memory();
        self.memory_refresh_epoch = self.memory_refresh_epoch.wrapping_add(1);
        if with_toast {
            let mem = self.state.system_memory;
            self.show_toast(
                format!(
                    "已刷新本机内存：已用 {:.1} GB / 总计 {:.1} GB（当前可分配上限 {:.1} GB）",
                    mem.used_mb as f32 / 1024.0,
                    mem.total_mb as f32 / 1024.0,
                    mem.allocatable_max_mb() as f32 / 1024.0
                ),
                cx,
            );
        } else {
            cx.notify();
        }
    }

    /// 持久化内置联机默认最大人数上限。
    pub fn set_mp_default_max_players(&mut self, count: u8, cx: &mut Context<Self>) {
        self.state.config.mp_default_max_players = count;
        self.state.save_config();
        cx.notify();
    }

    pub fn set_default_java(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.state.config.default_java_path = path.clone();
        self.state.save_config();
        match path {
            Some(p) => self.show_toast(format!("已指定默认 Java：{}", p.display()), cx),
            None => self.show_toast("已恢复为自动匹配最佳 Java", cx),
        }
    }

    pub fn rescan_java(&mut self, cx: &mut Context<Self>) {
        self.bridge.send(CoreCommand::ScanJava);
        self.show_toast("正在重新扫描本机 Java 运行时...", cx);
    }

    pub fn browse_java_executable(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("选择文件")),
        });
        let bridge = self.bridge.clone();
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                bridge.send(CoreCommand::ProbeJavaPath(selected));
                let _ = this.update(cx, |store, cx| {
                    store.show_toast("正在校验所选 Java 可执行文件...", cx);
                });
            }
        }));
    }

    pub fn set_download_mirror(&mut self, mirror: DownloadMirror, cx: &mut Context<Self>) {
        self.state.config.download_mirror = mirror;
        self.state.save_config();
        self.download
            .update(cx, |dl, cx| dl.refresh_version_manifest(mirror, cx));
        let label = match mirror {
            DownloadMirror::Bmclapi => "BMCLAPI 社区镜像",
            DownloadMirror::Official => "Mojang 官方源",
        };
        self.show_toast(format!("下载源已保存为：{label}"), cx);
    }

    pub fn set_download_concurrency(&mut self, concurrency: usize, cx: &mut Context<Self>) {
        self.state.config.download_concurrency = concurrency;
        self.state.save_config();
        self.show_toast(format!("下载并发数已保存为：{concurrency}"), cx);
    }

    pub fn toggle_rename_mod_with_zh_name(&mut self, cx: &mut Context<Self>) {
        let enabled = !self.state.config.rename_mod_with_zh_name;
        self.state.config.rename_mod_with_zh_name = enabled;
        self.state.save_config();
        self.show_toast(
            if enabled {
                "已开启模组中文译名前缀（[中文名]原文件名）"
            } else {
                "已关闭模组中文译名前缀（保留原文件名）"
            },
            cx,
        );
    }

    #[cfg(debug_assertions)]
    pub fn refresh_mcmod_database_manual(&mut self, cx: &mut Context<Self>) {
        if self.state.mcmod_syncing {
            self.show_toast("MC 百科词库正在同步中，请稍候...", cx);
            return;
        }
        self.state.mcmod_syncing = true;
        self.state.mcmod_error = None;
        self.bridge.send(CoreCommand::SyncMcmodDatabase {
            cache_dir: self.state.data_dir.join("mcmod"),
            force_refresh: true,
        });
        self.show_toast("正在从镜像源更新 MC 百科中文词库...", cx);
    }

    pub fn save_proxy_url(&mut self, raw: String, cx: &mut Context<Self>) {
        let raw = raw.trim().to_string();
        if raw.is_empty() {
            let _ = set_global_http_proxy(None);
            self.state.config.proxy_url = None;
            self.state.save_config();
            self.show_toast("已清除代理配置，恢复直连网络", cx);
            return;
        }
        match validate_proxy_url(&raw) {
            Ok(normalized) => {
                if let Err(err) = set_global_http_proxy(Some(normalized.clone())) {
                    self.show_error_toast("应用代理设置失败，请检查代理地址格式", err, cx);
                    return;
                }
                self.state.config.proxy_url = Some(normalized.clone());
                self.state.save_config();
                self.show_toast(format!("全局网络代理已启用：{normalized}"), cx);
            }
            Err(err) => self.show_toast(err.to_string(), cx),
        }
    }

    pub fn clear_proxy_url(&mut self, cx: &mut Context<Self>) {
        let _ = set_global_http_proxy(None);
        self.state.config.proxy_url = None;
        self.state.save_config();
        self.show_toast("已清除网络代理，恢复直连模式", cx);
    }

    pub fn test_proxy_connectivity(&mut self, raw: String, cx: &mut Context<Self>) {
        if self.state.testing_proxy {
            return;
        }
        let raw = raw.trim().to_string();
        let proxy_opt = if raw.is_empty() {
            None
        } else {
            match validate_proxy_url(&raw) {
                Ok(n) => Some(n),
                Err(err) => {
                    self.show_toast(err.to_string(), cx);
                    return;
                }
            }
        };
        self.state.testing_proxy = true;
        self.bridge.send(CoreCommand::TestHttpProxy {
            proxy_url: proxy_opt,
        });
        self.show_toast("正在测试网络代理连通性...", cx);
    }

    // ========================================================================
    // 游戏启动与运行控制
    // ========================================================================

    /// 点击破壳启动按钮；若无游戏目录返回 `Some(PendingGameDirAction)` 或无版本时返回 `true` 请求跳转下载中心。
    pub fn on_hatch_button_click(&mut self, cx: &mut Context<Self>) {
        match &self.state.launch_state {
            HatchLaunchState::Launching { .. } => {
                self.show_toast("正在破壳准备中，请稍候...", cx);
            }
            HatchLaunchState::Running { pid, version_name } => {
                let pid = *pid;
                let version_name = version_name.clone();
                self.state.launch_state = HatchLaunchState::Stopping { pid, version_name };
                self.bridge.send(CoreCommand::StopGame);
                self.show_toast("正在请求游戏正常关闭（保存存档中），再次点击可强制终止", cx);
                cx.notify();
            }
            HatchLaunchState::Stopping { .. } => {
                self.bridge.send(CoreCommand::ForceStopGame);
                self.show_toast("正在强制终止游戏进程...", cx);
            }
            HatchLaunchState::Idle => {
                if self.state.config.game_dirs.is_empty() {
                    self.prompt_empty_game_dir(PendingGameDirAction::SetupOnly, cx);
                    return;
                }
                if self.state.current_version_with_dir().is_none() {
                    cx.emit(AppStoreSignal::NavigateToDownload);
                    self.show_toast("已添加的游戏目录中暂无可用版本，请先下载游戏版本", cx);
                    return;
                }
                if let Some(acc) = self.state.active_account() {
                    if acc.kind == StoredAccountKind::Microsoft
                        && !self.state.has_valid_ms_token(&acc.uuid)
                    {
                        let uuid = acc.uuid.clone();
                        self.state.pending_launch_after_refresh = true;
                        self.state.launch_state = HatchLaunchState::Launching {
                            stage: "正在自动静默续期微软正版令牌...".to_string(),
                            progress: 0.05,
                        };
                        self.request_ms_silent_refresh(uuid);
                        cx.notify();
                        return;
                    }
                    if acc.kind == StoredAccountKind::AuthlibInjector
                        && !self.state.live_yggdrasil_sessions.contains_key(&acc.id)
                        && let Some(api_root) = acc.auth_server_url.clone()
                    {
                        let account_id = acc.id.clone();
                        let username = acc.username.clone();
                        let uuid = acc.uuid.clone();
                        let server_name = acc
                            .auth_server_name
                            .clone()
                            .unwrap_or_else(|| "外置皮肤站".to_string());
                        self.state.pending_launch_after_refresh = true;
                        self.state.launch_state = HatchLaunchState::Launching {
                            stage: "正在自动刷新外置皮肤站令牌...".to_string(),
                            progress: 0.05,
                        };
                        self.bridge.send(CoreCommand::SilentRefreshYggdrasil {
                            account_id,
                            username,
                            uuid,
                            api_root,
                            server_name,
                        });
                        cx.notify();
                        return;
                    }
                }
                self.launch_current_version_now(cx);
            }
        }
    }

    fn launch_current_version_now(&mut self, cx: &mut Context<Self>) {
        let Some((mc_dir, ver)) = self
            .state
            .current_version_with_dir()
            .map(|(dir, ver)| (dir, ver.clone()))
        else {
            self.state.launch_state = HatchLaunchState::Idle;
            self.show_toast("暂无可启动的游戏版本", cx);
            return;
        };

        let (account, authlib_server_url) = match self.state.active_account() {
            Some(acc) if acc.kind == StoredAccountKind::Microsoft => {
                match self.state.live_microsoft_sessions.get(&acc.uuid) {
                    Some(live) => (live.account.clone(), None),
                    None => {
                        self.state.launch_state = HatchLaunchState::Idle;
                        self.show_toast("微软正版会话无效，请点击左侧账号重新授权", cx);
                        return;
                    }
                }
            }
            Some(acc) if acc.kind == StoredAccountKind::AuthlibInjector => {
                match self.state.live_yggdrasil_sessions.get(&acc.id) {
                    Some(live) => (live.clone(), acc.auth_server_url.clone()),
                    None => {
                        self.state.launch_state = HatchLaunchState::Idle;
                        self.show_toast("外置登录会话已失效，请点击左侧账号重新登录", cx);
                        return;
                    }
                }
            }
            Some(acc) => (Account::offline(acc.username.clone()), None),
            None => (
                Account::offline(self.state.config.player_name.clone()),
                None,
            ),
        };
        let authlib_cache_dir = authlib_server_url
            .as_ref()
            .map(|_| self.state.data_dir.join("authlib"));

        let game_dir = ver.version_dir.clone();
        self.state.launch_state = HatchLaunchState::Launching {
            stage: format!("准备启动 {} ...", ver.name),
            progress: 0.08,
        };
        self.state.push_log(
            false,
            format!(
                "[Hatchy/INFO] 开始破壳启动：{} (MC {} / {}) | 账号：{} | 隔离目录：{}",
                ver.name,
                ver.mc_version,
                ver.loader_display(),
                account.username,
                game_dir.display()
            ),
        );
        info!(
            version_name = %ver.name,
            mc_version = %ver.mc_version,
            player = %account.username,
            "UI 触发真实游戏启动"
        );
        self.bridge.send(CoreCommand::LaunchGame {
            mc_dir,
            game_dir,
            version_name: ver.name,
            account,
            authlib_server_url,
            authlib_cache_dir,
            java_path: self.state.config.default_java_path.clone(),
            memory_mb: self.state.config.max_memory_mb,
            mirror: self.state.config.download_mirror,
            concurrency: self.state.config.download_concurrency,
        });
        cx.notify();
    }

    // ========================================================================
    // 游戏时间与皮肤云端调度
    // ========================================================================

    pub fn refresh_playtime_dashboard_silent(&mut self, range: PlaytimeRange) {
        if let Err(err) = self.state.playtime_repo().query_dashboard(range) {
            self.state.push_log(
                true,
                format!("[Playtime/WARN] 查询 SQLite 游戏时间快照失败：{err}"),
            );
        }
    }

    pub fn delete_playtime_session(&mut self, session_id: i64, cx: &mut Context<Self>) -> bool {
        match self.state.playtime_repo().delete_session(session_id) {
            Ok(()) => {
                self.show_toast("已删除该条游玩记录", cx);
                true
            }
            Err(err) => {
                self.show_error_toast("删除游玩记录失败", err, cx);
                false
            }
        }
    }

    pub fn clear_all_playtime(&mut self, cx: &mut Context<Self>) -> bool {
        match self.state.playtime_repo().clear_all() {
            Ok(()) => {
                self.show_toast("已清空全部游戏时间统计记录", cx);
                true
            }
            Err(err) => {
                self.show_error_toast("清空游玩记录失败", err, cx);
                false
            }
        }
    }

    fn request_ms_silent_refresh(&mut self, account_uuid: String) {
        if self.state.ms_refresh_inflight.insert(account_uuid.clone()) {
            self.bridge.send(CoreCommand::SilentRefreshMicrosoft {
                account_uuid,
                avatars_dir: self.state.avatars_dir(),
            });
        }
    }

    pub fn dispatch_wardrobe_action(
        &mut self,
        action: PendingWardrobeAction,
        cx: &mut Context<Self>,
    ) {
        let uuid = action.uuid().to_string();
        let (access_token, fresh_profile) = match self
            .state
            .live_microsoft_sessions
            .get(&uuid)
            .filter(|s| !s.needs_refresh())
        {
            Some(session) => (
                Some(session.account.access_token.clone()),
                session.fresh_profile(),
            ),
            None => (None, None),
        };

        let Some(token) = access_token else {
            self.wardrobe.update(cx, |w, cx| {
                match &action {
                    PendingWardrobeAction::FetchProfile { .. } => w.state.loading = true,
                    _ => w.state.busy = true,
                }
                w.state.error = None;
                w.pending_action = Some(action);
                w.inflight_action = None;
                cx.notify();
            });
            self.request_ms_silent_refresh(uuid);
            return;
        };

        let cache_dir = self.state.wardrobe_cache_dir();
        let avatars_dir = self.state.avatars_dir();
        let request_id = self.wardrobe.update(cx, |w, cx| {
            let rid = w.next_request_id();
            w.state.error = None;
            w.inflight_action = Some(action.clone());
            match &action {
                PendingWardrobeAction::FetchProfile { .. } => w.state.loading = true,
                _ => w.state.busy = true,
            }
            cx.notify();
            rid
        });

        match action {
            PendingWardrobeAction::FetchProfile {
                uuid, force_remote, ..
            } => {
                let prefetched_profile = if force_remote { None } else { fresh_profile };
                self.bridge.send(CoreCommand::FetchWardrobeProfile {
                    request_id,
                    uuid,
                    access_token: token,
                    prefetched_profile,
                    avatars_dir,
                    cache_dir,
                });
            }
            PendingWardrobeAction::UploadSkin {
                uuid,
                variant,
                png_bytes,
                filename,
                ..
            } => {
                self.bridge.send(CoreCommand::UploadMinecraftSkin {
                    request_id,
                    uuid,
                    access_token: token,
                    variant: variant.as_api_str().to_string(),
                    png_bytes,
                    filename,
                    avatars_dir,
                    cache_dir,
                });
            }
            PendingWardrobeAction::SetCape { uuid, cape_id, .. } => {
                self.bridge.send(CoreCommand::SetMinecraftCape {
                    request_id,
                    uuid,
                    access_token: token,
                    cape_id,
                    cache_dir,
                });
            }
        }
    }

    /// 拉取或刷新当前微软正版账号的皮肤与披风档案。
    ///
    /// - `force_remote = false`（自动进入/切号）：允许复用 30 秒内刚在静默续期拿到的官方档案，省去重复请求；
    /// - `force_remote = true`（用户手动点击刷新）：忽略缓存，强制向 Mojang 拉取最新档案。
    pub fn refresh_wardrobe_profile(&mut self, force_remote: bool, cx: &mut Context<Self>) {
        if self.wardrobe.read(cx).is_busy() {
            return;
        }
        let Some(acc) = self.state.active_account() else {
            return;
        };
        if acc.kind != StoredAccountKind::Microsoft {
            return;
        }
        let uuid = acc.uuid.clone();
        self.dispatch_wardrobe_action(
            PendingWardrobeAction::FetchProfile {
                uuid,
                force_remote,
                retried_after_401: false,
            },
            cx,
        );
    }

    pub fn sync_current_wardrobe_to_cloud(&mut self, cx: &mut Context<Self>) {
        let Some(acc) = self.state.active_account() else {
            return;
        };
        if acc.kind != StoredAccountKind::Microsoft {
            self.show_toast("仅微软正版账号支持同步皮肤与模型到云端", cx);
            return;
        }
        let uuid = acc.uuid.clone();
        let username = acc.username.clone();
        let (variant, raw_png_opt, label) = {
            let w = &self.wardrobe.read(cx).state;
            (
                w.selected_variant,
                w.current_skin_png
                    .clone()
                    .or_else(|| w.skin_texture.to_png_bytes().ok()),
                w.current_skin_label.clone(),
            )
        };
        let Some(raw_png) = raw_png_opt else {
            self.show_toast("当前无可同步的皮肤图像，请先刷新云端档案或选择一款皮肤", cx);
            return;
        };
        let normalized = match normalize_mojang_upload_skin_png(&raw_png) {
            Ok((bytes, _)) => bytes,
            Err(err) => {
                let ui_err = brief_ui_error(&err.to_string(), "皮肤文件不符合官方规范");
                self.wardrobe.update(cx, |w, cx| {
                    w.state.error = Some(ui_err.clone());
                    cx.notify();
                });
                self.show_toast(ui_err, cx);
                return;
            }
        };

        // 覆盖云端前检查本地皮肤库是否已有当前云端皮肤，若没有则自动备份一张，防止丢失旧皮肤
        let repo = self.state.skin_library_repo();
        match self.wardrobe.update(cx, |w, cx| {
            w.backup_cloud_skin_if_missing(&repo, &username, &normalized, cx)
        }) {
            Ok(Some(backup_name)) => {
                self.state.push_log(
                    false,
                    format!("[Wardrobe/INFO] 已在同步前自动备份旧云端皮肤至本地库：{backup_name}"),
                );
                self.show_toast(
                    format!("已自动备份旧云端皮肤至本地库「{backup_name}」，正在同步新皮肤..."),
                    cx,
                );
            }
            Ok(None) => {}
            Err(err) => {
                self.state.push_log(true, format!("[Wardrobe/WARN] {err}"));
                self.show_error_toast("备份旧云端皮肤失败，已暂停同步以防丢失旧皮肤", err, cx);
                return;
            }
        }

        let filename = format!("{label}.png");
        self.dispatch_wardrobe_action(
            PendingWardrobeAction::UploadSkin {
                uuid,
                variant,
                png_bytes: normalized,
                filename,
                retried_after_401: false,
            },
            cx,
        );
    }

    pub fn select_minecraft_cape(&mut self, cape_id: Option<String>, cx: &mut Context<Self>) {
        let Some(acc) = self.state.active_account() else {
            return;
        };
        if acc.kind != StoredAccountKind::Microsoft {
            return;
        }
        let uuid = acc.uuid.clone();
        self.dispatch_wardrobe_action(
            PendingWardrobeAction::SetCape {
                uuid,
                cape_id,
                retried_after_401: false,
            },
            cx,
        );
    }

    pub fn import_skin_to_library(&mut self, cx: &mut Context<Self>) {
        let variant = self.wardrobe.read(cx).state.selected_variant;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("导入本地皮肤（64×64 或 64×32 PNG）")),
        });
        self._dialog_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.into_iter().next()
            {
                let read_res = std::fs::read(&path);
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("自定义皮肤")
                    .to_string();
                let _ = this.update(cx, |store, cx| match read_res {
                    Ok(bytes) => {
                        let normalized = match normalize_mojang_upload_skin_png(&bytes) {
                            Ok((out, _)) => out,
                            Err(err) => {
                                store.show_error_toast("皮肤文件不符合官方规范", err, cx);
                                return;
                            }
                        };
                        let repo = store.state.skin_library_repo();
                        match repo.add_skin_bytes(&stem, variant, &normalized) {
                            Ok(entry) => {
                                let name = entry.name.clone();
                                let id = entry.id.clone();
                                store.wardrobe.update(cx, |w, cx| {
                                    let _ = w.reload_local_skins(&repo, cx);
                                    let _ = w.preview_saved_skin(&id, cx);
                                });
                                let is_ms = store
                                    .state
                                    .active_account()
                                    .is_some_and(|a| a.kind == StoredAccountKind::Microsoft);
                                if is_ms {
                                    store.show_toast(
                                        format!("已导入「{name}」并开启 3D 预览，点击「同步当前皮肤到云端」即可在游戏内生效"),
                                        cx,
                                    );
                                } else {
                                    store.show_toast(
                                        format!("已保存「{name}」至本地皮肤库并开启 3D 预览"),
                                        cx,
                                    );
                                }
                            }
                            Err(err) => {
                                store.show_error_toast("保存皮肤至本地文件夹失败", err, cx);
                            }
                        }
                    }
                    Err(err) => {
                        store.show_error_toast("读取皮肤文件失败", err, cx);
                    }
                });
            }
        }));
    }

    // ========================================================================
    // 通用工具：日志、剪贴板、系统浏览器/资源管理器、Toast
    // ========================================================================

    pub fn open_launcher_logs_dir(&mut self, cx: &mut Context<Self>) {
        let dir = self.state.launcher_logs_dir();
        self.open_path_in_explorer(&dir, cx);
    }

    pub fn cleanup_launcher_logs_now(&mut self, cx: &mut Context<Self>) {
        let dir = self.state.launcher_logs_dir();
        let removed = hatchy_core::logging::cleanup_expired_logs(
            &dir,
            hatchy_core::logging::DEFAULT_LOG_RETENTION_DAYS,
            hatchy_core::logging::DEFAULT_MAX_LOG_FILES,
        );
        if removed > 0 {
            self.show_toast(format!("已清理 {removed} 个过期启动器日志文件"), cx);
        } else {
            self.show_toast(
                format!(
                    "暂无过期日志（自动保留最近 {} 天）",
                    hatchy_core::logging::DEFAULT_LOG_RETENTION_DAYS
                ),
                cx,
            );
        }
    }

    pub fn open_path_in_explorer(&mut self, path: &Path, cx: &mut Context<Self>) {
        let _ = std::fs::create_dir_all(path);
        #[cfg(windows)]
        let res = std::process::Command::new("explorer").arg(path).spawn();
        #[cfg(target_os = "macos")]
        let res = std::process::Command::new("open").arg(path).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let res = std::process::Command::new("xdg-open").arg(path).spawn();
        if let Err(err) = res {
            self.show_error_toast("打开目录失败", err, cx);
        }
    }

    pub fn open_external_url(&mut self, url: &str, cx: &mut Context<Self>) {
        let url = url.trim();
        #[cfg(windows)]
        let res = {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            if url.starts_with("https://") || url.starts_with("http://") {
                std::process::Command::new("rundll32")
                    .args(["url.dll,FileProtocolHandler", url])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn()
            } else {
                std::process::Command::new("cmd")
                    .args(["/C", "start", "", url])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn()
            }
        };
        #[cfg(target_os = "macos")]
        let res = std::process::Command::new("open").arg(url).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let res = std::process::Command::new("xdg-open").arg(url).spawn();
        if let Err(err) = res {
            self.show_error_toast("唤起系统浏览器失败", err, cx);
        }
    }

    pub fn copy_text(&mut self, text: &str, toast: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        self.show_toast(toast, cx);
    }

    pub fn copy_filtered_logs(&mut self, filter: LogFilter, cx: &mut Context<Self>) {
        let lines: Vec<String> = self
            .state
            .filtered_logs_with(filter)
            .into_iter()
            .map(|e| e.line)
            .collect();
        let count = lines.len();
        cx.write_to_clipboard(ClipboardItem::new_string(lines.join("\n")));
        self.show_toast(format!("已复制 {count} 行日志到剪贴板"), cx);
    }

    pub fn clear_logs(&mut self, cx: &mut Context<Self>) {
        self.state.logs.clear();
        self.state
            .push_log(false, "[Hatchy/INFO] 已清空当前日志显示缓冲区");
        self.show_toast("已清空日志缓冲区", cx);
    }

    pub fn dismiss_crash_diagnosis(&mut self, cx: &mut Context<Self>) {
        self.state.last_crash_diagnosis = None;
        cx.notify();
    }

    pub fn show_error_toast(
        &mut self,
        fallback: &str,
        raw_err: impl std::fmt::Display,
        cx: &mut Context<Self>,
    ) {
        let raw = raw_err.to_string();
        self.state
            .push_log(true, format!("[Hatchy/ERROR] {fallback}：{raw}"));
        let ui_msg = brief_ui_error(&raw, fallback);
        self.show_toast(ui_msg, cx);
    }

    pub fn show_toast(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.toast_seq = self.toast_seq.wrapping_add(1);
        let current_seq = self.toast_seq;
        let text = message.into();
        self.state.last_toast_text = text.clone();
        self.state.toast = Some(text);
        cx.notify();

        self._toast_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            let _ = this.update(cx, |store, cx| {
                if store.toast_seq == current_seq {
                    store.state.toast = None;
                    cx.notify();
                }
            });
        }));
    }
}
