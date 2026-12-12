//! Hatchy 根应用视图 `HatchyApp`（Phase 5 全功能版）。
//!
//! 负责管理：
//! - 多游戏目录与实时 `versions/` 扫描（脱离 `instances.toml`）
//! - 微软正版账号自动静默续期（无手动续期按钮，过期自动刷新并无缝续启游戏）
//! - 下载中心三步向导（版本选择 → 实例命名与加载器选择 → 安装详情含暂停/继续/取消）
//! - Modrinth 模组/整合包检索、前置依赖递归安装与本地 `.mrpack` 导入
//! - 本地 Mod 启停重命名与删除

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::animation::ease_out_cubic;
use gpui_kit::base::motion::{Presence, Transition};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectState};
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, ExternalPaths, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement, PathPromptOptions, Render, ScrollStrategy,
    SharedString, Styled, Subscription, UniformListScrollHandle, Window, div,
    prelude::FluentBuilder as _, px,
};
use hatchy_core::auth::{
    Account, SkinTextureData, YggdrasilAuthSession, YggdrasilProfile,
    normalize_mojang_upload_skin_png, offline_uuid,
};
use hatchy_core::brief_ui_error;
use hatchy_core::download::{set_global_http_proxy, validate_proxy_url};
use hatchy_core::instance::{
    ExistingDirStrategy, ResourceLinkStatus, SharedResourceKind, VersionJavaMode, VersionSettings,
    create_resource_junction, delete_mod, delete_version_instance, inspect_resource_link,
    remove_resource_junction, rename_version_instance, scan_game_dir_versions, toggle_mod_enabled,
};
use hatchy_core::launch::diagnose_crash;
use hatchy_core::loader::{LoaderKind, format_default_instance_name, sanitize_instance_dir_name};
use hatchy_core::multiplayer::{
    ExtraPortSpec, HostRoomParams, JoinRoomParams, MAX_EXTRA_PORTS, validate_extra_ports,
};
use hatchy_core::platform::{
    CurseForgeFile, CurseForgeModHit, ModpackPreview, ModrinthProjectType, ModrinthSearchHit,
    ModrinthVersion, builtin_curseforge_api_key, cached_icon_path, format_mod_filename_with_zh,
};
use hatchy_core::updater::{NormalStartupNotice, normalize_version_str, spawn_self_updater};
use hatchy_storage::{
    DownloadMirror, IconPack, NewPlaytimeSession, PlaytimeRange, SkinModelVariant, StoredAccount,
    StoredAccountKind, ThemeMode, unix_now_secs,
};
use tracing::info;

use crate::components::account_modal::render_account_modal;
use crate::components::empty_dir_modal::render_empty_game_dir_modal;
use crate::components::modpack_import_modal::render_modpack_import_modal;
use crate::components::motion::{DUR_FAST, DUR_NORMAL, page_enter};
use crate::components::scroll_box::SmoothFocusAnchor;
use crate::components::sidebar::render_sidebar;
use crate::components::skin_viewer_3d::Skin3dViewerController;
use crate::components::title_bar::render_title_bar;
use crate::components::update_modal::render_update_modal;
use crate::runtime::{CoreBridge, CoreCommand, CoreEvent};
use crate::state::{
    ALL_MC_VERSIONS_LABEL, AccountModalTab, AppRoute, AppState, AppUpdateState,
    CurseForgeModDetailState, DownloadCoreStep, DownloadTab, HatchLaunchState,
    JavaDownloadProgress, LiveMicrosoftSession, MicrosoftLoginState, ModDownloadSource,
    ModpackImportModalState, ModrinthProjectDetailState, PendingGameDirAction,
    PendingWardrobeAction, UNKNOWN_MC_VERSION_GROUP, VersionManageTab, YggdrasilLoginState,
    build_mc_version_dropdown_items, compare_mc_version_desc, default_expanded_mc_groups,
};
use crate::theme::apply_hatchy_theme_colors;
use crate::tray::{TrayAction, TrayController, init_system_tray};
use crate::views::download::render_download_view;
use crate::views::home::render_home_view;
use crate::views::instances::render_instances_view;
use crate::views::logs::render_logs_view;
use crate::views::multiplayer::render_multiplayer_view;
use crate::views::playtime::render_playtime_view;
use crate::views::settings::render_settings_view;
use crate::views::wardrobe::render_wardrobe_view;

/// Hatchy 主窗口根视图实体。
pub struct HatchyApp {
    /// 全局应用状态（配置与多账号持久化 + 动态目录扫描状态）
    pub state: AppState,
    /// 下载中心 Step 1 版本搜索输入框
    pub version_search_input: Entity<InputState>,
    /// 下载中心 Step 2 实例命名输入框
    pub install_name_input: Entity<InputState>,
    /// 下载中心各页签独立搜索输入框（各自拥有专属提示词且切换页签不串词）
    pub modrinth_search_input: Entity<InputState>,
    pub curseforge_search_input: Entity<InputState>,
    pub modpack_search_input: Entity<InputState>,
    pub resourcepack_search_input: Entity<InputState>,
    pub shader_search_input: Entity<InputState>,
    /// 下载中心 Modrinth / CurseForge 模组与资源游戏版本筛选下拉框
    pub modrinth_mc_ver_select: Entity<SelectState<SearchableVec<SharedString>>>,
    /// 本地整合包导入预览弹窗：目标实例名称输入框
    pub modpack_name_input: Entity<InputState>,
    /// 本地整合包导入预览弹窗：Minecraft 版本下拉框
    pub modpack_mc_ver_select: Entity<SelectState<SearchableVec<SharedString>>>,
    /// 本地整合包导入预览弹窗：Mod 加载器版本下拉框
    pub modpack_loader_ver_select: Entity<SelectState<SearchableVec<SharedString>>>,
    /// 账号弹窗：离线玩家名输入框
    pub offline_username_input: Entity<InputState>,
    /// 账号弹窗：外置皮肤站地址输入框
    pub yggdrasil_server_input: Entity<InputState>,
    /// 账号弹窗：外置皮肤站邮箱/用户名输入框
    pub yggdrasil_username_input: Entity<InputState>,
    /// 账号弹窗：外置皮肤站密码输入框（掩码显示）
    pub yggdrasil_password_input: Entity<InputState>,
    /// 设置页：全局 HTTP/HTTPS 网络代理地址输入框
    pub proxy_url_input: Entity<InputState>,
    /// 版本独立设置：额外 JVM 参数输入框
    pub ver_jvm_args_input: Entity<InputState>,
    /// 版本独立设置：自定义窗口宽度输入框
    pub ver_width_input: Entity<InputState>,
    /// 版本独立设置：自定义窗口高度输入框
    pub ver_height_input: Entity<InputState>,
    /// 版本独立设置：重命名版本输入框
    pub ver_rename_input: Entity<InputState>,
    /// 内置联机：房主手动指定本地 MC 端口输入框
    pub mp_host_port_input: Entity<InputState>,
    /// 内置联机：房间名称输入框
    pub mp_room_name_input: Entity<InputState>,
    /// 内置联机：房主可选密码输入框
    pub mp_host_password_input: Entity<InputState>,
    /// 内置联机：高级附加模组端口输入框
    pub mp_extra_port_input: Entity<InputState>,
    /// 内置联机：访客 6 位房间码输入框
    pub mp_join_code_input: Entity<InputState>,
    /// 内置联机：访客房间密码输入框
    pub mp_join_password_input: Entity<InputState>,
    /// 设置页最大堆内存（`-Xmx`）原生滑块实体
    pub memory_slider: Entity<SliderState>,
    /// 版本独立设置页最大堆内存（`-Xmx`）原生滑块实体（上限为设备总内存 - 已使用内存）
    pub ver_memory_slider: Entity<SliderState>,
    /// 版本独立内存滑块动态重建时的独立订阅句柄
    _ver_memory_slider_sub: Subscription,
    /// 全局内存滑块动态重建时的独立订阅句柄
    _memory_slider_sub: Subscription,
    /// 上次同步滑块时的可分配内存上限（MB），用于仅在上限变动时平滑重建滑块
    last_slider_max_mb: u32,
    /// 用户是否正在拖动全局内存滑块（拖动期间暂缓重建滑块，防止脱手）
    dragging_global_memory_slider: bool,
    /// 用户是否正在拖动版本独立内存滑块
    dragging_ver_memory_slider: bool,
    /// 日志页虚拟列表滚动句柄
    pub logs_scroll_handle: UniformListScrollHandle,
    /// 下载中心 Step 1 核心版本虚拟列表滚动句柄（配套原生垂直滚动条）
    pub core_versions_scroll_handle: UniformListScrollHandle,
    /// 版本设置页「确认永久删除」按钮的平滑滚动聚焦锚点
    pub ver_delete_focus_anchor: SmoothFocusAnchor,
    /// 主页「当前版本」上拉选单的自动居中聚焦锚点
    pub home_picker_focus_anchor: SmoothFocusAnchor,
    /// 实例管理列表页自动居中聚焦当前活动版本的锚点
    pub instances_list_focus_anchor: SmoothFocusAnchor,
    /// 3D 皮肤与披风实时预览舞台控制器
    pub skin_viewer: Skin3dViewerController,
    /// 后台 Tokio 核心引擎异步桥接句柄
    bridge: CoreBridge,
    /// 加载到的中文字体家族名
    font_family: Option<&'static str>,
    /// 轻提示递增序号（防旧定时器误清）
    toast_seq: u64,
    /// Modrinth 项目详情页动态流式拉取递增请求序号（用于丢弃旧回包与取消后台分批拉取）
    mr_detail_req_seq: u64,
    /// CurseForge 模组详情页全量拉取递增请求序号（用于丢弃旧回包与取消后台分页）
    cf_detail_req_seq: u64,
    /// 当后台加载器版本回包后，需在下一帧 `render` 中同步写入 `install_name_input` 的待写文本
    pending_install_name_sync: Option<String>,
    /// 进入或重置版本独立设置时，在下一帧 `render` 将配置值安全写入对应输入框
    pending_ver_settings_sync: bool,
    /// 版本清单加载完成后，在下一帧 `render` 更新模组列表游戏版本下拉框选项
    pending_mc_ver_select_sync: bool,
    /// 本地整合包预览弹窗打开或清单刷新后，在下一帧 `render` 同步名称输入框与版本下拉框
    pending_modpack_modal_sync: bool,
    /// 本地整合包预览弹窗加载器版本回包后，在下一帧 `render` 同步加载器版本下拉框选项
    pending_modpack_loader_select_sync: bool,
    /// 程序主动改写实例名输入框时短暂屏蔽「手动编辑」标记
    suppress_name_edit_flag: bool,
    /// 系统托盘图标句柄（持有期间常驻托盘，Drop 时自动销毁）
    tray: Option<TrayController>,
    /// 系统托盘事件接收通道（交由 `main.rs` 顶层 App 任务消费，确保隐藏主窗口期间常驻存活）
    tray_rx: Option<async_channel::Receiver<TrayAction>>,
    /// 是否已经写过“隐藏到后台托盘”日志
    logged_tray_hide: bool,
    /// 组件事件订阅句柄集合
    _subscriptions: Vec<Subscription>,
}

impl HatchyApp {
    /// 初始化主窗口状态、绑定控件事件订阅，并触发后台初始扫描与自动静默续期。
    pub fn new(
        font_family: Option<&'static str>,
        startup_notice: NormalStartupNotice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (bridge, event_rx) = CoreBridge::start();
        let mut state = AppState::load_from_disk();

        apply_hatchy_theme_colors(
            state.effective_theme_mode(),
            state.colors(),
            font_family,
            Some(window),
            cx,
        );
        cx.set_reduce_motion(state.config.reduce_motion);

        let version_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索版本号（如 1.21.4）..."));
        let install_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("例如：1.21.4 或 1.21.4-Fabric_0.16.10")
        });
        let modrinth_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索 Modrinth 模组（如 Sodium、Lithium、JEI）...")
        });
        let curseforge_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索 CurseForge 模组（如 JEI、Create、JourneyMap）...")
        });
        let modpack_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索整合包（如 Fabulously Optimized、Better MC）...")
        });
        let resourcepack_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索资源包（如 Faithful、Fresh Animations）...")
        });
        let shader_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("搜索光影包（如 Complementary、BSL、Solas）...")
        });
        let init_mc_ver_items: Vec<SharedString> =
            build_mc_version_dropdown_items(state.version_manifest.as_ref())
                .into_iter()
                .map(SharedString::from)
                .collect();
        let modrinth_mc_ver_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(init_mc_ver_items), None, window, cx)
                .searchable(true)
        });
        let modpack_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入整合包实例名称"));
        let init_modpack_mc_items: Vec<SharedString> =
            build_modpack_mc_version_items(state.version_manifest.as_ref());
        let modpack_mc_ver_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(init_modpack_mc_items), None, window, cx)
                .searchable(true)
        });
        let modpack_loader_ver_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(Vec::<SharedString>::new()),
                None,
                window,
                cx,
            )
            .searchable(true)
        });
        let offline_username_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入离线玩家名"));
        let yggdrasil_server_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("皮肤站地址（如 https://littleskin.cn/api/yggdrasil）")
        });
        let yggdrasil_username_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("皮肤站账号 / 邮箱"));
        let yggdrasil_password_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("皮肤站密码");
            s.set_masked(true, window, cx);
            s
        });
        let init_proxy = state.config.proxy_url.clone().unwrap_or_default();
        let proxy_url_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("留空直连，或填 HTTP 代理如 http://127.0.0.1:7890");
            if !init_proxy.is_empty() {
                s.set_value(&init_proxy, window, cx);
            }
            s
        });
        let ver_jvm_args_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("例如：-XX:+UseG1GC -XX:+UnlockExperimentalVMOptions")
        });
        let ver_width_input = cx.new(|cx| InputState::new(window, cx).placeholder("宽（如 1280）"));
        let ver_height_input = cx.new(|cx| InputState::new(window, cx).placeholder("高（如 720）"));
        let ver_rename_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入新版本名称"));
        let mp_host_port_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("自动识别或填 25565"));
        let mp_room_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("默认使用世界标题"));
        let mp_host_password_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("留空则公开加入");
            s.set_masked(true, window, cx);
            s
        });
        let mp_extra_port_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("端口号（1024~65535）"));
        let mp_join_code_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("6 位房间码（如 H8K-39M）"));
        let mp_join_password_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("若房主设置了密码");
            s.set_masked(true, window, cx);
            s
        });

        let alloc_max = state.system_memory.allocatable_max_mb();
        let init_mem = state.config.max_memory_mb.clamp(1024, alloc_max) as f32;
        let memory_slider = cx.new(|_| {
            SliderState::new()
                .min(1024.0)
                .max(alloc_max as f32)
                .step(256.0)
                .default_value(init_mem)
        });
        let ver_memory_slider = cx.new(|_| {
            SliderState::new()
                .min(1024.0)
                .max(alloc_max as f32)
                .step(256.0)
                .default_value(init_mem)
        });

        let mut subscriptions = Vec::new();

        subscriptions.push(cx.subscribe(
            &version_search_input,
            |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.state.version_search = input.read(cx).value().to_string();
                    this.reset_core_version_list_scroll();
                    cx.notify();
                }
            },
        ));

        subscriptions.push(
            cx.subscribe(&install_name_input, |this, _, event: &InputEvent, _| {
                if matches!(event, InputEvent::Change)
                    && !this.suppress_name_edit_flag
                    && let DownloadCoreStep::Configure {
                        name_edited_manually,
                        ..
                    } = &mut this.state.download_core_step
                {
                    *name_edited_manually = true;
                }
            }),
        );

        subscriptions.push(cx.subscribe(
            &modrinth_mc_ver_select,
            |this, _, event: &SelectEvent<SearchableVec<SharedString>>, cx| {
                let SelectEvent::Confirm(opt_val) = event;
                let next_ver = opt_val
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != ALL_MC_VERSIONS_LABEL);
                if this.state.modrinth_filter_mc_version != next_ver {
                    this.state.modrinth_filter_mc_version = next_ver;
                    match this.state.download_tab {
                        DownloadTab::ModrinthMod => match this.state.mod_download_source {
                            ModDownloadSource::Modrinth => {
                                this.search_modrinth_current(ModrinthProjectType::Mod, cx);
                            }
                            ModDownloadSource::CurseForge => {
                                this.search_curseforge_current(cx);
                            }
                        },
                        DownloadTab::Modpack => {
                            this.search_modrinth_current(ModrinthProjectType::Modpack, cx);
                        }
                        DownloadTab::ResourcePack => {
                            this.search_modrinth_current(ModrinthProjectType::ResourcePack, cx);
                        }
                        DownloadTab::Shader => {
                            this.search_modrinth_current(ModrinthProjectType::Shader, cx);
                        }
                        DownloadTab::Core => cx.notify(),
                    }
                }
            },
        ));

        subscriptions.push(cx.subscribe(
            &modpack_mc_ver_select,
            |this, _, event: &SelectEvent<SearchableVec<SharedString>>, cx| {
                let SelectEvent::Confirm(opt_val) = event;
                let Some(next_ver) = opt_val
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                let mut fetch_kind: Option<LoaderKind> = None;
                if let Some(modal) = &mut this.state.modpack_import_modal
                    && modal.selected_mc_version.as_deref() != Some(next_ver.as_str())
                {
                    modal.selected_mc_version = Some(next_ver.clone());
                    if modal.selected_loader_kind != LoaderKind::Vanilla {
                        modal.selected_loader_version = None;
                        modal.available_loaders.clear();
                        modal.loader_error = None;
                        modal.loading_loaders = true;
                        fetch_kind = Some(modal.selected_loader_kind);
                        this.pending_modpack_loader_select_sync = true;
                    }
                }
                if let Some(kind) = fetch_kind {
                    this.bridge.send(CoreCommand::FetchLoaderVersions {
                        mc_version: next_ver,
                        loader_kind: kind,
                    });
                }
                cx.notify();
            },
        ));

        subscriptions.push(cx.subscribe(
            &modpack_loader_ver_select,
            |this, _, event: &SelectEvent<SearchableVec<SharedString>>, cx| {
                let SelectEvent::Confirm(opt_val) = event;
                let Some(next_lv) = opt_val
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                if let Some(modal) = &mut this.state.modpack_import_modal {
                    modal.selected_loader_version = Some(next_lv);
                }
                cx.notify();
            },
        ));

        let memory_slider_sub = Self::bind_global_memory_slider(&memory_slider, cx);
        let ver_memory_slider_sub = Self::bind_version_memory_slider(&ver_memory_slider, cx);

        // 后台初始任务：Java 扫描、全部已添加游戏目录实时扫描（用于聚合全局实例总数）、版本清单拉取
        state.manifest_loading = true;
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

        // 若已保存微软正版账号，启动时自动静默续期；外置账号同步校验刷新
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

        // 启动后台同步 MC 百科开源映射词库（优先秒级加载本地缓存，过期或缺失时自动静默联网更新）
        state.mcmod_syncing = true;
        bridge.send(CoreCommand::SyncMcmodDatabase {
            cache_dir: state.data_dir.join("mcmod"),
            force_refresh: false,
        });

        // 无阻塞消费后台 Tokio 核心事件
        cx.spawn(async move |this, cx| {
            while let Ok(event) = event_rx.recv().await {
                let updated = this.update(cx, |app, cx| {
                    app.handle_core_event(event, cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        // 后台实时刷新本机物理内存占用（每 2 秒在后台线程采集，主页/全局设置/版本设置同步实时更新）
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let fresh = cx
                    .background_executor()
                    .spawn(async { hatchy_core::system::query_system_memory() })
                    .await;
                let updated = this.update(cx, |app, cx| {
                    app.apply_live_system_memory(fresh, cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        // 阶段 3 启动反馈：更新成功或失败回滚后，首帧就绪即弹出简短中文轻提示
        if startup_notice.updated_from.is_some() || startup_notice.update_failed.is_some() {
            let updated_from = startup_notice.updated_from.clone();
            let update_failed = startup_notice.update_failed.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(350))
                    .await;
                let _ = this.update(cx, |app, cx| {
                    if let Some(old_ver) = updated_from {
                        let cur_ver = env!("CARGO_PKG_VERSION");
                        let msg = format!("已成功更新至 Hatchy v{cur_ver}（原 v{old_ver}）");
                        app.state.push_log(false, format!("[Updater/INFO] {msg}"));
                        app.show_toast(msg, cx);
                    } else if let Some(reason) = update_failed {
                        app.state.push_log(
                            true,
                            format!("[Updater/ERROR] 自动更新失败已回滚：{reason}"),
                        );
                        let ui_err = brief_ui_error(
                            &reason,
                            "自动更新失败，已保留原版本，请查看日志或手动下载",
                        );
                        app.show_toast(ui_err, cx);
                    }
                });
            })
            .detach();
        }

        // 若通过将整合包拖放到可执行文件上冷启动，首帧就绪后自动检测阻塞并启动安装流程
        if !startup_notice.open_paths.is_empty() {
            let open_paths = startup_notice.open_paths.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let _ = this.update(cx, |app, cx| {
                    app.handle_external_modpack_paths(&open_paths, cx);
                });
            })
            .detach();
        }

        // 仅在程序启动时后台静默检查一次更新（运行期间不再自动轮询）
        if state.config.auto_check_update {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let _ = this.update(cx, |app, cx| {
                    app.check_for_app_update(false, cx);
                });
            })
            .detach();
        }

        // 初始化系统托盘：事件循环交由 `main.rs` 的 App 级任务消费，
        // 这样点击主窗口关闭键时可直接隐藏（销毁）窗口而不退出进程，托盘与后台服务持续运行。
        let (tray_controller, tray_rx) = match init_system_tray(state.config.icon_pack) {
            Some((controller, rx)) => (Some(controller), Some(rx)),
            None => (None, None),
        };

        Self {
            state,
            version_search_input,
            install_name_input,
            modrinth_search_input,
            curseforge_search_input,
            modpack_search_input,
            resourcepack_search_input,
            shader_search_input,
            modrinth_mc_ver_select,
            modpack_name_input,
            modpack_mc_ver_select,
            modpack_loader_ver_select,
            offline_username_input,
            yggdrasil_server_input,
            yggdrasil_username_input,
            yggdrasil_password_input,
            proxy_url_input,
            ver_jvm_args_input,
            ver_width_input,
            ver_height_input,
            ver_rename_input,
            mp_host_port_input,
            mp_room_name_input,
            mp_host_password_input,
            mp_extra_port_input,
            mp_join_code_input,
            mp_join_password_input,
            memory_slider,
            ver_memory_slider,
            _ver_memory_slider_sub: ver_memory_slider_sub,
            _memory_slider_sub: memory_slider_sub,
            last_slider_max_mb: alloc_max,
            dragging_global_memory_slider: false,
            dragging_ver_memory_slider: false,
            logs_scroll_handle: UniformListScrollHandle::new(),
            core_versions_scroll_handle: UniformListScrollHandle::new(),
            ver_delete_focus_anchor: SmoothFocusAnchor::default(),
            home_picker_focus_anchor: SmoothFocusAnchor::default(),
            instances_list_focus_anchor: SmoothFocusAnchor::default(),
            skin_viewer: Skin3dViewerController::default(),
            bridge,
            font_family,
            toast_seq: 0,
            mr_detail_req_seq: 0,
            cf_detail_req_seq: 0,
            pending_install_name_sync: None,
            pending_ver_settings_sync: false,
            pending_mc_ver_select_sync: false,
            pending_modpack_modal_sync: false,
            pending_modpack_loader_select_sync: false,
            suppress_name_edit_flag: false,
            tray: tray_controller,
            tray_rx,
            logged_tray_hide: false,
            _subscriptions: subscriptions,
        }
    }

    /// 取出系统托盘事件通道供 App 级后台循环消费。
    pub fn take_tray_rx(&mut self) -> Option<async_channel::Receiver<TrayAction>> {
        self.tray_rx.take()
    }

    /// 从系统托盘重新打开主窗口时，重新绑定窗口主题并刷新界面。
    pub fn on_window_reopened(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        apply_hatchy_theme_colors(
            self.state.effective_theme_mode(),
            self.state.colors(),
            self.font_family,
            Some(window),
            cx,
        );
        cx.notify();
    }

    /// 主窗口关闭隐藏到系统托盘时记录一次提示日志。
    pub fn note_hidden_to_tray(&mut self) {
        if !self.logged_tray_hide {
            self.logged_tray_hide = true;
            self.state.push_log(
                false,
                "[Hatchy/INFO] 主窗口已隐藏到后台托盘，点击托盘图标可恢复，右键可完全退出",
            );
        }
    }

    /// 托盘「完全退出」前触发关闭游戏与联机会话，返回 `(需等待游戏, 需等待联机)`。
    pub fn prepare_quit(&mut self, cx: &mut Context<Self>) -> (bool, bool) {
        let mut need_wait_game = false;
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
        if self.state.multiplayer.active_room.is_some() {
            self.bridge.send(CoreCommand::LeaveMultiplayerRoom);
            need_wait_mp = true;
        }
        (need_wait_game, need_wait_mp)
    }

    /// 返回当前游戏进程与联机会话是否均已完全结束。
    pub fn is_quit_ready(&self) -> bool {
        let game_busy = matches!(
            self.state.launch_state,
            HatchLaunchState::Running { .. } | HatchLaunchState::Stopping { .. }
        );
        let mp_busy = self.state.multiplayer.active_room.is_some();
        !game_busy && !mp_busy
    }

    /// 处理后台 `hatchy-core` 推回的结构化事件。
    fn handle_core_event(&mut self, event: CoreEvent, cx: &mut Context<Self>) {
        match event {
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
                    self.set_version_java_mode(VersionJavaMode::Custom, Some(path), cx);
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
                // 忽略已被用户移除的目录的迟到扫描结果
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

                // 仅在当前选定启动版本为空或已失效时兜底更新，绝不因切换/扫描其他目录而篡改已选版本
                if self.state.reconcile_active_version() {
                    self.state.save_config();
                }
                if self.state.managing_version_target.is_some()
                    && self.state.version_manage_tab == VersionManageTab::Content
                {
                    self.state.reload_managed_version_content();
                }

                if self
                    .state
                    .managing_version_target
                    .as_ref()
                    .is_some_and(|(d, _)| d == &game_dir)
                {
                    self.state.reload_managed_mods();
                }
                cx.notify();
            }
            CoreEvent::ManifestLoaded(manifest) => {
                self.state.manifest_loading = false;
                self.state.manifest_error = None;
                self.state.push_log(
                    false,
                    format!(
                        "[Hatchy/INFO] 版本清单加载完成：共 {} 个版本，最新正式版 {}",
                        manifest.versions.len(),
                        manifest.latest.release
                    ),
                );
                self.state.version_manifest = Some(manifest);
                self.pending_mc_ver_select_sync = true;
                if self.state.modpack_import_modal.is_some() {
                    self.pending_modpack_modal_sync = true;
                }
                cx.notify();
            }
            CoreEvent::ManifestFailed(err) => {
                self.state.manifest_loading = false;
                self.state.manifest_error =
                    Some(brief_ui_error(&err, "拉取版本清单失败，请检查网络设置"));
                self.state
                    .push_log(true, format!("[Hatchy/WARN] 拉取版本清单失败：{err}"));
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
                    self.pending_modpack_loader_select_sync = true;
                }
                if let DownloadCoreStep::Configure {
                    mc_version: cur_mc,
                    loader_kind: cur_kind,
                    loader_version,
                    available_loaders,
                    loading_loaders,
                    loader_error,
                    name_edited_manually,
                } = &mut self.state.download_core_step
                    && *cur_mc == mc_version
                    && *cur_kind == loader_kind
                {
                    *loading_loaders = false;
                    *loader_error = None;
                    let picked = versions
                        .iter()
                        .find(|v| v.stable)
                        .or_else(|| versions.first())
                        .map(|v| v.version.clone());
                    *loader_version = picked.clone();
                    *available_loaders = versions;

                    if !*name_edited_manually {
                        let auto_name = format_default_instance_name(
                            &mc_version,
                            loader_kind,
                            picked.as_deref(),
                        );
                        self.pending_install_name_sync = Some(auto_name);
                    }
                }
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
                if let DownloadCoreStep::Configure {
                    mc_version: cur_mc,
                    loader_kind: cur_kind,
                    loading_loaders,
                    loader_error,
                    ..
                } = &mut self.state.download_core_step
                    && *cur_mc == mc_version
                    && *cur_kind == loader_kind
                {
                    *loading_loaders = false;
                    *loader_error = Some(ui_err);
                }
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
                if let Some(snap) = &snapshot
                    && let DownloadCoreStep::Installing {
                        stage,
                        percent,
                        speed_bps,
                        done_files,
                        total_files,
                        paused,
                        finished,
                        cancelled,
                        ..
                    } = &mut self.state.download_core_step
                    && !*finished
                    && !*cancelled
                {
                    *stage = snap.stage.clone();
                    *percent = snap.percent;
                    *speed_bps = snap.speed_bps;
                    *done_files = snap.done_files;
                    *total_files = snap.total_files;
                    *paused = snap.paused;
                }
                self.state.active_download = snapshot;
                cx.notify();
            }
            CoreEvent::LocalModpackInspected { pack_path, result } => {
                self.state.inspecting_modpack_path = None;
                match result {
                    Ok(preview) => {
                        if self.state.version_manifest.is_none() && !self.state.manifest_loading {
                            self.state.manifest_loading = true;
                            self.bridge.send(CoreCommand::FetchVersionManifest {
                                mirror: self.state.config.download_mirror,
                            });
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
                let inst_dir = game_dir.join("versions").join(&instance_name);
                if let DownloadCoreStep::Installing {
                    stage,
                    percent,
                    speed_bps,
                    paused,
                    finished,
                    instance_dir,
                    restricted_mods: restricted_slot,
                    import_warnings,
                    ..
                } = &mut self.state.download_core_step
                {
                    *stage = if restricted_count > 0 {
                        format!(
                            "「{instance_name}」导入完成，但有 {restricted_count} 个受限 Mod 需手动下载补齐"
                        )
                    } else {
                        format!("「{instance_name}」安装完成，可立即前往主页启动")
                    };
                    *percent = 100;
                    *speed_bps = 0;
                    *paused = false;
                    *finished = true;
                    *instance_dir = Some(inst_dir);
                    *restricted_slot = restricted_mods;
                    *import_warnings = warnings;
                }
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
                        "「{instance_name}」导入完成，另有 {restricted_count} 个受限 Mod 需在下方手动补齐"
                    )
                } else {
                    format!("实例「{instance_name}」安装完成！")
                };
                self.show_toast(toast_msg, cx);
            }
            CoreEvent::InstallCancelled { instance_name } => {
                if let DownloadCoreStep::Installing {
                    stage,
                    speed_bps,
                    paused,
                    cancelled,
                    ..
                } = &mut self.state.download_core_step
                {
                    *stage = format!("已取消「{instance_name}」的下载安装任务");
                    *speed_bps = 0;
                    *paused = false;
                    *cancelled = true;
                }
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
                if let DownloadCoreStep::Installing {
                    stage,
                    speed_bps,
                    paused,
                    error: err_slot,
                    ..
                } = &mut self.state.download_core_step
                {
                    *stage = "安装过程中遇到错误".to_string();
                    *speed_bps = 0;
                    *paused = false;
                    *err_slot = Some(ui_err.clone());
                }
                self.state.push_log(
                    true,
                    format!("[Hatchy/ERROR] 安装「{instance_name}」失败：{error}"),
                );
                self.show_toast(ui_err, cx);
            }
            CoreEvent::ModrinthSearchLoaded {
                project_type,
                hits,
                total_hits,
                append,
            } => {
                if !append {
                    self.state.modrinth_loading = false;
                    self.state.modrinth_error = None;
                }
                let icon_urls: Vec<String> = hits
                    .iter()
                    .filter_map(|h| h.icon_url.clone())
                    .filter(|u| !u.trim().is_empty())
                    .collect();
                let batch_empty = hits.is_empty();
                let list = match project_type {
                    ModrinthProjectType::Mod => &mut self.state.modrinth_mod_hits,
                    ModrinthProjectType::Modpack => &mut self.state.modrinth_pack_hits,
                    ModrinthProjectType::ResourcePack => &mut self.state.modrinth_rp_hits,
                    ModrinthProjectType::Shader => &mut self.state.modrinth_shader_hits,
                };
                if append {
                    let mut existing: HashSet<String> =
                        list.iter().map(|h| h.project_id.clone()).collect();
                    for h in hits {
                        if existing.insert(h.project_id.clone()) {
                            list.push(h);
                        }
                    }
                } else {
                    *list = hits;
                }
                let loaded_len = list.len();
                let page = self.state.modrinth_page_mut(project_type);
                page.loading_more = false;
                page.total_hits = total_hits.max(loaded_len);
                page.exhausted = batch_empty || (total_hits > 0 && loaded_len >= total_hits);
                if !append {
                    page.scroll_reset_epoch = page.scroll_reset_epoch.wrapping_add(1);
                }
                self.enqueue_remote_icons(icon_urls);
                cx.notify();
            }
            CoreEvent::ModrinthSearchFailed {
                project_type,
                error,
                append,
            } => {
                if append {
                    self.state.modrinth_page_mut(project_type).loading_more = false;
                    self.state
                        .push_log(true, format!("[Modrinth/WARN] 加载下一页失败：{error}"));
                } else {
                    self.state.modrinth_loading = false;
                    self.state.modrinth_error =
                        Some(brief_ui_error(&error, "检索失败，请检查网络连接后重试"));
                    self.state
                        .push_log(true, format!("[Modrinth/WARN] 检索失败：{error}"));
                }
                cx.notify();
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
                if let Some(detail) = &mut self.state.modrinth_project_detail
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

                        // 若用户尚未手动交互，随每次增量合并自动聚焦到「当前排序后的第 1 个版本分组」
                        // （有外部筛选 MC 版本时优先聚焦该版本，否则严格只展开排在最前面的最新版本）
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
                        // 资源包与光影包默认选中全部分组；模组与整合包优先选中筛选加载器或常见加载器首组
                        let chosen_group = match detail.project_type {
                            ModrinthProjectType::ResourcePack | ModrinthProjectType::Shader => {
                                "all".to_string()
                            }
                            ModrinthProjectType::Mod | ModrinthProjectType::Modpack => {
                                let preferred = detail
                                    .preferred_loader
                                    .or(self.state.modrinth_filter_loader)
                                    .filter(|l| *l != LoaderKind::Vanilla)
                                    .map(|l| l.slug().to_string());
                                preferred
                                    .filter(|p| {
                                        versions.iter().any(|v| {
                                            v.loaders.iter().any(|l| l.eq_ignore_ascii_case(p))
                                        })
                                    })
                                    .or_else(|| {
                                        ["fabric", "neoforge", "forge", "quilt"]
                                            .into_iter()
                                            .find(|&slug| {
                                                versions.iter().any(|v| {
                                                    v.loaders
                                                        .iter()
                                                        .any(|l| l.eq_ignore_ascii_case(slug))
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
            CoreEvent::ModrinthProjectVersionsFailed {
                project_id,
                request_id,
                error,
                append,
            } => {
                if let Some(detail) = &mut self.state.modrinth_project_detail
                    && detail.hit.project_id == project_id
                    && detail.request_id == request_id
                {
                    detail.loading_more_versions = false;
                    if !append {
                        detail.loading = false;
                        detail.error = Some(brief_ui_error(&error, "拉取版本列表失败，请稍后重试"));
                    }
                }
                self.state.push_log(
                    true,
                    format!("[Modrinth/WARN] 拉取项目版本列表失败：{error}"),
                );
                cx.notify();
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
            CoreEvent::LocalModUpdatesChecked {
                version_dir,
                result,
            } => {
                self.state.checking_mod_updates = false;
                let still_same = self
                    .state
                    .managing_version()
                    .is_some_and(|v| v.version_dir == version_dir);
                match result {
                    Ok(map) => {
                        let recognized = map.len();
                        let updatable = map.values().filter(|info| info.has_update()).count();
                        if still_same {
                            self.state.local_mod_updates = map;
                        }
                        let msg = if recognized == 0 {
                            "未在 Modrinth 匹配到当前目录中的 Mod 文件".to_string()
                        } else if updatable == 0 {
                            format!("已识别 {recognized} 个 Modrinth 模组，全部均为最新版本")
                        } else {
                            format!("已识别 {recognized} 个模组，发现 {updatable} 个可更新版本")
                        };
                        self.state.push_log(false, format!("[Modrinth/INFO] {msg}"));
                        self.show_toast(msg, cx);
                    }
                    Err(err) => {
                        self.state.push_log(
                            true,
                            format!("[Modrinth/WARN] 检查本地 Mod 更新失败：{err}"),
                        );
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
                if self
                    .state
                    .managing_version()
                    .is_some_and(|v| v.version_dir == version_dir)
                {
                    self.state.reload_managed_mods();
                    self.state.local_mod_updates.clear();
                }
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
                    format!("[Auth/INFO] 本地微软回调监听已就绪 (127.0.0.1:{port})，已打开浏览器等待授权"),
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
                    },
                );

                self.state.account_store.upsert(
                    StoredAccount {
                        id: uuid.clone(),
                        username: username.clone(),
                        uuid,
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

                if silent {
                    self.state.push_log(
                        false,
                        format!("[Auth/INFO] 微软正版账号「{username}」已自动静默续期"),
                    );
                    if let Some(pending) = self.state.pending_wardrobe_action.take() {
                        self.dispatch_wardrobe_action(pending, cx);
                    }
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
                    if let Some(pending) = self.state.pending_wardrobe_action.take() {
                        self.dispatch_wardrobe_action(pending, cx);
                    }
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
            CoreEvent::MsAuthFailed { silent, error } => {
                self.state.ms_refresh_inflight.clear();
                let ui_err = brief_ui_error(&error, "正版登录状态已过期，请重新登录微软账号");
                if silent {
                    self.state
                        .push_log(true, format!("[Auth/WARN] 微软自动静默续期失败：{error}"));
                    if self.state.pending_wardrobe_action.take().is_some() {
                        self.state.wardrobe.loading = false;
                        self.state.wardrobe.busy = false;
                        self.state.wardrobe.error = Some(ui_err.clone());
                    }
                    if self.state.pending_launch_after_refresh {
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
                hits,
                total_count,
                append,
            } => {
                if !append {
                    self.state.curseforge_loading = false;
                    self.state.curseforge_error = None;
                }
                let icon_urls: Vec<String> = hits
                    .iter()
                    .filter_map(|h| h.icon_url.clone())
                    .filter(|u| !u.trim().is_empty())
                    .collect();
                let batch_empty = hits.is_empty();
                if append {
                    let mut existing: HashSet<u64> = self
                        .state
                        .curseforge_mod_hits
                        .iter()
                        .map(|h| h.id)
                        .collect();
                    for h in hits {
                        if existing.insert(h.id) {
                            self.state.curseforge_mod_hits.push(h);
                        }
                    }
                } else {
                    self.state.curseforge_mod_hits = hits;
                }
                let loaded_len = self.state.curseforge_mod_hits.len();
                let page = &mut self.state.curseforge_mod_page;
                page.loading_more = false;
                page.total_hits = total_count.max(loaded_len);
                page.exhausted = batch_empty || (total_count > 0 && loaded_len >= total_count);
                if !append {
                    page.scroll_reset_epoch = page.scroll_reset_epoch.wrapping_add(1);
                }
                self.enqueue_remote_icons(icon_urls);
                cx.notify();
            }
            CoreEvent::CurseForgeSearchFailed { error, append } => {
                if append {
                    self.state.curseforge_mod_page.loading_more = false;
                    self.state.push_log(
                        true,
                        format!("[CurseForge/WARN] 加载下一页模组失败：{error}"),
                    );
                } else {
                    self.state.curseforge_loading = false;
                    self.state.curseforge_error =
                        Some(brief_ui_error(&error, "模组检索失败，请检查网络后重试"));
                    self.state
                        .push_log(true, format!("[CurseForge/WARN] 模组检索失败：{error}"));
                }
                cx.notify();
            }
            CoreEvent::CurseForgeFilesLoaded {
                mod_id,
                request_id,
                files,
                total_count,
                append,
                finished,
            } => {
                if let Some(detail) = &mut self.state.curseforge_mod_detail
                    && detail.hit.id == mod_id
                    && detail.request_id == request_id
                {
                    detail.total_files_count = total_count.max(detail.files.len());
                    detail.loading_all_files = !finished;
                    if append {
                        let mut existing_ids: HashSet<u64> =
                            detail.files.iter().map(|f| f.id).collect();
                        for f in files {
                            if existing_ids.insert(f.id) {
                                detail.files.push(f);
                            }
                        }
                        detail.files.sort_by(|a, b| b.file_date.cmp(&a.file_date));
                        detail.total_files_count = detail.total_files_count.max(detail.files.len());

                        // 若用户尚未手动操作，随每次增量合并自动只展开「当前排序后的第 1 个版本分组」
                        // （有外部筛选 MC 版本时优先展开该版本，否则严格聚焦排在最前面的最新版本）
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

                        // 从拉取到的文件与模组元信息中收集实际支持的加载器集合，优先选中外部传递的加载器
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
                            .or(self.state.modrinth_filter_loader)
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
            CoreEvent::CurseForgeFilesFailed {
                mod_id,
                request_id,
                error,
                append,
            } => {
                if let Some(detail) = &mut self.state.curseforge_mod_detail
                    && detail.hit.id == mod_id
                    && detail.request_id == request_id
                {
                    detail.loading_all_files = false;
                    if !append {
                        detail.loading = false;
                        detail.error = Some(brief_ui_error(&error, "拉取版本列表失败，请稍后重试"));
                    }
                }
                self.state.push_log(
                    true,
                    format!("[CurseForge/WARN] 拉取模组文件列表失败：{error}"),
                );
                cx.notify();
            }
            CoreEvent::RemoteIconCached { url, path } => {
                self.state.mod_icon_inflight.remove(&url);
                self.state.mod_icon_cache.insert(url, path);
                cx.notify();
            }
            CoreEvent::ModDependenciesMetaLoaded {
                source,
                request_id,
                items,
            } => {
                let mut icon_urls = Vec::new();
                match source {
                    ModDownloadSource::Modrinth => {
                        if let Some(detail) = &mut self.state.modrinth_project_detail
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
                        if let Some(detail) = &mut self.state.curseforge_mod_detail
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
                        self.refresh_playtime_dashboard_silent();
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
                        self.refresh_playtime_dashboard_silent();
                        if self.state.active_route == AppRoute::Playtime {
                            cx.notify();
                        }
                    }
                }
            }
            CoreEvent::GameLogLine { is_stderr, line } => {
                self.state.push_log(is_stderr, line);
                if self.state.active_route == AppRoute::Logs {
                    let count = self.state.filtered_logs().len();
                    if count > 0 {
                        self.logs_scroll_handle
                            .scroll_to_item(count - 1, ScrollStrategy::Bottom);
                    }
                }
                cx.notify();
            }
            CoreEvent::GameExited {
                exit_code,
                elapsed_secs,
                user_stopped,
            } => {
                self.state.launch_state = HatchLaunchState::Idle;
                self.state.active_download = None;
                self.state.active_playtime_started = None;
                // 若由用户手动停止且进程非零退出（例如超时兜底或二次强制终止返回 1），
                // 向 SQLite 记录为 None 而非异常退出码，避免游玩统计误判为“启动崩溃”。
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
                    } else {
                        self.refresh_playtime_dashboard_silent();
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
                self.state.active_download = None;
                self.state
                    .push_log(true, format!("[Hatchy/ERROR] 启动失败：{err}"));
                self.show_toast(
                    brief_ui_error(&err, "游戏启动失败，请检查 Java 或版本完整性"),
                    cx,
                );
            }
            CoreEvent::WardrobeProfileLoaded {
                uuid,
                profile,
                skin_texture,
                skin_png_bytes,
                cape_texture,
                cape_previews,
                notice,
            } => {
                if let Some(active_skin) = profile.active_skin() {
                    self.state.wardrobe.selected_variant =
                        SkinModelVariant::from_str_lossy(&active_skin.variant);
                    if let Some(acc) = self
                        .state
                        .account_store
                        .accounts
                        .iter_mut()
                        .find(|a| a.uuid == uuid)
                    {
                        acc.skin_url = Some(active_skin.url.clone());
                        self.state.save_accounts();
                    }
                }
                if let Some(tex) = skin_texture {
                    self.state.wardrobe.current_skin_png =
                        skin_png_bytes.or_else(|| tex.to_png_bytes().ok());
                    self.state.wardrobe.skin_texture = tex;
                    self.state.wardrobe.current_skin_label = "当前云端皮肤".to_string();
                } else {
                    let fallback = SkinTextureData::default_hatchy_skin();
                    self.state.wardrobe.current_skin_png = fallback.to_png_bytes().ok();
                    self.state.wardrobe.skin_texture = std::sync::Arc::new(fallback);
                    self.state.wardrobe.current_skin_label = "默认预览皮肤".to_string();
                }
                self.state.wardrobe.cape_texture = cape_texture;
                self.state.wardrobe.cape_previews = cape_previews;
                self.state.wardrobe.texture_epoch =
                    self.state.wardrobe.texture_epoch.wrapping_add(1);
                self.state.wardrobe.account_uuid = Some(uuid);
                self.state.wardrobe.profile = Some(profile);
                self.state.wardrobe.loading = false;
                self.state.wardrobe.busy = false;
                self.state.wardrobe.error = None;
                self.state.wardrobe.previewing_local_skin_id = None;
                if let Some(msg) = notice {
                    self.state.push_log(false, format!("[Wardrobe/INFO] {msg}"));
                    self.show_toast(msg, cx);
                } else {
                    cx.notify();
                }
            }
            CoreEvent::WardrobeActionFailed { uuid: _, error } => {
                let ui_err = brief_ui_error(&error, "皮肤或披风同步失败，请稍后重试");
                self.state.wardrobe.loading = false;
                self.state.wardrobe.busy = false;
                self.state.wardrobe.error = Some(ui_err.clone());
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
                                // 手动检查发现新版本，直接打开详情弹窗
                                self.state.update_modal_open = true;
                                cx.notify();
                            } else {
                                // 后台自动检查仅在标题栏点亮胶囊并轻提示，不强行打断当前操作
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
                let bg_download_active =
                    self.state.active_download.is_some() || self.state.java_download.is_some();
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
                    // 准备完毕且无游戏/下载阻塞时，直接拉起自举更新器并重启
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
                self.state.multiplayer.lan_worlds = worlds;
                if let Some(sel) = self.state.multiplayer.selected_lan_port
                    && !self
                        .state
                        .multiplayer
                        .lan_worlds
                        .iter()
                        .any(|w| w.port == sel)
                {
                    self.state.multiplayer.selected_lan_port = None;
                }
                cx.notify();
            }
            CoreEvent::MultiplayerConnected(summary) => {
                self.state.multiplayer.busy = false;
                self.state.multiplayer.busy_label.clear();
                self.state.multiplayer.error = None;
                self.state.multiplayer.host_metrics = Default::default();
                let code = summary.room_code.clone();
                self.state.multiplayer.active_room = Some(summary);
                self.state.push_log(
                    false,
                    format!("[Multiplayer/INFO] 联机会话已就绪，房间码：{code}"),
                );
                self.show_toast("联机房间已就绪", cx);
                cx.notify();
            }
            CoreEvent::MultiplayerHostMetricsUpdated(metrics) => {
                self.state.multiplayer.host_metrics = metrics;
                cx.notify();
            }
            CoreEvent::MultiplayerDisconnected { reason } => {
                self.state.multiplayer.busy = false;
                self.state.multiplayer.busy_label.clear();
                self.state.multiplayer.active_room = None;
                self.state.multiplayer.host_metrics = Default::default();
                if let Some(msg) = reason {
                    self.state.multiplayer.error = Some(msg.clone());
                    self.state
                        .push_log(true, format!("[Multiplayer/WARN] 联机断开：{msg}"));
                } else {
                    self.show_toast("已退出联机房间", cx);
                }
                cx.notify();
            }
            CoreEvent::MultiplayerFailed(err) => {
                self.state.multiplayer.busy = false;
                self.state.multiplayer.busy_label.clear();
                self.state.multiplayer.error = Some(err.clone());
                self.state
                    .push_log(true, format!("[Multiplayer/ERROR] {err}"));
                cx.notify();
            }
        }
    }

    // ========================================================================
    // 启动器自动更新（双源检查、下载校验与自举重启）
    // ========================================================================

    /// 触发启动器更新检查（`manual = true` 为用户点击检查，`false` 为启动静默检查）。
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
        // 若已有就绪包，手动点击直接打开弹窗方便立即重启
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

    /// 切换「启动时自动检查更新」开关并持久化至 `config.toml`。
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

    /// 打开全局自动更新详情弹窗。
    pub fn open_update_modal(&mut self, cx: &mut Context<Self>) {
        if self.state.app_update_state.available_update().is_some() {
            self.state.update_modal_open = true;
            cx.notify();
        }
    }

    /// 关闭全局自动更新详情弹窗（不影响后台下载进度与就绪状态）。
    pub fn close_update_modal(&mut self, cx: &mut Context<Self>) {
        self.state.update_modal_open = false;
        cx.notify();
    }

    /// 开始下载并校验当前检测到的新版本更新包。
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

    /// 取消正在进行的更新包下载任务。
    pub fn cancel_app_update_download(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.state.app_update_state,
            AppUpdateState::Downloading { .. }
        ) {
            self.bridge.send(CoreCommand::CancelAppUpdate);
            cx.notify();
        }
    }

    /// 跳过当前提示的新版本（持久化至 `config.toml`，后台自动检查将不再重复提醒该版本）。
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

    /// 阶段 1 -> 阶段 2：检查游戏/下载保护并拉起自举无头更新器，随后退出旧进程。
    pub fn restart_and_apply_update(&mut self, cx: &mut Context<Self>) {
        let AppUpdateState::ReadyToInstall {
            update,
            stage_dir,
            stage_exe,
        } = self.state.app_update_state.clone()
        else {
            return;
        };

        // 保护 1：游戏正在启动/运行/停止中时禁止重启，避免丢失游玩时长与子进程句柄
        if !matches!(self.state.launch_state, HatchLaunchState::Idle) {
            self.show_toast("更新包已就绪，请退出游戏后再点击重启更新", cx);
            return;
        }

        // 保护 2：存在未完成的资源或 Java 下载任务时提醒稍候
        if self.state.active_download.is_some() || self.state.java_download.is_some() {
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
    // 账号管理与微软自动静默续期
    // ========================================================================

    pub fn open_account_modal(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.state.account_modal_open = true;
        self.state.account_modal_tab = AccountModalTab::List;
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
            // 切换账号时重置皮肤衣橱云端状态，若正处于衣橱页且切到正版账号则自动刷新
            self.state.wardrobe.account_uuid = None;
            self.state.wardrobe.profile = None;
            self.state.wardrobe.cape_texture = None;
            self.state.wardrobe.cape_previews.clear();
            self.state.wardrobe.error = None;
            self.state.wardrobe.previewing_local_skin_id = None;
            let fallback = SkinTextureData::default_hatchy_skin();
            self.state.wardrobe.current_skin_png = fallback.to_png_bytes().ok();
            self.state.wardrobe.current_skin_label = "Steve".to_string();
            self.state.wardrobe.skin_texture = std::sync::Arc::new(fallback);
            self.state.wardrobe.texture_epoch = self.state.wardrobe.texture_epoch.wrapping_add(1);
            // 切换到微软正版或外置账号时若内存令牌尚未就绪，后台自动静默刷新（去重防 429）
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
            if self.state.active_route == AppRoute::Wardrobe && kind == StoredAccountKind::Microsoft
            {
                self.refresh_wardrobe_profile(cx);
            }
            self.show_toast(format!("已切换当前账号：{name}"), cx);
        }
    }

    /// 拖拽重排已保存账号顺序并原子持久化至 `accounts.toml`（不改变当前激活账号）。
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

    pub fn add_offline_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let username = self
            .offline_username_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if username.is_empty() {
            self.show_toast("请输入有效的离线玩家名", cx);
            return;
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
        self.offline_username_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.state.account_modal_tab = AccountModalTab::List;
        self.show_toast(format!("已添加并切换至离线账号：{username}"), cx);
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

    /// 快捷填充常见外置皮肤站地址（如 LittleSkin）。
    pub fn fill_yggdrasil_preset_url(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.yggdrasil_server_input.update(cx, |input, cx| {
            input.set_value(url, window, cx);
        });
        cx.notify();
    }

    /// 提交外置皮肤站账号密码认证。
    pub fn start_yggdrasil_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let server_url = self
            .yggdrasil_server_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let username = self
            .yggdrasil_username_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let password = self.yggdrasil_password_input.read(cx).value().to_string();
        if server_url.is_empty() || username.is_empty() || password.is_empty() {
            self.show_toast("请完整填写皮肤站地址、账号与密码", cx);
            return;
        }
        // 登录提交后立即清空密码输入框，减少敏感明文驻留
        self.yggdrasil_password_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.state.yggdrasil_login_state = YggdrasilLoginState::Authenticating;
        self.bridge.send(CoreCommand::AuthenticateYggdrasil {
            server_url,
            username,
            password,
        });
        cx.notify();
    }

    /// 多角色外置账号下选中某个角色完成登录保存。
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

    pub fn copy_text(&mut self, text: &str, toast: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        self.show_toast(toast, cx);
    }

    pub fn open_external_url(&mut self, url: &str, cx: &mut Context<Self>) {
        let url = url.trim();
        #[cfg(windows)]
        let res = {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            if url.starts_with("https://") || url.starts_with("http://") {
                // 使用 rundll32 直接调用系统默认浏览器，避免 cmd.exe 将查询串中的 '&' 误解析为命令分隔符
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

    // ========================================================================
    // 多游戏目录管理、动态扫描与本地 Mod 管理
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

    /// 弹窗回调：用户确认自动创建系统默认游戏目录并继续挂起操作。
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
            Err(err) => {
                self.show_toast(err, cx);
            }
        }
    }

    /// 弹窗回调：用户选择手动添加已有游戏目录，选定后激活并继续挂起操作。
    pub fn confirm_prompt_browse_game_dir(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("选择目录")),
        });

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                let _ = this.update(cx, |app, cx| {
                    let pending = app.state.empty_game_dir_prompt.take();
                    app.add_and_activate_game_dir(selected.clone(), cx);
                    if let Some(action) = pending {
                        app.resume_pending_game_dir_action(action, selected, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn resume_pending_game_dir_action(
        &mut self,
        action: PendingGameDirAction,
        game_dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        match action {
            PendingGameDirAction::StartWizardInstall {
                mc_version,
                loader_kind,
                loader_version,
                instance_name,
            } => {
                self.execute_wizard_install_in_dir(
                    game_dir,
                    mc_version,
                    loader_kind,
                    loader_version,
                    instance_name,
                    cx,
                );
            }
            PendingGameDirAction::InstallModrinthModpack { project_id, title } => {
                self.execute_modrinth_modpack_in_dir(game_dir, project_id, title, cx);
            }
            PendingGameDirAction::InstallModrinthModpackVersion { version, title } => {
                self.execute_modrinth_modpack_version_in_dir(game_dir, version, title, cx);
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

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                let _ = this.update(cx, |app, cx| {
                    app.add_and_activate_game_dir(selected, cx);
                });
            }
        })
        .detach();
    }

    fn add_and_activate_game_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if !self.state.config.game_dirs.contains(&dir) {
            self.state.config.game_dirs.push(dir.clone());
        }
        self.state.config.active_game_dir = Some(dir.clone());
        self.state.managing_version_target = None;
        self.instances_list_focus_anchor.request_focus_center();
        self.state.save_config();
        self.bridge.send(CoreCommand::ScanGameDir {
            game_dir: dir.clone(),
        });
        self.show_toast(format!("已添加并浏览游戏目录：{}", dir.display()), cx);
    }

    /// 切换「实例管理」当前浏览的游戏目录；绝不更改当前选定要启动的游戏版本。
    pub fn switch_active_game_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if self.state.config.active_game_dir.as_ref() == Some(&dir) {
            return;
        }
        self.state.config.active_game_dir = Some(dir.clone());
        self.state.managing_version_target = None;
        self.instances_list_focus_anchor.request_focus_center();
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
        if self
            .state
            .managing_version_target
            .as_ref()
            .is_some_and(|(d, _)| d == dir)
        {
            self.state.managing_version_target = None;
            self.state.current_mod_files.clear();
        }
        // 仅当被移除的目录正是当前选定版本所属目录时，才兜底切换到其他剩余目录的可用版本
        self.state.reconcile_active_version();
        self.state.save_config();
        self.show_toast("已从列表移除该游戏目录（不会删除磁盘文件）", cx);
    }

    /// 精确选定某个游戏目录下的某个版本作为当前待启动游戏版本。
    pub fn select_version(&mut self, game_dir: PathBuf, name: &str, cx: &mut Context<Self>) {
        if self.state.version_exists(&game_dir, name) {
            self.state.config.active_version_game_dir = Some(game_dir);
            self.state.config.active_version_name = Some(name.to_string());
            self.state.instance_picker_open = false;
            self.state.save_config();
            self.show_toast(format!("当前活动版本已切换为：{name}"), cx);
        }
    }

    /// 进入某个版本的「独立管理页面」，左侧边栏自动切换为版本专属菜单，并记住返回来源页。
    pub fn enter_version_manage(
        &mut self,
        game_dir: PathBuf,
        ver_name: &str,
        tab: VersionManageTab,
        return_route: AppRoute,
        cx: &mut Context<Self>,
    ) {
        let has_mods_dir = self
            .state
            .versions_by_dir
            .get(&game_dir)
            .and_then(|list| list.iter().find(|v| v.name == ver_name))
            .is_some_and(|v| v.has_mods_dir());
        let resolved_tab = if tab == VersionManageTab::Mods && !has_mods_dir {
            VersionManageTab::Overview
        } else {
            tab
        };
        self.state.version_manage_return_route = return_route;
        self.state.active_route = AppRoute::Instances;
        self.state.managing_version_target = Some((game_dir, ver_name.to_string()));
        self.state.version_manage_tab = resolved_tab;
        self.state.confirming_delete_version = false;
        self.state.active_resource_link_picker = None;
        self.state.local_mod_updates.clear();
        self.state.checking_mod_updates = false;
        self.state.reload_managed_mods();
        self.state.reload_managed_version_settings();
        if resolved_tab == VersionManageTab::Content {
            self.state.reload_managed_version_content();
        } else {
            self.state.version_content_snapshot = None;
        }
        self.pending_ver_settings_sync = true;
        cx.notify();
    }

    /// 退出版本独立管理模式，恢复全局导航侧边栏并返回进入前的来源页面（主页或实例管理）。
    pub fn exit_version_manage(&mut self, cx: &mut Context<Self>) {
        let return_to = self.state.version_manage_return_route;
        self.state.managing_version_target = None;
        self.state.confirming_delete_version = false;
        self.state.active_resource_link_picker = None;
        self.state.version_content_snapshot = None;
        self.state.local_mod_updates.clear();
        self.state.current_mod_files.clear();
        self.state.active_route = return_to;
        if return_to == AppRoute::Instances {
            self.instances_list_focus_anchor.request_focus_center();
        }
        cx.notify();
    }

    pub fn switch_version_manage_tab(&mut self, tab: VersionManageTab, cx: &mut Context<Self>) {
        self.state.version_manage_tab = tab;
        self.state.confirming_delete_version = false;
        self.state.active_resource_link_picker = None;
        if tab == VersionManageTab::Mods {
            self.state.reload_managed_mods();
        } else if tab == VersionManageTab::Content {
            self.state.reload_managed_version_content();
        } else if tab == VersionManageTab::Settings {
            self.state.reload_managed_version_settings();
            self.pending_ver_settings_sync = true;
        }
        cx.notify();
    }

    // ========================================================================
    // 单版本独立配置覆写与实例维护操作（Phase 7.1）
    // ========================================================================

    fn persist_managing_version_settings(&mut self) -> Result<(), String> {
        let Some(ver) = self.state.managing_version() else {
            return Err("未找到当前正在管理的版本".into());
        };
        let dir = ver.version_dir.clone();
        self.state
            .managing_version_settings
            .save(&dir)
            .map_err(|e| e.to_string())
    }

    fn bind_global_memory_slider(
        slider: &Entity<SliderState>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(slider, |this, _, event: &SliderEvent, cx| {
            let max_mb = this.state.system_memory.allocatable_max_mb();
            match event {
                SliderEvent::Change(val) => {
                    this.dragging_global_memory_slider = true;
                    let mb = (val.end().round() as u32).clamp(1024, max_mb);
                    if this.state.config.max_memory_mb != mb {
                        this.state.config.max_memory_mb = mb;
                        cx.notify();
                    }
                }
                SliderEvent::Release(val) => {
                    this.dragging_global_memory_slider = false;
                    let mb = (val.end().round() as u32).clamp(1024, max_mb);
                    this.state.config.max_memory_mb = mb;
                    this.state.save_config();
                    this.show_toast(format!("全局最大堆内存已保存：{mb} MB"), cx);
                }
            }
        })
    }

    fn bind_version_memory_slider(
        slider: &Entity<SliderState>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(slider, |this, _, event: &SliderEvent, cx| {
            let max_mb = this.state.system_memory.allocatable_max_mb();
            match event {
                SliderEvent::Change(val) => {
                    this.dragging_ver_memory_slider = true;
                    let mb = (val.end().round() as u32).clamp(1024, max_mb);
                    if this.state.managing_version_settings.max_memory_mb != Some(mb) {
                        this.state.managing_version_settings.max_memory_mb = Some(mb);
                        cx.notify();
                    }
                }
                SliderEvent::Release(val) => {
                    this.dragging_ver_memory_slider = false;
                    let mb = (val.end().round() as u32).clamp(1024, max_mb);
                    this.state.managing_version_settings.max_memory_mb = Some(mb);
                    match this.persist_managing_version_settings() {
                        Ok(()) => {
                            this.show_toast(format!("当前版本独立最大内存已保存：{mb} MB"), cx);
                        }
                        Err(err) => {
                            this.show_error_toast("保存版本内存设置失败", err, cx);
                        }
                    }
                }
            }
        })
    }

    /// 接收后台实时探测到的本机内存快照，更新内存指示条并在未拖动时平滑同步滑块上限。
    fn apply_live_system_memory(
        &mut self,
        fresh: hatchy_core::system::SystemMemoryInfo,
        cx: &mut Context<Self>,
    ) {
        if self.state.system_memory == fresh {
            return;
        }
        self.state.system_memory = fresh;
        let new_max = fresh.allocatable_max_mb();
        if new_max != self.last_slider_max_mb {
            if !self.dragging_global_memory_slider {
                self.sync_global_memory_slider_from_state(cx);
            }
            if !self.dragging_ver_memory_slider {
                self.sync_version_memory_slider_from_state(cx);
            }
            if !self.dragging_global_memory_slider && !self.dragging_ver_memory_slider {
                self.last_slider_max_mb = new_max;
            }
        }
        let showing_memory_view =
            matches!(self.state.active_route, AppRoute::Home | AppRoute::Settings)
                || (self.state.active_route == AppRoute::Instances
                    && self.state.managing_version_target.is_some()
                    && self.state.version_manage_tab == VersionManageTab::Settings);
        if showing_memory_view {
            cx.notify();
        }
    }

    fn sync_version_memory_slider_from_state(&mut self, cx: &mut Context<Self>) {
        let max_mb = self.state.system_memory.allocatable_max_mb();
        let current_mb = self
            .state
            .managing_version_settings
            .max_memory_mb
            .unwrap_or(self.state.config.max_memory_mb)
            .clamp(1024, max_mb);
        let slider = cx.new(|_| {
            SliderState::new()
                .min(1024.0)
                .max(max_mb as f32)
                .step(256.0)
                .default_value(current_mb as f32)
        });
        self._ver_memory_slider_sub = Self::bind_version_memory_slider(&slider, cx);
        self.ver_memory_slider = slider;
    }

    fn sync_global_memory_slider_from_state(&mut self, cx: &mut Context<Self>) {
        let max_mb = self.state.system_memory.allocatable_max_mb();
        let current_mb = self.state.config.max_memory_mb.clamp(1024, max_mb);
        let slider = cx.new(|_| {
            SliderState::new()
                .min(1024.0)
                .max(max_mb as f32)
                .step(256.0)
                .default_value(current_mb as f32)
        });
        self._memory_slider_sub = Self::bind_global_memory_slider(&slider, cx);
        self.memory_slider = slider;
    }

    /// 刷新本机实时内存并按最新「设备上限 - 已使用内存」重建版本独立内存滑块。
    fn rebuild_version_memory_slider(&mut self, cx: &mut Context<Self>) {
        self.state.refresh_system_memory();
        self.last_slider_max_mb = self.state.system_memory.allocatable_max_mb();
        self.sync_version_memory_slider_from_state(cx);
    }

    /// 刷新本机实时内存并按最新「设备上限 - 已使用内存」重建全局内存滑块。
    fn rebuild_global_memory_slider(&mut self, cx: &mut Context<Self>) {
        self.state.refresh_system_memory();
        self.last_slider_max_mb = self.state.system_memory.allocatable_max_mb();
        self.sync_global_memory_slider_from_state(cx);
    }

    /// 手动刷新实时设备内存占用并同步更新当前内存滑块上限。
    pub fn refresh_memory_sliders(&mut self, cx: &mut Context<Self>) {
        self.rebuild_global_memory_slider(cx);
        self.rebuild_version_memory_slider(cx);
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
    }

    pub fn set_version_memory_override(
        &mut self,
        mb: Option<u32>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let max_mb = self.state.system_memory.allocatable_max_mb();
        let clamped_opt = mb.map(|v| v.clamp(1024, max_mb));
        self.state.managing_version_settings.max_memory_mb = clamped_opt;
        let display_val = clamped_opt
            .unwrap_or(self.state.config.max_memory_mb)
            .clamp(1024, max_mb);
        if let Some(win) = window {
            self.ver_memory_slider.update(cx, |slider, cx| {
                slider.set_value(display_val as f32, win, cx);
            });
        }
        match self.persist_managing_version_settings() {
            Ok(()) => {
                let msg = match clamped_opt {
                    Some(v) => format!("当前版本独立最大内存已设为：{v} MB"),
                    None => "当前版本内存已恢复为继承全局设置".to_string(),
                };
                self.show_toast(msg, cx);
            }
            Err(err) => self.show_error_toast("保存版本内存设置失败", err, cx),
        }
    }

    pub fn set_version_java_mode(
        &mut self,
        mode: VersionJavaMode,
        path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.state.managing_version_settings.java_mode = mode;
        self.state.managing_version_settings.java_path = match mode {
            VersionJavaMode::Custom => path.clone(),
            VersionJavaMode::InheritGlobal | VersionJavaMode::Auto => None,
        };
        match self.persist_managing_version_settings() {
            Ok(()) => {
                let msg = match mode {
                    VersionJavaMode::InheritGlobal => {
                        "当前版本 Java 已设为：继承全局设置".to_string()
                    }
                    VersionJavaMode::Auto => {
                        "当前版本 Java 已设为：自动匹配（忽略全局固定指定）".to_string()
                    }
                    VersionJavaMode::Custom => match path {
                        Some(p) => format!("当前版本已独立指定 Java：{}", p.display()),
                        None => "当前版本 Java 已设为继承全局设置".to_string(),
                    },
                };
                self.show_toast(msg, cx);
            }
            Err(err) => self.show_error_toast("保存版本 Java 设置失败", err, cx),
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
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                bridge.send(CoreCommand::ProbeVersionJavaPath(selected));
                let _ = this.update(cx, |app, cx| {
                    app.show_toast("正在校验所选独立 Java 可执行文件...", cx);
                });
            }
        })
        .detach();
    }

    pub fn toggle_version_fullscreen(&mut self, cx: &mut Context<Self>) {
        self.state.managing_version_settings.fullscreen =
            !self.state.managing_version_settings.fullscreen;
        let enabled = self.state.managing_version_settings.fullscreen;
        match self.persist_managing_version_settings() {
            Ok(()) => self.show_toast(
                if enabled {
                    "已开启：启动此版本时默认全屏"
                } else {
                    "已关闭全屏启动，恢复窗口模式"
                },
                cx,
            ),
            Err(err) => self.show_error_toast("保存全屏设置失败", err, cx),
        }
    }

    pub fn set_version_resolution_preset(
        &mut self,
        size: Option<(u32, u32)>,
        cx: &mut Context<Self>,
    ) {
        match size {
            Some((w, h)) => {
                self.state.managing_version_settings.fullscreen = false;
                self.state.managing_version_settings.window_width = Some(w);
                self.state.managing_version_settings.window_height = Some(h);
            }
            None => {
                self.state.managing_version_settings.window_width = None;
                self.state.managing_version_settings.window_height = None;
            }
        }
        self.pending_ver_settings_sync = true;
        match self.persist_managing_version_settings() {
            Ok(()) => {
                let msg = match size {
                    Some((w, h)) => format!("当前版本启动分辨率已设为：{w} × {h}"),
                    None => "当前版本启动分辨率已恢复为默认".to_string(),
                };
                self.show_toast(msg, cx);
            }
            Err(err) => self.show_error_toast("保存分辨率设置失败", err, cx),
        }
    }

    /// 保存当前版本输入的额外 JVM 参数与自定义窗口宽高。
    pub fn save_version_text_settings(&mut self, cx: &mut Context<Self>) {
        let jvm_raw = self.ver_jvm_args_input.read(cx).value().trim().to_string();
        let w_raw = self.ver_width_input.read(cx).value().trim().to_string();
        let h_raw = self.ver_height_input.read(cx).value().trim().to_string();

        let width = if w_raw.is_empty() {
            None
        } else {
            match w_raw.parse::<u32>() {
                Ok(v) if v >= 320 => Some(v),
                _ => {
                    self.show_toast("窗口宽度请输入不小于 320 的整数（留空表示默认）", cx);
                    return;
                }
            }
        };
        let height = if h_raw.is_empty() {
            None
        } else {
            match h_raw.parse::<u32>() {
                Ok(v) if v >= 240 => Some(v),
                _ => {
                    self.show_toast("窗口高度请输入不小于 240 的整数（留空表示默认）", cx);
                    return;
                }
            }
        };
        if width.is_some() != height.is_some() {
            self.show_toast("请同时填写窗口宽度与高度，或同时留空使用默认分辨率", cx);
            return;
        }

        self.state.managing_version_settings.extra_jvm_args = jvm_raw;
        self.state.managing_version_settings.window_width = width;
        self.state.managing_version_settings.window_height = height;
        match self.persist_managing_version_settings() {
            Ok(()) => self.show_toast("已保存该版本的自定义 JVM 参数与分辨率设置", cx),
            Err(err) => self.show_error_toast("保存版本独立设置失败", err, cx),
        }
    }

    pub fn reset_version_settings(&mut self, cx: &mut Context<Self>) {
        self.state.managing_version_settings = VersionSettings::default();
        self.pending_ver_settings_sync = true;
        match self.persist_managing_version_settings() {
            Ok(()) => self.show_toast("已重置该版本的全部独立覆写，恢复继承全局设置", cx),
            Err(err) => self.show_error_toast("重置版本设置失败", err, cx),
        }
    }

    /// 安全重命名当前正在管理的版本（同步迁移文件夹、JSON/JAR 与当前选定版本引用）。
    pub fn rename_managing_version(&mut self, cx: &mut Context<Self>) {
        let Some((game_dir, old_name)) = self.state.managing_version_target.clone() else {
            return;
        };
        let new_raw = self.ver_rename_input.read(cx).value().trim().to_string();
        match rename_version_instance(&game_dir, &old_name, &new_raw) {
            Ok(new_name) => {
                // 若当前选定启动版本正好是它，无缝迁移选中指向
                if self.state.config.active_version_game_dir.as_ref() == Some(&game_dir)
                    && self.state.config.active_version_name.as_deref() == Some(old_name.as_str())
                {
                    self.state.config.active_version_name = Some(new_name.clone());
                    self.state.save_config();
                }
                // 同步本地扫描缓存，确保管理页面立即可见新名称
                let refreshed = scan_game_dir_versions(&game_dir);
                self.state
                    .versions_by_dir
                    .insert(game_dir.clone(), refreshed);
                self.state.managing_version_target = Some((game_dir.clone(), new_name.clone()));
                self.state.reload_managed_mods();
                self.state.reload_managed_version_settings();
                self.pending_ver_settings_sync = true;
                self.bridge.send(CoreCommand::ScanGameDir { game_dir });
                self.show_toast(format!("版本已重命名为：{new_name}"), cx);
            }
            Err(err) => {
                self.show_error_toast("重命名失败，请检查名称或文件占用", err, cx);
            }
        }
    }

    /// 对当前正在管理的版本执行 SHA1 完整性校验与缺失文件补全。
    pub fn verify_managing_version_integrity(&mut self, cx: &mut Context<Self>) {
        if self.state.verifying_integrity || self.state.active_download.is_some() {
            self.show_toast("当前已有下载或校验任务进行中，请稍候", cx);
            return;
        }
        let Some((game_dir, version_name)) = self.state.managing_version_target.clone() else {
            return;
        };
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

    /// 确认后永久删除当前正在管理的版本目录并退出管理模式。
    pub fn delete_managing_version(&mut self, cx: &mut Context<Self>) {
        let Some((game_dir, version_name)) = self.state.managing_version_target.clone() else {
            return;
        };
        match delete_version_instance(&game_dir, &version_name) {
            Ok(()) => {
                let refreshed = scan_game_dir_versions(&game_dir);
                self.state
                    .versions_by_dir
                    .insert(game_dir.clone(), refreshed);
                self.state.reconcile_active_version();
                self.state.save_config();
                self.bridge.send(CoreCommand::ScanGameDir { game_dir });
                self.exit_version_manage(cx);
                self.show_toast(format!("已永久删除版本「{version_name}」"), cx);
            }
            Err(err) => {
                self.state.confirming_delete_version = false;
                self.show_error_toast("删除版本失败，请关闭占用程序后重试", err, cx);
            }
        }
    }

    pub fn open_current_version_directory(&mut self, cx: &mut Context<Self>) {
        if let Some(ver) = self.state.current_version() {
            let dir = ver.version_dir.clone();
            self.open_path_in_explorer(&dir, cx);
        } else if let Some(dir) = self.state.config.active_game_dir.clone() {
            self.open_path_in_explorer(&dir, cx);
        } else {
            self.prompt_empty_game_dir(PendingGameDirAction::SetupOnly, cx);
        }
    }

    /// 主页点击「管理版本」入口：进入当前活动版本的独立管理概览页，返回时回到主页。
    pub fn open_current_version_manage(&mut self, cx: &mut Context<Self>) {
        if let Some((game_dir, ver)) = self.state.current_version_with_dir() {
            let name = ver.name.clone();
            self.enter_version_manage(
                game_dir,
                &name,
                VersionManageTab::Overview,
                AppRoute::Home,
                cx,
            );
        } else {
            self.switch_route(AppRoute::Instances, cx);
        }
    }

    pub fn toggle_local_mod(&mut self, mod_path: &Path, cx: &mut Context<Self>) {
        match toggle_mod_enabled(mod_path) {
            Ok(new_path) => {
                let is_now_enabled = new_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".jar"));
                self.state.reload_managed_mods();
                if let Some(dir) = self
                    .state
                    .managing_version_target
                    .as_ref()
                    .map(|(d, _)| d.clone())
                    .or_else(|| self.state.config.active_game_dir.clone())
                {
                    self.bridge.send(CoreCommand::ScanGameDir { game_dir: dir });
                }
                self.show_toast(
                    if is_now_enabled {
                        "已启用该 Mod"
                    } else {
                        "已禁用该 Mod（重命名为 .jar.disabled）"
                    },
                    cx,
                );
            }
            Err(err) => {
                self.show_error_toast("切换 Mod 状态失败，请检查文件权限", err, cx);
            }
        }
    }

    pub fn delete_local_mod(&mut self, mod_path: &Path, cx: &mut Context<Self>) {
        match delete_mod(mod_path) {
            Ok(()) => {
                self.state.reload_managed_mods();
                if let Some(dir) = self
                    .state
                    .managing_version_target
                    .as_ref()
                    .map(|(d, _)| d.clone())
                    .or_else(|| self.state.config.active_game_dir.clone())
                {
                    self.bridge.send(CoreCommand::ScanGameDir { game_dir: dir });
                }
                self.show_toast("已删除该 Mod 文件", cx);
            }
            Err(err) => {
                self.show_error_toast("删除 Mod 失败，请检查文件是否被占用", err, cx);
            }
        }
    }

    /// 检查当前管理版本本地 `mods/` 下全部 Mod 的 Modrinth SHA1 来源与兼容更新。
    pub fn check_managing_mods_updates(&mut self, cx: &mut Context<Self>) {
        if self.state.checking_mod_updates {
            self.show_toast("正在检查 Mod 更新，请稍候...", cx);
            return;
        }
        let Some(ver) = self.state.managing_version().cloned() else {
            return;
        };
        if self.state.current_mod_files.is_empty() {
            self.show_toast("当前版本 mods/ 目录为空，无需检查", cx);
            return;
        }
        self.state.checking_mod_updates = true;
        self.bridge.send(CoreCommand::CheckLocalModUpdates {
            version_dir: ver.version_dir,
            mods: self.state.current_mod_files.clone(),
            mc_version: ver.mc_version,
            loader_kind: ver.loader_kind,
        });
        self.show_toast("正在计算本地 Mod SHA1 并查询 Modrinth 更新...", cx);
    }

    /// 更新单条本地 Mod 文件至 Modrinth 最新兼容版本。
    pub fn update_single_local_mod(
        &mut self,
        old_path: PathBuf,
        new_version: ModrinthVersion,
        cx: &mut Context<Self>,
    ) {
        if self.state.updating_local_mods {
            self.show_toast("已有 Mod 更新任务正在执行，请稍候...", cx);
            return;
        }
        let Some((game_dir, _)) = self.state.managing_version_target.clone() else {
            return;
        };
        let Some(ver) = self.state.managing_version() else {
            return;
        };
        let ver_dir = ver.version_dir.clone();
        let ver_num = new_version.version_number.clone();
        let rename_with_zh = self.state.config.rename_mod_with_zh_name;
        let mcmod_db = self.state.mcmod_db.clone();
        self.state.updating_local_mods = true;
        self.bridge.send(CoreCommand::UpdateLocalMods {
            game_dir,
            version_dir: ver_dir,
            items: vec![(old_path, new_version)],
            rename_with_zh,
            mcmod_db,
        });
        self.show_toast(format!("正在更新模组至 {ver_num} ..."), cx);
    }

    /// 一键更新当前管理版本中全部已发现新版本的本地 Mod。
    pub fn update_all_local_mods(&mut self, cx: &mut Context<Self>) {
        if self.state.updating_local_mods {
            self.show_toast("已有 Mod 更新任务正在执行，请稍候...", cx);
            return;
        }
        let Some((game_dir, _)) = self.state.managing_version_target.clone() else {
            return;
        };
        let Some(ver) = self.state.managing_version() else {
            return;
        };
        let ver_dir = ver.version_dir.clone();
        let items: Vec<(PathBuf, ModrinthVersion)> = self
            .state
            .local_mod_updates
            .values()
            .filter_map(|info| {
                info.latest_version
                    .as_ref()
                    .map(|latest| (info.file_path.clone(), latest.clone()))
            })
            .collect();
        if items.is_empty() {
            self.show_toast("当前没有待更新的 Mod", cx);
            return;
        }
        let count = items.len();
        let rename_with_zh = self.state.config.rename_mod_with_zh_name;
        let mcmod_db = self.state.mcmod_db.clone();
        self.state.updating_local_mods = true;
        self.bridge.send(CoreCommand::UpdateLocalMods {
            game_dir,
            version_dir: ver_dir,
            items,
            rename_with_zh,
            mcmod_db,
        });
        self.show_toast(format!("开始一键更新 {count} 个 Mod ..."), cx);
    }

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

    // ========================================================================
    // 跨版本资源文件夹 Junction 目录联接与全局共享源管理
    // ========================================================================

    /// 将当前全局共享资源目录策略实时同步给后台核心引擎（供安装/导入/启动自动链接钩子使用）。
    fn sync_shared_resource_policy_to_runtime(&self) {
        self.bridge.send(CoreCommand::UpdateSharedResourcePolicy {
            enabled: self.state.config.auto_link_shared_resources,
            shared_dirs: self.state.config.shared_resource_dirs.clone(),
        });
    }

    /// 展开或收起当前版本某一资源/模组目录的 Junction 目标选择面板。
    ///
    /// 若该目录当前为已含文件的本地普通目录，则直接阻止展开并提示用户先清空/移走文件。
    pub fn toggle_resource_link_picker(
        &mut self,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) {
        if self.state.active_resource_link_picker == Some(kind) {
            self.state.active_resource_link_picker = None;
            cx.notify();
            return;
        }
        // 展开前刷新一次磁盘快照，后续 120fps 展开/收起动画全程直接读取内存快照（零磁盘 I/O）
        self.state.reload_managed_version_content();
        if let Some(ver) = self.state.managing_version() {
            let link_path = ver.version_dir.join(kind.dir_name());
            if let ResourceLinkStatus::LocalDir { entry_count } = inspect_resource_link(&link_path)
                && entry_count > 0
            {
                self.show_toast(
                    format!(
                        "「{}」目录内已有 {entry_count} 个项目，暂不允许直接创建链接，请先手动清空或移走文件",
                        kind.display_zh()
                    ),
                    cx,
                );
                return;
            }
        }
        self.state.active_resource_link_picker = Some(kind);
        cx.notify();
    }

    /// 将当前管理版本的指定资源/模组目录通过 NTFS Junction 链接到目标目录。
    ///
    /// 安全规则：若原位置是已含文件的本地普通文件夹，严格拒绝创建链接，保护现有文件不被改动。
    pub fn link_current_version_resource_to(
        &mut self,
        kind: SharedResourceKind,
        target_dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some((game_dir, ver)) = self
            .state
            .managing_version_target
            .as_ref()
            .map(|(d, _)| d.clone())
            .zip(self.state.managing_version().cloned())
        else {
            return;
        };

        let link_path = ver.version_dir.join(kind.dir_name());

        // 若本地普通目录内已有文件，禁止直接创建链接
        if let ResourceLinkStatus::LocalDir { entry_count } = inspect_resource_link(&link_path)
            && entry_count > 0
        {
            self.state.active_resource_link_picker = None;
            self.show_toast(
                format!(
                    "「{}」目录内已有 {entry_count} 个项目，暂不允许创建链接，请先手动清空或移走后再试",
                    kind.display_zh()
                ),
                cx,
            );
            return;
        }

        match create_resource_junction(
            &link_path,
            &target_dir,
            ExistingDirStrategy::AbortIfNonEmpty,
        ) {
            Ok(report) => {
                // 仅对支持全局共享的资源目录清除自动链接排除标记
                if kind.supports_global_sharing() {
                    self.state.reload_managed_version_settings();
                    self.state
                        .managing_version_settings
                        .clear_shared_resource_opt_out(kind.dir_name());
                    let _ = self.persist_managing_version_settings();
                }

                self.state.active_resource_link_picker = None;

                // 若切换的是 mods 组合目录，立即刷新「模组管理」页列表并清空旧的更新检测缓存
                if kind == SharedResourceKind::Mods {
                    self.state.reload_managed_mods();
                    self.state.local_mod_updates.clear();
                }

                // 立即刷新当前游戏目录扫描缓存，让资源/模组统计与概览页同步更新
                let refreshed = scan_game_dir_versions(&game_dir);
                self.state
                    .versions_by_dir
                    .insert(game_dir.clone(), refreshed);
                self.state.reload_managed_version_content();
                self.bridge.send(CoreCommand::ScanGameDir { game_dir });

                let msg = format!(
                    "已将「{}」链接至 {}",
                    kind.display_zh(),
                    report.target_path.display()
                );
                self.state.push_log(false, format!("[Junction/INFO] {msg}"));
                self.show_toast(msg, cx);
            }
            Err(err) => {
                self.state.push_log(
                    true,
                    format!("[Junction/ERROR] 链接「{}」失败：{err}", kind.display_zh()),
                );
                self.show_error_toast("链接目录失败，请检查目录权限", err, cx);
            }
        }
    }

    /// 单版本「存档与资源」页快捷操作：一键将指定资源目录设置为与全局共享设置一致。
    pub fn sync_current_version_resource_to_global(
        &mut self,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) {
        if !kind.supports_global_sharing() {
            return;
        }
        let Some(target_dir) = self
            .state
            .config
            .shared_resource_dirs
            .get(kind.dir_name())
            .cloned()
        else {
            self.show_toast(
                format!(
                    "全局设置尚未配置「{}」的共享源目录，请先前往「设置」页配置",
                    kind.display_zh()
                ),
                cx,
            );
            return;
        };
        self.link_current_version_resource_to(kind, target_dir, cx);
    }

    /// 弹出系统文件夹选择器，为当前版本的指定资源/模组目录选择电脑任意目录作为 Junction 目标。
    pub fn browse_and_link_current_version_resource(
        &mut self,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("选择目录")),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected_dir) = paths.into_iter().next()
            {
                let _ = this.update(cx, |app, cx| {
                    app.link_current_version_resource_to(kind, selected_dir, cx);
                });
            }
        })
        .detach();
    }

    /// 安全解除当前版本指定资源/模组目录的 Junction 链接，恢复独立空目录；
    /// 对支持全局共享的资源目录同时写入防自动复联标记。
    pub fn unlink_current_version_resource(
        &mut self,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) {
        let Some((game_dir, ver)) = self
            .state
            .managing_version_target
            .as_ref()
            .map(|(d, _)| d.clone())
            .zip(self.state.managing_version().cloned())
        else {
            return;
        };
        let link_path = ver.version_dir.join(kind.dir_name());
        match remove_resource_junction(&link_path, true) {
            Ok(()) => {
                // 仅对支持全局共享的目录写入单版本排除标记，防止后续启动游戏自动复联
                if kind.supports_global_sharing() {
                    self.state.reload_managed_version_settings();
                    self.state
                        .managing_version_settings
                        .opt_out_shared_resource(kind.dir_name());
                    let _ = self.persist_managing_version_settings();
                }

                self.state.active_resource_link_picker = None;

                if kind == SharedResourceKind::Mods {
                    self.state.reload_managed_mods();
                    self.state.local_mod_updates.clear();
                }

                let refreshed = scan_game_dir_versions(&game_dir);
                self.state
                    .versions_by_dir
                    .insert(game_dir.clone(), refreshed);
                self.state.reload_managed_version_content();
                self.bridge.send(CoreCommand::ScanGameDir { game_dir });

                let msg = format!(
                    "已安全解除「{}」的链接（源目录文件完好保留，已恢复独立空目录）",
                    kind.display_zh()
                );
                self.state.push_log(false, format!("[Junction/INFO] {msg}"));
                self.show_toast(msg, cx);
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
            }
        }
    }

    /// 设置页：切换「新版本自动链接全局共享资源目录」总开关。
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

    /// 设置页：浏览选择某类资源的全局共享源目录。
    pub fn browse_shared_resource_dir(&mut self, kind: SharedResourceKind, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("选择目录")),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected_dir) = paths.into_iter().next()
            {
                let _ = this.update(cx, |app, cx| {
                    app.state
                        .config
                        .shared_resource_dirs
                        .insert(kind.dir_name().to_string(), selected_dir.clone());
                    app.state.save_config();
                    app.sync_shared_resource_policy_to_runtime();
                    app.show_toast(
                        format!(
                            "已设置「{}」全局共享目录：{}",
                            kind.display_zh(),
                            selected_dir.display()
                        ),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// 设置页：快捷将当前游戏根目录下的公共 `<.minecraft>/<dir_name>` 设为该类资源的全局共享源。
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

    /// 设置页：清空某类资源的全局共享源配置（不删除磁盘文件，也不影响现有已建链接）。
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
    // 下载中心三步向导与 Modrinth 生态交互
    // ========================================================================

    pub fn switch_route(&mut self, route: AppRoute, cx: &mut Context<Self>) {
        self.state.active_route = route;
        self.state.instance_picker_open = false;
        if route == AppRoute::Instances && self.state.managing_version_target.is_none() {
            self.instances_list_focus_anchor.request_focus_center();
        }
        if route == AppRoute::Settings {
            if self.state.refresh_custom_themes() {
                apply_hatchy_theme_colors(
                    self.state.effective_theme_mode(),
                    self.state.colors(),
                    self.font_family,
                    None,
                    cx,
                );
            }
            self.rebuild_global_memory_slider(cx);
        }
        if route == AppRoute::Multiplayer {
            self.bridge.send(CoreCommand::StartLanDiscovery);
        } else {
            self.bridge.send(CoreCommand::StopLanDiscovery);
        }
        if route == AppRoute::Playtime {
            self.state.confirming_clear_playtime = false;
            self.refresh_playtime_dashboard_silent();
        }
        if route == AppRoute::Wardrobe
            && let Some(acc) = self.state.active_account()
            && acc.kind == StoredAccountKind::Microsoft
            && self.state.wardrobe.account_uuid.as_deref() != Some(acc.uuid.as_str())
            && !self.state.wardrobe.loading
        {
            self.refresh_wardrobe_profile(cx);
            return;
        }
        if route == AppRoute::Download
            && self.state.version_manifest.is_none()
            && !self.state.manifest_loading
        {
            self.refresh_version_manifest(cx);
        }
        cx.notify();
    }

    pub fn switch_download_tab(&mut self, tab: DownloadTab, cx: &mut Context<Self>) {
        self.state.download_tab = tab;
        if self.state.modrinth_project_detail.take().is_some() {
            self.bridge.send(CoreCommand::CancelModrinthVersionsFetch);
        }
        if self.state.curseforge_mod_detail.take().is_some() {
            self.bridge.send(CoreCommand::CancelCurseForgeFilesFetch);
        }
        if self.state.version_manifest.is_none() && !self.state.manifest_loading {
            self.refresh_version_manifest(cx);
        }
        match tab {
            DownloadTab::ModrinthMod if self.state.modrinth_mod_hits.is_empty() => {
                self.search_modrinth_current(ModrinthProjectType::Mod, cx);
            }
            DownloadTab::Modpack if self.state.modrinth_pack_hits.is_empty() => {
                self.search_modrinth_current(ModrinthProjectType::Modpack, cx);
            }
            DownloadTab::ResourcePack if self.state.modrinth_rp_hits.is_empty() => {
                self.search_modrinth_current(ModrinthProjectType::ResourcePack, cx);
            }
            DownloadTab::Shader if self.state.modrinth_shader_hits.is_empty() => {
                self.search_modrinth_current(ModrinthProjectType::Shader, cx);
            }
            _ => cx.notify(),
        }
    }

    /// 将下载中心「游戏核心」版本列表滚动条立即复位至顶端。
    pub fn reset_core_version_list_scroll(&mut self) {
        self.state.core_version_scroll_epoch = self.state.core_version_scroll_epoch.wrapping_add(1);
        self.core_versions_scroll_handle
            .scroll_to_item(0, ScrollStrategy::Top);
    }

    pub fn refresh_version_manifest(&mut self, cx: &mut Context<Self>) {
        self.state.manifest_loading = true;
        self.state.manifest_error = None;
        self.reset_core_version_list_scroll();
        self.bridge.send(CoreCommand::FetchVersionManifest {
            mirror: self.state.config.download_mirror,
        });
        cx.notify();
    }

    /// Step 1 -> Step 2：选中 MC 版本，进入实例命名与加载器配置页。
    pub fn select_core_version_for_configure(
        &mut self,
        mc_version: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let default_name = format_default_instance_name(&mc_version, LoaderKind::Vanilla, None);
        self.set_install_name_programmatically(&default_name, window, cx);
        self.state.download_core_step = DownloadCoreStep::Configure {
            mc_version,
            loader_kind: LoaderKind::Vanilla,
            loader_version: None,
            available_loaders: Vec::new(),
            loading_loaders: false,
            loader_error: None,
            name_edited_manually: false,
        };
        cx.notify();
    }

    /// Step 2：切换模组加载器（再次点击已选加载器可取消选择并还原为原版）。
    pub fn toggle_wizard_loader_kind(
        &mut self,
        kind: LoaderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_kind = match &self.state.download_core_step {
            DownloadCoreStep::Configure { loader_kind, .. } if *loader_kind == kind => {
                LoaderKind::Vanilla
            }
            DownloadCoreStep::Configure { .. } => kind,
            _ => return,
        };
        self.reload_wizard_loader_versions(next_kind, window, cx);
    }

    /// Step 2：设置目标加载器类型并拉取对应版本列表与更新默认实例名称。
    pub fn reload_wizard_loader_versions(
        &mut self,
        kind: LoaderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (mc_ver, should_auto_name) = match &mut self.state.download_core_step {
            DownloadCoreStep::Configure {
                mc_version,
                loader_kind,
                loader_version,
                available_loaders,
                loading_loaders,
                loader_error,
                name_edited_manually,
            } => {
                *loader_kind = kind;
                *loader_version = None;
                available_loaders.clear();
                *loader_error = None;
                *loading_loaders = kind != LoaderKind::Vanilla;
                (mc_version.clone(), !*name_edited_manually)
            }
            _ => return,
        };

        if should_auto_name {
            let auto_name = format_default_instance_name(&mc_ver, kind, None);
            self.set_install_name_programmatically(&auto_name, window, cx);
        }

        if kind != LoaderKind::Vanilla {
            self.bridge.send(CoreCommand::FetchLoaderVersions {
                mc_version: mc_ver,
                loader_kind: kind,
            });
        }
        cx.notify();
    }

    /// Step 2：选中具体的加载器版本，若未手动改名则按规范自动刷新实例名。
    pub fn select_wizard_loader_version(
        &mut self,
        ver: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let auto_update = match &mut self.state.download_core_step {
            DownloadCoreStep::Configure {
                mc_version,
                loader_kind,
                loader_version,
                name_edited_manually,
                ..
            } => {
                *loader_version = Some(ver.clone());
                if !*name_edited_manually {
                    Some(format_default_instance_name(
                        mc_version,
                        *loader_kind,
                        Some(&ver),
                    ))
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some(new_name) = auto_update {
            self.set_install_name_programmatically(&new_name, window, cx);
        }
        cx.notify();
    }

    fn set_install_name_programmatically(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.suppress_name_edit_flag = true;
        self.install_name_input.update(cx, |input, cx| {
            input.set_value(name, window, cx);
        });
        self.suppress_name_edit_flag = false;
    }

    /// Step 2 -> Step 3：校验配置；若当前游戏目录为空则弹窗询问用户创建默认目录或手动添加目录。
    pub fn start_wizard_install(&mut self, cx: &mut Context<Self>) {
        if self.state.active_download.is_some() {
            self.show_toast("当前已有正在进行的下载任务，请先等待或取消", cx);
            return;
        }

        let (mc_version, loader_kind, loader_version) = match &self.state.download_core_step {
            DownloadCoreStep::Configure {
                mc_version,
                loader_kind,
                loader_version,
                ..
            } => (mc_version.clone(), *loader_kind, loader_version.clone()),
            _ => return,
        };

        if loader_kind != LoaderKind::Vanilla && loader_version.is_none() {
            self.show_toast("请先等待或选择一个可用的加载器版本", cx);
            return;
        }

        let raw_name = self.install_name_input.read(cx).value().trim().to_string();
        let instance_name = sanitize_instance_dir_name(&if raw_name.is_empty() {
            format_default_instance_name(&mc_version, loader_kind, loader_version.as_deref())
        } else {
            raw_name
        });

        let Some(game_dir) = self.state.config.active_game_dir.clone() else {
            self.prompt_empty_game_dir(
                PendingGameDirAction::StartWizardInstall {
                    mc_version,
                    loader_kind,
                    loader_version,
                    instance_name,
                },
                cx,
            );
            return;
        };

        self.execute_wizard_install_in_dir(
            game_dir,
            mc_version,
            loader_kind,
            loader_version,
            instance_name,
            cx,
        );
    }

    fn execute_wizard_install_in_dir(
        &mut self,
        game_dir: PathBuf,
        mc_version: String,
        loader_kind: LoaderKind,
        loader_version: Option<String>,
        instance_name: String,
        cx: &mut Context<Self>,
    ) {
        let loader_label = match (&loader_kind, &loader_version) {
            (LoaderKind::Vanilla, _) => "原版".to_string(),
            (kind, Some(lv)) => format!("{} {lv}", kind.display_name()),
            (kind, None) => kind.display_name().to_string(),
        };

        self.state.download_core_step = DownloadCoreStep::Installing {
            instance_name: instance_name.clone(),
            mc_version: mc_version.clone(),
            loader_label,
            stage: "正在准备下载清单与依赖...".to_string(),
            percent: 0,
            speed_bps: 0,
            done_files: 0,
            total_files: 0,
            paused: false,
            finished: false,
            cancelled: false,
            error: None,
            instance_dir: None,
            restricted_mods: Vec::new(),
            import_warnings: Vec::new(),
        };

        self.bridge.send(CoreCommand::InstallWithLoader {
            game_dir,
            mc_version,
            loader_kind,
            loader_version,
            instance_name: instance_name.clone(),
            mirror: self.state.config.download_mirror,
            concurrency: self.state.config.download_concurrency,
        });
        self.show_toast(format!("开始下载安装「{instance_name}」"), cx);
    }

    pub fn toggle_pause_download(&mut self, cx: &mut Context<Self>) {
        if let DownloadCoreStep::Installing { paused, .. } = &mut self.state.download_core_step {
            if *paused {
                *paused = false;
                self.bridge.send(CoreCommand::ResumeDownload);
                self.show_toast("已继续下载任务", cx);
            } else {
                *paused = true;
                self.bridge.send(CoreCommand::PauseDownload);
                self.show_toast("已暂停下载任务", cx);
            }
        }
    }

    pub fn cancel_download(&mut self, cx: &mut Context<Self>) {
        self.bridge.send(CoreCommand::CancelDownload);
        self.show_toast("正在取消下载任务并清理临时文件...", cx);
    }

    pub fn search_modrinth_current(
        &mut self,
        project_type: ModrinthProjectType,
        cx: &mut Context<Self>,
    ) {
        let search_input = match project_type {
            ModrinthProjectType::Mod => &self.modrinth_search_input,
            ModrinthProjectType::Modpack => &self.modpack_search_input,
            ModrinthProjectType::ResourcePack => &self.resourcepack_search_input,
            ModrinthProjectType::Shader => &self.shader_search_input,
        };
        let query = search_input.read(cx).value().trim().to_string();
        let (mc_version, loader) = match project_type {
            ModrinthProjectType::Mod => (
                self.state.modrinth_filter_mc_version.clone(),
                self.state.modrinth_filter_loader,
            ),
            ModrinthProjectType::Modpack
            | ModrinthProjectType::ResourcePack
            | ModrinthProjectType::Shader => (self.state.modrinth_filter_mc_version.clone(), None),
        };

        let page = self.state.modrinth_page_mut(project_type);
        page.query = query.clone();
        page.mc_version = mc_version.clone();
        page.loader = loader;
        page.total_hits = 0;
        page.loading_more = false;
        page.exhausted = false;
        page.scroll_reset_epoch = page.scroll_reset_epoch.wrapping_add(1);

        self.state.modrinth_loading = true;
        self.state.modrinth_error = None;
        self.bridge.send(CoreCommand::SearchModrinth {
            query,
            project_type,
            mc_version,
            loader,
            offset: 0,
            append: false,
        });
        cx.notify();
    }

    /// 滚动触底或点击底部按钮时，自动拉取 Modrinth 下一页结果并追加到列表。
    pub fn load_more_modrinth(
        &mut self,
        project_type: ModrinthProjectType,
        cx: &mut Context<Self>,
    ) {
        if self.state.modrinth_loading {
            return;
        }
        let offset = match project_type {
            ModrinthProjectType::Mod => self.state.modrinth_mod_hits.len(),
            ModrinthProjectType::Modpack => self.state.modrinth_pack_hits.len(),
            ModrinthProjectType::ResourcePack => self.state.modrinth_rp_hits.len(),
            ModrinthProjectType::Shader => self.state.modrinth_shader_hits.len(),
        };
        if offset == 0 {
            return;
        }
        let page = self.state.modrinth_page_mut(project_type);
        if page.loading_more || page.exhausted {
            return;
        }
        if page.total_hits > 0 && offset >= page.total_hits {
            page.exhausted = true;
            cx.notify();
            return;
        }
        page.loading_more = true;
        let query = page.query.clone();
        let mc_version = page.mc_version.clone();
        let loader = page.loader;
        self.bridge.send(CoreCommand::SearchModrinth {
            query,
            project_type,
            mc_version,
            loader,
            offset,
            append: true,
        });
        cx.notify();
    }

    /// 批量预加载远程模组/资源图标：已命中的本地磁盘缓存立即载入内存，缺失的派发后台并发下载。
    pub fn enqueue_remote_icons(&mut self, urls: impl IntoIterator<Item = String>) {
        let cache_dir = self.state.data_dir.join("mod-icons");
        let mut to_fetch: Vec<String> = Vec::new();
        for raw in urls {
            let url = raw.trim().to_string();
            if url.is_empty() || self.state.mod_icon_cache.contains_key(&url) {
                continue;
            }
            let local = cached_icon_path(&cache_dir, &url);
            if local.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
                self.state.mod_icon_cache.insert(url, local);
                continue;
            }
            if self.state.mod_icon_inflight.insert(url.clone()) {
                to_fetch.push(url);
            }
        }
        if !to_fetch.is_empty() {
            self.bridge.send(CoreCommand::FetchRemoteIcons {
                urls: to_fetch,
                cache_dir,
            });
        }
    }

    /// 打开 Modrinth 项目独立详情页（支持模组、整合包、资源包与光影包），拉取全部 Release 列表并传递外部已选加载器。
    pub fn open_modrinth_project_detail(
        &mut self,
        hit: ModrinthSearchHit,
        project_type: ModrinthProjectType,
        cx: &mut Context<Self>,
    ) {
        let project_id = hit.project_id.clone();
        if let Some(icon) = hit.icon_url.clone() {
            self.enqueue_remote_icons([icon]);
        }
        let preferred_loader = matches!(
            project_type,
            ModrinthProjectType::Mod | ModrinthProjectType::Modpack
        )
        .then(|| {
            self.state
                .modrinth_filter_loader
                .filter(|l| *l != LoaderKind::Vanilla)
        })
        .flatten();
        let initial_group = preferred_loader
            .map(|l| l.slug().to_string())
            .unwrap_or_else(|| "all".to_string());
        let preferred_mc_version = self.state.modrinth_filter_mc_version.clone();
        let known_mc_versions =
            sort_known_mc_versions_for_stream(&hit.versions, preferred_mc_version.as_deref());
        let total_batches = if known_mc_versions.len() <= 2 {
            1
        } else {
            1 + (known_mc_versions.len() - 2).div_ceil(4)
        };
        self.mr_detail_req_seq = self.mr_detail_req_seq.wrapping_add(1).max(1);
        let request_id = self.mr_detail_req_seq;
        self.state.modrinth_project_detail = Some(ModrinthProjectDetailState {
            project_type,
            hit,
            versions: Vec::new(),
            loading: true,
            error: None,
            request_id,
            loading_more_versions: total_batches > 1,
            loaded_batches: 0,
            total_batches,
            preferred_loader,
            preferred_mc_version,
            selected_loader_group: initial_group,
            expanded_mc_groups: HashSet::new(),
            user_interacted: false,
            dep_meta: HashMap::new(),
            dep_meta_inflight: HashSet::new(),
            dep_meta_loading: false,
            selected_dep_ids: HashSet::new(),
            initialized_dep_ids: HashSet::new(),
        });
        self.bridge.send(CoreCommand::FetchModrinthProjectVersions {
            project_id,
            request_id,
            known_mc_versions,
        });
        cx.notify();
    }

    /// 离开 Modrinth 项目详情页并立即中止仍在进行的后台分批版本拉取。
    pub fn close_modrinth_project_detail(&mut self, cx: &mut Context<Self>) {
        self.state.modrinth_project_detail = None;
        self.bridge.send(CoreCommand::CancelModrinthVersionsFetch);
        cx.notify();
    }

    /// 在 Modrinth 项目详情页切换加载器分组，并自动重置默认展开的游戏版本分组。
    pub fn select_modrinth_loader_group(&mut self, slug: String, cx: &mut Context<Self>) {
        if let Some(detail) = &mut self.state.modrinth_project_detail {
            detail.user_interacted = true;
            detail.selected_loader_group = slug;
            detail.expanded_mc_groups = compute_modrinth_default_expanded(
                &detail.versions,
                &detail.selected_loader_group,
                detail.preferred_mc_version.as_deref(),
            );
        }
        cx.notify();
    }

    /// 在 Modrinth 项目详情页折叠或展开指定游戏版本分组。
    pub fn toggle_modrinth_mc_group(&mut self, mc_ver: String, cx: &mut Context<Self>) {
        if let Some(detail) = &mut self.state.modrinth_project_detail {
            detail.user_interacted = true;
            if !detail.expanded_mc_groups.remove(&mc_ver) {
                detail.expanded_mc_groups.insert(mc_ver);
            }
        }
        cx.notify();
    }

    pub fn retry_modrinth_project_detail(&mut self, project_id: String, cx: &mut Context<Self>) {
        self.mr_detail_req_seq = self.mr_detail_req_seq.wrapping_add(1).max(1);
        let request_id = self.mr_detail_req_seq;
        let known_mc_versions = if let Some(detail) = &mut self.state.modrinth_project_detail {
            let sorted = sort_known_mc_versions_for_stream(
                &detail.hit.versions,
                detail.preferred_mc_version.as_deref(),
            );
            let total_batches = if sorted.len() <= 2 {
                1
            } else {
                1 + (sorted.len() - 2).div_ceil(4)
            };
            detail.request_id = request_id;
            detail.loading = true;
            detail.loading_more_versions = total_batches > 1;
            detail.loaded_batches = 0;
            detail.total_batches = total_batches;
            detail.error = None;
            detail.versions.clear();
            detail.expanded_mc_groups.clear();
            detail.user_interacted = false;
            detail.dep_meta.clear();
            detail.dep_meta_inflight.clear();
            detail.dep_meta_loading = false;
            detail.selected_dep_ids.clear();
            detail.initialized_dep_ids.clear();
            sorted
        } else {
            Vec::new()
        };
        self.bridge.send(CoreCommand::FetchModrinthProjectVersions {
            project_id,
            request_id,
            known_mc_versions,
        });
        cx.notify();
    }

    /// 在整合包详情页选择某个具体 Release 版本执行一键导入。
    pub fn install_modrinth_modpack_version(
        &mut self,
        version: ModrinthVersion,
        title: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.modpack_install_blocker() {
            self.show_toast(reason, cx);
            return;
        }
        let Some(game_dir) = self.state.config.active_game_dir.clone() else {
            self.prompt_empty_game_dir(
                PendingGameDirAction::InstallModrinthModpackVersion { version, title },
                cx,
            );
            return;
        };
        self.execute_modrinth_modpack_version_in_dir(game_dir, version, title, cx);
    }

    fn execute_modrinth_modpack_version_in_dir(
        &mut self,
        game_dir: PathBuf,
        version: ModrinthVersion,
        title: String,
        cx: &mut Context<Self>,
    ) {
        let ver_num = version.version_number.clone();
        self.state.modrinth_project_detail = None;
        self.state.download_tab = DownloadTab::Core;
        self.state.download_core_step = DownloadCoreStep::Installing {
            instance_name: title.clone(),
            mc_version: format!("整合包 {ver_num}"),
            loader_label: ".mrpack 自动解析".to_string(),
            stage: format!("正在下载整合包「{title} {ver_num}」..."),
            percent: 0,
            speed_bps: 0,
            done_files: 0,
            total_files: 0,
            paused: false,
            finished: false,
            cancelled: false,
            error: None,
            instance_dir: None,
            restricted_mods: Vec::new(),
            import_warnings: Vec::new(),
        };
        self.bridge
            .send(CoreCommand::InstallModrinthModpackVersion {
                version,
                title: title.clone(),
                game_dir,
                mirror: self.state.config.download_mirror,
                concurrency: self.state.config.download_concurrency,
            });
        self.show_toast(format!("开始导入整合包「{title} {ver_num}」"), cx);
    }

    /// 计算资源管理器「另存为」对话框的默认初始目录：
    /// - 资源包/光影包优先定位至已配置的全局共享目录；
    /// - 其次定位至当前活动版本的对应子目录（`mods` / `resourcepacks` / `shaderpacks`）；
    /// - 再依次回退至版本目录、游戏目录或当前工作目录。
    fn resolve_default_download_dir(&self, subdir: &str) -> PathBuf {
        if let Some(shared) = self.state.config.shared_resource_dirs.get(subdir)
            && shared.is_dir()
        {
            return shared.clone();
        }
        if let Some(ver) = self.state.current_version() {
            let sub = ver.version_dir.join(subdir);
            if sub.is_dir() {
                return sub;
            }
            if ver.version_dir.is_dir() {
                return ver.version_dir.clone();
            }
        }
        if let Some(game_dir) = &self.state.config.active_game_dir
            && game_dir.is_dir()
        {
            return game_dir.clone();
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    /// 资源包 / 光影包详情页点击下载：弹出原生另存为对话框（预填默认文件名，支持自定义改名），
    /// 不递归 Mod 前置依赖。
    pub fn browse_download_modrinth_asset_version(
        &mut self,
        version: ModrinthVersion,
        title: String,
        project_type: ModrinthProjectType,
        cx: &mut Context<Self>,
    ) {
        let ver_num = version.version_number.clone();
        let kind_zh = project_type.display_zh();
        let subdir = match project_type {
            ModrinthProjectType::ResourcePack => "resourcepacks",
            ModrinthProjectType::Shader => "shaderpacks",
            _ => "mods",
        };
        let default_dir = self.resolve_default_download_dir(subdir);
        let suggested_name = version
            .primary_file()
            .map(|f| f.filename.clone())
            .unwrap_or_else(|| format!("{title}-{ver_num}.zip"));

        let receiver = cx.prompt_for_new_path(&default_dir, Some(&suggested_name));
        let bridge = self.bridge.clone();
        cx.spawn(async move |this, cx| {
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
                let _ = this.update(cx, |app, cx| {
                    app.show_toast(
                        format!(
                            "开始下载{kind_zh}「{display_name}」至 {}",
                            target_dir.display()
                        ),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// 模组详情页点击某条 Release 的「下载」：弹出原生另存为对话框（预填默认命名规则，支持自定义文件名）；
    /// 将按用户在详情页中勾选的前置模组集合，把匹配的前置一并递归保存到同一父目录下。
    pub fn browse_download_modrinth_version(
        &mut self,
        version: ModrinthVersion,
        title: String,
        selected_loader: Option<LoaderKind>,
        group_mc_version: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let mc_hint = group_mc_version
            .filter(|s| !s.trim().is_empty() && s != UNKNOWN_MC_VERSION_GROUP)
            .or_else(|| self.state.modrinth_filter_mc_version.clone());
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
        let selected_dep_project_ids: HashSet<String> = self
            .state
            .modrinth_project_detail
            .as_ref()
            .map(|d| d.selected_dep_ids.clone())
            .unwrap_or_default();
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
            let slug = self
                .state
                .modrinth_project_detail
                .as_ref()
                .map(|d| d.hit.slug.as_str())
                .unwrap_or("");
            self.state
                .mcmod_db
                .as_deref()
                .and_then(|db| db.lookup_modrinth_mod(slug, &title))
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
        cx.spawn(async move |this, cx| {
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
                let _ = this.update(cx, |app, cx| {
                    let msg = if has_selected_deps_for_version {
                        format!(
                            "开始下载「{display_name}」（含所选前置）至 {}",
                            target_dir.display()
                        )
                    } else {
                        format!("开始下载「{display_name}」至 {}", target_dir.display())
                    };
                    app.show_toast(msg, cx);
                });
            }
        })
        .detach();
    }

    /// 一键从 Adoptium（Eclipse Temurin）自动下载并解压缺失的官方 JRE。
    pub fn download_auto_java(&mut self, major_version: u32, cx: &mut Context<Self>) {
        if self.state.java_download.is_some() {
            self.show_toast("当前已有 Java 下载任务进行中，请稍候", cx);
            return;
        }
        let runtimes_dir = self.state.data_dir.join("runtimes");
        self.state.java_download = Some(JavaDownloadProgress {
            major: major_version,
            stage: format!("正在准备下载 Adoptium Java {major_version}..."),
            percent: 2,
        });
        self.bridge.send(CoreCommand::DownloadAutoJava {
            major_version,
            runtimes_dir,
        });
        self.show_toast(
            format!("开始自动下载 Adoptium Temurin Java {major_version} JRE"),
            cx,
        );
    }

    pub fn install_modrinth_modpack(
        &mut self,
        project_id: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.modpack_install_blocker() {
            self.show_toast(reason, cx);
            return;
        }
        let Some(game_dir) = self.state.config.active_game_dir.clone() else {
            self.prompt_empty_game_dir(
                PendingGameDirAction::InstallModrinthModpack { project_id, title },
                cx,
            );
            return;
        };

        self.execute_modrinth_modpack_in_dir(game_dir, project_id, title, cx);
    }

    fn execute_modrinth_modpack_in_dir(
        &mut self,
        game_dir: PathBuf,
        project_id: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.state.download_tab = DownloadTab::Core;
        self.state.download_core_step = DownloadCoreStep::Installing {
            instance_name: title.clone(),
            mc_version: "Modrinth 整合包".to_string(),
            loader_label: ".mrpack 自动解析".to_string(),
            stage: format!("正在获取整合包「{title}」最新版本..."),
            percent: 0,
            speed_bps: 0,
            done_files: 0,
            total_files: 0,
            paused: false,
            finished: false,
            cancelled: false,
            error: None,
            instance_dir: None,
            restricted_mods: Vec::new(),
            import_warnings: Vec::new(),
        };

        self.bridge.send(CoreCommand::InstallModrinthModpack {
            project_id,
            title: title.clone(),
            game_dir,
            mirror: self.state.config.download_mirror,
            concurrency: self.state.config.download_concurrency,
        });
        self.show_toast(format!("开始一键导入 Modrinth 整合包「{title}」"), cx);
    }

    /// 检查启动器当前是否允许开始安装整合包；若被其他下载/校验/更新任务阻塞，返回中文提示原因。
    pub fn modpack_install_blocker(&self) -> Option<String> {
        if self.state.inspecting_modpack_path.is_some() {
            return Some("正在解析整合包清单，请稍候...".to_string());
        }
        if let Some(dl) = &self.state.active_download {
            return Some(format!(
                "当前正在执行「{}」，暂无法安装整合包，请等待当前任务完成",
                dl.instance_name
            ));
        }
        if matches!(
            self.state.download_core_step,
            DownloadCoreStep::Installing {
                finished: false,
                cancelled: false,
                error: None,
                ..
            }
        ) {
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

    /// 处理外部拖入窗口或拖到 `hatchy.exe` 上传入的整合包文件路径（支持 `.mrpack` 与 `.zip`）。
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

        if let Some(reason) = self.modpack_install_blocker() {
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
        if let Some(reason) = self.modpack_install_blocker() {
            self.show_toast(reason, cx);
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("选择整合包 (.mrpack / .zip)")),
        });

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                let _ = this.update(cx, |app, cx| {
                    let supported =
                        selected
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| {
                                ext.eq_ignore_ascii_case("mrpack")
                                    || ext.eq_ignore_ascii_case("zip")
                            });
                    if !supported {
                        app.show_toast("暂仅支持导入 .mrpack 或 .zip 格式的整合包文件", cx);
                        return;
                    }
                    app.start_import_local_mrpack(selected, cx);
                });
            }
        })
        .detach();
    }

    fn start_import_local_mrpack(&mut self, mrpack_path: PathBuf, cx: &mut Context<Self>) {
        if let Some(reason) = self.modpack_install_blocker() {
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
        if let Some(reason) = self.modpack_install_blocker() {
            self.show_toast(reason, cx);
            return;
        }
        self.state.inspecting_modpack_path = Some(mrpack_path.clone());
        self.bridge.send(CoreCommand::InspectLocalModpack {
            pack_path: mrpack_path,
        });
        self.show_toast("正在解析整合包清单...", cx);
    }

    /// 预检成功后打开导入前预览确认弹窗。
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
        self.pending_modpack_modal_sync = true;

        if need_fetch_loaders && let Some(mc_ver) = selected_mc_version {
            self.bridge.send(CoreCommand::FetchLoaderVersions {
                mc_version: mc_ver,
                loader_kind: selected_loader_kind,
            });
        }
        cx.notify();
    }

    /// 关闭本地整合包导入前预览确认弹窗。
    pub fn dismiss_modpack_import_modal(&mut self, cx: &mut Context<Self>) {
        if let Some(m) = self.state.modpack_import_modal.take() {
            self.state.last_modpack_import_modal = Some(m);
        }
        cx.notify();
    }

    /// 在整合包预览弹窗中展开或收起手动修改运行环境面板。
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

    /// 在整合包预览弹窗中切换 Mod 加载器类型（Vanilla / Fabric / Quilt / NeoForge / Forge）。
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
                // 切回原识别加载器时恢复原识别版本号，否则重新拉取列表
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
            self.pending_modpack_loader_select_sync = true;
        }
        if let Some(mc_version) = fetch_mc {
            self.bridge.send(CoreCommand::FetchLoaderVersions {
                mc_version,
                loader_kind: kind,
            });
        }
        cx.notify();
    }

    /// 确认导入当前预览的本地整合包，切换到安装详情页并启动统一导入管线。
    pub fn confirm_modpack_import_modal(&mut self, cx: &mut Context<Self>) {
        let Some(modal) = self.state.modpack_import_modal.clone() else {
            return;
        };
        if let Some(reason) = self.modpack_install_blocker() {
            self.show_toast(reason, cx);
            return;
        }
        let Some(game_dir) = self.state.config.active_game_dir.clone() else {
            self.dismiss_modpack_import_modal(cx);
            self.prompt_empty_game_dir(
                PendingGameDirAction::ImportLocalMrpack {
                    mrpack_path: modal.pack_path,
                },
                cx,
            );
            return;
        };

        let Some(mc_version) = modal
            .selected_mc_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            self.show_toast("请先选择目标 Minecraft 版本", cx);
            return;
        };

        let loader_kind = modal.selected_loader_kind;
        let loader_version = modal
            .selected_loader_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if loader_kind != LoaderKind::Vanilla && loader_version.is_none() {
            self.show_toast(
                format!("请先选择 {} 加载器版本号", loader_kind.display_name()),
                cx,
            );
            return;
        }

        let input_name = self.modpack_name_input.read(cx).value().trim().to_string();
        let raw_name = if input_name.is_empty() {
            modal.preview.name.clone()
        } else {
            input_name
        };
        let instance_name = sanitize_instance_dir_name(&raw_name);
        let loader_label = match (loader_kind, loader_version.as_deref()) {
            (LoaderKind::Vanilla, _) => "原版 (Vanilla)".to_string(),
            (kind, Some(lv)) => format!("{} {lv}", kind.display_name()),
            (kind, None) => kind.display_name().to_string(),
        };

        // 关闭预览弹窗并切换到安装进度详情页
        self.dismiss_modpack_import_modal(cx);
        self.state.active_route = AppRoute::Download;
        self.state.managing_version_target = None;
        self.state.download_tab = DownloadTab::Core;
        self.state.download_core_step = DownloadCoreStep::Installing {
            instance_name: instance_name.clone(),
            mc_version: mc_version.clone(),
            loader_label: format!("{} · {loader_label}", modal.preview.format.display_label()),
            stage: "1/5 正在准备导入整合包...".to_string(),
            percent: 0,
            speed_bps: 0,
            done_files: 0,
            total_files: 0,
            paused: false,
            finished: false,
            cancelled: false,
            error: None,
            instance_dir: None,
            restricted_mods: Vec::new(),
            import_warnings: Vec::new(),
        };

        self.bridge.send(CoreCommand::ImportLocalModpack {
            pack_path: modal.pack_path,
            game_dir,
            custom_instance_name: instance_name.clone(),
            mc_version_override: Some(mc_version),
            loader_kind_override: Some(loader_kind),
            loader_version_override: loader_version,
            mirror: self.state.config.download_mirror,
            concurrency: self.state.config.download_concurrency,
        });
        self.show_toast(format!("开始导入整合包「{instance_name}」"), cx);
    }

    // ========================================================================
    // 设置页交互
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
        apply_hatchy_theme_colors(mode, self.state.colors(), self.font_family, Some(window), cx);
        let label = match mode {
            ThemeMode::Light => "已切换至：蛋壳浅色主题",
            ThemeMode::Dark => "已切换至：暖巢深色主题",
        };
        self.show_toast(label, cx);
    }

    /// 设置页：切换至指定自定义主题（与自带风格主题互斥，并即时重新读取最新配色文件）。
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

    /// 设置页：切换像素图标组（新版像素 / 旧版图标）并实时同步系统托盘图标。
    pub fn set_icon_pack(&mut self, pack: IconPack, cx: &mut Context<Self>) {
        if self.state.config.icon_pack == pack {
            return;
        }
        self.state.config.icon_pack = pack;
        self.state.save_config();
        if let Some(tray) = &self.tray {
            tray.set_icon_pack(pack);
        }
        let label = match pack {
            IconPack::New => "已切换至：新版图标组",
            IconPack::Legacy => "已切换至：旧版图标组",
        };
        self.show_toast(label, cx);
    }

    /// 设置页：切换「减弱界面动效」偏好并即时联动 GPUI 全局 `reduce_motion`。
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

    pub fn set_memory_mb(&mut self, mb: u32, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let max_mb = self.state.system_memory.allocatable_max_mb();
        let clamped = mb.clamp(1024, max_mb);
        self.state.config.max_memory_mb = clamped;
        self.state.save_config();
        if let Some(win) = window {
            self.memory_slider.update(cx, |slider, cx| {
                slider.set_value(clamped as f32, win, cx);
            });
        }
        self.show_toast(format!("最大堆内存已保存：{clamped} MB"), cx);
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
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(selected) = paths.into_iter().next()
            {
                bridge.send(CoreCommand::ProbeJavaPath(selected));
                let _ = this.update(cx, |app, cx| {
                    app.show_toast("正在校验所选 Java 可执行文件...", cx);
                });
            }
        })
        .detach();
    }

    pub fn set_download_mirror(&mut self, mirror: DownloadMirror, cx: &mut Context<Self>) {
        self.state.config.download_mirror = mirror;
        self.state.save_config();
        self.refresh_version_manifest(cx);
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

    /// 切换「下载模组时自动在文件名前添加 `[中文名]`」开关。
    pub fn toggle_rename_mod_with_zh_name(&mut self, cx: &mut Context<Self>) {
        let enabled = !self.state.config.rename_mod_with_zh_name;
        self.state.config.rename_mod_with_zh_name = enabled;
        self.state.save_config();
        let msg = if enabled {
            "已开启模组中文译名前缀（[中文名]原文件名）"
        } else {
            "已关闭模组中文译名前缀（保留原文件名）"
        };
        self.show_toast(msg, cx);
    }

    /// 手动刷新 MC 百科开源映射词库缓存（仅 Debug 构建下在设置页展示入口）。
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

    // ========================================================================
    // 全局网络代理与 CurseForge API 设置（Phase 7.3）
    // ========================================================================

    pub fn save_proxy_url(&mut self, cx: &mut Context<Self>) {
        let raw = self.proxy_url_input.read(cx).value().trim().to_string();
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
            Err(err) => {
                self.show_toast(err.to_string(), cx);
            }
        }
    }

    pub fn clear_proxy_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = set_global_http_proxy(None);
        self.state.config.proxy_url = None;
        self.state.save_config();
        self.proxy_url_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.show_toast("已清除网络代理，恢复直连模式", cx);
    }

    pub fn test_proxy_connectivity(&mut self, cx: &mut Context<Self>) {
        if self.state.testing_proxy {
            return;
        }
        let raw = self.proxy_url_input.read(cx).value().trim().to_string();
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
    // CurseForge 模组检索与下载（使用代码内置 BUILTIN_CURSEFORGE_API_KEY）
    // ========================================================================

    pub fn switch_mod_download_source(&mut self, src: ModDownloadSource, cx: &mut Context<Self>) {
        self.state.mod_download_source = src;
        if self.state.modrinth_project_detail.take().is_some() {
            self.bridge.send(CoreCommand::CancelModrinthVersionsFetch);
        }
        if self.state.curseforge_mod_detail.take().is_some() {
            self.bridge.send(CoreCommand::CancelCurseForgeFilesFetch);
        }
        if src == ModDownloadSource::CurseForge
            && self.state.curseforge_mod_hits.is_empty()
            && builtin_curseforge_api_key().is_some()
        {
            self.search_curseforge_current(cx);
        } else {
            cx.notify();
        }
    }

    pub fn search_curseforge_current(&mut self, cx: &mut Context<Self>) {
        let Some(api_key) = builtin_curseforge_api_key().map(str::to_string) else {
            self.show_toast(
                "尚未配置内置 CurseForge API Key（请在源码 BUILTIN_CURSEFORGE_API_KEY 处替换）",
                cx,
            );
            return;
        };
        let query = self
            .curseforge_search_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let mc_version = self.state.modrinth_filter_mc_version.clone();
        let loader = self.state.modrinth_filter_loader;
        let page = &mut self.state.curseforge_mod_page;
        page.query = query.clone();
        page.mc_version = mc_version.clone();
        page.loader = loader;
        page.total_hits = 0;
        page.loading_more = false;
        page.exhausted = false;
        page.scroll_reset_epoch = page.scroll_reset_epoch.wrapping_add(1);

        self.state.curseforge_loading = true;
        self.state.curseforge_error = None;
        self.bridge.send(CoreCommand::SearchCurseForge {
            api_key,
            query,
            mc_version,
            loader,
            offset: 0,
            append: false,
        });
        cx.notify();
    }

    /// 滚动触底或点击底部按钮时，自动拉取 CurseForge 下一页模组并追加到列表。
    pub fn load_more_curseforge(&mut self, cx: &mut Context<Self>) {
        if self.state.curseforge_loading {
            return;
        }
        let offset = self.state.curseforge_mod_hits.len();
        if offset == 0 {
            return;
        }
        let Some(api_key) = builtin_curseforge_api_key().map(str::to_string) else {
            return;
        };
        let page = &mut self.state.curseforge_mod_page;
        if page.loading_more || page.exhausted {
            return;
        }
        if page.total_hits > 0 && offset >= page.total_hits {
            page.exhausted = true;
            cx.notify();
            return;
        }
        page.loading_more = true;
        let query = page.query.clone();
        let mc_version = page.mc_version.clone();
        let loader = page.loader;
        self.bridge.send(CoreCommand::SearchCurseForge {
            api_key,
            query,
            mc_version,
            loader,
            offset,
            append: true,
        });
        cx.notify();
    }

    pub fn open_curseforge_mod_detail(&mut self, hit: CurseForgeModHit, cx: &mut Context<Self>) {
        let Some(api_key) = builtin_curseforge_api_key().map(str::to_string) else {
            self.show_toast(
                "尚未配置内置 CurseForge API Key（请在源码 BUILTIN_CURSEFORGE_API_KEY 处替换）",
                cx,
            );
            return;
        };
        if let Some(icon) = hit.icon_url.clone() {
            self.enqueue_remote_icons([icon]);
        }
        let mod_id = hit.id;
        let mc_version = self.state.modrinth_filter_mc_version.clone();
        let preferred_loader = self
            .state
            .modrinth_filter_loader
            .filter(|l| *l != LoaderKind::Vanilla);
        let initial_group = preferred_loader
            .map(|l| l.slug().to_string())
            .unwrap_or_else(|| "all".to_string());
        self.cf_detail_req_seq = self.cf_detail_req_seq.wrapping_add(1).max(1);
        let request_id = self.cf_detail_req_seq;
        self.state.curseforge_mod_detail = Some(CurseForgeModDetailState {
            hit,
            files: Vec::new(),
            loading: true,
            error: None,
            request_id,
            total_files_count: 0,
            loading_all_files: true,
            preferred_loader,
            preferred_mc_version: mc_version.clone(),
            selected_loader_group: initial_group,
            expanded_mc_groups: HashSet::new(),
            user_interacted: false,
            dep_meta: HashMap::new(),
            dep_meta_inflight: HashSet::new(),
            dep_meta_loading: false,
            selected_dep_ids: HashSet::new(),
            initialized_dep_ids: HashSet::new(),
        });
        self.bridge.send(CoreCommand::FetchCurseForgeFiles {
            api_key,
            mod_id,
            request_id,
            preferred_mc_version: mc_version,
            preferred_loader,
        });
        cx.notify();
    }

    /// 退出 CurseForge 模组详情页并立即中止仍在进行的后台历史版本分页拉取。
    pub fn close_curseforge_mod_detail(&mut self, cx: &mut Context<Self>) {
        self.state.curseforge_mod_detail = None;
        self.bridge.send(CoreCommand::CancelCurseForgeFilesFetch);
        cx.notify();
    }

    /// 在 CurseForge 模组详情页折叠或展开指定游戏版本分组。
    pub fn toggle_curseforge_mc_group(&mut self, mc_ver: String, cx: &mut Context<Self>) {
        if let Some(detail) = &mut self.state.curseforge_mod_detail {
            detail.user_interacted = true;
            if !detail.expanded_mc_groups.remove(&mc_ver) {
                detail.expanded_mc_groups.insert(mc_ver);
            }
        }
        cx.notify();
    }

    /// 在 CurseForge 模组详情页切换加载器分组，并默认展开该加载器下的第一个游戏版本分组。
    pub fn select_curseforge_loader_group(&mut self, slug: String, cx: &mut Context<Self>) {
        let lower = slug.to_ascii_lowercase();
        if let Some(detail) = &mut self.state.curseforge_mod_detail {
            detail.user_interacted = true;
            detail.selected_loader_group = lower;
            detail.expanded_mc_groups = compute_curseforge_default_expanded(
                &detail.files,
                &detail.selected_loader_group,
                detail.preferred_mc_version.as_deref(),
            );
        }
        cx.notify();
    }

    /// 重新全量拉取 CurseForge 模组详情的全部历史发布文件列表。
    pub fn reload_curseforge_mod_detail(&mut self, cx: &mut Context<Self>) {
        let Some(api_key) = builtin_curseforge_api_key().map(str::to_string) else {
            return;
        };
        self.cf_detail_req_seq = self.cf_detail_req_seq.wrapping_add(1).max(1);
        let request_id = self.cf_detail_req_seq;
        let Some(detail) = &mut self.state.curseforge_mod_detail else {
            return;
        };
        let mod_id = detail.hit.id;
        let current_loader = if detail.selected_loader_group == "all" {
            detail.preferred_loader
        } else {
            let k = LoaderKind::from_slug(&detail.selected_loader_group);
            (k != LoaderKind::Vanilla)
                .then_some(k)
                .or(detail.preferred_loader)
        };
        let pref_mc = detail.preferred_mc_version.clone();
        detail.preferred_loader = current_loader;
        detail.request_id = request_id;
        detail.loading = true;
        detail.loading_all_files = true;
        detail.total_files_count = 0;
        detail.error = None;
        detail.files.clear();
        detail.expanded_mc_groups.clear();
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
            preferred_mc_version: pref_mc,
            preferred_loader: current_loader,
        });
        cx.notify();
    }

    /// 扫描当前 Modrinth 模组详情页已拉取版本中的前置依赖：
    /// 首次发现的必需前置默认勾选、可选前置默认不勾选，并批量拉取未缓存的前置名称与图标。
    fn sync_modrinth_detail_dependencies(&mut self) {
        let Some(detail) = &mut self.state.modrinth_project_detail else {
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

    /// 扫描当前 CurseForge 模组详情页已拉取文件中的前置依赖：
    /// 首次发现的必需前置默认勾选、可选前置默认不勾选，并批量拉取未缓存的前置名称与图标。
    fn sync_curseforge_detail_dependencies(&mut self) {
        let Some(api_key) = builtin_curseforge_api_key().map(str::to_string) else {
            return;
        };
        let Some(detail) = &mut self.state.curseforge_mod_detail else {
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
                api_key: Some(api_key),
                dep_ids: missing_ids,
            });
        }
    }

    /// 切换模组详情页中单个前置模组的勾选状态（Modrinth / CurseForge 统一处理）。
    pub fn toggle_mod_detail_dep(
        &mut self,
        source: ModDownloadSource,
        dep_id: String,
        cx: &mut Context<Self>,
    ) {
        let selected_set = match source {
            ModDownloadSource::Modrinth => self
                .state
                .modrinth_project_detail
                .as_mut()
                .map(|d| &mut d.selected_dep_ids),
            ModDownloadSource::CurseForge => self
                .state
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

    /// 批量设置当前加载器分组下可见前置模组的勾选状态（用于「仅选必需」「全不选」快捷操作）。
    pub fn set_mod_detail_deps_for_scope(
        &mut self,
        source: ModDownloadSource,
        scope_ids: Vec<String>,
        select_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let selected_set = match source {
            ModDownloadSource::Modrinth => self
                .state
                .modrinth_project_detail
                .as_mut()
                .map(|d| &mut d.selected_dep_ids),
            ModDownloadSource::CurseForge => self
                .state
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

    /// CurseForge 模组详情页点击某条文件的「下载」：弹出原生另存为对话框，
    /// 并按用户在详情页勾选的前置模组集合递归下载匹配版本的 CurseForge 前置模组。
    pub fn browse_download_curseforge_file(
        &mut self,
        file: CurseForgeFile,
        title: String,
        selected_loader: Option<LoaderKind>,
        group_mc_version: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let api_key = builtin_curseforge_api_key().unwrap_or_default().to_string();
        let mc_hint = group_mc_version
            .filter(|s| !s.trim().is_empty() && s != UNKNOWN_MC_VERSION_GROUP)
            .or_else(|| self.state.modrinth_filter_mc_version.clone());
        let file_mc_versions = file.mc_versions();
        let preferred_mc_version = if let Some(mc) = mc_hint {
            file_mc_versions
                .iter()
                .find(|g| g.eq_ignore_ascii_case(&mc))
                .cloned()
                .or_else(|| file_mc_versions.first().cloned())
        } else {
            file_mc_versions.first().cloned()
        };

        let selected_dep_mod_ids: HashSet<u64> = self
            .state
            .curseforge_mod_detail
            .as_ref()
            .map(|d| {
                d.selected_dep_ids
                    .iter()
                    .filter_map(|s| s.parse::<u64>().ok())
                    .collect()
            })
            .unwrap_or_default();
        let has_selected_deps_for_file = !selected_dep_mod_ids.is_empty()
            && file.dependencies.iter().any(|dep| {
                (dep.is_required() || dep.is_optional())
                    && selected_dep_mod_ids.contains(&dep.mod_id)
            });

        let rename_with_zh = self.state.config.rename_mod_with_zh_name;
        let zh_name = if rename_with_zh {
            let slug = self
                .state
                .curseforge_mod_detail
                .as_ref()
                .map(|d| d.hit.slug.as_str())
                .unwrap_or("");
            self.state
                .mcmod_db
                .as_deref()
                .and_then(|db| db.lookup_curseforge_mod(slug, &title))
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
        let suggested_name = format_mod_filename_with_zh(zh_name.as_deref(), &file.file_name);

        let receiver = cx.prompt_for_new_path(&default_dir, Some(&suggested_name));
        let bridge = self.bridge.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(chosen_path))) = receiver.await {
                let dest_dir = chosen_path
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
                    dest_dir: dest_dir.clone(),
                    zh_name,
                    custom_filename,
                    mcmod_db_for_deps,
                });
                let _ = this.update(cx, |app, cx| {
                    let msg = if has_selected_deps_for_file {
                        format!(
                            "开始下载 CurseForge 模组「{display_name}」（含所选前置）至 {}",
                            dest_dir.display()
                        )
                    } else {
                        format!(
                            "开始下载 CurseForge 模组「{display_name}」至 {}",
                            dest_dir.display()
                        )
                    };
                    app.show_toast(msg, cx);
                });
            }
        })
        .detach();
    }

    // ========================================================================
    // 核心启动流程（含到期自动静默续期并无缝拉起游戏）
    // ========================================================================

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
                    self.switch_route(AppRoute::Download, cx);
                    self.show_toast("已添加的游戏目录中暂无可用版本，请先下载游戏版本", cx);
                    return;
                }

                // 若当前为微软正版或外置账号且会话缺失/过期，自动发起无感静默续期并在完成后无缝启动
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

        // 严格版本隔离：每个版本的独立 --gameDir 指向 <game_dir>/versions/<version_name>
        let game_dir = ver.version_dir.clone();
        self.state.instance_picker_open = false;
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
    // 游戏时间统计（SQLite）与 3D 皮肤/披风管理
    // ========================================================================

    /// 从 SQLite 静默重查当前时间窗口的游戏时间仪表板快照。
    fn refresh_playtime_dashboard_silent(&mut self) {
        match self
            .state
            .playtime_repo()
            .query_dashboard(self.state.playtime_range)
        {
            Ok(snap) => {
                self.state.playtime_dashboard = snap;
            }
            Err(err) => {
                self.state.push_log(
                    true,
                    format!("[Playtime/WARN] 查询 SQLite 游戏时间快照失败：{err}"),
                );
            }
        }
    }

    pub fn refresh_playtime_dashboard(&mut self, cx: &mut Context<Self>) {
        self.refresh_playtime_dashboard_silent();
        cx.notify();
    }

    pub fn set_playtime_range(&mut self, range: PlaytimeRange, cx: &mut Context<Self>) {
        if self.state.playtime_range == range {
            return;
        }
        self.state.playtime_range = range;
        self.refresh_playtime_dashboard_silent();
        cx.notify();
    }

    pub fn select_playtime_heatmap_date(&mut self, date: String, cx: &mut Context<Self>) {
        self.state.playtime_selected_date = Some(date);
        cx.notify();
    }

    pub fn delete_playtime_session(&mut self, session_id: i64, cx: &mut Context<Self>) {
        match self.state.playtime_repo().delete_session(session_id) {
            Ok(()) => {
                self.refresh_playtime_dashboard_silent();
                self.show_toast("已删除该条游玩记录", cx);
            }
            Err(err) => {
                self.show_error_toast("删除游玩记录失败", err, cx);
            }
        }
    }

    pub fn clear_all_playtime(&mut self, cx: &mut Context<Self>) {
        self.state.confirming_clear_playtime = false;
        match self.state.playtime_repo().clear_all() {
            Ok(()) => {
                self.state.playtime_selected_date = None;
                self.refresh_playtime_dashboard_silent();
                self.show_toast("已清空全部游戏时间统计记录", cx);
            }
            Err(err) => {
                self.show_error_toast("清空游玩记录失败", err, cx);
            }
        }
    }

    pub fn open_playtime_version_in_instances(
        &mut self,
        game_dir: PathBuf,
        ver_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.state.version_exists(&game_dir, &ver_name) {
            self.enter_version_manage(
                game_dir,
                &ver_name,
                VersionManageTab::Overview,
                AppRoute::Playtime,
                cx,
            );
        } else {
            self.show_toast("该实例当前未在已添加的游戏目录中找到", cx);
        }
    }

    /// 从账号管理弹窗快捷打开指定微软正版账号的 3D 皮肤与披风页。
    pub fn open_wardrobe_for_account(&mut self, account_id: &str, cx: &mut Context<Self>) {
        if self.state.account_store.active_account_id.as_deref() != Some(account_id) {
            self.select_account(account_id, cx);
        }
        self.state.account_modal_open = false;
        self.switch_route(AppRoute::Wardrobe, cx);
    }

    /// 去重派发微软正版静默续期：若同一账号正在续期中则不重复请求，防止触发 Mojang 429 限流。
    fn request_ms_silent_refresh(&mut self, account_uuid: String) {
        if self.state.ms_refresh_inflight.insert(account_uuid.clone()) {
            self.bridge.send(CoreCommand::SilentRefreshMicrosoft {
                account_uuid,
                avatars_dir: self.state.avatars_dir(),
            });
        }
    }

    /// 统一调度正版皮肤/披风云端动作：令牌有效时直发后台，过期或未就绪时自动静默续期并无缝续执行。
    fn dispatch_wardrobe_action(&mut self, action: PendingWardrobeAction, cx: &mut Context<Self>) {
        let uuid = match &action {
            PendingWardrobeAction::FetchProfile { uuid }
            | PendingWardrobeAction::UploadSkin { uuid, .. }
            | PendingWardrobeAction::SetCape { uuid, .. } => uuid.clone(),
        };

        let access_token = self
            .state
            .live_microsoft_sessions
            .get(&uuid)
            .filter(|s| !s.needs_refresh())
            .map(|s| s.account.access_token.clone());

        let Some(token) = access_token else {
            match &action {
                PendingWardrobeAction::FetchProfile { .. } => self.state.wardrobe.loading = true,
                _ => self.state.wardrobe.busy = true,
            }
            self.state.wardrobe.error = None;
            self.state.pending_wardrobe_action = Some(action);
            self.request_ms_silent_refresh(uuid);
            cx.notify();
            return;
        };

        let cache_dir = self.state.wardrobe_cache_dir();
        let avatars_dir = self.state.avatars_dir();
        self.state.wardrobe.error = None;

        match action {
            PendingWardrobeAction::FetchProfile { uuid } => {
                self.state.wardrobe.loading = true;
                self.bridge.send(CoreCommand::FetchWardrobeProfile {
                    uuid,
                    access_token: token,
                    avatars_dir,
                    cache_dir,
                });
            }
            PendingWardrobeAction::UploadSkin {
                uuid,
                variant,
                png_bytes,
                filename,
            } => {
                self.state.wardrobe.busy = true;
                self.bridge.send(CoreCommand::UploadMinecraftSkin {
                    uuid,
                    access_token: token,
                    variant: variant.as_api_str().to_string(),
                    png_bytes,
                    filename,
                    avatars_dir,
                    cache_dir,
                });
            }
            PendingWardrobeAction::SetCape { uuid, cape_id } => {
                self.state.wardrobe.busy = true;
                self.bridge.send(CoreCommand::SetMinecraftCape {
                    uuid,
                    access_token: token,
                    cape_id,
                    cache_dir,
                });
            }
        }
        cx.notify();
    }

    pub fn refresh_wardrobe_profile(&mut self, cx: &mut Context<Self>) {
        let Some(acc) = self.state.active_account() else {
            return;
        };
        if acc.kind != StoredAccountKind::Microsoft {
            return;
        }
        let uuid = acc.uuid.clone();
        self.dispatch_wardrobe_action(PendingWardrobeAction::FetchProfile { uuid }, cx);
    }

    /// 将当前 3D 预览中的皮肤与选定手臂模型（Classic / Slim）一键同步至 Mojang 云端。
    pub fn sync_current_wardrobe_to_cloud(&mut self, cx: &mut Context<Self>) {
        let Some(acc) = self.state.active_account() else {
            return;
        };
        if acc.kind != StoredAccountKind::Microsoft {
            self.show_toast("仅微软正版账号支持同步皮肤与模型到云端", cx);
            return;
        }
        let uuid = acc.uuid.clone();
        let variant = self.state.wardrobe.selected_variant;
        let raw_png = match self
            .state
            .wardrobe
            .current_skin_png
            .clone()
            .or_else(|| self.state.wardrobe.skin_texture.to_png_bytes().ok())
        {
            Some(b) => b,
            None => {
                self.show_toast("当前无可同步的皮肤图像，请先刷新云端档案或选择一款皮肤", cx);
                return;
            }
        };
        let normalized = match normalize_mojang_upload_skin_png(&raw_png) {
            Ok((bytes, _)) => bytes,
            Err(err) => {
                let ui_err = brief_ui_error(&err.to_string(), "皮肤文件不符合官方规范");
                self.state.wardrobe.error = Some(ui_err.clone());
                self.show_toast(ui_err, cx);
                return;
            }
        };
        let filename = format!("{}.png", self.state.wardrobe.current_skin_label);
        self.dispatch_wardrobe_action(
            PendingWardrobeAction::UploadSkin {
                uuid,
                variant,
                png_bytes: normalized,
                filename,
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
        if cape_id.is_some() {
            // 装备披风时优雅将 3D 人物转至背面，方便直观欣赏披风效果
            self.skin_viewer.focus_back();
        }
        self.dispatch_wardrobe_action(PendingWardrobeAction::SetCape { uuid, cape_id }, cx);
    }

    /// 打开本地皮肤存放文件夹（`.hatchy/skins/`）。
    pub fn open_skins_folder(&mut self, cx: &mut Context<Self>) {
        let dir = self.state.skins_dir();
        let _ = std::fs::create_dir_all(&dir);
        self.open_path_in_explorer(&dir, cx);
    }

    /// 重新扫描 `.hatchy/skins/` 文件夹（支持手动放入 PNG 后即时刷新显示）。
    pub fn reload_local_skin_library(&mut self, cx: &mut Context<Self>) {
        match self.state.skin_library_repo().list_all() {
            Ok(list) => {
                let count = list.len();
                self.state.saved_skins = list;
                self.show_toast(format!("已刷新本地皮肤文件夹（共 {count} 款皮肤）"), cx);
            }
            Err(err) => {
                self.show_error_toast("扫描本地皮肤文件夹失败", err, cx);
            }
        }
    }

    /// 导入本地 PNG 皮肤至 `.hatchy/skins/` 文件夹并立即在左侧 3D 舞台试穿。
    pub fn import_skin_to_library(&mut self, cx: &mut Context<Self>) {
        let variant = self.state.wardrobe.selected_variant;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("导入本地皮肤（64×64 或 64×32 PNG）")),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.into_iter().next()
            {
                let read_res = std::fs::read(&path);
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("自定义皮肤")
                    .to_string();
                let _ = this.update(cx, |app, cx| match read_res {
                    Ok(bytes) => {
                        let normalized = match normalize_mojang_upload_skin_png(&bytes) {
                            Ok((out, _)) => out,
                            Err(err) => {
                                app.show_error_toast("皮肤文件不符合官方规范", err, cx);
                                return;
                            }
                        };
                        match app.state.skin_library_repo().add_skin_bytes(
                            &stem,
                            variant,
                            &normalized,
                        ) {
                            Ok(entry) => {
                                if let Ok(list) = app.state.skin_library_repo().list_all() {
                                    app.state.saved_skins = list;
                                }
                                app.preview_saved_skin(&entry.id, cx);
                                app.show_toast(format!("已保存并应用皮肤「{}」", entry.name), cx);
                            }
                            Err(err) => {
                                app.show_error_toast("保存皮肤至本地文件夹失败", err, cx);
                            }
                        }
                    }
                    Err(err) => {
                        app.show_error_toast("读取皮肤文件失败", err, cx);
                    }
                });
            }
        })
        .detach();
    }

    /// 在 3D 舞台中即时试穿本地文件夹皮肤库中的指定皮肤（同时更新待同步到云端的源 PNG）。
    pub fn preview_saved_skin(&mut self, skin_id: &str, cx: &mut Context<Self>) {
        let Some(entry) = self
            .state
            .saved_skins
            .iter()
            .find(|s| s.id == skin_id)
            .cloned()
        else {
            return;
        };
        match std::fs::read(&entry.file_path) {
            Ok(bytes) => match SkinTextureData::from_png_bytes(&bytes) {
                Ok(tex) => {
                    self.state.wardrobe.skin_texture = std::sync::Arc::new(tex);
                    self.state.wardrobe.current_skin_png = Some(bytes);
                    self.state.wardrobe.current_skin_label = entry.name.clone();
                    self.state.wardrobe.selected_variant = entry.variant;
                    self.state.wardrobe.previewing_local_skin_id = Some(entry.id);
                    self.state.wardrobe.texture_epoch =
                        self.state.wardrobe.texture_epoch.wrapping_add(1);
                    self.skin_viewer.focus_front();
                    cx.notify();
                }
                Err(err) => {
                    self.show_error_toast("加载皮肤预览失败", err, cx);
                }
            },
            Err(err) => {
                self.show_error_toast("读取皮肤文件失败", err, cx);
            }
        }
    }

    pub fn delete_saved_skin(&mut self, skin_id: &str, cx: &mut Context<Self>) {
        if skin_id.starts_with("default:") {
            self.show_toast("官方默认皮肤受保护，无法删除", cx);
            return;
        }
        match self.state.skin_library_repo().delete_skin(skin_id) {
            Ok(()) => {
                if self.state.wardrobe.previewing_local_skin_id.as_deref() == Some(skin_id) {
                    self.state.wardrobe.previewing_local_skin_id = None;
                }
                if let Ok(list) = self.state.skin_library_repo().list_all() {
                    self.state.saved_skins = list;
                }
                self.show_toast("已从本地皮肤文件夹移除", cx);
            }
            Err(err) => {
                self.show_error_toast("删除皮肤失败", err, cx);
            }
        }
    }

    // ========================================================================
    // 日志页与轻提示辅助方法
    // ========================================================================

    pub fn copy_filtered_logs(&mut self, cx: &mut Context<Self>) {
        let lines: Vec<String> = self
            .state
            .filtered_logs()
            .into_iter()
            .map(|e| e.line)
            .collect();
        let count = lines.len();
        cx.write_to_clipboard(ClipboardItem::new_string(lines.join("\n")));
        self.show_toast(format!("已复制 {count} 行日志到剪贴板"), cx);
    }

    pub fn scroll_logs_to_bottom(&mut self, cx: &mut Context<Self>) {
        let count = self.state.filtered_logs().len();
        if count > 0 {
            self.logs_scroll_handle
                .scroll_to_item(count - 1, ScrollStrategy::Bottom);
        }
        cx.notify();
    }

    pub fn clear_logs(&mut self, cx: &mut Context<Self>) {
        self.state.logs.clear();
        self.state.push_log(false, "[Hatchy/INFO] 日志缓冲区已清空");
        self.show_toast("已清空日志缓冲区", cx);
    }

    /// 将完整原始错误记录到后台日志，同时在 UI 层仅展示简短友好中文提示。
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

        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            let _ = this.update(cx, |app, cx| {
                if app.toast_seq == current_seq {
                    app.state.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 联机页：点选自动发现的本地局域网世界，自动回填端口与房间标题。
    pub fn select_lan_world(
        &mut self,
        port: u16,
        motd: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.multiplayer.selected_lan_port = Some(port);
        self.mp_host_port_input.update(cx, |input, cx| {
            input.set_value(port.to_string(), window, cx);
        });
        if self.mp_room_name_input.read(cx).value().trim().is_empty() {
            self.mp_room_name_input.update(cx, |input, cx| {
                input.set_value(&motd, window, cx);
            });
        }
        cx.notify();
    }

    /// 联机页：向高级附加端口列表添加条目（硬限最多 2 个、禁止系统特权端口）。
    pub fn add_extra_port_spec(&mut self, spec: ExtraPortSpec, cx: &mut Context<Self>) {
        if self.state.multiplayer.extra_ports.len() >= MAX_EXTRA_PORTS {
            self.show_toast(format!("最多允许配置 {MAX_EXTRA_PORTS} 个附加端口"), cx);
            return;
        }
        let mut next = self.state.multiplayer.extra_ports.clone();
        next.push(spec);
        if let Err(err) = validate_extra_ports(&next) {
            self.show_toast(err.to_string(), cx);
            return;
        }
        self.state.multiplayer.extra_ports = next;
        cx.notify();
    }

    /// 联机页：读取输入框端口并添加到高级附加端口列表。
    pub fn submit_extra_port_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.mp_extra_port_input.read(cx).value().trim().to_string();
        let Ok(port) = raw.parse::<u16>() else {
            self.show_toast("请输入有效的端口号（1024~65535）", cx);
            return;
        };
        let proto = self.state.multiplayer.extra_port_proto;
        self.add_extra_port_spec(
            ExtraPortSpec {
                protocol: proto,
                service_port: port,
            },
            cx,
        );
        self.mp_extra_port_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
    }

    /// 联机页：房主发起建房（开房前自动执行本地 MC SLP 探活）。
    pub fn start_host_multiplayer_room(&mut self, cx: &mut Context<Self>) {
        let port_raw = self.mp_host_port_input.read(cx).value().trim().to_string();
        let port = if port_raw.is_empty() {
            self.state
                .multiplayer
                .selected_lan_port
                .or_else(|| self.state.multiplayer.lan_worlds.first().map(|w| w.port))
        } else {
            port_raw.parse::<u16>().ok()
        };
        let Some(local_mc_port) = port.filter(|&p| p >= 1024) else {
            self.state.multiplayer.error = Some(
                "请先在游戏中开启「对局域网开放」，或手动输入有效的本地 MC 端口（1024~65535）"
                    .into(),
            );
            cx.notify();
            return;
        };

        let room_name = self.mp_room_name_input.read(cx).value().trim().to_string();
        let password_raw = self
            .mp_host_password_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let password = (!password_raw.is_empty()).then_some(password_raw);

        self.state.multiplayer.busy = true;
        self.state.multiplayer.busy_label = "正在校验 MC 端口并创建房间...".to_string();
        self.state.multiplayer.error = None;
        cx.notify();

        self.bridge.send(CoreCommand::HostMultiplayerRoom {
            params: HostRoomParams {
                local_mc_port,
                room_name,
                max_players: self.state.multiplayer.max_players,
                password,
                extra_ports: self.state.multiplayer.extra_ports.clone(),
                signaling_url: self.state.config.mp_signaling_url.clone(),
                runtime_dir: self.state.runtimes_dir(),
            },
        });
    }

    /// 联机页：访客输入 6 位房间码加入房间。
    pub fn join_multiplayer_room(&mut self, cx: &mut Context<Self>) {
        let room_code = self.mp_join_code_input.read(cx).value().trim().to_string();
        if room_code.is_empty() {
            self.state.multiplayer.error = Some("请输入房主分享的 6 位房间码".into());
            cx.notify();
            return;
        }
        let password_raw = self
            .mp_join_password_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let password = (!password_raw.is_empty()).then_some(password_raw);

        self.state.multiplayer.busy = true;
        self.state.multiplayer.busy_label = "正在建立安全 P2P 隧道...".to_string();
        self.state.multiplayer.error = None;
        cx.notify();

        self.bridge.send(CoreCommand::JoinMultiplayerRoom {
            params: JoinRoomParams {
                room_code,
                password,
                signaling_url: self.state.config.mp_signaling_url.clone(),
                runtime_dir: self.state.runtimes_dir(),
            },
        });
    }

    /// 联机页：房主关闭房间或访客退出房间。
    pub fn leave_multiplayer_room(&mut self, cx: &mut Context<Self>) {
        self.state.multiplayer.busy = true;
        self.state.multiplayer.busy_label = "正在断开联机...".to_string();
        cx.notify();
        self.bridge.send(CoreCommand::LeaveMultiplayerRoom);
    }

    /// 联机页：房主踢出并封禁指定访客虚拟 IP。
    pub fn kick_multiplayer_peer(&mut self, guest_ip: std::net::Ipv4Addr, cx: &mut Context<Self>) {
        self.bridge
            .send(CoreCommand::KickMultiplayerPeer { guest_ip });
        self.show_toast(format!("已踢出并封禁访客 {guest_ip}"), cx);
    }

    /// 复制文本到系统剪贴板并弹出轻提示。
    pub fn copy_text_with_toast(
        &mut self,
        text: String,
        toast: &'static str,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.show_toast(toast, cx);
    }
}

impl Render for HatchyApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 若后台加载器版本回包触发了自动默认命名更新，在当前帧安全写入输入框
        if let Some(auto_name) = self.pending_install_name_sync.take() {
            self.set_install_name_programmatically(&auto_name, window, cx);
        }

        // 版本清单就绪后，安全同步更新模组列表游戏版本下拉框选项
        if self.pending_mc_ver_select_sync {
            self.pending_mc_ver_select_sync = false;
            let items: Vec<SharedString> =
                build_mc_version_dropdown_items(self.state.version_manifest.as_ref())
                    .into_iter()
                    .map(SharedString::from)
                    .collect();
            self.modrinth_mc_ver_select.update(cx, |sel, cx| {
                sel.set_items(SearchableVec::new(items), window, cx);
            });
        }

        // 本地整合包预览弹窗打开或清单刷新后，在当前帧安全同步名称输入框与 MC 版本下拉框
        if self.pending_modpack_modal_sync {
            self.pending_modpack_modal_sync = false;
            if let Some(modal) = self.state.modpack_import_modal.clone() {
                let default_name = sanitize_instance_dir_name(&modal.preview.name);
                self.modpack_name_input.update(cx, |input, cx| {
                    input.set_value(&default_name, window, cx);
                });
                let mut mc_items =
                    build_modpack_mc_version_items(self.state.version_manifest.as_ref());
                if let Some(detected_mc) = modal.selected_mc_version.as_deref()
                    && !mc_items.iter().any(|x| x.as_ref() == detected_mc)
                {
                    mc_items.insert(0, SharedString::from(detected_mc.to_string()));
                }
                self.modpack_mc_ver_select.update(cx, |sel, cx| {
                    sel.set_items(SearchableVec::new(mc_items), window, cx);
                });
                self.pending_modpack_loader_select_sync = true;
            }
        }

        // 本地整合包预览弹窗加载器版本回包后，在当前帧同步加载器版本下拉框
        if self.pending_modpack_loader_select_sync {
            self.pending_modpack_loader_select_sync = false;
            let loader_items: Vec<SharedString> = self
                .state
                .modpack_import_modal
                .as_ref()
                .map(|m| {
                    let mut list: Vec<SharedString> = m
                        .available_loaders
                        .iter()
                        .map(|v| SharedString::from(v.version.clone()))
                        .collect();
                    if let Some(sel_lv) = m.selected_loader_version.as_deref()
                        && !list.iter().any(|x| x.as_ref() == sel_lv)
                    {
                        list.insert(0, SharedString::from(sel_lv.to_string()));
                    }
                    list
                })
                .unwrap_or_default();
            self.modpack_loader_ver_select.update(cx, |sel, cx| {
                sel.set_items(SearchableVec::new(loader_items), window, cx);
            });
        }

        // 进入/重置版本独立设置时，在当前帧安全同步文本输入框与实时内存滑块上限
        if self.pending_ver_settings_sync {
            self.pending_ver_settings_sync = false;
            self.rebuild_version_memory_slider(cx);
            let cfg = self.state.managing_version_settings.clone();
            let cur_name = self
                .state
                .managing_version_target
                .as_ref()
                .map(|(_, n)| n.clone())
                .unwrap_or_default();
            let w_str = cfg.window_width.map(|v| v.to_string()).unwrap_or_default();
            let h_str = cfg.window_height.map(|v| v.to_string()).unwrap_or_default();
            self.ver_jvm_args_input.update(cx, |input, cx| {
                input.set_value(&cfg.extra_jvm_args, window, cx);
            });
            self.ver_width_input.update(cx, |input, cx| {
                input.set_value(&w_str, window, cx);
            });
            self.ver_height_input.update(cx, |input, cx| {
                input.set_value(&h_str, window, cx);
            });
            self.ver_rename_input.update(cx, |input, cx| {
                input.set_value(&cur_name, window, cx);
            });
        }

        let colors = self.state.colors();
        let reduce_motion = self.state.config.reduce_motion;
        let toast_visible = self.state.toast.is_some();
        let toast_text = self
            .state
            .toast
            .clone()
            .unwrap_or_else(|| self.state.last_toast_text.clone());

        let toast_presence = Presence::new("global-toast-presence", toast_visible)
            .transition(
                Transition::new(if toast_visible { DUR_NORMAL } else { DUR_FAST })
                    .ease(ease_out_cubic),
            )
            .sample(window, cx);

        let route_anim_key: usize = match self.state.active_route {
            AppRoute::Home => 10,
            AppRoute::Multiplayer => 15,
            AppRoute::Instances => {
                if self.state.managing_version_target.is_some() {
                    20 + match self.state.version_manage_tab {
                        VersionManageTab::Overview => 1,
                        VersionManageTab::Mods => 2,
                        VersionManageTab::Content => 3,
                        VersionManageTab::Settings => 4,
                    }
                } else {
                    20
                }
            }
            AppRoute::Download => 30,
            AppRoute::Playtime => 35,
            AppRoute::Wardrobe => 38,
            AppRoute::Logs => 40,
            AppRoute::Settings => 50,
        };

        let main_content = match self.state.active_route {
            AppRoute::Home => render_home_view(self, window, cx).into_any_element(),
            AppRoute::Multiplayer => render_multiplayer_view(self, window, cx).into_any_element(),
            AppRoute::Instances => render_instances_view(self, window, cx).into_any_element(),
            AppRoute::Download => render_download_view(self, window, cx).into_any_element(),
            AppRoute::Playtime => render_playtime_view(self, window, cx).into_any_element(),
            AppRoute::Wardrobe => render_wardrobe_view(self, window, cx).into_any_element(),
            AppRoute::Logs => render_logs_view(self, cx).into_any_element(),
            AppRoute::Settings => render_settings_view(self, window, cx).into_any_element(),
        };
        let animated_main_content = page_enter(
            ("main-route-transition", route_anim_key),
            px(0.),
            px(6.),
            reduce_motion,
            div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .w_full()
                .h_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(main_content),
        );

        let sidebar_el = render_sidebar(self, window, cx);
        let account_modal_el = render_account_modal(self, window, cx);
        let empty_dir_modal_el = render_empty_game_dir_modal(self, window, cx);
        let modpack_import_modal_el = render_modpack_import_modal(self, window, cx);
        let update_modal_el = render_update_modal(self, window, cx);
        let drop_blocker = self.modpack_install_blocker();
        let has_active_drag = cx.has_active_drag();

        div()
            .group("hatchy-file-drop")
            .relative()
            .size_full()
            .bg(colors.bg)
            .text_color(colors.text)
            .when_some(self.font_family, |this, family| this.font_family(family))
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.handle_external_modpack_paths(paths.paths(), cx);
            }))
            .child(render_title_bar(self, window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(sidebar_el)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .min_h(px(0.))
                            .h_full()
                            .flex()
                            .flex_col()
                            .p(px(20.))
                            .overflow_hidden()
                            .child(animated_main_content),
                    ),
            )
            .when_some(account_modal_el, |this, modal| this.child(modal))
            .when_some(empty_dir_modal_el, |this, modal| this.child(modal))
            .when_some(modpack_import_modal_el, |this, modal| this.child(modal))
            .when_some(update_modal_el, |this, modal| this.child(modal))
            // 外部文件拖入窗口时的全屏引导蒙层（仅外部文件拖拽进入时通过 group_drag_over 显现）
            .when(has_active_drag, |this| {
                let is_blocked = drop_blocker.is_some();
                let accent_color = if is_blocked {
                    colors.wattle
                } else {
                    colors.accent
                };
                let title_text = if is_blocked {
                    "当前暂无法安装整合包"
                } else {
                    "松开鼠标以安装整合包"
                };
                let subtitle_text = drop_blocker.unwrap_or_else(|| {
                    "支持拖入 .mrpack / .zip 整合包文件，松手后自动解析并展示导入预览".to_string()
                });
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .opacity(0.)
                        .group_drag_over::<ExternalPaths>("hatchy-file-drop", |s| s.opacity(1.))
                        .bg(colors.bg.opacity(0.76))
                        .p(px(28.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(420.))
                                .p(px(24.))
                                .rounded(px(18.))
                                .bg(colors.card)
                                .border_2()
                                .border_color(accent_color)
                                .shadow_lg()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .w(px(48.))
                                        .h(px(48.))
                                        .rounded_full()
                                        .bg(accent_color.opacity(0.16))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            Icon::new(if is_blocked {
                                                IconName::CircleAlert
                                            } else {
                                                IconName::ArrowDown
                                            })
                                            .large()
                                            .text_color(accent_color),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child(title_text),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(colors.muted)
                                        .text_center()
                                        .child(subtitle_text),
                                ),
                        ),
                )
            })
            .when(
                toast_presence.should_render() && !toast_text.is_empty(),
                |this| {
                    let p = toast_presence.progress.clamp(0.0, 1.0);
                    let bottom_px = 20.0 - (1.0 - p) * 14.0;
                    this.child(
                        div()
                            .absolute()
                            .right(px(22.))
                            .bottom(px(bottom_px))
                            .max_w(px(460.))
                            .opacity(p)
                            .px(px(14.))
                            .py(px(9.))
                            .rounded(px(11.))
                            .bg(colors.text)
                            .text_color(colors.bg)
                            .shadow_md()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(toast_text),
                    )
                },
            )
    }
}

/// 构建本地整合包预览弹窗的 Minecraft 版本下拉选项（去掉“全部版本”筛选项）。
fn build_modpack_mc_version_items(
    manifest: Option<&hatchy_core::meta::VersionManifest>,
) -> Vec<SharedString> {
    build_mc_version_dropdown_items(manifest)
        .into_iter()
        .filter(|v| v != ALL_MC_VERSIONS_LABEL)
        .map(SharedString::from)
        .collect()
}

/// 将 Modrinth 搜索结果携带的已知游戏版本去重并按「预选优先 + 最新倒序」排列，供首屏秒开与分批补齐使用。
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
