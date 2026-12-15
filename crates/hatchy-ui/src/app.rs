//! Hatchy 根应用视图 `HatchyApp`（业务状态 Manager 与页面视图彻底分离架构）。
//!
//! 架构约束：
//! - 全部长期存活的业务状态与后台异步任务托管于 `AppStore` / `DownloadManager` /
//!   `MultiplayerManager` / `WardrobeManager` / `ServerManager`；
//! - `HatchyApp` 仅持有当前唯一激活的页面视图枚举 `active_page: ActivePage`，绝不缓存全部普通页面；
//! - 所有页面创建与重建仅在菜单点击或事件订阅回调中执行，严禁在 `render()` 内创建视图实例；
//! - 每个页面均拥有独立的 `ElementId`、自有 `ScrollHandle` / `FocusHandle` 与表单控件。

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::base::animation::ease_out_cubic;
use gpui_kit::base::motion::{Presence, Transition};
use gpui_kit::component::input::InputState;
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectState};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    App, AppContext as _, Context, Entity, ExternalPaths, FontWeight, InteractiveElement as _,
    IntoElement, ObjectFit, ParentElement, Render, SharedString, Styled, StyledImage as _,
    Subscription, Window, div, img, prelude::FluentBuilder as _, px, rgba,
};
use hatchy_core::auth::{YggdrasilAuthSession, YggdrasilProfile};
use hatchy_core::loader::{LoaderKind, sanitize_instance_dir_name};
use hatchy_core::updater::NormalStartupNotice;
use hatchy_storage::{StoredAccountKind, ThemeMode};

use crate::components::account_modal::render_account_modal;
use crate::components::empty_dir_modal::render_empty_game_dir_modal;
use crate::components::modpack_import_modal::render_modpack_import_modal;
use crate::components::motion::{DUR_FAST, DUR_NORMAL, page_enter};
use crate::components::sidebar::render_sidebar;
use crate::components::title_bar::render_title_bar;
use crate::components::update_modal::render_update_modal;
use crate::managers::{
    AppStore, AppStoreSignal, DownloadManager, MultiplayerManager, NavAction, ServerManager,
    WardrobeManager,
};
use crate::runtime::CoreCommand;
use crate::state::{
    ALL_MC_VERSIONS_LABEL, AccountModalTab, AppRoute, PendingGameDirAction, VersionManageTab,
    build_mc_version_dropdown_items,
};
use crate::theme::apply_hatchy_theme_colors;
use crate::tray::{TrayAction, TrayController, init_system_tray};
use crate::views::download::DownloadPage;
use crate::views::home::HomePage;
use crate::views::instances::{InstancesPage, VersionManagePage};
use crate::views::logs::LogsPage;
use crate::views::multiplayer::MultiplayerPage;
use crate::views::playtime::PlaytimePage;
use crate::views::servers::ServersWorkspacePage;
use crate::views::settings::SettingsPage;
use crate::views::wardrobe::WardrobePage;

/// 版本独立管理模式下的导航元数据（仅用于侧边栏渲染与返回跳转）。
#[derive(Debug, Clone)]
pub struct ManagingVersionNav {
    pub game_dir: PathBuf,
    pub ver_name: String,
    pub tab: VersionManageTab,
    pub return_route: AppRoute,
}

/// 当前唯一激活的页面视图实体（切换菜单时直接替换并销毁旧页面实例）。
pub enum ActivePage {
    Home(Entity<HomePage>),
    Multiplayer(Entity<MultiplayerPage>),
    Playtime(Entity<PlaytimePage>),
    Wardrobe(Entity<WardrobePage>),
    Instances(Entity<InstancesPage>),
    VersionManage(Entity<VersionManagePage>),
    Download(Entity<DownloadPage>),
    Logs(Entity<LogsPage>),
    Settings(Entity<SettingsPage>),
    Servers(Entity<ServersWorkspacePage>),
}

impl ActivePage {
    fn anim_key(&self) -> usize {
        match self {
            Self::Home(_) => 10,
            Self::Multiplayer(_) => 15,
            Self::Instances(_) => 20,
            Self::VersionManage(_) => 21,
            Self::Download(_) => 30,
            Self::Playtime(_) => 35,
            Self::Wardrobe(_) => 38,
            Self::Logs(_) => 40,
            Self::Settings(_) => 50,
            Self::Servers(_) => 100,
        }
    }

    fn into_any_element(&self) -> gpui_kit::AnyElement {
        match self {
            Self::Home(p) => p.clone().into_any_element(),
            Self::Multiplayer(p) => p.clone().into_any_element(),
            Self::Playtime(p) => p.clone().into_any_element(),
            Self::Wardrobe(p) => p.clone().into_any_element(),
            Self::Instances(p) => p.clone().into_any_element(),
            Self::VersionManage(p) => p.clone().into_any_element(),
            Self::Download(p) => p.clone().into_any_element(),
            Self::Logs(p) => p.clone().into_any_element(),
            Self::Settings(p) => p.clone().into_any_element(),
            Self::Servers(p) => p.clone().into_any_element(),
        }
    }
}

/// Hatchy 主窗口根视图实体。
pub struct HatchyApp {
    /// 长期存活的业务状态与后台任务管理器
    pub store: Entity<AppStore>,
    pub download: Entity<DownloadManager>,
    pub multiplayer: Entity<MultiplayerManager>,
    pub wardrobe: Entity<WardrobeManager>,
    pub servers: Entity<ServerManager>,
    /// 当前唯一激活页面（切页重建，旧页立即销毁）
    pub active_page: ActivePage,
    /// 当前是否处于一键开服工作区模式
    pub server_mode: bool,
    /// 游玩模式当前高亮路由
    pub active_route: AppRoute,
    /// 游玩模式当前版本独立管理导航上下文
    pub managing_version: Option<ManagingVersionNav>,
    /// 递增导航版本号（驱动不同页面容器的独立 `ElementId` 与入场动画）
    nav_epoch: u64,
    /// 全局模态框控件（账号弹窗）
    pub offline_username_input: Entity<InputState>,
    pub yggdrasil_server_input: Entity<InputState>,
    pub yggdrasil_username_input: Entity<InputState>,
    pub yggdrasil_password_input: Entity<InputState>,
    /// 全局模态框控件（本地整合包导入预览弹窗）
    pub modpack_name_input: Entity<InputState>,
    pub modpack_mc_ver_select: Entity<SelectState<SearchableVec<SharedString>>>,
    pub modpack_loader_ver_select: Entity<SelectState<SearchableVec<SharedString>>>,
    /// 中文字体家族名
    font_family: Option<&'static str>,
    /// 系统托盘句柄与事件接收端
    tray: Option<TrayController>,
    tray_rx: Option<async_channel::Receiver<TrayAction>>,
    logged_tray_hide: bool,
    /// 跨窗口长期订阅（观察各 Manager 通知以刷新标题栏/侧边栏）
    _manager_subs: Vec<Subscription>,
    /// 绑定当前窗口的订阅（托盘隐藏后重开窗口时自动重新绑定）
    _window_subs: Vec<Subscription>,
    /// 当前激活页面的导航事件订阅（切页时覆盖释放旧订阅）
    _active_page_sub: Option<Subscription>,
}

impl HatchyApp {
    pub fn new(
        font_family: Option<&'static str>,
        startup_notice: NormalStartupNotice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = cx.new(|cx| AppStore::new(font_family, startup_notice, cx));
        let (download, multiplayer, wardrobe, servers) = {
            let s = store.read(cx);
            (
                s.download.clone(),
                s.multiplayer.clone(),
                s.wardrobe.clone(),
                s.servers.clone(),
            )
        };

        {
            let (theme_mode, colors, reduce_motion) = {
                let s = store.read(cx);
                (
                    s.state.effective_theme_mode(),
                    s.state.colors(),
                    s.state.config.reduce_motion,
                )
            };
            apply_hatchy_theme_colors(theme_mode, colors, font_family, Some(window), cx);
            cx.set_reduce_motion(reduce_motion);
        }

        let (
            offline_username_input,
            yggdrasil_server_input,
            yggdrasil_username_input,
            yggdrasil_password_input,
            modpack_name_input,
            modpack_mc_ver_select,
            modpack_loader_ver_select,
        ) = Self::create_global_modal_controls(&download, window, cx);

        let (tray, tray_rx) = {
            let icon_pack = store.read(cx).state.config.icon_pack;
            match init_system_tray(icon_pack) {
                Some((controller, rx)) => (Some(controller), Some(rx)),
                None => (None, None),
            }
        };

        let mut manager_subs = Vec::new();
        manager_subs.push(cx.observe(&store, |_, _, cx| cx.notify()));
        manager_subs.push(cx.observe(&download, |_, _, cx| cx.notify()));
        manager_subs.push(cx.observe(&multiplayer, |_, _, cx| cx.notify()));
        manager_subs.push(cx.observe(&servers, |_, _, cx| cx.notify()));

        // 创建初始主页实体
        let initial_home = cx.new(|cx| HomePage::new(store.clone(), window, cx));

        let mut app = Self {
            store,
            download,
            multiplayer,
            wardrobe,
            servers,
            active_page: ActivePage::Home(initial_home),
            server_mode: false,
            active_route: AppRoute::Home,
            managing_version: None,
            nav_epoch: 1,
            offline_username_input,
            yggdrasil_server_input,
            yggdrasil_username_input,
            yggdrasil_password_input,
            modpack_name_input,
            modpack_mc_ver_select,
            modpack_loader_ver_select,
            font_family,
            tray,
            tray_rx,
            logged_tray_hide: false,
            _manager_subs: manager_subs,
            _window_subs: Vec::new(),
            _active_page_sub: None,
        };
        app.bind_window_subscriptions(window, cx);
        app.subscribe_current_page(window, cx);
        app
    }

    fn create_global_modal_controls(
        download: &Entity<DownloadManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        Entity<InputState>,
        Entity<InputState>,
        Entity<InputState>,
        Entity<InputState>,
        Entity<InputState>,
        Entity<SelectState<SearchableVec<SharedString>>>,
        Entity<SelectState<SearchableVec<SharedString>>>,
    ) {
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
        let modpack_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入整合包实例名称"));
        let init_modpack_mc_items =
            build_modpack_mc_version_items(download.read(cx).version_manifest.as_ref());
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
        (
            offline_username_input,
            yggdrasil_server_input,
            yggdrasil_username_input,
            yggdrasil_password_input,
            modpack_name_input,
            modpack_mc_ver_select,
            modpack_loader_ver_select,
        )
    }

    /// 绑定依赖当前 `Window` 生命周期的订阅（主窗口首次创建与托盘重开时调用）。
    fn bind_window_subscriptions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut subs = Vec::new();

        // 1. 监听 AppStore 的跨窗口/路由/弹窗信号
        let store = self.store.clone();
        subs.push(cx.subscribe_in(
            &store,
            window,
            |this, _, signal: &AppStoreSignal, window, cx| {
                this.handle_store_signal(signal.clone(), window, cx);
            },
        ));

        // 2. 监听整合包导入预览弹窗 MC 版本下拉框
        let mc_sel = self.modpack_mc_ver_select.clone();
        subs.push(cx.subscribe_in(
            &mc_sel,
            window,
            |this, _, event: &SelectEvent<SearchableVec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(opt_val) = event;
                let Some(next_ver) = opt_val
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                let mut need_loader_sync = false;
                this.store.update(cx, |store, cx| {
                    let mut fetch_kind: Option<LoaderKind> = None;
                    if let Some(modal) = &mut store.state.modpack_import_modal
                        && modal.selected_mc_version.as_deref() != Some(next_ver.as_str())
                    {
                        modal.selected_mc_version = Some(next_ver.clone());
                        if modal.selected_loader_kind != LoaderKind::Vanilla {
                            modal.selected_loader_version = None;
                            modal.available_loaders.clear();
                            modal.loader_error = None;
                            modal.loading_loaders = true;
                            fetch_kind = Some(modal.selected_loader_kind);
                            need_loader_sync = true;
                        }
                    }
                    if let Some(kind) = fetch_kind {
                        store.bridge.send(CoreCommand::FetchLoaderVersions {
                            mc_version: next_ver,
                            loader_kind: kind,
                        });
                    }
                    cx.notify();
                });
                if need_loader_sync {
                    this.sync_modpack_loader_select(window, cx);
                }
            },
        ));

        // 3. 监听整合包导入预览弹窗加载器版本下拉框
        let loader_sel = self.modpack_loader_ver_select.clone();
        subs.push(cx.subscribe(
            &loader_sel,
            |this, _, event: &SelectEvent<SearchableVec<SharedString>>, cx| {
                let SelectEvent::Confirm(opt_val) = event;
                let Some(next_lv) = opt_val
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                this.store.update(cx, |store, cx| {
                    if let Some(modal) = &mut store.state.modpack_import_modal {
                        modal.selected_loader_version = Some(next_lv);
                        cx.notify();
                    }
                });
            },
        ));

        self._window_subs = subs;
    }

    fn subscribe_current_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sub = match &self.active_page {
            ActivePage::Home(p) => Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                this.handle_nav_action(a.clone(), w, cx);
            })),
            ActivePage::Multiplayer(p) => Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                this.handle_nav_action(a.clone(), w, cx);
            })),
            ActivePage::Playtime(p) => Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                this.handle_nav_action(a.clone(), w, cx);
            })),
            ActivePage::Wardrobe(p) => Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                this.handle_nav_action(a.clone(), w, cx);
            })),
            ActivePage::Instances(p) => Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                this.handle_nav_action(a.clone(), w, cx);
            })),
            ActivePage::VersionManage(p) => {
                Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                    this.handle_nav_action(a.clone(), w, cx);
                }))
            }
            ActivePage::Download(p) => Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                this.handle_nav_action(a.clone(), w, cx);
            })),
            ActivePage::Logs(p) => Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                this.handle_nav_action(a.clone(), w, cx);
            })),
            ActivePage::Settings(p) => Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                this.handle_nav_action(a.clone(), w, cx);
            })),
            ActivePage::Servers(p) => Some(cx.subscribe_in(p, window, |this, _, a, w, cx| {
                this.handle_nav_action(a.clone(), w, cx);
            })),
        };
        self._active_page_sub = sub;
    }

    fn handle_store_signal(
        &mut self,
        signal: AppStoreSignal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match signal {
            AppStoreSignal::NavigateToDownload => {
                self.server_mode = false;
                self.managing_version = None;
                self.switch_route(AppRoute::Download, window, cx);
            }
            AppStoreSignal::ManifestUpdated => {
                let items = build_modpack_mc_version_items(
                    self.download.read(cx).version_manifest.as_ref(),
                );
                self.modpack_mc_ver_select.update(cx, |sel, cx| {
                    sel.set_items(SearchableVec::new(items), window, cx);
                });
            }
            AppStoreSignal::ModpackModalOpened => {
                self.sync_modpack_modal_controls(window, cx);
            }
            AppStoreSignal::ModpackLoaderListUpdated => {
                self.sync_modpack_loader_select(window, cx);
            }
            AppStoreSignal::IconPackChanged(pack) => {
                if let Some(tray) = &self.tray {
                    tray.set_icon_pack(pack);
                }
            }
            AppStoreSignal::VersionJavaProbed(path) => {
                if let ActivePage::VersionManage(page) = &self.active_page {
                    page.update(cx, |p, cx| p.apply_probed_java(path, cx));
                }
            }
            AppStoreSignal::ManagingVersionInvalidated => {
                if let Some(nav) = &self.managing_version {
                    let exists = self
                        .store
                        .read(cx)
                        .state
                        .version_exists(&nav.game_dir, &nav.ver_name);
                    if !exists {
                        self.exit_version_manage(window, cx);
                    }
                }
            }
            AppStoreSignal::ActiveAccountChanged { kind } => {
                if !self.server_mode
                    && self.active_route == AppRoute::Wardrobe
                    && kind == StoredAccountKind::Microsoft
                {
                    self.store
                        .update(cx, |s, cx| s.refresh_wardrobe_profile(false, cx));
                }
            }
            AppStoreSignal::AdoptiumReleasesUpdated => {}
        }
    }

    fn sync_modpack_modal_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(modal) = self.store.read(cx).state.modpack_import_modal.clone() {
            let default_name = sanitize_instance_dir_name(&modal.preview.name);
            self.modpack_name_input.update(cx, |input, cx| {
                input.set_value(&default_name, window, cx);
            });
            let mut mc_items =
                build_modpack_mc_version_items(self.download.read(cx).version_manifest.as_ref());
            if let Some(detected_mc) = modal.selected_mc_version.as_deref()
                && !mc_items.iter().any(|x| x.as_ref() == detected_mc)
            {
                mc_items.insert(0, SharedString::from(detected_mc.to_string()));
            }
            self.modpack_mc_ver_select.update(cx, |sel, cx| {
                sel.set_items(SearchableVec::new(mc_items), window, cx);
            });
            self.sync_modpack_loader_select(window, cx);
        }
    }

    fn sync_modpack_loader_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let loader_items: Vec<SharedString> = self
            .store
            .read(cx)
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

    // ========================================================================
    // 路由与页面按需重建（严格仅在事件回调中执行）
    // ========================================================================

    /// 离开当前页面时的轻量化清理（绝不中断任何后台下载、联机会话或服务端进程）。
    fn cleanup_leaving_page(&mut self, cx: &mut Context<Self>) {
        match &self.active_page {
            ActivePage::Multiplayer(_) => {
                self.multiplayer.update(cx, |mp, _| mp.on_page_leave());
            }
            ActivePage::Download(_) => {
                self.download.update(cx, |dl, _| dl.on_page_leave());
            }
            _ => {}
        }
    }

    /// 切换游玩模式主路由：在事件回调中直接重建目标页面实体，销毁旧页面与残留状态。
    pub fn switch_route(&mut self, route: AppRoute, window: &mut Window, cx: &mut Context<Self>) {
        self.cleanup_leaving_page(cx);
        self.server_mode = false;
        self.managing_version = None;
        self.active_route = route;
        self.nav_epoch = self.nav_epoch.wrapping_add(1);

        let store = self.store.clone();
        let download = self.download.clone();
        let multiplayer = self.multiplayer.clone();
        let wardrobe = self.wardrobe.clone();

        self.active_page = match route {
            AppRoute::Home => ActivePage::Home(cx.new(|cx| HomePage::new(store, window, cx))),
            AppRoute::Multiplayer => ActivePage::Multiplayer(
                cx.new(|cx| MultiplayerPage::new(store, multiplayer, window, cx)),
            ),
            AppRoute::Playtime => {
                ActivePage::Playtime(cx.new(|cx| PlaytimePage::new(store, window, cx)))
            }
            AppRoute::Wardrobe => {
                ActivePage::Wardrobe(cx.new(|cx| WardrobePage::new(store, wardrobe, window, cx)))
            }
            AppRoute::Instances => {
                ActivePage::Instances(cx.new(|cx| InstancesPage::new(store, window, cx)))
            }
            AppRoute::Download => {
                ActivePage::Download(cx.new(|cx| DownloadPage::new(store, download, window, cx)))
            }
            AppRoute::Logs => ActivePage::Logs(cx.new(|cx| LogsPage::new(store, window, cx))),
            AppRoute::Settings => {
                ActivePage::Settings(cx.new(|cx| SettingsPage::new(store, window, cx)))
            }
        };
        self.subscribe_current_page(window, cx);
        cx.notify();
    }

    /// 进入某个已安装版本的独立管理模式（重建 `VersionManagePage`）。
    pub fn enter_version_manage(
        &mut self,
        game_dir: PathBuf,
        ver_name: &str,
        tab: VersionManageTab,
        return_route: AppRoute,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cleanup_leaving_page(cx);
        let has_mods_dir = self
            .store
            .read(cx)
            .state
            .find_version(&game_dir, ver_name)
            .is_some_and(|v| v.has_mods_dir());
        let resolved_tab = if tab == VersionManageTab::Mods && !has_mods_dir {
            VersionManageTab::Overview
        } else {
            tab
        };
        self.server_mode = false;
        self.active_route = AppRoute::Instances;
        self.managing_version = Some(ManagingVersionNav {
            game_dir: game_dir.clone(),
            ver_name: ver_name.to_string(),
            tab: resolved_tab,
            return_route,
        });
        self.nav_epoch = self.nav_epoch.wrapping_add(1);

        let store = self.store.clone();
        let ver_name_owned = ver_name.to_string();
        self.active_page = ActivePage::VersionManage(cx.new(|cx| {
            VersionManagePage::new(store, game_dir, ver_name_owned, resolved_tab, window, cx)
        }));
        self.subscribe_current_page(window, cx);
        cx.notify();
    }

    /// 在版本独立管理模式下切换左侧子菜单（重新构建对应子页状态，重置滚动/表单/确认态）。
    pub fn switch_version_manage_tab(
        &mut self,
        tab: VersionManageTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut nav) = self.managing_version.clone() else {
            return;
        };
        nav.tab = tab;
        let game_dir = nav.game_dir.clone();
        let ver_name = nav.ver_name.clone();
        self.managing_version = Some(nav);
        self.nav_epoch = self.nav_epoch.wrapping_add(1);

        let store = self.store.clone();
        self.active_page = ActivePage::VersionManage(
            cx.new(|cx| VersionManagePage::new(store, game_dir, ver_name, tab, window, cx)),
        );
        self.subscribe_current_page(window, cx);
        cx.notify();
    }

    /// 退出版本独立管理模式并返回来源页面（重建目标页面）。
    pub fn exit_version_manage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let return_to = self
            .managing_version
            .take()
            .map_or(AppRoute::Instances, |m| m.return_route);
        self.switch_route(return_to, window, cx);
    }

    /// 切换「游玩模式 ↔ 一键开服工作区」。
    pub fn toggle_server_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.server_mode {
            let route = self.active_route;
            self.switch_route(route, window, cx);
        } else {
            self.cleanup_leaving_page(cx);
            self.server_mode = true;
            self.managing_version = None;
            self.nav_epoch = self.nav_epoch.wrapping_add(1);
            let store = self.store.clone();
            let servers = self.servers.clone();
            let download = self.download.clone();
            self.active_page = ActivePage::Servers(
                cx.new(|cx| ServersWorkspacePage::new(store, servers, download, window, cx)),
            );
            self.subscribe_current_page(window, cx);
            cx.notify();
        }
    }

    /// 跳转至开服工作区「新建服务器」进度视图（供标题栏服务端下载状态胶囊直达跳转）。
    pub fn open_server_create_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.server_mode {
            if let ActivePage::Servers(page) = &self.active_page {
                page.update(cx, |p, cx| p.open_create_page(window, cx));
                cx.notify();
                return;
            }
        }
        self.cleanup_leaving_page(cx);
        self.server_mode = true;
        self.managing_version = None;
        self.nav_epoch = self.nav_epoch.wrapping_add(1);
        let store = self.store.clone();
        let servers = self.servers.clone();
        let download = self.download.clone();
        self.active_page =
            ActivePage::Servers(cx.new(|cx| {
                ServersWorkspacePage::new_at_create(store, servers, download, window, cx)
            }));
        self.subscribe_current_page(window, cx);
        cx.notify();
    }

    /// 处理子页面通过 `EventEmitter<NavAction>` 发来的导航/弹窗请求。
    fn handle_nav_action(
        &mut self,
        action: NavAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            NavAction::SwitchRoute(route) => {
                self.switch_route(route, window, cx);
            }
            NavAction::SwitchToDownloadTab(tab) => {
                self.cleanup_leaving_page(cx);
                self.server_mode = false;
                self.managing_version = None;
                self.active_route = AppRoute::Download;
                self.nav_epoch = self.nav_epoch.wrapping_add(1);
                let store = self.store.clone();
                let download = self.download.clone();
                self.active_page =
                    ActivePage::Download(cx.new(|cx| {
                        DownloadPage::new_with_tab(store, download, Some(tab), window, cx)
                    }));
                self.subscribe_current_page(window, cx);
                cx.notify();
            }
            NavAction::EnterVersionManage {
                game_dir,
                ver_name,
                tab,
                return_route,
            } => {
                self.enter_version_manage(game_dir, &ver_name, tab, return_route, window, cx);
            }
            NavAction::RenameManagingVersion(new_name) => {
                if let Some(nav) = &mut self.managing_version {
                    nav.ver_name = new_name;
                    cx.notify();
                }
            }
            NavAction::ExitVersionManage => {
                self.exit_version_manage(window, cx);
            }
            NavAction::OpenAccountModal(tab) => {
                self.store.update(cx, |s, cx| s.open_account_modal(tab, cx));
            }
            NavAction::OpenUpdateModal => {
                self.store.update(cx, |s, cx| s.open_update_modal(cx));
            }
            NavAction::PromptEmptyGameDir(pending) => {
                self.store
                    .update(cx, |s, cx| s.prompt_empty_game_dir(pending, cx));
            }
            NavAction::OpenWardrobeForAccount(account_id) => {
                self.open_wardrobe_for_account(&account_id, window, cx);
            }
        }
    }

    // ========================================================================
    // 窗口生命周期与系统托盘接口
    // ========================================================================

    pub fn take_tray_rx(&mut self) -> Option<async_channel::Receiver<TrayAction>> {
        self.tray_rx.take()
    }

    /// 从系统托盘重新打开主窗口时，重新绑定主题、全局弹窗控件、窗口订阅并重建当前页面。
    pub fn on_window_reopened(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        {
            let s = self.store.read(cx);
            apply_hatchy_theme_colors(
                s.state.effective_theme_mode(),
                s.state.colors(),
                self.font_family,
                Some(window),
                cx,
            );
        }
        let (
            offline_username_input,
            yggdrasil_server_input,
            yggdrasil_username_input,
            yggdrasil_password_input,
            modpack_name_input,
            modpack_mc_ver_select,
            modpack_loader_ver_select,
        ) = Self::create_global_modal_controls(&self.download, window, cx);
        self.offline_username_input = offline_username_input;
        self.yggdrasil_server_input = yggdrasil_server_input;
        self.yggdrasil_username_input = yggdrasil_username_input;
        self.yggdrasil_password_input = yggdrasil_password_input;
        self.modpack_name_input = modpack_name_input;
        self.modpack_mc_ver_select = modpack_mc_ver_select;
        self.modpack_loader_ver_select = modpack_loader_ver_select;

        self.bind_window_subscriptions(window, cx);
        if self.server_mode {
            let store = self.store.clone();
            let servers = self.servers.clone();
            let download = self.download.clone();
            self.active_page = ActivePage::Servers(
                cx.new(|cx| ServersWorkspacePage::new(store, servers, download, window, cx)),
            );
            self.subscribe_current_page(window, cx);
        } else if let Some(nav) = self.managing_version.clone() {
            self.enter_version_manage(
                nav.game_dir,
                &nav.ver_name,
                nav.tab,
                nav.return_route,
                window,
                cx,
            );
        } else {
            let route = self.active_route;
            self.switch_route(route, window, cx);
        }
        cx.notify();
    }

    pub fn note_hidden_to_tray(&mut self, cx: &mut Context<Self>) {
        if !self.logged_tray_hide {
            self.logged_tray_hide = true;
            self.store.update(cx, |s, _| {
                s.state.push_log(
                    false,
                    "[Hatchy/INFO] 主窗口已隐藏到后台托盘，点击托盘图标可恢复，右键可完全退出",
                );
            });
        }
    }

    pub fn is_servers_busy(&self, cx: &App) -> bool {
        self.servers.read(cx).busy()
    }

    pub fn prepare_quit(&mut self, cx: &mut Context<Self>) -> (bool, bool) {
        self.store.update(cx, |s, cx| s.prepare_quit(cx))
    }

    pub fn is_quit_ready(&self, cx: &App) -> bool {
        self.store.read(cx).is_quit_ready(cx)
    }

    // ========================================================================
    // 全局模态框交互（供 title_bar / sidebar / 4 个全局弹窗调用）
    // ========================================================================

    pub fn open_account_modal(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.store
            .update(cx, |s, cx| s.open_account_modal(AccountModalTab::List, cx));
    }

    pub fn open_wardrobe_for_account(
        &mut self,
        account_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let need_switch = self
            .store
            .read(cx)
            .state
            .account_store
            .active_account_id
            .as_deref()
            != Some(account_id);
        self.store.update(cx, |s, cx| {
            if need_switch {
                s.select_account(account_id, cx);
            }
            s.close_account_modal(cx);
        });
        self.switch_route(AppRoute::Wardrobe, window, cx);
    }

    pub fn add_offline_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let username = self.offline_username_input.read(cx).value().to_string();
        let added = self
            .store
            .update(cx, |s, cx| s.add_offline_account_by_name(username, cx));
        if added {
            self.offline_username_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
        }
    }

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

    pub fn start_yggdrasil_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let server_url = self.yggdrasil_server_input.read(cx).value().to_string();
        let username = self.yggdrasil_username_input.read(cx).value().to_string();
        let password = self.yggdrasil_password_input.read(cx).value().to_string();
        let started = self.store.update(cx, |s, cx| {
            s.start_yggdrasil_login_creds(server_url, username, password, cx)
        });
        if started {
            self.yggdrasil_password_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
        }
    }

    pub fn select_yggdrasil_profile(
        &mut self,
        session: YggdrasilAuthSession,
        profile: YggdrasilProfile,
        cx: &mut Context<Self>,
    ) {
        self.store
            .update(cx, |s, cx| s.select_yggdrasil_profile(session, profile, cx));
    }

    pub fn confirm_modpack_import_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(modal) = self.store.read(cx).state.modpack_import_modal.clone() else {
            return;
        };
        if let Some(reason) = self.store.read(cx).modpack_install_blocker(cx) {
            self.store.update(cx, |s, cx| s.show_toast(reason, cx));
            return;
        }
        let Some(game_dir) = self.store.read(cx).state.config.active_game_dir.clone() else {
            self.store.update(cx, |s, cx| {
                s.dismiss_modpack_import_modal(cx);
                s.prompt_empty_game_dir(
                    PendingGameDirAction::ImportLocalMrpack {
                        mrpack_path: modal.pack_path,
                    },
                    cx,
                );
            });
            return;
        };

        let Some(mc_version) = modal
            .selected_mc_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            self.store
                .update(cx, |s, cx| s.show_toast("请先选择目标 Minecraft 版本", cx));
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
            self.store.update(cx, |s, cx| {
                s.show_toast(
                    format!("请先选择 {} 加载器版本号", loader_kind.display_name()),
                    cx,
                );
            });
            return;
        }

        let input_name = self.modpack_name_input.read(cx).value().trim().to_string();
        let raw_name = if input_name.is_empty() {
            modal.preview.name.clone()
        } else {
            input_name
        };
        let instance_name = sanitize_instance_dir_name(&raw_name);
        let loader_label_inner = match (loader_kind, loader_version.as_deref()) {
            (LoaderKind::Vanilla, _) => "原版 (Vanilla)".to_string(),
            (kind, Some(lv)) => format!("{} {lv}", kind.display_name()),
            (kind, None) => kind.display_name().to_string(),
        };
        let loader_label = format!(
            "{} · {loader_label_inner}",
            modal.preview.format.display_label()
        );
        let (mirror, concurrency) = {
            let cfg = &self.store.read(cx).state.config;
            (cfg.download_mirror, cfg.download_concurrency)
        };

        self.store
            .update(cx, |s, cx| s.dismiss_modpack_import_modal(cx));
        self.download.update(cx, |dl, cx| {
            dl.start_local_modpack_install(
                modal.pack_path,
                game_dir,
                instance_name.clone(),
                mc_version,
                loader_kind,
                loader_version,
                loader_label,
                mirror,
                concurrency,
                cx,
            );
        });
        self.switch_route(AppRoute::Download, window, cx);
        self.store.update(cx, |s, cx| {
            s.show_toast(format!("开始导入整合包「{instance_name}」"), cx);
        });
    }
}

impl Render for HatchyApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store_ref = self.store.read(cx);
        let colors = store_ref.state.colors();
        let reduce_motion = store_ref.state.config.reduce_motion;
        let is_dark_theme = store_ref.state.effective_theme_mode() == ThemeMode::Dark;
        let active_wallpaper = store_ref
            .state
            .is_wallpaper_active()
            .then(|| store_ref.state.resolved_wallpaper.clone())
            .flatten();
        let wallpaper_blur_intensity = store_ref
            .state
            .config
            .wallpaper
            .blur_intensity
            .clamp(0.0, 1.0);
        let wallpaper_overlay_opacity = store_ref
            .state
            .config
            .wallpaper
            .overlay_opacity
            .clamp(0.0, 0.85);
        let toast_visible = store_ref.state.toast.is_some();
        let toast_text = store_ref
            .state
            .toast
            .clone()
            .unwrap_or_else(|| store_ref.state.last_toast_text.clone());
        let drop_blocker = store_ref.modpack_install_blocker(cx);

        let toast_presence = Presence::new("global-toast-presence", toast_visible)
            .transition(
                Transition::new(if toast_visible { DUR_NORMAL } else { DUR_FAST })
                    .ease(ease_out_cubic),
            )
            .sample(window, cx);

        let has_active_drag = cx.has_active_drag();
        let account_modal_el = if self.server_mode {
            None
        } else {
            render_account_modal(self, window, cx)
        };
        let empty_dir_modal_el = if self.server_mode {
            None
        } else {
            render_empty_game_dir_modal(self, window, cx)
        };
        let modpack_import_modal_el = if self.server_mode {
            None
        } else {
            render_modpack_import_modal(self, window, cx)
        };
        let update_modal_el = render_update_modal(self, window, cx);

        // 主内容区：开服模式下由 ServersWorkspacePage 自包含左侧栏与右侧子页；
        // 游玩模式下由全局/版本侧边栏 + 当前激活的独立页面视图组成（严禁在 render 内新建视图）
        let workspace_body = if self.server_mode {
            div()
                .id(("workspace-servers-shell", self.nav_epoch))
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(self.active_page.into_any_element())
                .into_any_element()
        } else {
            let route_anim_key = self.active_page.anim_key();
            let page_container = div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .w_full()
                .h_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(
                    div()
                        .id(("active-page-host", self.nav_epoch))
                        .size_full()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(self.active_page.into_any_element()),
                );
            let animated_main_content = page_enter(
                (
                    "main-route-transition",
                    route_anim_key * 1000 + (self.nav_epoch as usize % 997),
                ),
                px(0.),
                px(6.),
                reduce_motion,
                page_container,
            );
            let sidebar_el = render_sidebar(self, window, cx);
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
                )
                .into_any_element()
        };

        let overlay_alpha_u8 = (wallpaper_overlay_opacity * 255.0).round() as u32;
        let wallpaper_overlay_color = if is_dark_theme {
            rgba(overlay_alpha_u8)
        } else {
            rgba(0xFFFFFF00 | overlay_alpha_u8)
        };

        div()
            .group("hatchy-file-drop")
            .relative()
            .size_full()
            .bg(colors.bg)
            .text_color(colors.text)
            .when_some(self.font_family, |this, family| this.font_family(family))
            .overflow_hidden()
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, cx| {
                if !window.default_prevented() {
                    window.blur(cx);
                }
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                if !this.server_mode {
                    this.store
                        .update(cx, |s, cx| s.handle_external_modpack_paths(paths.paths(), cx));
                }
            }))
            // 1. 底层（清晰壁纸）：强制 Aspect Fill / Cover 等比铺满居中裁剪
            .when_some(active_wallpaper.clone(), |this, wp| {
                this.child(
                    img(wp.raw_abs)
                        .absolute()
                        .inset_0()
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
            })
            // 2. 中层（模糊混合层）：离线高斯模糊图配合实时 opacity 混合，避免拖动滑块重复计算
            .when_some(
                active_wallpaper.as_ref().and_then(|wp| wp.blur_abs.clone()),
                |this, blur_path| {
                    this.child(
                        img(blur_path)
                            .absolute()
                            .inset_0()
                            .size_full()
                            .object_fit(ObjectFit::Cover)
                            .opacity(wallpaper_blur_intensity),
                    )
                },
            )
            // 3. 遮罩层（可读性保护）：随主题明暗切换黑/白半透明遮罩，确保前景文字与卡片清晰可读
            .when(active_wallpaper.is_some(), |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .size_full()
                        .bg(wallpaper_overlay_color),
                )
            })
            // 4. 顶层（启动器主 UI：标题栏与工作区内容）
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(render_title_bar(self, window, cx))
                    .child(workspace_body),
            )
            .when_some(account_modal_el, |this, modal| this.child(modal))
            .when_some(empty_dir_modal_el, |this, modal| this.child(modal))
            .when_some(modpack_import_modal_el, |this, modal| this.child(modal))
            .when_some(update_modal_el, |this, modal| this.child(modal))
            .when(has_active_drag && !self.server_mode, |this| {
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
