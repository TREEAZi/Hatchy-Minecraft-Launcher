//! 一键开服工作区与独立实例管理视图（暖萌治愈风 · 全主题语义色驱动）。
//!
//! 架构分层：
//! - 全部长期存活业务状态（实例列表、端口缓存、运行中进程控制通道、2000 行控制台日志缓冲、
//!   后台安装任务态、核心构建版本查询与房间码复制定时器）统一托管在 `ServerManager`；
//! - 本模块仅持有当前激活工作区与当前唯一激活子页（`ActiveServerSubPage`）的局部临时 UI 态
//!   （搜索输入、筛选标签、表单编辑框、页面自有滚动句柄与订阅）；
//! - 切换左侧子菜单时在事件回调中按需重建目标子页并丢弃旧子页态，绝不在 `render()` 中创建实体，
//!   也绝不在视图结构体中持有任何后台异步 `Task`。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled, Subscription, UniformListScrollHandle,
    Window, div, prelude::FluentBuilder as _, px, relative, uniform_list,
};
use hatchy_core::download::DownloadSource as _;
use hatchy_core::meta::{VersionSummary, VersionType};
use hatchy_core::multiplayer::{
    ExtraPortProtocol, ExtraPortSpec, MAX_EXTRA_PORTS, format_room_code_display,
    validate_extra_ports,
};
use hatchy_core::server::{self, Core, CoreCategory, Instance, Settings, properties};

use crate::components::motion::{
    SegmentedItem, SegmentedStyle, animated_chevron, animated_ratio, animated_switch_pill,
    loading_spinner, page_enter, pulsing_status_dot, reveal_panel, sliding_segmented_bar,
    spring_px,
};
use crate::components::scroll_box::{
    smooth_scroll_y, smooth_uniform_list_wrap_with_bottom, smooth_uniform_list_wrap_with_reset,
};
use crate::components::sidebar::{sidebar_active_indicator, sidebar_pill_base};
use crate::managers::{
    AppStore, DownloadManager, MAX_SERVER_LOGS, NavAction, ServerLiveState, ServerManager,
    ServerSignal, next_page_instance_id,
};
use crate::runtime::format_speed;
use crate::state::VersionFilter;
use crate::theme::HatchyColors;

/// 开服工作区子页面枚举。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    List,
    Create,
    Directory,
    Console,
    Room,
    Settings,
    Properties,
    Files,
}

/// 新建服务器向导步骤（对齐下载中心三步流：选游戏版本 → 选核心与构建版本 → 命名/内存与 EULA 安装）。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum CreateStep {
    #[default]
    SelectMcVersion,
    SelectCoreAndBuild,
    ConfirmAndInstall,
}

/// 服务器列表核心分组筛选器（配合滑动分段选择器）。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum CoreFilter {
    #[default]
    All,
    Plugin,
    Mod,
    Other,
}

/// 服务器列表运行状态筛选器（配合滑动分段选择器）。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum StatusFilter {
    #[default]
    All,
    Running,
    Stopped,
}

/// 当前选中实例对应目录的存在标记缓存（避免渲染帧执行磁盘 I/O）。
#[derive(Clone, Copy, Default)]
struct ServerDirFlags {
    has_mods: bool,
    has_plugins: bool,
    has_world: bool,
}

/// 实例 `mods/` 或 `plugins/` 目录下的单个扩展条目。
#[derive(Clone)]
struct ServerJarEntry {
    file_name: String,
    display_name: String,
    path: PathBuf,
    enabled: bool,
    size_bytes: u64,
}

const WORKSPACE_MENU: &[(Page, &str, IconName)] = &[
    (Page::List, "服务器列表", IconName::LayoutDashboard),
    (Page::Create, "新建服务器", IconName::ArrowDown),
    (Page::Directory, "开服设置", IconName::Settings),
];

const INSTANCE_MENU: &[(Page, &str, IconName)] = &[
    (Page::Console, "实时控制台", IconName::SquareTerminal),
    (Page::Settings, "基础与 JVM", IconName::Settings),
    (Page::Properties, "服务器配置", IconName::Blocks),
    (Page::Files, "模组与插件", IconName::Folder),
    (Page::Room, "联机与房间码", IconName::Globe),
];

// ============================================================================
// 子页局部临时 UI 态定义（随子页切换按需重建并释放，绝不残留跨页状态）
// ============================================================================

struct ListSubState {
    sub_id: u64,
    scroll_handle: ScrollHandle,
    search: Entity<InputState>,
    core_filter: CoreFilter,
    status_filter: StatusFilter,
    _subs: Vec<Subscription>,
}

struct CreateSubState {
    sub_id: u64,
    ver_scroll_handle: UniformListScrollHandle,
    ver_scroll_epoch: u64,
    core_ver_scroll_handle: ScrollHandle,
    step3_scroll_handle: ScrollHandle,
    step: CreateStep,
    ver_filter: VersionFilter,
    ver_search: Entity<InputState>,
    mc_version: String,
    /// Step 2 当前展开的核心生态分组抽屉（手风琴互斥：同一时间仅展开一个）
    expanded_core_category: CoreCategory,
    core: Core,
    selected_core_version: Option<String>,
    name_manual: bool,
    name: Entity<InputState>,
    min: Entity<InputState>,
    max: Entity<InputState>,
    agreed: bool,
    _subs: Vec<Subscription>,
}

struct DirectorySubState {
    sub_id: u64,
    scroll_handle: ScrollHandle,
}

struct ConsoleSubState {
    sub_id: u64,
    scroll_handle: UniformListScrollHandle,
    scroll_bottom_epoch: u64,
    follow_until: Option<Instant>,
    command: Entity<InputState>,
    _subs: Vec<Subscription>,
}

struct SettingsSubState {
    sub_id: u64,
    scroll_handle: ScrollHandle,
    core: Core,
    name: Entity<InputState>,
    min: Entity<InputState>,
    max: Entity<InputState>,
    java: Entity<InputState>,
    args: Entity<TextareaState>,
}

struct PropertiesSubState {
    sub_id: u64,
    scroll_handle: ScrollHandle,
    fields: Vec<Entity<InputState>>,
    raw: Entity<TextareaState>,
    source: String,
    raw_mode: bool,
    et_password: Entity<InputState>,
    et_extra_port_input: Entity<InputState>,
    et_extra_port_proto: ExtraPortProtocol,
    et_extra_ports: Vec<ExtraPortSpec>,
}

struct FilesSubState {
    sub_id: u64,
    scroll_handle: ScrollHandle,
    world_name: String,
    dir_flags: ServerDirFlags,
    mod_files: Vec<ServerJarEntry>,
    plugin_files: Vec<ServerJarEntry>,
}

struct RoomSubState {
    sub_id: u64,
    scroll_handle: ScrollHandle,
}

/// 开服工作区当前唯一激活子页的局部视图状态枚举。
enum ActiveServerSubPage {
    List(ListSubState),
    Create(CreateSubState),
    Directory(DirectorySubState),
    Console(ConsoleSubState),
    Settings(SettingsSubState),
    Properties(PropertiesSubState),
    Files(FilesSubState),
    Room(RoomSubState),
}

impl ActiveServerSubPage {
    fn kind(&self) -> Page {
        match self {
            Self::List(_) => Page::List,
            Self::Create(_) => Page::Create,
            Self::Directory(_) => Page::Directory,
            Self::Console(_) => Page::Console,
            Self::Settings(_) => Page::Settings,
            Self::Properties(_) => Page::Properties,
            Self::Files(_) => Page::Files,
            Self::Room(_) => Page::Room,
        }
    }

    fn sub_id(&self) -> u64 {
        match self {
            Self::List(s) => s.sub_id,
            Self::Create(s) => s.sub_id,
            Self::Directory(s) => s.sub_id,
            Self::Console(s) => s.sub_id,
            Self::Settings(s) => s.sub_id,
            Self::Properties(s) => s.sub_id,
            Self::Files(s) => s.sub_id,
            Self::Room(s) => s.sub_id,
        }
    }

    fn anim_key(&self) -> u64 {
        let step_offset = match self {
            Self::Create(s) => s.step as u64,
            _ => 0,
        };
        self.sub_id().wrapping_mul(8).wrapping_add(step_offset)
    }
}

/// 一键开服工作区独立页面视图（由 `HatchyApp` 在进入开服模式时按需创建，切回游玩模式时销毁）。
pub struct ServersWorkspacePage {
    page_id: u64,
    store: Entity<AppStore>,
    servers: Entity<ServerManager>,
    download: Entity<DownloadManager>,
    focus_handle: FocusHandle,
    selected: Option<PathBuf>,
    /// 当前选中实例的模组+插件总数（用于侧边栏徽章展示，进入实例或在 Files 页刷新时同步）
    selected_ext_count: usize,
    last_console_log_epoch: u64,
    active_subpage: ActiveServerSubPage,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavAction> for ServersWorkspacePage {}

impl ServersWorkspacePage {
    pub fn new(
        store: Entity<AppStore>,
        servers: Entity<ServerManager>,
        download: Entity<DownloadManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_initial_page(store, servers, download, Page::List, window, cx)
    }

    /// 创建开服工作区并直接定位到「新建服务器」页面（供标题栏服务端下载胶囊直达跳转）。
    pub fn new_at_create(
        store: Entity<AppStore>,
        servers: Entity<ServerManager>,
        download: Entity<DownloadManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_initial_page(store, servers, download, Page::Create, window, cx)
    }

    fn new_with_initial_page(
        store: Entity<AppStore>,
        servers: Entity<ServerManager>,
        download: Entity<DownloadManager>,
        initial_page: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let page_id = next_page_instance_id();
        let focus_handle = cx.focus_handle();

        // 进入工作区时按当前根目录扫描最新服务器实例列表
        let root_res = store.read(cx).server_root();
        servers.update(cx, |srv, cx| {
            srv.clear_error(cx);
            srv.refresh_servers(root_res, cx);
        });
        let last_console_log_epoch = servers.read(cx).console_log_epoch;

        let active_subpage = ActiveServerSubPage::List(Self::build_list_sub(window, cx));

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&store, |_, _, cx| cx.notify()));
        subscriptions.push(cx.observe(&download, |_, _, cx| cx.notify()));
        subscriptions.push(cx.observe(&servers, |this, srv_entity, cx| {
            let (epoch, last_logged) = {
                let srv = srv_entity.read(cx);
                (srv.console_log_epoch, srv.last_logged_server.clone())
            };
            if epoch != this.last_console_log_epoch {
                this.last_console_log_epoch = epoch;
                if let ActiveServerSubPage::Console(st) = &mut this.active_subpage
                    && this.selected.is_some()
                    && this.selected == last_logged
                    && st.follow_until.is_some_and(|d| Instant::now() <= d)
                {
                    st.scroll_bottom_epoch = st.scroll_bottom_epoch.wrapping_add(1);
                }
            }
            cx.notify();
        }));
        subscriptions.push(cx.subscribe_in(
            &servers,
            window,
            |this, srv_entity, signal: &ServerSignal, window, cx| match signal {
                ServerSignal::CoreVersionsUpdated => {
                    if let ActiveServerSubPage::Create(st) = &mut this.active_subpage {
                        let srv = srv_entity.read(cx);
                        if srv.core_ver_mc == st.mc_version && srv.core_ver_core == st.core {
                            st.selected_core_version = srv
                                .core_versions
                                .iter()
                                .find(|v| v.stable)
                                .or_else(|| srv.core_versions.first())
                                .map(|v| v.version.clone());
                            cx.notify();
                        }
                    }
                }
                ServerSignal::InstallFinished(true) => {
                    if matches!(this.active_subpage, ActiveServerSubPage::Create(_)) {
                        this.navigate_server(Page::List, window, cx);
                    }
                }
                ServerSignal::InstallFinished(false) => {
                    cx.notify();
                }
                ServerSignal::InstallCancelled => {
                    cx.notify();
                }
                ServerSignal::ServersRefreshed => {
                    if let Some(sel) = &this.selected
                        && srv_entity.read(cx).instance_by_path(sel).is_none()
                    {
                        this.selected = None;
                        this.selected_ext_count = 0;
                        if !matches!(
                            this.active_subpage,
                            ActiveServerSubPage::List(_)
                                | ActiveServerSubPage::Create(_)
                                | ActiveServerSubPage::Directory(_)
                        ) {
                            this.navigate_server(Page::List, window, cx);
                        }
                    }
                }
            },
        ));

        let mut page = Self {
            page_id,
            store,
            servers,
            download,
            focus_handle,
            selected: None,
            selected_ext_count: 0,
            last_console_log_epoch,
            active_subpage,
            _subscriptions: subscriptions,
        };
        if initial_page != Page::List {
            page.navigate_server(initial_page, window, cx);
        }
        page
    }

    /// 公开跳转接口：切到「新建服务器」页（供点击标题栏下载状态胶囊时直接跳转查看进度）。
    pub fn open_create_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.active_subpage, ActiveServerSubPage::Create(_)) {
            self.navigate_server(Page::Create, window, cx);
        } else {
            cx.notify();
        }
    }

    // ------------------------------------------------------------------------
    // 子页状态工厂方法（仅在初始化与菜单事件回调中调用，绝不在 render() 中调用）
    // ------------------------------------------------------------------------

    fn make_input(
        window: &mut Window,
        cx: &mut Context<Self>,
        hint: &'static str,
    ) -> Entity<InputState> {
        cx.new(|cx| InputState::new(window, cx).placeholder(hint))
    }

    fn build_list_sub(window: &mut Window, cx: &mut Context<Self>) -> ListSubState {
        let search = Self::make_input(window, cx, "搜索服务器名称、核心或版本...");
        let sub = cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        ListSubState {
            sub_id: next_page_instance_id(),
            scroll_handle: ScrollHandle::new(),
            search,
            core_filter: CoreFilter::All,
            status_filter: StatusFilter::All,
            _subs: vec![sub],
        }
    }

    fn build_create_sub(&self, window: &mut Window, cx: &mut Context<Self>) -> CreateSubState {
        let is_installing = self.servers.read(cx).is_installing();
        if !is_installing {
            let mirror = self.store.read(cx).state.config.download_mirror;
            let need_manifest = {
                let dl = self.download.read(cx);
                dl.version_manifest.is_none() && !dl.manifest_loading
            };
            if need_manifest {
                self.download
                    .update(cx, |dl, cx| dl.refresh_version_manifest(mirror, cx));
            }
            self.servers
                .update(cx, |srv, cx| srv.reset_core_version_query(cx));
        }

        let ver_search = Self::make_input(window, cx, "搜索版本号（如 1.21.4）...");
        let name = Self::make_input(window, cx, "例如：1.21.4-Paper");
        let min = Self::make_input(window, cx, "1024");
        let max = Self::make_input(window, cx, "4096");
        set_input(&min, "1024", window, cx);
        set_input(&max, "4096", window, cx);

        let mut subs = Vec::new();
        subs.push(cx.subscribe(&ver_search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && let ActiveServerSubPage::Create(st) = &mut this.active_subpage
            {
                st.ver_scroll_epoch = st.ver_scroll_epoch.wrapping_add(1);
                cx.notify();
            }
        }));
        subs.push(cx.subscribe(&name, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && let ActiveServerSubPage::Create(st) = &mut this.active_subpage
                && st.step == CreateStep::ConfirmAndInstall
                && !input.read(cx).value().trim().is_empty()
            {
                st.name_manual = true;
            }
        }));

        CreateSubState {
            sub_id: next_page_instance_id(),
            ver_scroll_handle: UniformListScrollHandle::new(),
            ver_scroll_epoch: 0,
            core_ver_scroll_handle: ScrollHandle::new(),
            step3_scroll_handle: ScrollHandle::new(),
            step: CreateStep::SelectMcVersion,
            ver_filter: VersionFilter::Release,
            ver_search,
            mc_version: String::new(),
            expanded_core_category: CoreCategory::Plugin,
            core: Core::Paper,
            selected_core_version: None,
            name_manual: false,
            name,
            min,
            max,
            agreed: false,
            _subs: subs,
        }
    }

    fn build_directory_sub() -> DirectorySubState {
        DirectorySubState {
            sub_id: next_page_instance_id(),
            scroll_handle: ScrollHandle::new(),
        }
    }

    fn build_console_sub(window: &mut Window, cx: &mut Context<Self>) -> ConsoleSubState {
        let command = Self::make_input(
            window,
            cx,
            "输入服务端指令并回车发送，例如 say 欢迎光临 / op 玩家名",
        );
        let sub = cx.subscribe_in(
            &command,
            window,
            |this, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && matches!(this.active_subpage, ActiveServerSubPage::Console(_))
                    && let Some(path) = this.selected.clone()
                {
                    let line = input.read(cx).value().trim().to_owned();
                    if !line.is_empty() {
                        this.clear_server_error(cx);
                        match this.send_console_command(&path, line, cx) {
                            Ok(()) => {
                                set_input(&input, "", window, cx);
                            }
                            Err(e) => {
                                this.set_server_error(format!("{e:#}"), cx);
                            }
                        }
                        cx.notify();
                    }
                }
            },
        );
        ConsoleSubState {
            sub_id: next_page_instance_id(),
            scroll_handle: UniformListScrollHandle::new(),
            scroll_bottom_epoch: 0,
            follow_until: None,
            command,
            _subs: vec![sub],
        }
    }

    fn build_settings_sub(
        inst: &Instance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SettingsSubState {
        let name = Self::make_input(window, cx, "例如：1.21.4-Paper");
        let min = Self::make_input(window, cx, "1024");
        let max = Self::make_input(window, cx, "4096");
        let java = Self::make_input(window, cx, "留空自动匹配，或输入 java.exe 完整路径");
        let args = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(4)
                .placeholder("每行填写一个额外 JVM 参数，例如：\n-XX:+UseG1GC")
        });

        set_input(&name, inst.name.as_str(), window, cx);
        set_input(&min, inst.settings.min_mb.to_string(), window, cx);
        set_input(&max, inst.settings.max_mb.to_string(), window, cx);
        set_input(
            &java,
            inst.settings
                .java
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            window,
            cx,
        );
        let jvm_text = inst.settings.jvm_args.join("\n");
        args.update(cx, |input, cx| input.set_value(jvm_text, window, cx));

        SettingsSubState {
            sub_id: next_page_instance_id(),
            scroll_handle: ScrollHandle::new(),
            core: inst.settings.core,
            name,
            min,
            max,
            java,
            args,
        }
    }

    fn build_properties_sub(
        inst: &Instance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<PropertiesSubState> {
        let source = properties::read(&inst.path)?;
        let raw = cx.new(|cx| TextareaState::new(window, cx).rows(18));
        raw.update(cx, |input, cx| input.set_value(source.clone(), window, cx));

        let fields: Vec<Entity<InputState>> = properties::FIELDS
            .iter()
            .map(|f| Self::make_input(window, cx, f.1))
            .collect();
        for (field, value) in fields.iter().zip(properties::values(&source)) {
            set_input(field, value, window, cx);
        }

        let et_password = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("留空则公开加入，填写后好友需输入密码");
            s.set_masked(true, window, cx);
            s
        });
        set_input(
            &et_password,
            inst.settings.easytier_password.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let et_extra_port_input = Self::make_input(window, cx, "端口号（1024~65535，如 24454）");

        Ok(PropertiesSubState {
            sub_id: next_page_instance_id(),
            scroll_handle: ScrollHandle::new(),
            fields,
            raw,
            source,
            raw_mode: false,
            et_password,
            et_extra_port_input,
            et_extra_port_proto: ExtraPortProtocol::Udp,
            et_extra_ports: inst.settings.easytier_extra_ports.clone(),
        })
    }

    fn build_files_sub(inst: &Instance) -> FilesSubState {
        let world_name = properties::read(&inst.path)
            .ok()
            .and_then(|raw| properties::value(&raw, "level-name"))
            .unwrap_or_else(|| "world".into());
        let (dir_flags, mod_files, plugin_files) = scan_server_extensions(&inst.path, &world_name);
        FilesSubState {
            sub_id: next_page_instance_id(),
            scroll_handle: ScrollHandle::new(),
            world_name,
            dir_flags,
            mod_files,
            plugin_files,
        }
    }

    fn build_room_sub() -> RoomSubState {
        RoomSubState {
            sub_id: next_page_instance_id(),
            scroll_handle: ScrollHandle::new(),
        }
    }

    // ------------------------------------------------------------------------
    // 状态访问与 Manager 桥接辅助
    // ------------------------------------------------------------------------

    fn colors(&self, cx: &App) -> HatchyColors {
        self.store.read(cx).state.colors()
    }

    fn reduce_motion(&self, cx: &App) -> bool {
        self.store.read(cx).state.config.reduce_motion
    }

    fn current_instance(&self, cx: &App) -> Option<Instance> {
        let sel = self.selected.as_deref()?;
        self.servers.read(cx).instance_by_path(sel).cloned()
    }

    fn clear_server_error(&self, cx: &mut Context<Self>) {
        self.servers.update(cx, |srv, cx| srv.clear_error(cx));
    }

    fn set_server_error(&self, msg: impl Into<String>, cx: &mut Context<Self>) {
        self.servers.update(cx, |srv, cx| srv.set_error(msg, cx));
    }

    fn refresh_servers(&self, cx: &mut Context<Self>) {
        let root = self.store.read(cx).server_root();
        self.servers
            .update(cx, |srv, cx| srv.refresh_servers(root, cx));
    }

    fn open_path_in_explorer(&self, path: &Path, cx: &mut Context<Self>) {
        self.store
            .update(cx, |s, cx| s.open_path_in_explorer(path, cx));
    }

    fn show_toast(&self, msg: impl Into<String>, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.show_toast(msg, cx));
    }

    fn copy_text(&self, text: &str, toast: &str, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.copy_text(text, toast, cx));
    }

    fn copy_room_code_with_feedback(&self, code: &str, cx: &mut Context<Self>) {
        self.copy_text(code, "EasyTier 房间码已复制到剪贴板", cx);
        self.servers
            .update(cx, |srv, cx| srv.mark_code_copied(code.to_string(), cx));
    }

    fn refresh_version_manifest(&self, cx: &mut Context<Self>) {
        let mirror = self.store.read(cx).state.config.download_mirror;
        self.download
            .update(cx, |dl, cx| dl.refresh_version_manifest(mirror, cx));
    }

    // ------------------------------------------------------------------------
    // 子页切换与实例进入（在点击/事件回调中重建目标子页，绝不在 render() 中执行）
    // ------------------------------------------------------------------------

    fn navigate_server(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_subpage.kind() == page {
            return;
        }
        self.clear_server_error(cx);
        match page {
            Page::List => {
                self.selected = None;
                self.selected_ext_count = 0;
                self.active_subpage = ActiveServerSubPage::List(Self::build_list_sub(window, cx));
            }
            Page::Create => {
                self.selected = None;
                self.selected_ext_count = 0;
                self.active_subpage =
                    ActiveServerSubPage::Create(self.build_create_sub(window, cx));
            }
            Page::Directory => {
                self.selected = None;
                self.selected_ext_count = 0;
                self.active_subpage = ActiveServerSubPage::Directory(Self::build_directory_sub());
            }
            Page::Console => {
                if self.current_instance(cx).is_some() {
                    self.active_subpage =
                        ActiveServerSubPage::Console(Self::build_console_sub(window, cx));
                } else {
                    self.selected = None;
                    self.active_subpage =
                        ActiveServerSubPage::List(Self::build_list_sub(window, cx));
                }
            }
            Page::Settings => {
                if let Some(inst) = self.current_instance(cx) {
                    self.active_subpage = ActiveServerSubPage::Settings(
                        Self::build_settings_sub(&inst, window, cx),
                    );
                } else {
                    self.selected = None;
                    self.active_subpage =
                        ActiveServerSubPage::List(Self::build_list_sub(window, cx));
                }
            }
            Page::Properties => {
                if let Some(inst) = self.current_instance(cx) {
                    match Self::build_properties_sub(&inst, window, cx) {
                        Ok(sub) => {
                            self.active_subpage = ActiveServerSubPage::Properties(sub);
                        }
                        Err(e) => {
                            self.set_server_error(format!("{e:#}"), cx);
                        }
                    }
                } else {
                    self.selected = None;
                    self.active_subpage =
                        ActiveServerSubPage::List(Self::build_list_sub(window, cx));
                }
            }
            Page::Files => {
                if let Some(inst) = self.current_instance(cx) {
                    let sub = Self::build_files_sub(&inst);
                    self.selected_ext_count = sub.mod_files.len() + sub.plugin_files.len();
                    self.active_subpage = ActiveServerSubPage::Files(sub);
                } else {
                    self.selected = None;
                    self.active_subpage =
                        ActiveServerSubPage::List(Self::build_list_sub(window, cx));
                }
            }
            Page::Room => {
                if self.current_instance(cx).is_some() {
                    self.active_subpage = ActiveServerSubPage::Room(Self::build_room_sub());
                } else {
                    self.selected = None;
                    self.active_subpage =
                        ActiveServerSubPage::List(Self::build_list_sub(window, cx));
                }
            }
        }
        cx.notify();
    }

    /// 点击实例卡片或「独立设置」，进入该实例并打开全新实时控制台子页。
    fn enter_instance(
        &mut self,
        instance: &Instance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.clear_server_error(cx);
        self.selected = Some(instance.path.clone());
        // 顺手统计一次该实例的模组与插件数量供侧边栏徽章显示
        let files_preview = Self::build_files_sub(instance);
        self.selected_ext_count =
            files_preview.mod_files.len() + files_preview.plugin_files.len();
        self.active_subpage = ActiveServerSubPage::Console(Self::build_console_sub(window, cx));
        cx.notify();
        Ok(())
    }

    // ------------------------------------------------------------------------
    // 新建服务器向导逻辑
    // ------------------------------------------------------------------------

    fn fetch_server_core_versions(&mut self, core: Core, cx: &mut Context<Self>) {
        let mc_version = {
            let ActiveServerSubPage::Create(st) = &mut self.active_subpage else {
                return;
            };
            if st.mc_version.is_empty() {
                return;
            }
            st.core = core;
            st.expanded_core_category = core.category();
            st.selected_core_version = None;
            st.mc_version.clone()
        };
        let mirror = self.store.read(cx).server_mirror();
        self.servers.update(cx, |srv, cx| {
            srv.fetch_core_versions(mc_version, core, mirror, cx);
        });
        cx.notify();
    }

    fn select_create_mc_version(&mut self, mc_version: String, cx: &mut Context<Self>) {
        let target_core = {
            let ActiveServerSubPage::Create(st) = &mut self.active_subpage else {
                return;
            };
            st.mc_version = mc_version;
            st.step = CreateStep::SelectCoreAndBuild;
            st.name_manual = false;
            if st.core == Core::Custom {
                st.expanded_core_category = CoreCategory::Plugin;
                Core::Paper
            } else {
                st.expanded_core_category = st.core.category();
                st.core
            }
        };
        self.clear_server_error(cx);
        self.fetch_server_core_versions(target_core, cx);
    }

    fn filtered_create_mc_versions(
        &self,
        st: &CreateSubState,
        cx: &Context<Self>,
    ) -> Vec<VersionSummary> {
        let dl = self.download.read(cx);
        let Some(manifest) = &dl.version_manifest else {
            return Vec::new();
        };
        let query = st.ver_search.read(cx).value().trim().to_lowercase();
        let filter = st.ver_filter;
        manifest
            .versions
            .iter()
            .filter(|v| {
                let type_ok = match filter {
                    VersionFilter::Release => v.version_type == VersionType::Release,
                    VersionFilter::Snapshot => v.version_type == VersionType::Snapshot,
                    VersionFilter::All => true,
                };
                if !type_ok {
                    return false;
                }
                if query.is_empty() {
                    true
                } else {
                    v.id.to_lowercase().contains(&query)
                }
            })
            .cloned()
            .collect()
    }

    fn apply_create_server(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let ActiveServerSubPage::Create(st) = &self.active_subpage else {
            return Ok(());
        };
        let name = st.name.read(cx).value().trim().to_owned();
        server::validate_name(&name)?;
        ensure!(!st.mc_version.is_empty(), "请先选择游戏核心版本");
        let loader = if st.core == Core::Vanilla {
            None
        } else {
            Some(
                st.selected_core_version
                    .clone()
                    .context("请选择服务端核心版本")?,
            )
        };
        let settings = Settings {
            core: st.core,
            version: st.mc_version.clone(),
            min_mb: st
                .min
                .read(cx)
                .value()
                .trim()
                .parse()
                .context("最小内存无效")?,
            max_mb: st
                .max
                .read(cx)
                .value()
                .trim()
                .parse()
                .context("最大内存无效")?,
            java: None,
            jvm_args: Vec::new(),
            jar: None,
            loader,
            java_major: None,
            easytier_password: None,
            easytier_extra_ports: Vec::new(),
        };
        settings.validate()?;
        ensure!(st.agreed, "请先阅读并同意 Mojang EULA 协议");
        ensure!(!self.servers.read(cx).is_installing(), "正在安装服务端，请稍候");

        let (root, mirror, default_java) = {
            let store = self.store.read(cx);
            (
                store.server_root()?,
                store.server_mirror(),
                store.state.config.default_java_path.clone(),
            )
        };
        let agreed = st.agreed;
        self.servers.update(cx, |srv, cx| {
            srv.start_install_server(root, name, settings, agreed, mirror, default_java, cx);
        });
        Ok(())
    }

    // ------------------------------------------------------------------------
    // 实例控制、基础与 JVM 设置、server.properties、模组插件、EasyTier 联机
    // ------------------------------------------------------------------------

    fn apply_instance_settings(
        &mut self,
        inst: &Instance,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let ActiveServerSubPage::Settings(st) = &self.active_subpage else {
            return Ok(());
        };
        let name = st.name.read(cx).value().trim().to_owned();
        server::validate_name(&name)?;
        let settings = Settings {
            core: st.core,
            version: inst.settings.version.clone(),
            min_mb: st
                .min
                .read(cx)
                .value()
                .trim()
                .parse()
                .context("最小内存无效")?,
            max_mb: st
                .max
                .read(cx)
                .value()
                .trim()
                .parse()
                .context("最大内存无效")?,
            java: {
                let text = st.java.read(cx).value();
                (!text.trim().is_empty()).then(|| PathBuf::from(text.trim()))
            },
            jvm_args: st
                .args
                .read(cx)
                .value()
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            jar: inst.settings.jar.clone(),
            loader: inst.settings.loader.clone(),
            java_major: inst.settings.java_major,
            easytier_password: inst.settings.easytier_password.clone(),
            easytier_extra_ports: inst.settings.easytier_extra_ports.clone(),
        };
        settings.validate()?;
        ensure!(
            !self
                .servers
                .read(cx)
                .live
                .get(&inst.path)
                .is_some_and(ServerLiveState::is_active),
            "请先停止实例后再保存核心设置"
        );
        let dest = server::save_settings(inst, &name, &settings)?;
        let root = self.store.read(cx).server_root();
        let old_path = inst.path.clone();
        self.selected = Some(dest.clone());
        self.servers.update(cx, |srv, cx| {
            srv.migrate_live_path(&old_path, dest);
            srv.refresh_servers(root, cx);
        });
        self.show_toast("核心与 JVM 设置已保存", cx);
        Ok(())
    }

    fn start_stop_server(&self, inst: &Instance, cx: &mut Context<Self>) {
        let is_active = self
            .servers
            .read(cx)
            .live
            .get(&inst.path)
            .is_some_and(ServerLiveState::is_active);
        if is_active {
            let path = inst.path.clone();
            self.servers
                .update(cx, |srv, cx| srv.stop_server(&path, cx));
        } else {
            let default_java = self.store.read(cx).state.config.default_java_path.clone();
            let inst_owned = inst.clone();
            self.servers.update(cx, |srv, cx| {
                srv.start_server(inst_owned, default_java, cx);
            });
        }
    }

    fn send_console_command(
        &mut self,
        path: &Path,
        line: String,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.servers
            .update(cx, |srv, cx| srv.send_console_command(path, line, cx))?;
        if let ActiveServerSubPage::Console(st) = &mut self.active_subpage {
            st.follow_until = Some(Instant::now() + Duration::from_millis(1200));
            st.scroll_bottom_epoch = st.scroll_bottom_epoch.wrapping_add(1);
        }
        Ok(())
    }

    fn send_console_stop(&mut self, path: &Path, cx: &mut Context<Self>) -> Result<()> {
        self.servers
            .update(cx, |srv, cx| srv.send_stop_with_echo(path, cx))?;
        if let ActiveServerSubPage::Console(st) = &mut self.active_subpage {
            st.follow_until = Some(Instant::now() + Duration::from_millis(1200));
            st.scroll_bottom_epoch = st.scroll_bottom_epoch.wrapping_add(1);
        }
        Ok(())
    }

    fn refresh_selected_jars(&mut self, cx: &mut Context<Self>) {
        let Some(inst) = self.current_instance(cx) else {
            return;
        };
        let refreshed = Self::build_files_sub(&inst);
        self.selected_ext_count = refreshed.mod_files.len() + refreshed.plugin_files.len();
        if let ActiveServerSubPage::Files(st) = &mut self.active_subpage {
            st.world_name = refreshed.world_name;
            st.dir_flags = refreshed.dir_flags;
            st.mod_files = refreshed.mod_files;
            st.plugin_files = refreshed.plugin_files;
        }
        cx.notify();
    }

    fn toggle_server_jar(&mut self, entry: &ServerJarEntry, cx: &mut Context<Self>) -> Result<()> {
        let target = if entry.enabled {
            entry
                .path
                .with_file_name(format!("{}.disabled", entry.file_name))
        } else {
            let trimmed = entry
                .file_name
                .strip_suffix(".disabled")
                .unwrap_or(&entry.file_name);
            entry.path.with_file_name(trimmed)
        };
        std::fs::rename(&entry.path, &target)
            .with_context(|| format!("无法切换 {} 的启用状态", entry.display_name))?;
        self.refresh_selected_jars(cx);
        Ok(())
    }

    fn save_instance_easytier_settings(
        &self,
        path: &Path,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let ActiveServerSubPage::Properties(props) = &self.active_subpage else {
            return Ok(());
        };
        let password = {
            let raw = props.et_password.read(cx).value().trim().to_owned();
            (!raw.is_empty()).then_some(raw)
        };
        let extra_ports = props.et_extra_ports.clone();
        validate_extra_ports(&extra_ports).map_err(|e| anyhow::anyhow!("{e}"))?;

        let inst = self
            .servers
            .read(cx)
            .instance_by_path(path)
            .cloned()
            .context("找不到当前服务器实例")?;
        let mut updated = inst.settings.clone();
        updated.easytier_password = password;
        updated.easytier_extra_ports = extra_ports;
        server::save_settings(&inst, &inst.name, &updated)?;
        self.servers.update(cx, |srv, cx| {
            srv.update_cached_instance_settings(path, None, updated, cx);
        });
        Ok(())
    }

    fn add_server_extra_port(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let ActiveServerSubPage::Properties(props) = &mut self.active_subpage else {
            return Ok(());
        };
        ensure!(
            props.et_extra_ports.len() < MAX_EXTRA_PORTS,
            "附加模组端口最多允许配置 {MAX_EXTRA_PORTS} 个"
        );
        let raw = props.et_extra_port_input.read(cx).value().trim().to_owned();
        let port: u16 = raw.parse().context("请输入 1024~65535 之间的有效端口号")?;
        let spec = ExtraPortSpec {
            protocol: props.et_extra_port_proto,
            service_port: port,
        };
        let mut next = props.et_extra_ports.clone();
        next.push(spec);
        validate_extra_ports(&next).map_err(|e| anyhow::anyhow!("{e}"))?;
        props.et_extra_ports = next;
        let input = props.et_extra_port_input.clone();
        set_input(&input, "", window, cx);
        Ok(())
    }

    fn share_server_instance(
        &self,
        path: &Path,
        room_name: String,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let (password, extra_ports) = if self.selected.as_deref() == Some(path)
            && let ActiveServerSubPage::Properties(props) = &self.active_subpage
        {
            let pw = props.et_password.read(cx).value().trim().to_owned();
            let ports = props.et_extra_ports.clone();
            validate_extra_ports(&ports).map_err(|e| anyhow::anyhow!("{e}"))?;
            ((!pw.is_empty()).then_some(pw), ports)
        } else if let Some(inst) = self.servers.read(cx).instance_by_path(path) {
            (
                inst.settings
                    .easytier_password
                    .clone()
                    .filter(|s| !s.trim().is_empty()),
                inst.settings.easytier_extra_ports.clone(),
            )
        } else {
            (None, Vec::new())
        };

        let (max_players, signaling_url, runtime_dir) = {
            let store = self.store.read(cx);
            (
                store.state.config.mp_default_max_players,
                store.state.config.mp_signaling_url.clone(),
                store.state.runtimes_dir(),
            )
        };
        self.servers.update(cx, |srv, cx| {
            srv.share_server(
                path,
                room_name,
                password,
                extra_ports,
                max_players,
                signaling_url,
                runtime_dir,
                cx,
            )
        })
    }

    fn unshare_server_instance(&self, path: &Path, cx: &mut Context<Self>) -> Result<()> {
        self.servers
            .update(cx, |srv, cx| srv.unshare_server(path, cx))
    }
}

fn set_input(
    field: &Entity<InputState>,
    text: impl Into<String>,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
) {
    let text = text.into();
    field.update(cx, |state, cx| state.set_value(text, window, cx));
}

/// 根据核心类型返回主题语义色 `(前景色, 浅背景色)`。
fn core_colors(core: Core, c: &HatchyColors) -> (Hsla, Hsla) {
    match core {
        Core::Vanilla => (c.core_vanilla, c.core_vanilla_soft),
        Core::Paper => (c.core_paper, c.core_paper_soft),
        Core::Purpur => (c.core_purpur, c.core_purpur_soft),
        Core::Folia => (c.core_folia, c.core_folia_soft),
        Core::Leaves => (c.core_leaves, c.core_leaves_soft),
        Core::Fabric => (c.core_fabric, c.core_fabric_soft),
        Core::NeoForge => (c.core_neoforge, c.core_neoforge_soft),
        Core::Forge => (c.core_forge, c.core_forge_soft),
        Core::Quilt => (c.core_quilt, c.core_quilt_soft),
        Core::Custom => (c.muted, c.muted_soft),
    }
}

/// 核心类型的友好中文简介（用于新建向导 Step 2 分组卡片）。
fn core_description(core: Core) -> &'static str {
    match core {
        Core::Paper => "高性能插件服务端，兼容 Spigot / Bukkit",
        Core::Purpur => "基于 Paper，提供丰富自定义玩法配置",
        Core::Folia => "PaperMC 多线程区域并行高性能核心",
        Core::Leaves => "专注原版生电特性的高性能插件核心",
        Core::Fabric => "轻量现代模组核心，更新迅速占用极低",
        Core::NeoForge => "1.20.1+ 现代主流大型模组生态核心",
        Core::Forge => "经典老牌大型模组核心，兼容海量 Mod",
        Core::Quilt => "兼容 Fabric 生态的社区现代模组核心",
        Core::Vanilla => "Mojang 官方纯净原版服务端，原汁原味",
        Core::Custom => "自定义服务端核心",
    }
}

/// 扫描单个目录（`mods/` 或 `plugins/`）下的 `.jar` 与 `.jar.disabled` 文件。
fn scan_jar_dir(dir: &Path) -> Vec<ServerJarEntry> {
    let mut entries = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return entries;
    };
    for item in read_dir.flatten() {
        let path = item.path();
        if !path.is_file() {
            continue;
        }
        let file_name = item.file_name().to_string_lossy().into_owned();
        let lower = file_name.to_ascii_lowercase();
        let (enabled, display_name) = if lower.ends_with(".jar") {
            (true, file_name.clone())
        } else if lower.ends_with(".jar.disabled") {
            let stripped = file_name[..file_name.len() - ".disabled".len()].to_string();
            (false, stripped)
        } else {
            continue;
        };
        let size_bytes = item.metadata().map(|m| m.len()).unwrap_or(0);
        entries.push(ServerJarEntry {
            file_name,
            display_name,
            path,
            enabled,
            size_bytes,
        });
    }
    entries.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
    });
    entries
}

/// 扫描实例下各子目录的存在情况与 `mods/`、`plugins/` 文件列表。
fn scan_server_extensions(
    instance_dir: &Path,
    world_name: &str,
) -> (ServerDirFlags, Vec<ServerJarEntry>, Vec<ServerJarEntry>) {
    let mods_dir = instance_dir.join("mods");
    let plugins_dir = instance_dir.join("plugins");
    let world_dir = instance_dir.join(world_name);
    let flags = ServerDirFlags {
        has_mods: mods_dir.is_dir(),
        has_plugins: plugins_dir.is_dir(),
        has_world: !world_name.trim().is_empty() && world_dir.is_dir(),
    };
    let mods = if flags.has_mods {
        scan_jar_dir(&mods_dir)
    } else {
        Vec::new()
    };
    let plugins = if flags.has_plugins {
        scan_jar_dir(&plugins_dir)
    } else {
        Vec::new()
    };
    (flags, mods, plugins)
}

/// 格式化文件体积（KB / MB）。
fn format_file_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// 格式化内存展示（例如 `1.0 GB / 4.0 GB`）。
fn format_mem_range(min_mb: u32, max_mb: u32) -> String {
    let fmt = |mb: u32| {
        if mb >= 1024 && mb % 512 == 0 {
            format!("{:.1} GB", mb as f32 / 1024.0)
        } else {
            format!("{mb} MB")
        }
    };
    format!("{} / {}", fmt(min_mb), fmt(max_mb))
}

// ============================================================================
// 通用暖萌治愈风基础样式原语（零硬编码色值）
// ============================================================================

/// 按钮语义风格变体。
#[derive(Clone, Copy, PartialEq, Eq)]
enum BtnVariant {
    /// 主操作按钮（小鸡嫩黄实心）
    Primary,
    /// 次级按钮（卡片底色 + 细边框）
    Secondary,
    /// 描边强调按钮（暖橙/琥珀描边 + 柔和浅底）
    OutlineAccent,
    /// 危险/停止按钮（红肉垂柔和底 + 红肉垂边框）
    DangerSoft,
    /// 成功/薄荷按钮
    MintSoft,
}

#[allow(clippy::too_many_arguments)]
fn action_btn(
    page: &ServersWorkspacePage,
    cx: &mut Context<ServersWorkspacePage>,
    id: impl Into<String>,
    label: impl Into<String>,
    icon: Option<IconName>,
    variant: BtnVariant,
    disabled: bool,
    action: impl Fn(&mut ServersWorkspacePage, &mut Window, &mut Context<ServersWorkspacePage>) -> Result<()>
        + 'static,
) -> AnyElement {
    let c = page.colors(cx);
    let (bg, border, fg, hover_bg) = match variant {
        BtnVariant::Primary => (c.accent, c.accent, c.accent_fg, c.accent_hover),
        BtnVariant::Secondary => (c.card, c.border, c.text, c.card_hover),
        BtnVariant::OutlineAccent => (c.beak_soft, c.beak, c.beak, c.accent_soft),
        BtnVariant::DangerSoft => (c.wattle_soft, c.wattle, c.wattle, c.wattle_soft),
        BtnVariant::MintSoft => (c.mint_soft, c.mint, c.mint, c.mint_soft),
    };

    div()
        .id(SharedString::from(id.into()))
        .flex_shrink_0()
        .px(px(12.))
        .py(px(6.))
        .rounded(px(9.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(12.5))
        .font_weight(match variant {
            BtnVariant::Primary | BtnVariant::DangerSoft | BtnVariant::OutlineAccent => {
                FontWeight::SEMIBOLD
            }
            _ => FontWeight::MEDIUM,
        })
        .text_color(fg)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .when(disabled, |el| el.opacity(0.5))
        .when(!disabled, |el| {
            el.cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |p, _, w, cx| {
                    cx.stop_propagation();
                    p.clear_server_error(cx);
                    if let Err(e) = action(p, w, cx) {
                        p.set_server_error(format!("{e:#}"), cx);
                    }
                    cx.notify();
                }))
        })
        .when_some(icon, |el, ic| el.child(Icon::new(ic).xsmall()))
        .child(label.into())
        .into_any_element()
}

/// 标准 Hatchy 卡片容器。
fn card(c: &HatchyColors) -> Div {
    div()
        .w_full()
        .p(px(16.))
        .rounded(px(14.))
        .bg(c.card)
        .border_1()
        .border_color(c.border)
        .flex()
        .flex_col()
        .gap(px(12.))
}

/// 表单字段组（标签 + 提示 + 输入框）。
fn labeled_field(
    label: &'static str,
    hint: Option<&'static str>,
    input: &Entity<InputState>,
    c: &HatchyColors,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(5.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_baseline()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c.text)
                        .child(label),
                )
                .when_some(hint, |el, h| {
                    el.child(div().text_size(px(11.)).text_color(c.muted).child(h))
                }),
        )
        .child(Input::new(input))
}

/// 核心版本彩色徽章（如 `Paper 1.21.4`、`原版 1.21.4`）。
fn core_badge(core: Core, version: &str, loader: Option<&str>, c: &HatchyColors) -> Div {
    let (fg, bg) = core_colors(core, c);
    let core_label = core.display_name();
    let text = match loader {
        Some(b) if !b.is_empty() => format!("{core_label} {version} ({b})"),
        _ => format!("{core_label} {version}"),
    };
    div()
        .px(px(8.))
        .py(px(2.))
        .rounded(px(6.))
        .bg(bg)
        .border_1()
        .border_color(fg.opacity(0.35))
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(fg)
        .child(text)
}

/// 运行状态胶囊（带呼吸灯圆点）。
fn status_pill(
    id: String,
    live: Option<&ServerLiveState>,
    c: &HatchyColors,
    reduce_motion: bool,
) -> Div {
    let (label, dot_color, bg, text_color, pulse) = match live {
        Some(l) if l.stopping => ("停止中...", c.wattle, c.wattle_soft, c.wattle, true),
        Some(l) if l.sender.is_some() && l.ready => {
            ("运行中", c.mint, c.mint_soft, c.mint, true)
        }
        Some(l) if l.sender.is_some() => ("启动中...", c.beak, c.beak_soft, c.beak, true),
        _ => ("已停止", c.muted, c.muted_soft, c.muted, false),
    };

    div()
        .flex_shrink_0()
        .px(px(9.))
        .py(px(3.))
        .rounded(px(999.))
        .bg(bg)
        .border_1()
        .border_color(dot_color.opacity(0.35))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .child(pulsing_status_dot(
            SharedString::from(id),
            7.0,
            dot_color,
            pulse,
            reduce_motion,
        ))
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(text_color)
                .child(label),
        )
}

/// 启停服务器按钮（运行中为红肉垂停止按钮，启动/停止中禁用防连击，已停止为小鸡嫩黄启动按钮）。
fn power_button(
    page: &ServersWorkspacePage,
    cx: &mut Context<ServersWorkspacePage>,
    i: &Instance,
    id_suffix: impl std::fmt::Display,
) -> AnyElement {
    let (is_active, is_transitioning, is_stopping, is_ready) = {
        let srv = page.servers.read(cx);
        let live = srv.live.get(&i.path);
        (
            live.is_some_and(ServerLiveState::is_active),
            live.is_some_and(|l| (l.is_active() && !l.ready) || l.stopping),
            live.is_some_and(|l| l.stopping),
            live.is_some_and(|l| l.ready),
        )
    };
    let instance = i.clone();
    let label = if is_stopping {
        "停止中..."
    } else if is_active && !is_ready {
        "启动中..."
    } else if is_active {
        "■ 停止"
    } else {
        "▶ 启动"
    };
    action_btn(
        page,
        cx,
        format!("server-power-{id_suffix}"),
        label,
        None,
        if is_active {
            BtnVariant::DangerSoft
        } else {
            BtnVariant::Primary
        },
        is_transitioning,
        move |p, _, cx| {
            p.start_stop_server(&instance, cx);
            Ok(())
        },
    )
}

// ============================================================================
// 一、开服工作区左侧边栏（复用全局侧栏宽度、胶囊菜单与弹簧指示条 + 底部 EasyTier 状态卡）
// ============================================================================

fn sidebar(
    page: &ServersWorkspacePage,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
) -> AnyElement {
    let c = page.colors(cx);
    let reduce_motion = page.reduce_motion(cx);
    let current_page = page.active_subpage.kind();
    let selected = page.current_instance(cx);
    let menu = if selected.is_some() {
        INSTANCE_MENU
    } else {
        WORKSPACE_MENU
    };

    let active_idx = menu
        .iter()
        .position(|item| item.0 == current_page)
        .unwrap_or_default();
    let indicator_top = spring_px(
        if selected.is_some() {
            "server-inst-sidebar-indicator"
        } else {
            "server-ws-sidebar-indicator"
        },
        active_idx as f32 * 42.0 + 9.0,
        window,
        cx,
    );

    let (running_count, rooms_count, items_count_text, installing) = {
        let srv = page.servers.read(cx);
        (
            srv.running_count(),
            srv.active_rooms_count(),
            srv.items.len().to_string(),
            srv.is_installing(),
        )
    };

    // 顶部区域：工作区卡 / 实例返回+摘要卡 + 导航菜单
    let top_section = if let Some(inst) = selected {
        let (online_text, is_running, has_room) = {
            let srv = page.servers.read(cx);
            let live = srv.live.get(&inst.path);
            let online = live
                .and_then(|l| l.online)
                .map(|(n, max)| format!("在线 {n}/{max}"))
                .unwrap_or_else(|| live.map_or("已停止", ServerLiveState::label).to_string());
            (
                online,
                live.is_some_and(ServerLiveState::is_active),
                live.is_some_and(|l| l.room.is_some()),
            )
        };
        let ext_count = page.selected_ext_count;

        page_enter(
            "server-sidebar-instance-mode",
            px(-10.),
            px(0.),
            reduce_motion,
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div().px(px(12.)).child(
                        div()
                            .id("server-sidebar-back")
                            .w_full()
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(10.))
                            .bg(c.card)
                            .border_1()
                            .border_color(c.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.text)
                            .cursor_pointer()
                            .hover(|st| st.bg(c.card_hover))
                            .on_click(cx.listener(|p, _, w, cx| {
                                p.navigate_server(Page::List, w, cx);
                            }))
                            .child(Icon::new(IconName::ChevronLeft).xsmall())
                            .child("返回服务器列表"),
                    ),
                )
                .child(
                    div().px(px(12.)).child(
                        div()
                            .w_full()
                            .p(px(11.))
                            .rounded(px(12.))
                            .bg(c.beak_soft)
                            .border_1()
                            .border_color(c.beak.opacity(0.6))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c.beak)
                                            .child("正在管理服务器"),
                                    )
                                    .child(pulsing_status_dot(
                                        "server-sidebar-inst-dot",
                                        7.0,
                                        if is_running { c.mint } else { c.muted },
                                        is_running,
                                        reduce_motion,
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(c.text)
                                    .truncate()
                                    .child(inst.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(c.muted)
                                    .truncate()
                                    .child(format!(
                                        "{} {} · {online_text}",
                                        inst.settings.core.display_name(),
                                        inst.settings.version
                                    )),
                            ),
                    ),
                )
                .child({
                    let mut nav = div()
                        .relative()
                        .px(px(12.))
                        .flex()
                        .flex_col()
                        .gap(px(4.));
                    for (target_page, label, icon) in INSTANCE_MENU.iter().copied() {
                        let is_active = target_page == current_page;
                        let show_dot = (target_page == Page::Console && is_running)
                            || (target_page == Page::Room && has_room);
                        let dot_color = if target_page == Page::Room {
                            c.mint
                        } else {
                            c.beak
                        };
                        let badge = if target_page == Page::Files && ext_count > 0 {
                            Some(ext_count.to_string())
                        } else {
                            None
                        };
                        nav = nav.child(
                            sidebar_pill_base(label, label, icon, is_active, &c)
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    p.navigate_server(target_page, w, cx);
                                }))
                                .when_some(badge, |el, text| {
                                    el.child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(px(6.))
                                            .bg(c.accent_soft)
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c.text)
                                            .child(text),
                                    )
                                })
                                .when(show_dot, |el| {
                                    el.child(pulsing_status_dot(
                                        SharedString::from(format!("srv-inst-dot-{label}")),
                                        7.0,
                                        dot_color,
                                        true,
                                        reduce_motion,
                                    ))
                                }),
                        );
                    }
                    nav.child(sidebar_active_indicator(indicator_top, c.beak))
                }),
        )
    } else {
        page_enter(
            "server-sidebar-workspace-mode",
            px(8.),
            px(0.),
            reduce_motion,
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div().px(px(12.)).child(
                        div()
                            .w_full()
                            .p(px(11.))
                            .rounded(px(12.))
                            .bg(c.card)
                            .border_1()
                            .border_color(c.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .w(px(34.))
                                    .h(px(34.))
                                    .rounded(px(10.))
                                    .bg(c.beak_soft)
                                    .border_1()
                                    .border_color(c.beak.opacity(0.45))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(c.beak)
                                    .child(Icon::new(IconName::SquareTerminal).small()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(c.text)
                                            .truncate()
                                            .child("一键开服"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(c.muted)
                                            .truncate()
                                            .child(if running_count > 0 {
                                                format!("{running_count} 个服务端运行中")
                                            } else {
                                                "独立专用服务器管理".to_string()
                                            }),
                                    ),
                            ),
                    ),
                )
                .child({
                    let mut nav = div()
                        .relative()
                        .px(px(12.))
                        .flex()
                        .flex_col()
                        .gap(px(4.));
                    for (target_page, label, icon) in WORKSPACE_MENU.iter().copied() {
                        let is_active = target_page == current_page;
                        let badge = if target_page == Page::List {
                            Some(items_count_text.clone())
                        } else {
                            None
                        };
                        let show_dot = target_page == Page::Create && installing;
                        nav = nav.child(
                            sidebar_pill_base(label, label, icon, is_active, &c)
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    p.navigate_server(target_page, w, cx);
                                }))
                                .when_some(badge, |el, text| {
                                    el.child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(px(6.))
                                            .bg(c.accent_soft)
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c.text)
                                            .child(text),
                                    )
                                })
                                .when(show_dot, |el| {
                                    el.child(pulsing_status_dot(
                                        "srv-create-installing-dot",
                                        7.0,
                                        c.beak,
                                        true,
                                        reduce_motion,
                                    ))
                                }),
                        );
                    }
                    nav.child(sidebar_active_indicator(indicator_top, c.beak))
                }),
        )
    };

    // 底部固定 EasyTier 联机状态指示卡片
    let (et_title, et_sub, et_dot_color, et_pulse) = if rooms_count > 0 {
        (
            format!("联机中（{rooms_count} 个房间）"),
            "EasyTier P2P 隧道活跃".to_string(),
            c.mint,
            true,
        )
    } else if running_count > 0 {
        (
            "EasyTier 已就绪".to_string(),
            "可为运行中的服生成房间码".to_string(),
            c.mint,
            false,
        )
    } else {
        (
            "EasyTier 待启动".to_string(),
            "启动服务器后开启 P2P 联机".to_string(),
            c.muted,
            false,
        )
    };

    let easytier_card = div().px(px(12.)).child(
        div()
            .w_full()
            .p(px(12.))
            .rounded(px(13.))
            .bg(c.card)
            .border_1()
            .border_color(if rooms_count > 0 {
                c.mint.opacity(0.6)
            } else {
                c.border
            })
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.))
                    .child(pulsing_status_dot(
                        "sidebar-easytier-dot",
                        8.0,
                        et_dot_color,
                        et_pulse,
                        reduce_motion,
                    ))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(c.text)
                            .child(et_title),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(c.muted)
                    .truncate()
                    .child(et_sub),
            ),
    );

    div()
        .w(px(224.))
        .h_full()
        .flex_shrink_0()
        .py(px(12.))
        .bg(c.sidebar)
        .border_r_1()
        .border_color(c.border)
        .flex()
        .flex_col()
        .justify_between()
        .gap(px(12.))
        .overflow_hidden()
        .child(top_section)
        .child(easytier_card)
        .into_any_element()
}

// ============================================================================
// 二、右侧主工作区入口与 `Render` 实现（独立工作区侧栏 + 当前唯一激活子页）
// ============================================================================

impl Render for ServersWorkspacePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.colors(cx);
        let reduce_motion = self.reduce_motion(cx);
        let error_text = self.servers.read(cx).error.clone();
        let selected_instance = self.current_instance(cx);

        let error_banner = (!error_text.is_empty()).then(|| {
            div()
                .w_full()
                .flex_shrink_0()
                .px(px(14.))
                .py(px(10.))
                .rounded(px(11.))
                .bg(c.wattle_soft)
                .border_1()
                .border_color(c.wattle)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .flex_1()
                        .min_w(px(0.))
                        .child(Icon::new(IconName::CircleAlert).xsmall().text_color(c.wattle))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(12.5))
                                .text_color(c.wattle)
                                .child(error_text),
                        ),
                )
                .child(
                    div()
                        .id("server-dismiss-error")
                        .cursor_pointer()
                        .text_color(c.wattle)
                        .on_click(cx.listener(|p, _, _, cx| {
                            p.clear_server_error(cx);
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::X).xsmall()),
                )
        });

        let anim_key = self.active_subpage.anim_key();
        let body = match (&self.active_subpage, selected_instance.as_ref()) {
            (ActiveServerSubPage::List(st), _) => server_list_view(self, st, window, cx).into_any_element(),
            (ActiveServerSubPage::Create(st), _) => creation(self, st, window, cx),
            (ActiveServerSubPage::Directory(st), _) => smooth_scroll_y(
                ("server-dir-scroll", st.sub_id),
                &st.scroll_handle,
                directory(self, window, cx),
            )
            .into_any_element(),
            (ActiveServerSubPage::Console(st), Some(inst)) => div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(12.))
                .overflow_hidden()
                .child(instance_header(self, cx, inst))
                .child(div().flex_1().min_h(px(0.)).child(console(self, st, cx, inst)))
                .into_any_element(),
            (ActiveServerSubPage::Settings(st), Some(inst)) => div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(12.))
                .overflow_hidden()
                .child(instance_header(self, cx, inst))
                .child(smooth_scroll_y(
                    ("server-settings-scroll", st.sub_id),
                    &st.scroll_handle,
                    settings(self, st, cx, inst),
                ))
                .into_any_element(),
            (ActiveServerSubPage::Properties(st), Some(inst)) => div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(12.))
                .overflow_hidden()
                .child(instance_header(self, cx, inst))
                .child(
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .child(properties_view(self, st, window, cx, inst)),
                )
                .into_any_element(),
            (ActiveServerSubPage::Files(st), Some(inst)) => div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(12.))
                .overflow_hidden()
                .child(instance_header(self, cx, inst))
                .child(smooth_scroll_y(
                    ("server-files-scroll", st.sub_id),
                    &st.scroll_handle,
                    files(self, st, window, cx, inst),
                ))
                .into_any_element(),
            (ActiveServerSubPage::Room(st), Some(inst)) => div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(12.))
                .overflow_hidden()
                .child(instance_header(self, cx, inst))
                .child(smooth_scroll_y(
                    ("server-room-scroll", st.sub_id),
                    &st.scroll_handle,
                    room(self, cx, inst),
                ))
                .into_any_element(),
            _ => div().size_full().into_any_element(),
        };

        let right_content = div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .overflow_hidden()
            .when_some(error_banner, |el, banner| el.child(banner))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .child(page_enter(
                        ("server-subpage-enter", anim_key),
                        px(0.),
                        px(8.),
                        reduce_motion,
                        div().size_full().child(body),
                    )),
            );

        div()
            .id(("servers-workspace-root", self.page_id))
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(sidebar(self, window, cx))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .p(px(20.))
                    .overflow_hidden()
                    .child(right_content),
            )
    }
}

// ============================================================================
// 三、页面 1：「服务器列表」主视图（滑动分段筛选条 + 实例卡片）
// ============================================================================

fn server_list_view(
    page: &ServersWorkspacePage,
    st: &ListSubState,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
) -> Div {
    let c = page.colors(cx);
    let reduce_motion = page.reduce_motion(cx);

    let query = st.search.read(cx).value().trim().to_lowercase();
    let (filtered, total_items, installing, installing_meta) = {
        let srv = page.servers.read(cx);
        let list: Vec<Instance> = srv
            .items
            .iter()
            .filter(|inst| {
                let cat_ok = match st.core_filter {
                    CoreFilter::All => true,
                    CoreFilter::Plugin => inst.settings.core.category() == CoreCategory::Plugin,
                    CoreFilter::Mod => inst.settings.core.category() == CoreCategory::Mod,
                    CoreFilter::Other => inst.settings.core.category() == CoreCategory::Other,
                };
                if !cat_ok {
                    return false;
                }
                let is_running = srv
                    .live
                    .get(&inst.path)
                    .is_some_and(ServerLiveState::is_active);
                match st.status_filter {
                    StatusFilter::All => {}
                    StatusFilter::Running if !is_running => return false,
                    StatusFilter::Stopped if is_running => return false,
                    _ => {}
                }
                if !query.is_empty() {
                    let hay = format!(
                        "{} {} {} {}",
                        inst.name,
                        inst.settings.core.display_name(),
                        inst.settings.version,
                        inst.settings.loader.as_deref().unwrap_or("")
                    )
                    .to_lowercase();
                    if !hay.contains(&query) {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();
        (
            list,
            srv.items.len(),
            srv.is_installing(),
            srv.installing_meta.clone(),
        )
    };

    let (is_default_root, root_path) = {
        let store = page.store.read(cx);
        (
            store.state.config.server_root.is_none(),
            store.server_root().ok(),
        )
    };
    let root_display = root_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "./servers".to_string());

    // 顶部标题 + 操作行
    let header_row = div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(19.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child("服务器实例列表"),
                )
                .child(
                    div()
                        .px(px(8.))
                        .py(px(2.))
                        .rounded(px(999.))
                        .bg(c.accent_soft)
                        .text_size(px(12.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child(format!("{total_items}")),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(div().w(px(200.)).child(Input::new(&st.search)))
                .child(action_btn(
                    page,
                    cx,
                    "server-list-refresh",
                    "刷新",
                    Some(IconName::RefreshCw),
                    BtnVariant::Secondary,
                    false,
                    |p, _, cx| {
                        p.refresh_servers(cx);
                        Ok(())
                    },
                ))
                .child(action_btn(
                    page,
                    cx,
                    "server-list-create",
                    "+ 新建服务器",
                    None,
                    BtnVariant::Primary,
                    false,
                    |p, w, cx| {
                        p.navigate_server(Page::Create, w, cx);
                        Ok(())
                    },
                )),
        );

    // 滑动分段筛选栏（核心分类滑动条 + 运行状态滑动条）
    let core_seg_idx = match st.core_filter {
        CoreFilter::All => 0,
        CoreFilter::Plugin => 1,
        CoreFilter::Mod => 2,
        CoreFilter::Other => 3,
    };
    let core_seg_items = [
        ("srv-seg-core-all", "全部核心", 68.0, CoreFilter::All),
        ("srv-seg-core-plugin", "插件服", 58.0, CoreFilter::Plugin),
        ("srv-seg-core-mod", "模组服", 58.0, CoreFilter::Mod),
        ("srv-seg-core-other", "原版", 48.0, CoreFilter::Other),
    ]
    .into_iter()
    .map(|(id, label, width_px, target)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |p, _, _, cx| {
            if let ActiveServerSubPage::List(l) = &mut p.active_subpage {
                l.core_filter = target;
                cx.notify();
            }
        })),
    })
    .collect();
    let core_seg = sliding_segmented_bar(
        "srv-list-core-seg",
        core_seg_idx,
        core_seg_items,
        SegmentedStyle {
            pad_px: 3.0,
            gap_px: 3.0,
            item_height_px: 26.0,
            text_size_px: 12.0,
            outer_radius_px: 10.0,
            pill_radius_px: 7.5,
            track_bg: c.card,
            border_color: c.border,
            pill_bg: c.accent,
            active_text: c.accent_fg,
            inactive_text: c.muted,
            hover_text: c.text,
        },
        window,
        cx,
    );

    let status_seg_idx = match st.status_filter {
        StatusFilter::All => 0,
        StatusFilter::Running => 1,
        StatusFilter::Stopped => 2,
    };
    let status_seg_items = [
        ("srv-seg-st-all", "全部状态", 68.0, StatusFilter::All),
        ("srv-seg-st-run", "已启动", 56.0, StatusFilter::Running),
        ("srv-seg-st-stop", "已停止", 56.0, StatusFilter::Stopped),
    ]
    .into_iter()
    .map(|(id, label, width_px, target)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |p, _, _, cx| {
            if let ActiveServerSubPage::List(l) = &mut p.active_subpage {
                l.status_filter = target;
                cx.notify();
            }
        })),
    })
    .collect();
    let status_seg = sliding_segmented_bar(
        "srv-list-status-seg",
        status_seg_idx,
        status_seg_items,
        SegmentedStyle {
            pad_px: 3.0,
            gap_px: 3.0,
            item_height_px: 26.0,
            text_size_px: 12.0,
            outer_radius_px: 10.0,
            pill_radius_px: 7.5,
            track_bg: c.card,
            border_color: c.border,
            pill_bg: c.beak_soft,
            active_text: c.beak,
            inactive_text: c.muted,
            hover_text: c.text,
        },
        window,
        cx,
    );

    let filter_bar = div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(core_seg)
        .child(status_seg);

    // 根目录提示横幅（Banner）
    let root_banner = {
        let open_root = root_path.clone();
        div()
            .flex_shrink_0()
            .w_full()
            .px(px(14.))
            .py(px(10.))
            .rounded(px(12.))
            .bg(c.card)
            .border_1()
            .border_color(c.border)
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(Icon::new(IconName::FolderOpen).small().text_color(c.beak))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(12.))
                            .text_color(c.text)
                            .truncate()
                            .child(if is_default_root {
                                format!(
                                    "默认服务器根目录: {root_display}  ·  EasyTier 房间码联机已就绪"
                                )
                            } else {
                                format!(
                                    "自定义服务器根目录: {root_display}  ·  EasyTier 房间码联机已就绪"
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .when_some(open_root, |el, dir| {
                        el.child(action_btn(
                            page,
                            cx,
                            "banner-open-root",
                            "打开目录",
                            Some(IconName::Folder),
                            BtnVariant::Secondary,
                            false,
                            move |p, _, cx| {
                                p.open_path_in_explorer(&dir, cx);
                                Ok(())
                            },
                        ))
                    })
                    .child(action_btn(
                        page,
                        cx,
                        "banner-change-root",
                        "更改目录",
                        Some(IconName::Settings),
                        BtnVariant::Secondary,
                        false,
                        |p, w, cx| {
                            p.navigate_server(Page::Directory, w, cx);
                            Ok(())
                        },
                    )),
            )
    };

    // 列表滚动内容
    let mut list_body = div().w_full().flex().flex_col().gap(px(10.));

    if installing {
        let banner_text = match installing_meta {
            Some(meta) => format!(
                "正在后台下载并安装「{}」（{} {}），完成后将自动出现在下方列表...",
                meta.name,
                meta.core.display_name(),
                meta.mc_version
            ),
            None => "正在后台下载并安装新服务端，完成后将自动出现在下方列表...".to_string(),
        };
        list_body = list_body.child(
            div()
                .w_full()
                .p(px(14.))
                .rounded(px(12.))
                .bg(c.beak_soft)
                .border_1()
                .border_color(c.beak)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .child(loading_spinner(c.beak))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c.text)
                        .child(banner_text),
                ),
        );
    }

    if filtered.is_empty() && !installing {
        let is_empty_all = total_items == 0;
        list_body = list_body.child(
            card(&c)
                .items_center()
                .py(px(48.))
                .gap(px(10.))
                .child(
                    div()
                        .w(px(46.))
                        .h(px(46.))
                        .rounded(px(14.))
                        .bg(c.beak_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(c.beak)
                        .child(Icon::new(IconName::SquareTerminal).size(px(22.))),
                )
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child(if is_empty_all {
                            "当前目录还没有服务器实例"
                        } else {
                            "没有匹配当前筛选条件的服务器"
                        }),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(c.muted)
                        .child(if is_empty_all {
                            "支持 Paper / Purpur / Folia / Leaves / Fabric / NeoForge / Forge / Quilt / 原版一键开服"
                        } else {
                            "尝试清除搜索关键词或切换核心/状态筛选器"
                        }),
                )
                .child(if is_empty_all {
                    action_btn(
                        page,
                        cx,
                        "empty-create-server",
                        "+ 一键创建新服务器",
                        None,
                        BtnVariant::Primary,
                        false,
                        |p, w, cx| {
                            p.navigate_server(Page::Create, w, cx);
                            Ok(())
                        },
                    )
                } else {
                    action_btn(
                        page,
                        cx,
                        "reset-server-filters",
                        "重置筛选条件",
                        Some(IconName::RefreshCw),
                        BtnVariant::Secondary,
                        false,
                        |p, w, cx| {
                            let search = if let ActiveServerSubPage::List(l) = &mut p.active_subpage {
                                l.core_filter = CoreFilter::All;
                                l.status_filter = StatusFilter::All;
                                Some(l.search.clone())
                            } else {
                                None
                            };
                            if let Some(search) = search {
                                set_input(&search, "", w, cx);
                            }
                            Ok(())
                        },
                    )
                }),
        );
    } else {
        for (idx, inst) in filtered.iter().enumerate() {
            list_body = list_body.child(server_instance_card(page, cx, inst, idx, reduce_motion));
        }
    }

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .overflow_hidden()
        .child(header_row)
        .child(filter_bar)
        .child(root_banner)
        .child(smooth_scroll_y(
            ("server-list-scroll", st.sub_id),
            &st.scroll_handle,
            list_body,
        ))
}

/// 单个服务器实例卡片（上下两行：名称/徽章/状态/房间码 + 资源指标/操作按钮组）。
fn server_instance_card(
    page: &ServersWorkspacePage,
    cx: &mut Context<ServersWorkspacePage>,
    inst: &Instance,
    idx: usize,
    reduce_motion: bool,
) -> AnyElement {
    let c = page.colors(cx);
    let (port, online_str, is_ready_active, status_el, room_info) = {
        let srv = page.servers.read(cx);
        let live = srv.live.get(&inst.path);
        let port = srv
            .instance_ports
            .get(&inst.path)
            .cloned()
            .unwrap_or_else(|| "25565".to_string());
        let online = live
            .and_then(|l| l.online)
            .map(|(n, max)| format!("{n}/{max}"))
            .unwrap_or_else(|| "--".to_string());
        let is_ready_active = live.is_some_and(|l| l.is_active() && l.ready);
        let status_el = status_pill(format!("srv-card-dot-{idx}"), live, &c, reduce_motion);
        let room_info = live
            .and_then(|l| {
                if l.ready && l.is_active() {
                    l.room.clone()
                } else {
                    None
                }
            })
            .map(|code| {
                let copied = srv.is_code_recently_copied(&code);
                (code, copied)
            });
        (port, online, is_ready_active, status_el, room_info)
    };
    let mem_str = format_mem_range(inst.settings.min_mb, inst.settings.max_mb);

    let room_pill = room_info.map(|(code, copied)| {
        let display_code = format_room_code_display(&code);
        let code_copy = code.clone();
        div()
            .id(SharedString::from(format!("srv-card-copy-room-{idx}")))
            .flex_shrink_0()
            .px(px(9.))
            .py(px(3.))
            .rounded(px(999.))
            .bg(if copied { c.mint_soft } else { c.beak_soft })
            .border_1()
            .border_color(if copied { c.mint } else { c.beak })
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .hover(|st| st.opacity(0.9))
            .on_click(cx.listener(move |p, _, _, cx| {
                cx.stop_propagation();
                p.copy_room_code_with_feedback(&code_copy, cx);
                cx.notify();
            }))
            .child(
                Icon::new(if copied {
                    IconName::Check
                } else {
                    IconName::Copy
                })
                .xsmall()
                .text_color(if copied { c.mint } else { c.beak }),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if copied { c.mint } else { c.text })
                    .child(if copied {
                        "已复制 ✓".to_string()
                    } else {
                        format!("房间码: {display_code}")
                    }),
            )
    });

    let card_open = inst.clone();
    let manage_open = inst.clone();
    let folder_path = inst.path.clone();

    div()
        .id(SharedString::from(format!("server-card-{idx}")))
        .w_full()
        .p(px(16.))
        .rounded(px(14.))
        .bg(c.card)
        .border_1()
        .border_color(if is_ready_active {
            c.mint.opacity(0.55)
        } else {
            c.border
        })
        .flex()
        .flex_col()
        .gap(px(12.))
        .cursor_pointer()
        .hover(|st| st.bg(c.card_hover))
        .on_click(cx.listener(move |p, _, w, cx| {
            if let Err(e) = p.enter_instance(&card_open, w, cx) {
                p.set_server_error(format!("{e:#}"), cx);
            }
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .min_w(px(0.))
                        .child(
                            div()
                                .text_size(px(15.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(c.text)
                                .truncate()
                                .child(inst.name.clone()),
                        )
                        .child(core_badge(
                            inst.settings.core,
                            &inst.settings.version,
                            inst.settings.loader.as_deref(),
                            &c,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(status_el)
                        .when_some(room_pill, |el, pill| el.child(pill)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(14.))
                        .text_size(px(12.))
                        .text_color(c.muted)
                        .child(format!("内存: {mem_str}"))
                        .child(format!("玩家在线: {online_str}"))
                        .child(format!("端口: {port}")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(power_button(page, cx, inst, idx))
                        .child(action_btn(
                            page,
                            cx,
                            format!("srv-manage-{idx}"),
                            "独立设置",
                            Some(IconName::Settings),
                            BtnVariant::OutlineAccent,
                            false,
                            move |p, w, cx| p.enter_instance(&manage_open, w, cx),
                        ))
                        .child(action_btn(
                            page,
                            cx,
                            format!("srv-open-dir-{idx}"),
                            "打开目录",
                            Some(IconName::FolderOpen),
                            BtnVariant::Secondary,
                            false,
                            move |p, _, cx| {
                                p.open_path_in_explorer(&folder_path, cx);
                                Ok(())
                            },
                        )),
                ),
        )
        .into_any_element()
}

// ============================================================================
// 四、单实例详情页统一头部 + EasyTier 快捷控制胶囊
// ============================================================================

fn instance_header(
    page: &ServersWorkspacePage,
    cx: &mut Context<ServersWorkspacePage>,
    inst: &Instance,
) -> AnyElement {
    let c = page.colors(cx);
    let reduce_motion = page.reduce_motion(cx);
    let (is_ready, is_connecting, room_info, status_el) = {
        let srv = page.servers.read(cx);
        let live = srv.live.get(&inst.path);
        let ready = live.is_some_and(|l| l.ready && l.is_active() && !l.stopping);
        let connecting = live.is_some_and(|l| l.connecting);
        let room_info = live
            .and_then(|l| l.room.clone())
            .map(|code| {
                let copied = srv.is_code_recently_copied(&code);
                (code, copied)
            });
        let status_el = status_pill("inst-hdr-status-dot".into(), live, &c, reduce_motion);
        (ready, connecting, room_info, status_el)
    };

    let easytier_capsule = {
        let path_share = inst.path.clone();
        let path_unshare = inst.path.clone();
        let name_share = inst.name.clone();

        if is_ready {
            if is_connecting {
                div()
                    .px(px(12.))
                    .py(px(7.))
                    .rounded(px(11.))
                    .bg(c.beak_soft)
                    .border_1()
                    .border_color(c.beak)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(loading_spinner(c.beak))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c.text)
                            .child("EasyTier 正在连接..."),
                    )
                    .child(action_btn(
                        page,
                        cx,
                        "hdr-cancel-room",
                        "取消",
                        None,
                        BtnVariant::Secondary,
                        false,
                        move |p, _, cx| p.unshare_server_instance(&path_unshare, cx),
                    ))
            } else if let Some((code, copied)) = room_info {
                let display_code = format_room_code_display(&code);
                let code_copy = code.clone();
                div()
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(11.))
                    .bg(c.beak_soft)
                    .border_1()
                    .border_color(c.beak)
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(pulsing_status_dot(
                        "hdr-et-dot",
                        7.0,
                        c.mint,
                        true,
                        reduce_motion,
                    ))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(c.text)
                            .child(format!("房间码: {display_code}")),
                    )
                    .child(action_btn(
                        page,
                        cx,
                        "hdr-copy-room",
                        if copied { "已复制 ✓" } else { "复制" },
                        Some(if copied {
                            IconName::Check
                        } else {
                            IconName::Copy
                        }),
                        if copied {
                            BtnVariant::MintSoft
                        } else {
                            BtnVariant::Primary
                        },
                        false,
                        move |p, _, cx| {
                            p.copy_room_code_with_feedback(&code_copy, cx);
                            Ok(())
                        },
                    ))
                    .child(action_btn(
                        page,
                        cx,
                        "hdr-unshare-room",
                        "关闭联机",
                        None,
                        BtnVariant::Secondary,
                        false,
                        move |p, _, cx| p.unshare_server_instance(&path_unshare, cx),
                    ))
            } else {
                div()
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(11.))
                    .bg(c.sidebar)
                    .border_1()
                    .border_color(c.border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(Icon::new(IconName::Globe).xsmall().text_color(c.muted))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(c.muted)
                            .child("EasyTier 联机未开启"),
                    )
                    .child(action_btn(
                        page,
                        cx,
                        "hdr-share-room",
                        "开启联机",
                        Some(IconName::Zap),
                        BtnVariant::OutlineAccent,
                        false,
                        move |p, _, cx| p.share_server_instance(&path_share, name_share.clone(), cx),
                    ))
            }
        } else {
            div()
                .px(px(12.))
                .py(px(7.))
                .rounded(px(11.))
                .bg(c.sidebar)
                .border_1()
                .border_color(c.border)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(Icon::new(IconName::Globe).xsmall().text_color(c.muted))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(c.muted)
                        .child("服务端运行就绪后可一键开启 EasyTier 联机"),
                )
        }
    };

    div()
        .flex_shrink_0()
        .w_full()
        .p(px(14.))
        .rounded(px(14.))
        .bg(c.card)
        .border_1()
        .border_color(c.border)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .min_w(px(0.))
                .child(
                    div()
                        .text_size(px(17.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .truncate()
                        .child(inst.name.clone()),
                )
                .child(core_badge(
                    inst.settings.core,
                    &inst.settings.version,
                    inst.settings.loader.as_deref(),
                    &c,
                ))
                .child(status_el)
                .child(power_button(page, cx, inst, "hdr")),
        )
        .child(easytier_capsule)
        .into_any_element()
}

// ============================================================================
// 五、实例子页 1：实时控制台（2000 行环形缓冲 + uniform_list + 平滑滚底）
// ============================================================================

fn console(
    page: &ServersWorkspacePage,
    st: &ConsoleSubState,
    cx: &mut Context<ServersWorkspacePage>,
    inst: &Instance,
) -> AnyElement {
    let c = page.colors(cx);
    let (logs, is_ready) = {
        let srv = page.servers.read(cx);
        let live = srv.live.get(&inst.path);
        let logs: Vec<String> = live
            .map(|l| l.logs.iter().cloned().collect())
            .unwrap_or_default();
        let ready = live.is_some_and(|l| l.ready && !l.stopping && l.is_active());
        (logs, ready)
    };
    let logs_len = logs.len();
    let path_send = inst.path.clone();
    let path_save = inst.path.clone();
    let path_list = inst.path.clone();
    let path_stop = inst.path.clone();
    let path_clear = inst.path.clone();
    let path_copy = inst.path.clone();

    let term_err = c.terminal_error;
    let term_warn = c.terminal_warn;
    let term_info = c.terminal_info;
    let term_muted = c.terminal_muted;
    let term_text = c.terminal_text;
    let term_cmd = c.beak;

    // 终端顶栏工具条
    let toolbar = div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(c.muted)
                .child(format!(
                    "实时控制台日志（虚拟列表渲染 · {logs_len} / {MAX_SERVER_LOGS} 行）"
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(action_btn(
                    page,
                    cx,
                    "srv-console-copy",
                    "复制日志",
                    Some(IconName::Copy),
                    BtnVariant::Secondary,
                    logs_len == 0,
                    move |p, _, cx| {
                        let text = p
                            .servers
                            .read(cx)
                            .live
                            .get(&path_copy)
                            .map(|l| l.logs.iter().cloned().collect::<Vec<_>>().join("\n"))
                            .unwrap_or_default();
                        p.copy_text(&text, "服务端日志已复制到剪贴板", cx);
                        Ok(())
                    },
                ))
                .child(action_btn(
                    page,
                    cx,
                    "srv-console-bottom",
                    "回到底部",
                    Some(IconName::ArrowDown),
                    BtnVariant::Secondary,
                    logs_len == 0,
                    move |p, _, _| {
                        if let ActiveServerSubPage::Console(cs) = &mut p.active_subpage {
                            cs.scroll_bottom_epoch = cs.scroll_bottom_epoch.wrapping_add(1);
                        }
                        Ok(())
                    },
                ))
                .child(action_btn(
                    page,
                    cx,
                    "srv-console-clear",
                    "清空",
                    Some(IconName::Trash),
                    BtnVariant::Secondary,
                    logs_len == 0,
                    move |p, _, cx| {
                        p.servers
                            .update(cx, |srv, cx| srv.clear_console_logs(&path_clear, cx));
                        Ok(())
                    },
                )),
        );

    // 虚拟列表终端视图（支持平滑滚底过渡）
    let terminal_box = div()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .p(px(12.))
        .rounded(px(12.))
        .bg(c.terminal_bg)
        .border_1()
        .border_color(c.border)
        .overflow_hidden()
        .child(if logs_len == 0 {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.5))
                .text_color(term_muted)
                .child("暂无服务端输出日志，点击上方「▶ 启动」开启服务器")
                .into_any_element()
        } else {
            smooth_uniform_list_wrap_with_bottom(
                ("srv-console-terminal-wrap", st.sub_id),
                &st.scroll_handle,
                st.scroll_bottom_epoch,
                uniform_list(
                    ("srv-console-vlist", st.sub_id),
                    logs_len,
                    move |range, _, _| {
                        range
                            .map(|idx| {
                                let line = &logs[idx];
                                let (badge, badge_color, line_color) =
                                    if line.starts_with("[CMD]") {
                                        ("CMD", term_cmd, term_cmd)
                                    } else if line.contains("ERROR")
                                        || line.contains("[stderr]")
                                        || line.contains("FATAL")
                                        || line.contains("Exception")
                                    {
                                        ("ERR", term_err, term_err)
                                    } else if line.contains("WARN") {
                                        ("WRN", term_warn, term_warn)
                                    } else if line.contains("Done (")
                                        || line.contains("joined the game")
                                    {
                                        ("INF", term_info, term_info)
                                    } else {
                                        ("INF", term_muted, term_text)
                                    };

                                div()
                                    .id(("srv-log-row", idx))
                                    .w_full()
                                    .h(px(20.))
                                    .pr(px(10.))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .w(px(30.))
                                            .flex_shrink_0()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(badge_color)
                                            .child(badge),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(12.))
                                            .text_color(line_color)
                                            .truncate()
                                            .child(line.clone()),
                                    )
                            })
                            .collect()
                    },
                )
                .size_full()
                .track_scroll(&st.scroll_handle),
            )
            .into_any_element()
        });

    let cmd_input_send = st.command.clone();
    // 底部指令输入行 + 快捷指令按钮
    let command_bar = div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.))
        .child(div().flex_1().min_w(px(220.)).child(Input::new(&st.command)))
        .child(action_btn(
            page,
            cx,
            "srv-send-cmd",
            "发送指令",
            None,
            BtnVariant::Primary,
            !is_ready,
            move |p, w, cx| {
                let line = cmd_input_send.read(cx).value().trim().to_owned();
                p.send_console_command(&path_send, line, cx)?;
                set_input(&cmd_input_send, "", w, cx);
                Ok(())
            },
        ))
        .child(action_btn(
            page,
            cx,
            "srv-quick-save-all",
            "save-all",
            None,
            BtnVariant::Secondary,
            !is_ready,
            move |p, _, cx| {
                p.send_console_command(&path_save, "save-all".into(), cx)?;
                p.show_toast("已发送 save-all 保存世界", cx);
                Ok(())
            },
        ))
        .child(action_btn(
            page,
            cx,
            "srv-quick-list",
            "list",
            None,
            BtnVariant::Secondary,
            !is_ready,
            move |p, _, cx| p.send_console_command(&path_list, "list".into(), cx),
        ))
        .child(action_btn(
            page,
            cx,
            "srv-quick-stop",
            "stop",
            None,
            BtnVariant::DangerSoft,
            !is_ready,
            move |p, _, cx| p.send_console_stop(&path_stop, cx),
        ));

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .overflow_hidden()
        .child(toolbar)
        .child(terminal_box)
        .child(command_bar)
        .into_any_element()
}

// ============================================================================
// 六、实例子页 2：基础与 JVM 设置
// ============================================================================

fn settings(
    page: &ServersWorkspacePage,
    st: &SettingsSubState,
    cx: &mut Context<ServersWorkspacePage>,
    inst: &Instance,
) -> AnyElement {
    let c = page.colors(cx);
    let is_running = page
        .servers
        .read(cx)
        .live
        .get(&inst.path)
        .is_some_and(ServerLiveState::is_active);
    let current_java = st.java.read(cx).value().trim().to_string();
    let current_max = st.max.read(cx).value().trim().to_string();
    let java_options: Vec<(String, String)> = page
        .store
        .read(cx)
        .state
        .java_installations
        .iter()
        .map(|j| (j.path.display().to_string(), j.display_label()))
        .collect();

    let mut mem_presets = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.));
    for (min_mb, max_mb, label) in [
        (512, 1024, "1 GB"),
        (1024, 2048, "2 GB"),
        (1024, 4096, "4 GB"),
        (2048, 6144, "6 GB"),
        (2048, 8192, "8 GB"),
    ] {
        let is_selected = current_max == max_mb.to_string();
        let min_input = st.min.clone();
        let max_input = st.max.clone();
        mem_presets = mem_presets.child(action_btn(
            page,
            cx,
            format!("srv-mem-preset-{max_mb}"),
            label,
            None,
            if is_selected {
                BtnVariant::OutlineAccent
            } else {
                BtnVariant::Secondary
            },
            false,
            move |_, w, cx| {
                set_input(&min_input, min_mb.to_string(), w, cx);
                set_input(&max_input, max_mb.to_string(), w, cx);
                Ok(())
            },
        ));
    }

    let java_input_auto = st.java.clone();
    let mut java_list = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .child(action_btn(
            page,
            cx,
            "srv-java-auto",
            "自动匹配（跟随启动器设置）",
            None,
            if current_java.is_empty() {
                BtnVariant::OutlineAccent
            } else {
                BtnVariant::Secondary
            },
            false,
            move |_, w, cx| {
                set_input(&java_input_auto, "", w, cx);
                Ok(())
            },
        ));
    for (idx, (path_str, label)) in java_options.into_iter().enumerate() {
        let selected = current_java == path_str;
        let java_input = st.java.clone();
        java_list = java_list.child(action_btn(
            page,
            cx,
            format!("srv-java-pick-{idx}"),
            label,
            None,
            if selected {
                BtnVariant::OutlineAccent
            } else {
                BtnVariant::Secondary
            },
            false,
            move |_, w, cx| {
                set_input(&java_input, &path_str, w, cx);
                Ok(())
            },
        ));
    }

    let inst_save = inst.clone();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .when(is_running, |el| {
            el.child(
                div()
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(10.))
                    .bg(c.beak_soft)
                    .border_1()
                    .border_color(c.beak)
                    .text_size(px(12.))
                    .text_color(c.text)
                    .child("服务端正在运行中，修改名称、内存或 JVM 参数前请先停止服务器。"),
            )
        })
        .child(
            card(&c)
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child("基本信息与内存分配"),
                )
                .child(labeled_field(
                    "实例名称",
                    Some("重命名将同步修改对应子文件夹名"),
                    &st.name,
                    &c,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(160.))
                                .child(labeled_field("最小内存 -Xms (MiB)", None, &st.min, &c)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(160.))
                                .child(labeled_field("最大内存 -Xmx (MiB)", None, &st.max, &c)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(c.muted)
                                .child("推荐档位："),
                        )
                        .child(mem_presets),
                ),
        )
        .child(
            card(&c)
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child("Java 运行时"),
                )
                .child(labeled_field(
                    "Java 可执行文件路径",
                    Some("留空将优先使用启动器默认 Java，再按版本自动匹配"),
                    &st.java,
                    &c,
                ))
                .child(java_list),
        )
        .child(
            card(&c)
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child("自定义 JVM 启动参数"),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(c.muted)
                        .child("每行填写一个参数，含空格的路径可保留在同一行（无需额外引号）。"),
                )
                .child(Textarea::new(&st.args)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .child(action_btn(
                    page,
                    cx,
                    "save-server-settings",
                    "保存基础与 JVM 设置",
                    Some(IconName::Check),
                    BtnVariant::Primary,
                    is_running,
                    move |p, _, cx| p.apply_instance_settings(&inst_save, cx),
                )),
        )
        .into_any_element()
}

// ============================================================================
// 七、实例子页 3：服务器配置（server.properties + EasyTier 密码与附加端口 + 右侧概览）
// ============================================================================

fn properties_view(
    page: &ServersWorkspacePage,
    st: &PropertiesSubState,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
    inst: &Instance,
) -> AnyElement {
    let c = page.colors(cx);
    let (is_running, live_label, online_str, room_str, has_room) = {
        let srv = page.servers.read(cx);
        let live = srv.live.get(&inst.path);
        let is_running = live.is_some_and(ServerLiveState::is_active);
        let label = live.map_or("已停止", ServerLiveState::label).to_string();
        let online = live
            .and_then(|l| l.online)
            .map(|(n, max)| format!("{n} / {max}"))
            .unwrap_or_else(|| "离线 / 未探测".to_string());
        let room_opt = live.and_then(|l| l.room.as_deref());
        let room_str = room_opt
            .map(format_room_code_display)
            .unwrap_or_else(|| "未开启".to_string());
        (is_running, label, online, room_str, room_opt.is_some())
    };
    let path_save = inst.path.clone();
    let path_et_save = inst.path.clone();
    let path_open = inst.path.clone();

    // EasyTier 密码与附加端口配置卡片（无论可视化还是源码模式均可管理）
    let easytier_config_card = {
        let can_add = st.et_extra_ports.len() < MAX_EXTRA_PORTS;
        let proto = st.et_extra_port_proto;
        let extra_ports = st.et_extra_ports.clone();

        card(&c)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(c.text)
                                    .child("EasyTier 联机设置"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(c.muted)
                                    .child("设置当前服务器的联机房间密码与附加模组端口（下次开启联机生效）"),
                            ),
                    )
                    .child(action_btn(
                        page,
                        cx,
                        "prop-save-easytier-only",
                        "保存联机配置",
                        Some(IconName::Check),
                        BtnVariant::OutlineAccent,
                        false,
                        move |p, _, cx| {
                            p.save_instance_easytier_settings(&path_et_save, cx)?;
                            p.show_toast("EasyTier 联机配置已保存", cx);
                            Ok(())
                        },
                    )),
            )
            .child(labeled_field(
                "EasyTier 联机密码",
                Some("可选 · 留空公开加入"),
                &st.et_password,
                &c,
            ))
            .child(div().w_full().h(px(1.)).bg(c.border))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c.text)
                                    .child(format!(
                                        "附加模组端口（{}/{MAX_EXTRA_PORTS}）",
                                        extra_ports.len()
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(c.muted)
                                    .child("用于语音等额外端口模组（如 24454/UDP），仅向进服访客放行"),
                            ),
                    )
                    .when(can_add, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id("srv-et-proto-toggle")
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(8.))
                                        .bg(c.sidebar)
                                        .border_1()
                                        .border_color(c.border)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(c.text)
                                        .cursor_pointer()
                                        .hover(|st| st.bg(c.card_hover))
                                        .on_click(cx.listener(|p, _, _, cx| {
                                            if let ActiveServerSubPage::Properties(props) =
                                                &mut p.active_subpage
                                            {
                                                props.et_extra_port_proto =
                                                    match props.et_extra_port_proto {
                                                        ExtraPortProtocol::Udp => {
                                                            ExtraPortProtocol::Tcp
                                                        }
                                                        ExtraPortProtocol::Tcp => {
                                                            ExtraPortProtocol::Udp
                                                        }
                                                    };
                                                cx.notify();
                                            }
                                        }))
                                        .child(proto.as_str().to_uppercase()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .child(Input::new(&st.et_extra_port_input)),
                                )
                                .child(action_btn(
                                    page,
                                    cx,
                                    "srv-et-add-port",
                                    "添加端口",
                                    None,
                                    BtnVariant::Primary,
                                    false,
                                    |p, w, cx| p.add_server_extra_port(w, cx),
                                )),
                        )
                    })
                    .when(!extra_ports.is_empty(), |el| {
                        let mut tags = div().flex().flex_row().flex_wrap().gap(px(6.));
                        for (idx, spec) in extra_ports.iter().enumerate() {
                            let label = format!(
                                "{}/{}",
                                spec.service_port,
                                spec.protocol.as_str().to_uppercase()
                            );
                            tags = tags.child(
                                div()
                                    .id(("srv-et-port-tag", idx))
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(8.))
                                    .bg(c.sidebar)
                                    .border_1()
                                    .border_color(c.border)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c.text)
                                    .child(label)
                                    .child(
                                        div()
                                            .id(("srv-et-port-rm", idx))
                                            .cursor_pointer()
                                            .text_color(c.wattle)
                                            .on_click(cx.listener(move |p, _, _, cx| {
                                                if let ActiveServerSubPage::Properties(props) =
                                                    &mut p.active_subpage
                                                    && idx < props.et_extra_ports.len()
                                                {
                                                    props.et_extra_ports.remove(idx);
                                                    cx.notify();
                                                }
                                            }))
                                            .child(Icon::new(IconName::X).xsmall()),
                                    ),
                            );
                        }
                        el.child(tags)
                    }),
            )
    };

    // 左侧配置表单或源码视图
    let left_panel = if st.raw_mode {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                card(&c)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(c.text)
                                    .child("server.properties 源码编辑器"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(c.muted)
                                    .child("直接编辑原始键值对，保存后下次启动生效"),
                            ),
                    )
                    .child(Textarea::new(&st.raw)),
            )
            .child(easytier_config_card)
            .into_any_element()
    } else {
        // properties::FIELDS 顺序：
        // 0: server-port, 1: max-players, 2: online-mode, 3: gamemode, 4: difficulty, 5: motd, 6: white-list
        let port_field = &st.fields[0];
        let max_players_field = &st.fields[1];
        let online_field = &st.fields[2];
        let gamemode_field = &st.fields[3];
        let difficulty_field = &st.fields[4];
        let motd_field = &st.fields[5];
        let whitelist_field = &st.fields[6];

        let online_checked = online_field.read(cx).value().trim() == "true";
        let whitelist_checked = whitelist_field.read(cx).value().trim() == "true";
        let online_f_click = online_field.clone();
        let whitelist_f_click = whitelist_field.clone();

        let on_toggle_online = cx.listener(move |_, _, w, cx| {
            let next = if online_checked { "false" } else { "true" };
            set_input(&online_f_click, next, w, cx);
            cx.notify();
        });
        let online_switch = animated_switch_pill(
            "prop-online-mode-switch",
            online_checked,
            "正版验证",
            "离线允许",
            &c,
            window,
            cx,
            on_toggle_online,
        );

        let on_toggle_whitelist = cx.listener(move |_, _, w, cx| {
            let next = if whitelist_checked { "false" } else { "true" };
            set_input(&whitelist_f_click, next, w, cx);
            cx.notify();
        });
        let whitelist_switch = animated_switch_pill(
            "prop-whitelist-switch",
            whitelist_checked,
            "已启用",
            "已关闭",
            &c,
            window,
            cx,
            on_toggle_whitelist,
        );

        let max_p_dec = max_players_field.clone();
        let max_p_inc = max_players_field.clone();

        let choice_row = |key: &'static str,
                          field_ref: &Entity<InputState>,
                          choices: &[(&'static str, &'static str)],
                          cx: &mut Context<ServersWorkspacePage>| {
            let current = field_ref.read(cx).value().to_string();
            let mut row = div().flex().flex_row().flex_wrap().gap(px(6.));
            for &(val, title) in choices {
                let f = field_ref.clone();
                let active = current == val;
                row = row.child(action_btn(
                    page,
                    cx,
                    format!("prop-{key}-{val}"),
                    title,
                    None,
                    if active {
                        BtnVariant::Primary
                    } else {
                        BtnVariant::Secondary
                    },
                    false,
                    move |_, w, cx| {
                        set_input(&f, val, w, cx);
                        Ok(())
                    },
                ));
            }
            row
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            // 分组 1：网络与连接
            .child(
                card(&c)
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(c.text)
                            .child("网络与连接"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(12.))
                            .child(
                                div().flex_1().min_w(px(150.)).child(labeled_field(
                                    "监听端口 (server-port)",
                                    Some("默认 25565"),
                                    port_field,
                                    &c,
                                )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(180.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c.text)
                                            .child("最大玩家数 (max-players)"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(action_btn(
                                                page,
                                                cx,
                                                "prop-maxp-dec",
                                                "-",
                                                None,
                                                BtnVariant::Secondary,
                                                false,
                                                move |_, w, cx| {
                                                    let cur: u32 = max_p_dec
                                                        .read(cx)
                                                        .value()
                                                        .trim()
                                                        .parse()
                                                        .unwrap_or(20);
                                                    let next = cur.saturating_sub(1).max(1);
                                                    set_input(&max_p_dec, next.to_string(), w, cx);
                                                    Ok(())
                                                },
                                            ))
                                            .child(div().flex_1().child(Input::new(max_players_field)))
                                            .child(action_btn(
                                                page,
                                                cx,
                                                "prop-maxp-inc",
                                                "+",
                                                None,
                                                BtnVariant::Secondary,
                                                false,
                                                move |_, w, cx| {
                                                    let cur: u32 = max_p_inc
                                                        .read(cx)
                                                        .value()
                                                        .trim()
                                                        .parse()
                                                        .unwrap_or(20);
                                                    let next = cur.saturating_add(1).min(1000);
                                                    set_input(&max_p_inc, next.to_string(), w, cx);
                                                    Ok(())
                                                },
                                            )),
                                    ),
                            ),
                    )
                    .child(div().w_full().h(px(1.)).bg(c.border))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c.text)
                                            .child("正版验证 (online-mode)"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(c.muted)
                                            .child("若好友使用离线账号通过 EasyTier 联机，请关闭此项"),
                                    ),
                            )
                            .child(online_switch),
                    )
                    .child(div().w_full().h(px(1.)).bg(c.border))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c.text)
                                            .child("白名单限制 (white-list)"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(c.muted)
                                            .child("默认关闭；开启后仅白名单内玩家可进入服务器"),
                                    ),
                            )
                            .child(whitelist_switch),
                    ),
            )
            // 分组 2：EasyTier 联机安全与附加端口
            .child(easytier_config_card)
            // 分组 3：游戏规则与模式
            .child(
                card(&c)
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(c.text)
                            .child("游戏规则与模式"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c.text)
                                    .child("默认游戏模式 (gamemode)"),
                            )
                            .child(choice_row(
                                "gamemode",
                                gamemode_field,
                                &[
                                    ("survival", "生存"),
                                    ("creative", "创造"),
                                    ("adventure", "冒险"),
                                    ("spectator", "旁观"),
                                ],
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c.text)
                                    .child("游戏难度 (difficulty)"),
                            )
                            .child(choice_row(
                                "difficulty",
                                difficulty_field,
                                &[
                                    ("peaceful", "和平"),
                                    ("easy", "简单"),
                                    ("normal", "普通"),
                                    ("hard", "困难"),
                                ],
                                cx,
                            )),
                    ),
            )
            // 分组 4：服务器信息与标语
            .child(
                card(&c)
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(c.text)
                            .child("服务器信息与标语"),
                    )
                    .child(labeled_field(
                        "服务器标语 (motd)",
                        Some("显示在多人游戏列表中的欢迎语"),
                        motd_field,
                        &c,
                    )),
            )
            .into_any_element()
    };

    // 右侧「实例概览」常驻监控卡片
    let cur_port = st.fields[0].read(cx).value().to_string();
    let pw_status = if st.et_password.read(cx).value().trim().is_empty() {
        "公开（无密码）"
    } else {
        "已设密码保护"
    };
    let extra_port_summary = if st.et_extra_ports.is_empty() {
        "无".to_string()
    } else {
        st.et_extra_ports
            .iter()
            .map(|p| format!("{}/{}", p.service_port, p.protocol.as_str().to_uppercase()))
            .collect::<Vec<_>>()
            .join("、")
    };

    let metric_row = |label: &'static str, val: String, highlight: Option<Hsla>| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(div().text_size(px(12.)).text_color(c.muted).child(label))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(highlight.unwrap_or(c.text))
                    .truncate()
                    .child(val),
            )
    };

    let overview_sidebar = div()
        .w(px(248.))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            card(&c)
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child("实例概览"),
                )
                .child(metric_row(
                    "运行状态",
                    live_label,
                    Some(if is_running { c.mint } else { c.muted }),
                ))
                .child(metric_row(
                    "服务端核心",
                    format!("{} {}", inst.settings.core.display_name(), inst.settings.version),
                    None,
                ))
                .child(metric_row(
                    "内存配置",
                    format_mem_range(inst.settings.min_mb, inst.settings.max_mb),
                    None,
                ))
                .child(metric_row("在线玩家", online_str, None))
                .child(metric_row("监听端口", cur_port, None))
                .child(metric_row(
                    "EasyTier 房间码",
                    room_str,
                    has_room.then_some(c.beak),
                ))
                .child(metric_row("联机访问", pw_status.to_string(), None))
                .child(metric_row("附加端口", extra_port_summary, None))
                .child(div().w_full().h(px(1.)).bg(c.border))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(action_btn(
                            page,
                            cx,
                            "overview-to-console",
                            "前往实时控制台",
                            Some(IconName::SquareTerminal),
                            BtnVariant::Secondary,
                            false,
                            |p, w, cx| {
                                p.navigate_server(Page::Console, w, cx);
                                Ok(())
                            },
                        ))
                        .child(action_btn(
                            page,
                            cx,
                            "overview-open-dir",
                            "打开实例目录",
                            Some(IconName::FolderOpen),
                            BtnVariant::Secondary,
                            false,
                            move |p, _, cx| {
                                p.open_path_in_explorer(&path_open, cx);
                                Ok(())
                            },
                        )),
                ),
        );

    // 底部固定操作栏
    let footer_bar = div()
        .flex_shrink_0()
        .pt(px(10.))
        .border_t_1()
        .border_color(c.border)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(action_btn(
                    page,
                    cx,
                    "prop-save-btn",
                    "保存全部配置（下次启动生效）",
                    Some(IconName::Check),
                    BtnVariant::Primary,
                    is_running,
                    move |p, w, cx| {
                        ensure!(
                            !p.servers
                                .read(cx)
                                .live
                                .get(&path_save)
                                .is_some_and(ServerLiveState::is_active),
                            "请先停止服务器再保存 server.properties（EasyTier 配置可点击上方按钮单独保存）"
                        );
                        p.save_instance_easytier_settings(&path_save, cx)?;
                        let (source, raw_mode, raw_entity, raw_text, field_vals) = {
                            let ActiveServerSubPage::Properties(props) = &p.active_subpage else {
                                return Ok(());
                            };
                            (
                                props.source.clone(),
                                props.raw_mode,
                                props.raw.clone(),
                                props.raw.read(cx).value().to_string(),
                                props
                                    .fields
                                    .iter()
                                    .map(|f| f.read(cx).value().to_string())
                                    .collect::<Vec<_>>(),
                            )
                        };
                        ensure!(
                            properties::read(&path_save)? == source,
                            "文件已被外部修改，请重新进入管理页读取最新内容"
                        );
                        let text = if raw_mode {
                            raw_text
                        } else {
                            properties::update(&raw_text, &field_vals)?
                        };
                        server::atomic_write(&path_save.join("server.properties"), &text)?;
                        raw_entity.update(cx, |input, cx| input.set_value(text.clone(), w, cx));
                        if let ActiveServerSubPage::Properties(props) = &mut p.active_subpage {
                            props.source = text.clone();
                        }
                        let new_port = properties::value(&text, "server-port")
                            .unwrap_or_else(|| "25565".to_string());
                        p.servers.update(cx, |srv, cx| {
                            srv.update_cached_port(path_save.clone(), new_port, cx);
                        });
                        p.show_toast("服务器与联机配置已全部保存", cx);
                        Ok(())
                    },
                ))
                .child(action_btn(
                    page,
                    cx,
                    "prop-reset-default",
                    "恢复默认",
                    Some(IconName::RefreshCw),
                    BtnVariant::Secondary,
                    false,
                    |p, w, cx| {
                        let (fields, raw_mode, raw_entity) = {
                            let ActiveServerSubPage::Properties(props) = &p.active_subpage else {
                                return Ok(());
                            };
                            (props.fields.clone(), props.raw_mode, props.raw.clone())
                        };
                        for (f, (_, _, default_val)) in fields.iter().zip(properties::FIELDS) {
                            set_input(f, default_val, w, cx);
                        }
                        if raw_mode {
                            let vals: Vec<String> = properties::FIELDS
                                .iter()
                                .map(|(_, _, d)| (*d).to_string())
                                .collect();
                            let raw = raw_entity.read(cx).value().to_string();
                            let updated = properties::update(&raw, &vals)?;
                            raw_entity.update(cx, |input, cx| input.set_value(updated, w, cx));
                        }
                        p.show_toast("已恢复表单默认值（尚未保存）", cx);
                        Ok(())
                    },
                )),
        )
        .child(action_btn(
            page,
            cx,
            "prop-toggle-raw",
            if st.raw_mode {
                "返回可视化配置"
            } else {
                "</> 切换到源码视图"
            },
            None,
            BtnVariant::Secondary,
            false,
            |p, w, cx| {
                let (raw_mode, fields, raw_entity) = {
                    let ActiveServerSubPage::Properties(props) = &p.active_subpage else {
                        return Ok(());
                    };
                    (props.raw_mode, props.fields.clone(), props.raw.clone())
                };
                if raw_mode {
                    let raw_text = raw_entity.read(cx).value().to_string();
                    for (f, v) in fields.iter().zip(properties::values(&raw_text)) {
                        set_input(f, v, w, cx);
                    }
                } else {
                    let vals = fields
                        .iter()
                        .map(|f| f.read(cx).value().to_string())
                        .collect::<Vec<_>>();
                    let raw = raw_entity.read(cx).value().to_string();
                    let raw = if properties::values(&raw) == vals {
                        raw
                    } else {
                        properties::update(&raw, &vals)?
                    };
                    raw_entity.update(cx, |input, cx| input.set_value(raw, w, cx));
                }
                if let ActiveServerSubPage::Properties(props) = &mut p.active_subpage {
                    props.raw_mode = !props.raw_mode;
                }
                Ok(())
            },
        ));

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .overflow_hidden()
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .flex()
                .flex_row()
                .gap(px(14.))
                .overflow_hidden()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .child(smooth_scroll_y(
                            ("server-props-left-scroll", st.sub_id),
                            &st.scroll_handle,
                            left_panel,
                        )),
                )
                .child(overview_sidebar),
        )
        .child(footer_bar)
        .into_any_element()
}

// ============================================================================
// 八、实例子页 4：模组 / 插件与存档管理（目录按需显示 + 模组与插件卡片分离）
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn render_extension_card(
    page: &ServersWorkspacePage,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
    title: &'static str,
    dir_hint: &'static str,
    badge_text: &'static str,
    badge_fg: Hsla,
    badge_bg: Hsla,
    id_prefix: &'static str,
    entries: &[ServerJarEntry],
) -> AnyElement {
    let c = page.colors(cx);
    let enabled_count = entries.iter().filter(|e| e.enabled).count();
    let total_count = entries.len();

    let body: AnyElement = if entries.is_empty() {
        div()
            .py(px(22.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(5.))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c.text)
                    .child(format!("{dir_hint} 目录下暂无 .jar 文件")),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(c.muted)
                    .child(format!(
                        "可点击上方按钮打开 {dir_hint} 目录拖入文件，再点击刷新即可管理。"
                    )),
            )
            .into_any_element()
    } else {
        let mut list = div().flex().flex_col().gap(px(8.));
        for (idx, entry) in entries.iter().enumerate() {
            let entry_toggle = entry.clone();
            let on_toggle = cx.listener(move |p, _, _, cx| {
                if let Err(e) = p.toggle_server_jar(&entry_toggle, cx) {
                    p.set_server_error(format!("{e:#}"), cx);
                }
                cx.notify();
            });
            let switch = animated_switch_pill(
                SharedString::from(format!("{id_prefix}-toggle-{idx}")),
                entry.enabled,
                "已启用",
                "已禁用",
                &c,
                window,
                cx,
                on_toggle,
            );
            list = list.child(
                div()
                    .w_full()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(11.))
                    .bg(c.sidebar)
                    .border_1()
                    .border_color(c.border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(badge_bg)
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(badge_fg)
                                    .child(badge_text),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if entry.enabled { c.text } else { c.muted })
                                    .truncate()
                                    .child(entry.display_name.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.))
                                    .text_color(c.muted)
                                    .child(format_file_size(entry.size_bytes)),
                            ),
                    )
                    .child(switch),
            );
        }
        list.into_any_element()
    };

    card(&c)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(c.text)
                                .child(title),
                        )
                        .child(
                            div()
                                .px(px(7.))
                                .py(px(2.))
                                .rounded(px(999.))
                                .bg(c.accent_soft)
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c.text)
                                .child(format!("{enabled_count} / {total_count} 已启用")),
                        ),
                )
                .child(action_btn(
                    page,
                    cx,
                    format!("{id_prefix}-refresh"),
                    "刷新",
                    Some(IconName::RefreshCw),
                    BtnVariant::Secondary,
                    false,
                    |p, _, cx| {
                        p.refresh_selected_jars(cx);
                        Ok(())
                    },
                )),
        )
        .child(body)
        .into_any_element()
}

fn files(
    page: &ServersWorkspacePage,
    st: &FilesSubState,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
    inst: &Instance,
) -> AnyElement {
    let c = page.colors(cx);
    let flags = st.dir_flags;
    let world_name = st.world_name.clone();

    // 仅展示实际存在的目录快捷入口按钮
    let mut dir_entries: Vec<(&'static str, &'static str, String)> = Vec::new();
    if flags.has_mods {
        dir_entries.push(("open-mods-dir", "打开 mods 目录", "mods".to_string()));
    }
    if flags.has_plugins {
        dir_entries.push(("open-plugins-dir", "打开 plugins 目录", "plugins".to_string()));
    }
    if flags.has_world {
        dir_entries.push(("open-world-dir", "打开世界存档目录", world_name.clone()));
    }
    dir_entries.push(("open-root-dir", "打开实例根目录", String::new()));

    let mut dir_buttons = div().flex().flex_row().flex_wrap().gap(px(8.));
    for (id, label, sub_dir) in dir_entries {
        let target = if sub_dir.is_empty() {
            inst.path.clone()
        } else {
            inst.path.join(&sub_dir)
        };
        dir_buttons = dir_buttons.child(action_btn(
            page,
            cx,
            id,
            label,
            Some(IconName::FolderOpen),
            BtnVariant::Secondary,
            false,
            move |p, _, cx| {
                if !sub_dir.is_empty() {
                    server::validate_name(&sub_dir)?;
                }
                p.open_path_in_explorer(&target, cx);
                Ok(())
            },
        ));
    }

    let mut root = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            card(&c)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(c.text)
                                .child("目录快捷入口"),
                        )
                        .child(action_btn(
                            page,
                            cx,
                            "srv-rescan-dirs",
                            "重新扫描目录",
                            Some(IconName::RefreshCw),
                            BtnVariant::Secondary,
                            false,
                            |p, _, cx| {
                                p.refresh_selected_jars(cx);
                                Ok(())
                            },
                        )),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(c.muted)
                        .child(format!(
                            "仅展示实例中已创建的目录入口（配置存档名：{world_name}）"
                        )),
                )
                .child(dir_buttons),
        );

    if flags.has_mods {
        root = root.child(render_extension_card(
            page,
            window,
            cx,
            "已安装的模组",
            "mods/",
            "模组",
            c.core_fabric,
            c.core_fabric_soft,
            "srv-mods",
            &st.mod_files,
        ));
    }
    if flags.has_plugins {
        root = root.child(render_extension_card(
            page,
            window,
            cx,
            "已安装的插件",
            "plugins/",
            "插件",
            c.core_paper,
            c.core_paper_soft,
            "srv-plugins",
            &st.plugin_files,
        ));
    }
    if !flags.has_mods && !flags.has_plugins {
        root = root.child(
            card(&c)
                .items_center()
                .py(px(32.))
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c.text)
                        .child("当前服务器尚未生成 mods 或 plugins 目录"),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(c.muted)
                        .child("请先启动一次服务端自动初始化目录结构，或在实例根目录手动创建后点击「重新扫描目录」。"),
                ),
        );
    }

    root.into_any_element()
}

// ============================================================================
// 九、实例子页 5：联机与房间码（对齐 views/multiplayer.rs 风格）
// ============================================================================

fn room(
    page: &ServersWorkspacePage,
    cx: &mut Context<ServersWorkspacePage>,
    inst: &Instance,
) -> AnyElement {
    let c = page.colors(cx);
    let (is_ready, is_connecting, room_info, room_error) = {
        let srv = page.servers.read(cx);
        let live = srv.live.get(&inst.path);
        let ready = live.is_some_and(|l| l.ready && !l.stopping && l.is_active());
        let connecting = live.is_some_and(|l| l.connecting);
        let room_info = live.and_then(|l| l.room.clone()).map(|code| {
            let copied = srv.is_code_recently_copied(&code);
            (code, copied)
        });
        let room_error = live.and_then(|l| l.room_error.clone());
        (ready, connecting, room_info, room_error)
    };

    let path_share = inst.path.clone();
    let path_unshare = inst.path.clone();
    let name_share = inst.name.clone();

    let status_panel: AnyElement = if is_ready {
        if is_connecting {
            div()
                .w_full()
                .p(px(16.))
                .rounded(px(12.))
                .bg(c.sidebar)
                .border_1()
                .border_color(c.border)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .child(loading_spinner(c.beak))
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c.text)
                                .child("EasyTier 正在更新联机状态，请稍候..."),
                        ),
                )
                .child(action_btn(
                    page,
                    cx,
                    "room-cancel-btn",
                    "取消联机",
                    None,
                    BtnVariant::Secondary,
                    false,
                    move |p, _, cx| p.unshare_server_instance(&path_unshare, cx),
                ))
                .into_any_element()
        } else if let Some((code, copied)) = room_info {
            let display_code = format_room_code_display(&code);
            let code_copy = code.clone();
            div()
                .w_full()
                .p(px(16.))
                .rounded(px(12.))
                .bg(c.sidebar)
                .border_1()
                .border_color(c.beak)
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(c.muted)
                                .child("EasyTier 联机房间码（分享给好友加入）"),
                        )
                        .child(
                            div()
                                .text_size(px(28.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(c.text)
                                .child(display_code),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(action_btn(
                            page,
                            cx,
                            "room-copy-code",
                            if copied { "已复制 ✓" } else { "复制房间码" },
                            Some(if copied {
                                IconName::Check
                            } else {
                                IconName::Copy
                            }),
                            if copied {
                                BtnVariant::MintSoft
                            } else {
                                BtnVariant::Primary
                            },
                            false,
                            move |p, _, cx| {
                                p.copy_room_code_with_feedback(&code_copy, cx);
                                Ok(())
                            },
                        ))
                        .child(action_btn(
                            page,
                            cx,
                            "room-close-btn",
                            "关闭联机",
                            None,
                            BtnVariant::DangerSoft,
                            false,
                            move |p, _, cx| p.unshare_server_instance(&path_unshare, cx),
                        )),
                )
                .into_any_element()
        } else {
            div()
                .w_full()
                .p(px(16.))
                .rounded(px(12.))
                .bg(c.sidebar)
                .border_1()
                .border_color(c.border)
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c.text)
                                .child("服务器已就绪，尚未开启远程联机"),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(c.muted)
                                .child("开启后将通过 EasyTier P2P 隧道生成 6 位房间码，自动应用已配置的密码与附加端口。"),
                        ),
                )
                .child(action_btn(
                    page,
                    cx,
                    "room-start-share",
                    "开启联机 / 生成房间码",
                    Some(IconName::Zap),
                    BtnVariant::Primary,
                    false,
                    move |p, _, cx| p.share_server_instance(&path_share, name_share.clone(), cx),
                ))
                .into_any_element()
        }
    } else {
        div()
            .w_full()
            .p(px(16.))
            .rounded(px(12.))
            .bg(c.sidebar)
            .border_1()
            .border_color(c.border)
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(c.muted)
                    .child("请先启动服务器并等待控制台输出 Done 就绪后，再开启 EasyTier 房间码联机。"),
            )
            .child(action_btn(
                page,
                cx,
                "room-goto-console",
                "前往控制台",
                Some(IconName::SquareTerminal),
                BtnVariant::Primary,
                false,
                |p, w, cx| {
                    p.navigate_server(Page::Console, w, cx);
                    Ok(())
                },
            ))
            .into_any_element()
    };

    let pw_hint = if inst
        .settings
        .easytier_password
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        "未设置密码（公开加入）"
    } else {
        "已开启密码保护"
    };
    let ports_hint = if inst.settings.easytier_extra_ports.is_empty() {
        "仅放行游戏主端口".to_string()
    } else {
        let list = inst
            .settings
            .easytier_extra_ports
            .iter()
            .map(|p| format!("{}/{}", p.service_port, p.protocol.as_str().to_uppercase()))
            .collect::<Vec<_>>()
            .join("、");
        format!("附加模组端口：{list}")
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            card(&c)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(c.text)
                                .child("EasyTier P2P 联机"),
                        )
                        .child(
                            div()
                                .px(px(9.))
                                .py(px(3.))
                                .rounded(px(999.))
                                .bg(c.mint_soft)
                                .border_1()
                                .border_color(c.mint.opacity(0.45))
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c.mint)
                                .child("纯 P2P 零中继"),
                        ),
                )
                .child(status_panel)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(c.muted)
                                .child(format!("当前联机策略：{pw_hint} · {ports_hint}")),
                        )
                        .child(action_btn(
                            page,
                            cx,
                            "room-goto-et-config",
                            "修改密码与附加端口",
                            Some(IconName::Settings),
                            BtnVariant::Secondary,
                            false,
                            |p, w, cx| {
                                p.navigate_server(Page::Properties, w, cx);
                                Ok(())
                            },
                        )),
                )
                .when_some(room_error, |el, err| {
                    el.child(
                        div()
                            .px(px(12.))
                            .py(px(8.))
                            .rounded(px(9.))
                            .bg(c.wattle_soft)
                            .border_1()
                            .border_color(c.wattle)
                            .text_size(px(12.))
                            .text_color(c.wattle)
                            .child(err),
                    )
                }),
        )
        .child(
            card(&c)
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child("好友加入指引"),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .text_size(px(12.))
                        .text_color(c.muted)
                        .child("1. 复制上方 6 位房间码并发送给好友（若设置了密码请一并告知）。")
                        .child("2. 好友在 Hatchy「游玩 → 联机 → 加入房间」中输入房间码。")
                        .child("3. 加入成功后，好友在游戏多人列表中使用页面提供的 127.0.0.1 端口直连即可。")
                        .child("4. 关闭联机仅停止远程共享，本机服务端会继续运行；停止服务器将自动注销房间。"),
                ),
        )
        .into_any_element()
}

// ============================================================================
// 十、页面 3：「新建服务器」多步向导（与普通启动器下载中心流程保持一致）
// ============================================================================

fn format_byte_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let val = bytes as f64;
    if val >= MB {
        format!("{:.1} MB", val / MB)
    } else if val >= KB {
        format!("{:.0} KB", val / KB)
    } else {
        format!("{bytes} B")
    }
}

fn creation(
    page: &ServersWorkspacePage,
    st: &CreateSubState,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
) -> AnyElement {
    let c = page.colors(cx);
    let (installing, installing_meta, install_progress) = {
        let srv = page.servers.read(cx);
        (
            srv.is_installing(),
            srv.installing_meta.clone(),
            srv.install_progress.clone(),
        )
    };
    let mirror_name = page.store.read(cx).server_mirror().name();

    if installing {
        let (
            title_text,
            stage_text,
            percent,
            downloaded_bytes,
            total_bytes,
            speed_bps,
            is_paused,
            is_cancelling,
            can_pause,
        ) = if let Some(prog) = &install_progress {
            let title = if prog.cancelling {
                format!("正在取消「{}」的下载安装...", prog.name)
            } else if prog.paused && prog.can_pause {
                format!("已暂停下载「{}」", prog.name)
            } else {
                format!("正在下载并安装「{}」", prog.name)
            };
            (
                title,
                prog.stage.clone(),
                prog.percent,
                prog.downloaded_bytes,
                prog.total_bytes,
                prog.speed_bps,
                prog.paused && prog.can_pause,
                prog.cancelling,
                prog.can_pause,
            )
        } else {
            let title = match &installing_meta {
                Some(meta) => format!("正在下载并安装「{}」", meta.name),
                None => "正在下载并安装服务端核心".to_string(),
            };
            (
                title,
                "正在准备下载安装环境...".to_string(),
                0,
                0,
                None,
                0,
                false,
                false,
                true,
            )
        };

        let bar_ratio = animated_ratio(
            ("srv-install-progress-bar", st.sub_id),
            (percent as f32) / 100.0,
            window,
            cx,
        );
        let status_badge_label = if is_cancelling {
            "取消中"
        } else if is_paused {
            "已暂停"
        } else {
            "进行中"
        };
        let status_badge_bg = if is_cancelling {
            c.wattle_soft
        } else if is_paused {
            c.beak_soft
        } else {
            c.mint_soft
        };
        let status_badge_fg = if is_cancelling {
            c.wattle
        } else if is_paused {
            c.beak
        } else {
            c.mint
        };
        let bytes_label = match (downloaded_bytes, total_bytes) {
            (dl, Some(total)) if total > 0 => {
                format!("{} / {}", format_byte_size(dl), format_byte_size(total))
            }
            (dl, _) if dl > 0 => format!("已下载 {}", format_byte_size(dl)),
            _ => String::new(),
        };
        let speed_label = if is_paused || is_cancelling || speed_bps == 0 {
            String::new()
        } else {
            format_speed(speed_bps)
        };

        return div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(
                div()
                    .text_size(px(19.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(c.text)
                    .child("新建服务器 · 下载安装进度"),
            )
            .child(
                card(&c)
                    .gap(px(14.))
                    // 顶部：标题、核心徽章、下载源与状态胶囊
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(if is_paused {
                                        div()
                                            .w(px(10.))
                                            .h(px(10.))
                                            .rounded(px(999.))
                                            .bg(c.beak)
                                            .into_any_element()
                                    } else {
                                        loading_spinner(if is_cancelling { c.wattle } else { c.beak })
                                    })
                                    .child(
                                        div()
                                            .text_size(px(15.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(c.text)
                                            .child(title_text),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.))
                                    .when_some(installing_meta, |el, meta| {
                                        el.child(core_badge(
                                            meta.core,
                                            &meta.mc_version,
                                            meta.loader_version.as_deref(),
                                            &c,
                                        ))
                                    })
                                    .child(
                                        div()
                                            .px(px(8.))
                                            .py(px(2.))
                                            .rounded(px(999.))
                                            .bg(c.sidebar)
                                            .border_1()
                                            .border_color(c.border)
                                            .text_size(px(11.))
                                            .text_color(c.muted)
                                            .child(mirror_name),
                                    )
                                    .child(
                                        div()
                                            .px(px(9.))
                                            .py(px(2.))
                                            .rounded(px(999.))
                                            .bg(status_badge_bg)
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(status_badge_fg)
                                            .child(status_badge_label),
                                    ),
                            ),
                    )
                    // 中部：平滑进度条 + 阶段、体积、速率与百分比
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .child(
                                div()
                                    .w_full()
                                    .h(px(10.))
                                    .rounded(px(999.))
                                    .bg(c.sidebar)
                                    .border_1()
                                    .border_color(c.border)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(bar_ratio.clamp(0.0, 1.0)))
                                            .rounded(px(999.))
                                            .bg(if is_cancelling {
                                                c.wattle
                                            } else if is_paused {
                                                c.beak
                                            } else {
                                                c.accent
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(180.))
                                            .text_size(px(12.5))
                                            .text_color(c.text)
                                            .truncate()
                                            .child(stage_text),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(10.))
                                            .when(!bytes_label.is_empty(), |el| {
                                                el.child(
                                                    div()
                                                        .text_size(px(12.))
                                                        .text_color(c.muted)
                                                        .child(bytes_label),
                                                )
                                            })
                                            .when(!speed_label.is_empty(), |el| {
                                                el.child(
                                                    div()
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(c.beak)
                                                        .child(speed_label),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(c.text)
                                                    .child(format!("{percent}%")),
                                            ),
                                    ),
                            ),
                    )
                    // 底部：后台提示与暂停/继续、取消操作按钮
                    .child(
                        div()
                            .pt(px(10.))
                            .border_t_1()
                            .border_color(c.border)
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(220.))
                                    .text_size(px(12.))
                                    .text_color(c.muted)
                                    .child(if !can_pause && !is_cancelling {
                                        "安装器执行或校验收尾阶段暂不支持暂停，如需中止可直接点击右侧取消；切页时可在标题栏胶囊查看进度。"
                                    } else {
                                        "安装完成后会自动写入 eula=true 并刷新列表；切换到其他页面时，可在顶部标题栏胶囊实时查看状态。"
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(action_btn(
                                        page,
                                        cx,
                                        "srv-install-toggle-pause",
                                        if is_paused {
                                            "继续下载"
                                        } else if !can_pause {
                                            "当前阶段不支持暂停"
                                        } else {
                                            "暂停下载"
                                        },
                                        None,
                                        if is_paused {
                                            BtnVariant::Primary
                                        } else {
                                            BtnVariant::Secondary
                                        },
                                        is_cancelling || (!is_paused && !can_pause),
                                        |p, _, cx| {
                                            p.servers.update(cx, |srv, cx| {
                                                srv.toggle_pause_install(cx);
                                            });
                                            Ok(())
                                        },
                                    ))
                                    .child(action_btn(
                                        page,
                                        cx,
                                        "srv-install-cancel",
                                        if is_cancelling {
                                            "取消中..."
                                        } else if !can_pause {
                                            "取消安装"
                                        } else {
                                            "取消下载"
                                        },
                                        Some(IconName::X),
                                        BtnVariant::DangerSoft,
                                        is_cancelling,
                                        |p, _, cx| {
                                            p.servers.update(cx, |srv, cx| {
                                                srv.cancel_install(cx);
                                            });
                                            Ok(())
                                        },
                                    )),
                            ),
                    ),
            )
            .into_any_element();
    }

    let step_idx = st.step as usize;
    let step_badge = |num: &'static str, title: &'static str, idx: usize| {
        let active = step_idx == idx;
        let done = step_idx > idx;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.))
            .child(
                div()
                    .w(px(22.))
                    .h(px(22.))
                    .rounded(px(999.))
                    .bg(if done {
                        c.mint
                    } else if active {
                        c.accent
                    } else {
                        c.sidebar
                    })
                    .border_1()
                    .border_color(if done {
                        c.mint
                    } else if active {
                        c.accent
                    } else {
                        c.border
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(if done {
                        c.surface_white
                    } else if active {
                        c.accent_fg
                    } else {
                        c.muted
                    })
                    .child(if done { "✓" } else { num }),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(if active {
                        FontWeight::BOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active || done { c.text } else { c.muted })
                    .child(title),
            )
    };

    let header = div()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(19.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child("新建服务器"),
                )
                .when(
                    !st.mc_version.is_empty() && st.step != CreateStep::SelectMcVersion,
                    |el| {
                        el.child(
                            div()
                                .px(px(10.))
                                .py(px(3.))
                                .rounded(px(999.))
                                .bg(c.accent_soft)
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(c.text)
                                .child(format!("目标版本 MC {}", st.mc_version)),
                        )
                    },
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(10.))
                .child(step_badge("1", "选择游戏版本", 0))
                .child(div().w(px(18.)).h(px(1.)).bg(c.border))
                .child(step_badge("2", "选择服务端核心与版本", 1))
                .child(div().w(px(18.)).h(px(1.)).bg(c.border))
                .child(step_badge("3", "内存分配与 EULA 安装", 2)),
        );

    let step_content = match st.step {
        CreateStep::SelectMcVersion => creation_step_select_version(page, st, window, cx),
        CreateStep::SelectCoreAndBuild => creation_step_select_core(page, st, window, cx),
        CreateStep::ConfirmAndInstall => smooth_scroll_y(
            ("srv-create-step3-scroll", st.sub_id),
            &st.step3_scroll_handle,
            creation_step_confirm(page, st, cx),
        )
        .into_any_element(),
    };

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .overflow_hidden()
        .child(header)
        .child(div().flex_1().min_h(px(0.)).w_full().child(step_content))
        .into_any_element()
}

/// 新建向导 Step 1：筛选并选择目标 Minecraft 游戏版本（对齐下载中心 Step 1）。
fn creation_step_select_version(
    page: &ServersWorkspacePage,
    st: &CreateSubState,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
) -> AnyElement {
    let c = page.colors(cx);
    let filtered = page.filtered_create_mc_versions(st, cx);
    let total_count = filtered.len();
    let (manifest_loading, manifest_error) = {
        let dl = page.download.read(cx);
        (dl.manifest_loading, dl.manifest_error.clone())
    };

    let active_filter_idx: usize = match st.ver_filter {
        VersionFilter::Release => 0,
        VersionFilter::Snapshot => 1,
        VersionFilter::All => 2,
    };
    let filter_items = [
        ("srv-ver-filter-release", "正式版", 64.0, VersionFilter::Release),
        ("srv-ver-filter-snapshot", "快照版", 64.0, VersionFilter::Snapshot),
        ("srv-ver-filter-all", "全部", 52.0, VersionFilter::All),
    ]
    .into_iter()
    .map(|(id, label, width_px, target)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |p, _, _, cx| {
            if let ActiveServerSubPage::Create(cs) = &mut p.active_subpage {
                cs.ver_filter = target;
                cs.ver_scroll_epoch = cs.ver_scroll_epoch.wrapping_add(1);
                cx.notify();
            }
        })),
    })
    .collect();
    let filter_bar = sliding_segmented_bar(
        "srv-create-ver-filter-seg",
        active_filter_idx,
        filter_items,
        SegmentedStyle {
            pad_px: 3.0,
            gap_px: 3.0,
            item_height_px: 26.0,
            text_size_px: 12.0,
            outer_radius_px: 10.0,
            pill_radius_px: 7.5,
            track_bg: c.card,
            border_color: c.border,
            pill_bg: c.accent,
            active_text: c.accent_fg,
            inactive_text: c.muted,
            hover_text: c.text,
        },
        window,
        cx,
    );

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(filter_bar)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div().w(px(210.)).child(
                                Input::new(&st.ver_search)
                                    .h(px(32.))
                                    .text_size(px(12.5)),
                            ),
                        )
                        .child(action_btn(
                            page,
                            cx,
                            "srv-create-refresh-manifest",
                            "刷新清单",
                            Some(IconName::RefreshCw),
                            BtnVariant::Secondary,
                            manifest_loading,
                            |p, _, cx| {
                                p.refresh_version_manifest(cx);
                                Ok(())
                            },
                        )),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .p(px(10.))
                .rounded(px(14.))
                .bg(c.card)
                .border_1()
                .border_color(c.border)
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(if manifest_loading {
                    div()
                        .size_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .text_size(px(13.))
                        .text_color(c.muted)
                        .child(loading_spinner(c.accent))
                        .child("正在拉取 Minecraft 版本清单...")
                        .into_any_element()
                } else if let Some(err) = manifest_error {
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(c.wattle)
                                .child(format!("拉取版本清单失败：{err}")),
                        )
                        .child(action_btn(
                            page,
                            cx,
                            "srv-create-retry-manifest",
                            "重试拉取",
                            Some(IconName::RefreshCw),
                            BtnVariant::Primary,
                            false,
                            |p, _, cx| {
                                p.refresh_version_manifest(cx);
                                Ok(())
                            },
                        ))
                        .into_any_element()
                } else if total_count == 0 {
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.))
                        .text_color(c.muted)
                        .child("没有匹配的游戏版本，请调整搜索关键词或切换筛选类型")
                        .into_any_element()
                } else {
                    let entity = cx.entity().clone();
                    let scroll_handle = st.ver_scroll_handle.clone();
                    smooth_uniform_list_wrap_with_reset(
                        ("srv-create-ver-list-wrap", st.sub_id),
                        &scroll_handle,
                        st.ver_scroll_epoch,
                        uniform_list(
                            ("srv-create-ver-vlist", st.sub_id),
                            total_count,
                            move |range, _, _| {
                                range
                                    .map(|idx| {
                                        let v = &filtered[idx];
                                        let ver_id = v.id.clone();
                                        let ver_id_click = ver_id.clone();
                                        let (tag_text, tag_bg, tag_fg) = match v.version_type {
                                            VersionType::Release => {
                                                ("正式版", c.mint_soft, c.mint)
                                            }
                                            VersionType::Snapshot => {
                                                ("快照版", c.accent_soft, c.beak)
                                            }
                                            _ => ("远古版", c.sidebar, c.muted),
                                        };
                                        let date_str =
                                            v.release_time.get(..10).unwrap_or("").to_string();
                                        let entity_click = entity.clone();

                                        div()
                                            .id(("srv-mc-ver-row", idx))
                                            .w_full()
                                            .h(px(50.))
                                            .pr(px(10.))
                                            .pb(px(6.))
                                            .child(
                                                div()
                                                    .id(("srv-mc-ver-card", idx))
                                                    .w_full()
                                                    .h_full()
                                                    .px(px(12.))
                                                    .rounded(px(10.))
                                                    .bg(c.sidebar)
                                                    .border_1()
                                                    .border_color(c.border)
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap(px(10.))
                                                    .cursor_pointer()
                                                    .hover(|st| st.bg(c.card_hover))
                                                    .on_click(move |_, _, cx| {
                                                        let vid = ver_id_click.clone();
                                                        entity_click.update(cx, |this, cx| {
                                                            this.select_create_mc_version(vid, cx);
                                                        });
                                                    })
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap(px(10.))
                                                            .child(
                                                                div()
                                                                    .text_size(px(13.5))
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .text_color(c.text)
                                                                    .child(format!(
                                                                        "Minecraft {ver_id}"
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
                                                                    .px(px(7.))
                                                                    .py(px(2.))
                                                                    .rounded(px(6.))
                                                                    .bg(tag_bg)
                                                                    .text_size(px(10.5))
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(tag_fg)
                                                                    .child(tag_text),
                                                            )
                                                            .when(!date_str.is_empty(), |el| {
                                                                el.child(
                                                                    div()
                                                                        .text_size(px(11.))
                                                                        .text_color(c.muted)
                                                                        .child(date_str),
                                                                )
                                                            }),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(11.))
                                                            .py(px(4.))
                                                            .rounded(px(8.))
                                                            .bg(c.accent_soft)
                                                            .text_size(px(12.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(c.text)
                                                            .child("选择 ›"),
                                                    ),
                                            )
                                    })
                                    .collect()
                            },
                        )
                        .track_scroll(&scroll_handle)
                        .size_full(),
                    )
                    .into_any_element()
                }),
        )
        .into_any_element()
}

/// 新建向导 Step 2：按「插件服 / 模组服 / 其他」互斥手风琴抽屉选择服务端核心，为下方版本列表留出充足高度。
fn creation_step_select_core(
    page: &ServersWorkspacePage,
    st: &CreateSubState,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
) -> AnyElement {
    let c = page.colors(cx);
    let mc_ver = st.mc_version.clone();
    let current_core = st.core;
    let expanded_cat = st.expanded_core_category;
    let selected_build = st.selected_core_version.clone();
    let mirror_name = page.store.read(cx).server_mirror().name();
    let (core_ver_loading, core_ver_error, core_versions) = {
        let srv = page.servers.read(cx);
        if srv.core_ver_mc == mc_ver && srv.core_ver_core == current_core {
            (
                srv.core_ver_loading,
                srv.core_ver_error.clone(),
                srv.core_versions.clone(),
            )
        } else {
            (false, None, Vec::new())
        }
    };
    let can_next = !core_ver_loading && selected_build.is_some();

    // 互斥手风琴抽屉（插件服 / 模组服 / 其他）：同一时间仅展开一个分组，释放下方版本列表高度
    let mut accordions = div().flex().flex_col().gap(px(6.));
    for (cat_idx, (cat, desc)) in [
        (CoreCategory::Plugin, "支持 Bukkit / Spigot / Paper 插件生态"),
        (CoreCategory::Mod, "支持各类客户端/服务端模组生态（跟随全局下载源）"),
        (CoreCategory::Other, "官方原版等其他服务端核心"),
    ]
    .into_iter()
    .enumerate()
    {
        let cores = Core::selectable_by_category(cat);
        let is_open = expanded_cat == cat;
        let has_selected_core = current_core.category() == cat;
        let (sel_fg, sel_bg) = core_colors(current_core, &c);

        let chevron = animated_chevron(
            ("create-core-cat-chevron", st.sub_id.wrapping_mul(8) + cat_idx as u64),
            IconName::ChevronRight,
            is_open,
            0.25,
            if is_open { c.text } else { c.muted },
            window,
            cx,
        );

        let header = div()
            .id(("create-core-cat-header", cat_idx))
            .w_full()
            .px(px(10.))
            .py(px(7.))
            .rounded(px(9.))
            .bg(if is_open { c.accent_soft } else { c.sidebar })
            .border_1()
            .border_color(if is_open { c.accent } else { c.border })
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .cursor_pointer()
            .hover(|s| s.bg(c.card_hover))
            .on_click(cx.listener(move |p, _, _, cx| {
                if let ActiveServerSubPage::Create(cs) = &mut p.active_subpage {
                    cs.expanded_core_category = cat;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.))
                    .child(chevron)
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(c.text)
                            .child(cat.display_name()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(c.muted)
                            .truncate()
                            .child(desc),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .when(has_selected_core, |el| {
                        el.child(
                            div()
                                .px(px(7.))
                                .py(px(1.5))
                                .rounded(px(999.))
                                .bg(sel_bg)
                                .border_1()
                                .border_color(sel_fg.opacity(0.6))
                                .text_size(px(10.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(sel_fg)
                                .child(format!("已选 {}", current_core.display_name())),
                        )
                    })
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.5))
                            .rounded(px(6.))
                            .bg(c.card)
                            .border_1()
                            .border_color(c.border)
                            .text_size(px(10.5))
                            .text_color(c.muted)
                            .child(format!("{} 项", cores.len())),
                    ),
            );

        let body = reveal_panel(
            ("create-core-cat-panel", st.sub_id.wrapping_mul(8) + cat_idx as u64),
            is_open,
            window,
            cx,
            |cx| {
                let mut row = div()
                    .w_full()
                    .pt(px(6.))
                    .pb(px(2.))
                    .px(px(2.))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(7.));
                for &core in cores {
                    let selected = current_core == core;
                    let (fg, bg_soft) = core_colors(core, &c);
                    row = row.child(
                        div()
                            .id(SharedString::from(format!("create-core-{}", core.display_name())))
                            .w(px(164.))
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(10.))
                            .bg(if selected { bg_soft } else { c.sidebar })
                            .border_1()
                            .border_color(if selected { fg } else { c.border })
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .cursor_pointer()
                            .hover(|st| st.bg(c.card_hover))
                            .on_click(cx.listener(move |p, _, _, cx| {
                                p.fetch_server_core_versions(core, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if selected { fg } else { c.text })
                                            .child(core.display_name()),
                                    )
                                    .when(selected, |el| {
                                        el.child(Icon::new(IconName::Check).xsmall().text_color(fg))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(c.muted)
                                    .truncate()
                                    .child(core_description(core)),
                            ),
                    );
                }
                row
            },
        );

        accordions = accordions.child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(header)
                .when_some(body, |el, panel| el.child(panel)),
        );
    }

    // 服务端核心版本列表区域
    let version_list_panel: AnyElement = if core_ver_loading {
        div()
            .flex_1()
            .min_h(px(120.))
            .p(px(16.))
            .rounded(px(10.))
            .bg(c.sidebar)
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .text_size(px(12.5))
            .text_color(c.muted)
            .child(loading_spinner(c.beak))
            .child(format!(
                "正在查询适配 MC {mc_ver} 的 {} 服务端版本列表...",
                current_core.display_name()
            ))
            .into_any_element()
    } else if let Some(err) = core_ver_error {
        div()
            .p(px(14.))
            .rounded(px(10.))
            .bg(c.wattle_soft)
            .border_1()
            .border_color(c.wattle)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.))
                    .text_color(c.wattle)
                    .child(format!("查询服务端版本失败：{err}")),
            )
            .child(action_btn(
                page,
                cx,
                "srv-retry-core-vers",
                "重试",
                Some(IconName::RefreshCw),
                BtnVariant::Primary,
                false,
                move |p, _, cx| {
                    p.fetch_server_core_versions(current_core, cx);
                    Ok(())
                },
            ))
            .into_any_element()
    } else if core_versions.is_empty() {
        div()
            .flex_1()
            .min_h(px(110.))
            .p(px(14.))
            .rounded(px(10.))
            .bg(c.sidebar)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.5))
            .text_color(c.muted)
            .child(format!(
                "MC {mc_ver} 暂无可用的 {} 服务端版本，请切换其他核心或返回更换游戏版本",
                current_core.display_name()
            ))
            .into_any_element()
    } else {
        let mut rows = div().w_full().flex().flex_col().gap(px(5.));
        for (idx, opt) in core_versions.iter().take(80).enumerate() {
            let is_sel = selected_build.as_deref() == Some(opt.version.as_str());
            let ver_click = opt.version.clone();
            let display_ver = if matches!(
                current_core,
                Core::Paper | Core::Purpur | Core::Folia | Core::Leaves
            ) {
                format!("{} {} · 构建 #{}", current_core.display_name(), mc_ver, opt.version)
            } else if current_core == Core::Vanilla {
                format!("原版官方服务端 {}", opt.version)
            } else {
                format!("{} {}", current_core.display_name(), opt.version)
            };

            rows = rows.child(
                div()
                    .id(("srv-core-ver-opt", idx))
                    .w_full()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(9.))
                    .bg(if is_sel { c.accent_soft } else { c.sidebar })
                    .border_1()
                    .border_color(if is_sel { c.accent } else { c.border })
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(|st| st.bg(c.card_hover))
                    .on_click(cx.listener(move |p, _, _, cx| {
                        if let ActiveServerSubPage::Create(cs) = &mut p.active_subpage {
                            cs.selected_core_version = Some(ver_click.clone());
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(if is_sel {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(c.text)
                                    .child(display_ver),
                            )
                            .when_some(opt.note.clone(), |el, note| {
                                el.child(
                                    div()
                                        .px(px(6.))
                                        .py(px(1.5))
                                        .rounded(px(5.))
                                        .bg(if opt.stable { c.mint_soft } else { c.beak_soft })
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if opt.stable { c.mint } else { c.beak })
                                        .child(note),
                                )
                            }),
                    )
                    .when(is_sel, |el| {
                        el.child(Icon::new(IconName::Check).xsmall().text_color(c.beak))
                    }),
            );
        }
        smooth_scroll_y(
            ("srv-core-versions-scroll", st.sub_id),
            &st.core_ver_scroll_handle,
            rows,
        )
        .into_any_element()
    };

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .overflow_hidden()
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .flex()
                .flex_col()
                .gap(px(10.))
                .overflow_hidden()
                .child(card(&c).p(px(11.)).gap(px(6.)).flex_shrink_0().child(accordions))
                .child(
                    div()
                        .flex_1()
                        .min_h(px(180.))
                        .w_full()
                        .p(px(14.))
                        .rounded(px(14.))
                        .bg(c.card)
                        .border_1()
                        .border_color(c.border)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(c.text)
                                                .child(format!(
                                                    "选择 {} 服务端版本",
                                                    current_core.display_name()
                                                )),
                                        )
                                        .when(
                                            current_core.category() == CoreCategory::Mod
                                                || current_core == Core::Vanilla,
                                            |el| {
                                                el.child(
                                                    div()
                                                        .px(px(7.))
                                                        .py(px(1.5))
                                                        .rounded(px(999.))
                                                        .bg(c.sidebar)
                                                        .border_1()
                                                        .border_color(c.border)
                                                        .text_size(px(10.5))
                                                        .text_color(c.muted)
                                                        .child(format!("下载源：{mirror_name}")),
                                                )
                                            },
                                        ),
                                )
                                .when_some(selected_build, |el, ver| {
                                    el.child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(c.mint)
                                            .child(format!("已选：{ver}")),
                                    )
                                }),
                        )
                        .child(version_list_panel),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(action_btn(
                    page,
                    cx,
                    "create-step2-back",
                    "← 返回选择游戏版本",
                    None,
                    BtnVariant::Secondary,
                    false,
                    |p, _, _| {
                        if let ActiveServerSubPage::Create(cs) = &mut p.active_subpage {
                            cs.step = CreateStep::SelectMcVersion;
                        }
                        Ok(())
                    },
                ))
                .child(action_btn(
                    page,
                    cx,
                    "create-step2-next",
                    "下一步：内存分配与 EULA 确认 →",
                    None,
                    BtnVariant::Primary,
                    !can_next,
                    |p, w, cx| {
                        let fill_info = {
                            let ActiveServerSubPage::Create(cs) = &p.active_subpage else {
                                return Ok(());
                            };
                            ensure!(
                                cs.selected_core_version.is_some(),
                                "请先选择一个服务端核心版本"
                            );
                            let need_fill = !cs.name_manual
                                || cs.name.read(cx).value().trim().is_empty();
                            if need_fill {
                                Some((
                                    cs.name.clone(),
                                    format!("{}-{}", cs.mc_version, cs.core.display_name()),
                                ))
                            } else {
                                None
                            }
                        };
                        if let Some((name_input, suggested)) = fill_info {
                            set_input(&name_input, suggested, w, cx);
                            if let ActiveServerSubPage::Create(cs) = &mut p.active_subpage {
                                cs.name_manual = false;
                            }
                        }
                        if let ActiveServerSubPage::Create(cs) = &mut p.active_subpage {
                            cs.step = CreateStep::ConfirmAndInstall;
                        }
                        Ok(())
                    },
                )),
        )
        .into_any_element()
}

/// 新建向导 Step 3：实例命名、初始内存分配与 Mojang EULA 确认，最后下载安装。
fn creation_step_confirm(
    page: &ServersWorkspacePage,
    st: &CreateSubState,
    cx: &mut Context<ServersWorkspacePage>,
) -> Div {
    let c = page.colors(cx);
    let version = st.mc_version.clone();
    let loader_badge = if st.core == Core::Vanilla {
        None
    } else {
        st.selected_core_version.as_deref()
    };
    let current_max = st.max.read(cx).value().trim().to_string();

    let mut mem_presets = div().flex().flex_row().flex_wrap().gap(px(6.));
    for (min_mb, max_mb, label) in [
        (512, 2048, "2 GB (轻量)"),
        (1024, 4096, "4 GB (推荐)"),
        (2048, 6144, "6 GB (模组服)"),
        (2048, 8192, "8 GB (大型整合)"),
    ] {
        let selected = current_max == max_mb.to_string();
        let min_input = st.min.clone();
        let max_input = st.max.clone();
        mem_presets = mem_presets.child(action_btn(
            page,
            cx,
            format!("create-mem-{max_mb}"),
            label,
            None,
            if selected {
                BtnVariant::OutlineAccent
            } else {
                BtnVariant::Secondary
            },
            false,
            move |_, w, cx| {
                set_input(&min_input, min_mb.to_string(), w, cx);
                set_input(&max_input, max_mb.to_string(), w, cx);
                Ok(())
            },
        ));
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(14.))
        // 已选配置摘要横幅
        .child(
            div()
                .w_full()
                .px(px(14.))
                .py(px(11.))
                .rounded(px(12.))
                .bg(c.beak_soft)
                .border_1()
                .border_color(c.beak.opacity(0.55))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c.text)
                                .child("已选服务端："),
                        )
                        .child(core_badge(st.core, &version, loader_badge, &c)),
                )
                .child(action_btn(
                    page,
                    cx,
                    "create-step3-change",
                    "返回重新选择核心",
                    Some(IconName::ChevronLeft),
                    BtnVariant::Secondary,
                    false,
                    |p, _, _| {
                        if let ActiveServerSubPage::Create(cs) = &mut p.active_subpage {
                            cs.step = CreateStep::SelectCoreAndBuild;
                        }
                        Ok(())
                    },
                )),
        )
        // 实例命名与初始内存卡片
        .child(
            card(&c)
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child("实例名称与初始内存分配"),
                )
                .child(labeled_field(
                    "实例名称",
                    Some("将作为服务器子文件夹名，请勿包含特殊路径字符"),
                    &st.name,
                    &c,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(160.))
                                .child(labeled_field("最小内存 -Xms (MiB)", None, &st.min, &c)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(160.))
                                .child(labeled_field("最大内存 -Xmx (MiB)", None, &st.max, &c)),
                        ),
                )
                .child(mem_presets),
        )
        // EULA 确认卡片
        .child(
            card(&c)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(c.text)
                                .child("Mojang 最终用户许可协议 (EULA)"),
                        )
                        .child(action_btn(
                            page,
                            cx,
                            "create-read-eula",
                            "在线阅读协议",
                            Some(IconName::Globe),
                            BtnVariant::Secondary,
                            false,
                            |_, _, cx| {
                                cx.open_url("https://aka.ms/MinecraftEULA");
                                Ok(())
                            },
                        )),
                )
                .child(
                    div()
                        .id("create-accept-eula-box")
                        .p(px(12.))
                        .rounded(px(10.))
                        .bg(if st.agreed { c.mint_soft } else { c.sidebar })
                        .border_1()
                        .border_color(if st.agreed { c.mint } else { c.border })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .cursor_pointer()
                        .on_click(cx.listener(|p, _, _, cx| {
                            if let ActiveServerSubPage::Create(cs) = &mut p.active_subpage {
                                cs.agreed = !cs.agreed;
                                cx.notify();
                            }
                        }))
                        .child(
                            div()
                                .w(px(18.))
                                .h(px(18.))
                                .rounded(px(5.))
                                .bg(if st.agreed { c.mint } else { c.card })
                                .border_1()
                                .border_color(if st.agreed { c.mint } else { c.border })
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(st.agreed, |el| {
                                    el.child(
                                        Icon::new(IconName::Check)
                                            .xsmall()
                                            .text_color(c.surface_white),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c.text)
                                        .child("我已阅读并同意 Mojang EULA 协议"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(c.muted)
                                        .child("勾选并点击创建后，将下载所选核心并自动生成 eula=true 与默认配置。"),
                                ),
                        ),
                ),
        )
        // 底部创建按钮（未勾选 EULA 时禁用）
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(action_btn(
                    page,
                    cx,
                    "create-back-bottom",
                    "← 上一步",
                    None,
                    BtnVariant::Secondary,
                    false,
                    |p, _, _| {
                        if let ActiveServerSubPage::Create(cs) = &mut p.active_subpage {
                            cs.step = CreateStep::SelectCoreAndBuild;
                        }
                        Ok(())
                    },
                ))
                .child(action_btn(
                    page,
                    cx,
                    "create-install-submit",
                    "确认并下载安装服务端",
                    Some(IconName::ArrowDown),
                    BtnVariant::Primary,
                    !st.agreed,
                    |p, _, cx| p.apply_create_server(cx),
                )),
        )
}

// ============================================================================
// 十一、页面 4：「开服设置」（总根目录管理 + EasyTier 默认联机策略）
// ============================================================================

fn directory(
    page: &ServersWorkspacePage,
    window: &mut Window,
    cx: &mut Context<ServersWorkspacePage>,
) -> AnyElement {
    let c = page.colors(cx);
    let (is_custom, root_path, auto_share) = {
        let store = page.store.read(cx);
        (
            store.state.config.server_root.is_some(),
            store.server_root().ok(),
            store.state.config.server_auto_share,
        )
    };
    let root_display = root_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "无法解析默认目录".to_string());
    let busy = {
        let srv = page.servers.read(cx);
        srv.busy() || srv.is_installing()
    };

    let on_toggle_auto_share = cx.listener(|p, _, _, cx| {
        p.store.update(cx, |s, cx| s.toggle_server_auto_share(cx));
    });
    let auto_share_switch = animated_switch_pill(
        "srv-auto-share-switch",
        auto_share,
        "自动开启",
        "手动开启",
        &c,
        window,
        cx,
        on_toggle_auto_share,
    );

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            div()
                .text_size(px(19.))
                .font_weight(FontWeight::BOLD)
                .text_color(c.text)
                .child("开服设置"),
        )
        .child(
            card(&c)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(14.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(c.text)
                                .child("服务器总根目录"),
                        )
                        .child(
                            div()
                                .px(px(8.))
                                .py(px(2.))
                                .rounded(px(999.))
                                .bg(if is_custom { c.beak_soft } else { c.accent_soft })
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if is_custom { c.beak } else { c.text })
                                .child(if is_custom { "自定义目录" } else { "默认目录" }),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .px(px(12.))
                        .py(px(10.))
                        .rounded(px(10.))
                        .bg(c.sidebar)
                        .border_1()
                        .border_color(c.border)
                        .text_size(px(12.5))
                        .text_color(c.text)
                        .child(root_display),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(c.muted)
                        .child("未手动指定目录时，首次安装将在启动器同级目录自动创建 servers 文件夹。切换目录后仅重新扫描新路径，原有服务器与存档保留在原位置。"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(action_btn(
                            page,
                            cx,
                            "dir-choose-root",
                            "浏览选择文件夹",
                            Some(IconName::FolderOpen),
                            BtnVariant::Primary,
                            busy,
                            |p, _, cx| {
                                let srv_busy = {
                                    let srv = p.servers.read(cx);
                                    srv.busy() || srv.is_installing()
                                };
                                ensure!(
                                    !srv_busy,
                                    "请先停止正在运行的实例并等待安装完成"
                                );
                                p.store.update(cx, |s, cx| s.choose_server_root(cx));
                                Ok(())
                            },
                        ))
                        .child(action_btn(
                            page,
                            cx,
                            "dir-reset-root",
                            "重置为默认目录",
                            Some(IconName::RefreshCw),
                            BtnVariant::Secondary,
                            !is_custom || busy,
                            |p, _, cx| p.store.update(cx, |s, cx| s.reset_server_root(cx)),
                        ))
                        .when_some(root_path, |el, dir| {
                            el.child(action_btn(
                                page,
                                cx,
                                "dir-open-explorer",
                                "打开当前目录",
                                Some(IconName::Folder),
                                BtnVariant::Secondary,
                                false,
                                move |p, _, cx| {
                                    p.open_path_in_explorer(&dir, cx);
                                    Ok(())
                                },
                            ))
                        }),
                ),
        )
        .child(
            card(&c)
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c.text)
                        .child("EasyTier 联机默认策略"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c.text)
                                        .child("服务器启动时自动开启 EasyTier 房间码联机"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(c.muted)
                                        .child("开启后，当服务端控制台输出就绪（Done）时，自动创建 EasyTier P2P 房间并生成 6 位房间码。"),
                                ),
                        )
                        .child(auto_share_switch),
                ),
        )
        .into_any_element()
}
