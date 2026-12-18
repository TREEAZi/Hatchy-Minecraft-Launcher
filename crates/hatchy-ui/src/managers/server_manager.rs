//! 一键开服工作区长期存活业务状态管理器 `ServerManager`。
//!
//! 职责边界：
//! - 持有全部已扫描服务器实例清单与端口缓存；
//! - 持有运行中服务端进程控制通道、在线人数、EasyTier 联机房间码与 2000 行实时控制台日志缓冲；
//! - 持有新建服务器后台安装任务态（`installing` + `installing_meta`）与核心构建版本查询状态；
//! - 托管房间码复制反馈定时器等后台 `Task`，严禁将后台任务存入开服子页面视图。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use gpui_kit::{Context, EventEmitter, Task};
use hatchy_core::download::MirrorSource;
use hatchy_core::multiplayer::{HostRoomParams, validate_extra_ports};
use hatchy_core::server::{
    self, Core, CoreVersionOption, Instance, ServerInstallProgress, Settings,
    properties::{self, ServerPropertiesCatalog},
};

use crate::runtime::{CoreBridge, CoreCommand, format_speed};
use crate::server_runtime::{Control, Event};

/// 服务端控制台环形日志缓冲区容量上限。
pub const MAX_SERVER_LOGS: usize = 2000;

/// 单个专用服务器实例的长期运行态。
#[derive(Default)]
pub struct ServerLiveState {
    pub sender: Option<async_channel::Sender<Control>>,
    pub ready: bool,
    pub stopping: bool,
    pub online: Option<(u64, u64)>,
    pub room: Option<String>,
    pub room_error: Option<String>,
    pub connecting: bool,
    pub next_log_seq: u64,
    pub logs: VecDeque<(u64, String)>,
}

impl ServerLiveState {
    pub fn label(&self) -> &'static str {
        if self.stopping {
            "停止中"
        } else if self.sender.is_none() {
            "已停止"
        } else if self.ready {
            "运行中"
        } else {
            "启动中"
        }
    }

    pub fn is_active(&self) -> bool {
        self.sender.is_some()
    }

    pub fn log(&mut self, line: String) {
        if self.logs.len() >= MAX_SERVER_LOGS {
            self.logs.pop_front();
        }
        self.next_log_seq = self.next_log_seq.wrapping_add(1);
        self.logs.push_back((self.next_log_seq, line));
    }
}

/// 正在后台安装的新服务器摘要信息（用于离开「新建服务器」再切回时恢复展示安装中状态）。
#[derive(Debug, Clone)]
pub struct ServerInstallMeta {
    pub name: String,
    pub mc_version: String,
    pub core: Core,
    pub loader_version: Option<String>,
}

/// 服务端后台下载安装实时进度状态（供新建服务器进度页与标题栏胶囊共用）。
#[derive(Debug, Clone)]
pub struct ServerInstallProgressState {
    pub name: String,
    pub mc_version: String,
    pub core: Core,
    pub loader_version: Option<String>,
    pub stage: String,
    pub percent: u8,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    pub paused: bool,
    pub cancelling: bool,
    /// 当前阶段是否支持暂停（HTTP 下载阶段为 `true`，外部安装器运行与写盘收尾阶段为 `false`）
    pub can_pause: bool,
}

impl ServerInstallProgressState {
    /// 生成标题栏下载状态胶囊紧凑文案。
    pub fn pill_text(&self) -> String {
        if self.cancelling {
            format!("正在取消开服 {}...", self.name)
        } else if self.paused && self.can_pause {
            format!("已暂停开服 {} · {}%", self.name, self.percent)
        } else if self.speed_bps > 0 {
            format!(
                "下载服务端 {} · {}% · {}",
                self.name,
                self.percent,
                format_speed(self.speed_bps)
            )
        } else {
            format!("安装服务端 {} · {}%", self.name, self.percent)
        }
    }
}

/// `ServerManager` 向开服页面视图发出的异步控制信号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerSignal {
    CoreVersionsUpdated,
    InstallFinished(bool),
    InstallCancelled,
    ServersRefreshed,
}

/// 开服工作区长期业务状态管理器。
pub struct ServerManager {
    bridge: CoreBridge,
    pub items: Vec<Instance>,
    pub instance_ports: HashMap<PathBuf, String>,
    pub live: HashMap<PathBuf, ServerLiveState>,
    /// 是否正在后台下载安装新服务器
    pub installing: bool,
    pub installing_meta: Option<ServerInstallMeta>,
    /// 后台服务端安装实时进度快照（与标题栏状态胶囊同步）
    pub install_progress: Option<ServerInstallProgressState>,
    /// 最近一次安装结果（成功/失败后供当前仍停留在开服区的视图响应）
    pub last_install_epoch: u64,
    pub last_install_succeeded: bool,
    /// 工作区级错误提示（如扫描失败、安装失败、启动失败）
    pub error: String,
    /// 新建向导 Step 2 核心构建版本查询状态
    pub core_ver_req_seq: u64,
    pub core_ver_mc: String,
    pub core_ver_core: Core,
    pub core_ver_loading: bool,
    pub core_ver_error: Option<String>,
    pub core_versions: Vec<CoreVersionOption>,
    /// 控制台日志更新递增序号（便于当前激活的控制台页面触发平滑滚底）
    pub console_log_epoch: u64,
    /// 最近一次追加日志的服务端实例路径
    pub last_logged_server: Option<PathBuf>,
    /// 最近一次复制的房间码及时间戳（2 秒内显示「已复制 ✓」）
    pub copied_code: Option<(String, Instant)>,
    /// 当前生效的 `server.properties` 动态元数据 Schema（内嵌 + 远程热更新 + 用户覆盖）
    pub properties_catalog: Arc<ServerPropertiesCatalog>,
    /// 房间码复制提示恢复定时器任务（由 Manager 持有，绝不放入页面）
    _copied_timer_task: Option<Task<()>>,
}

impl EventEmitter<ServerSignal> for ServerManager {}

impl ServerManager {
    pub fn new(bridge: CoreBridge) -> Self {
        Self {
            bridge,
            items: Vec::new(),
            instance_ports: HashMap::new(),
            live: HashMap::new(),
            installing: false,
            installing_meta: None,
            install_progress: None,
            last_install_epoch: 0,
            last_install_succeeded: false,
            error: String::new(),
            core_ver_req_seq: 0,
            core_ver_mc: String::new(),
            core_ver_core: Core::Paper,
            core_ver_loading: false,
            core_ver_error: None,
            core_versions: Vec::new(),
            console_log_epoch: 0,
            last_logged_server: None,
            copied_code: None,
            properties_catalog: Arc::new(properties::embedded_catalog().clone()),
            _copied_timer_task: None,
        }
    }

    /// 更新当前生效的 `server.properties` 动态 Schema 目录。
    pub fn on_properties_schema_loaded(
        &mut self,
        catalog: Arc<ServerPropertiesCatalog>,
        cx: &mut Context<Self>,
    ) {
        self.properties_catalog = catalog;
        cx.notify();
    }

    pub fn busy(&self) -> bool {
        self.live.values().any(ServerLiveState::is_active)
    }

    pub fn is_installing(&self) -> bool {
        self.installing
    }

    pub fn running_count(&self) -> usize {
        self.live.values().filter(|l| l.is_active()).count()
    }

    pub fn active_rooms_count(&self) -> usize {
        self.live.values().filter(|l| l.room.is_some()).count()
    }

    pub fn instance_by_path(&self, path: &Path) -> Option<&Instance> {
        self.items.iter().find(|i| i.path == path)
    }

    pub fn is_code_recently_copied(&self, code: &str) -> bool {
        self.copied_code
            .as_ref()
            .is_some_and(|(c, at)| c == code && at.elapsed() < Duration::from_secs(2))
    }

    pub fn mark_code_copied(&mut self, code: String, cx: &mut Context<Self>) {
        self.copied_code = Some((code, Instant::now()));
        self._copied_timer_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |mgr, cx| {
                if mgr
                    .copied_code
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(2))
                {
                    mgr.copied_code = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub fn clear_error(&mut self, cx: &mut Context<Self>) {
        self.error.clear();
        cx.notify();
    }

    pub fn set_error(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        self.error = msg.into();
        cx.notify();
    }

    /// 停止全部运行中的服务端实例，返回是否仍有需要等待退出的进程。
    pub fn stop_all(&mut self) -> bool {
        for live in self.live.values_mut() {
            if let Some(sender) = &live.sender {
                let _ = sender.try_send(Control::Stop);
                live.stopping = true;
            }
        }
        self.busy()
    }

    /// 扫描指定开服根目录下的全部服务器实例与端口配置。
    pub fn refresh_servers(&mut self, root_res: Result<PathBuf>, cx: &mut Context<Self>) {
        match root_res.and_then(|root| server::scan(&root)) {
            Ok((items, warnings)) => {
                let mut ports = HashMap::with_capacity(items.len());
                for item in &items {
                    let port = properties::read(&item.path)
                        .ok()
                        .and_then(|raw| properties::value(&raw, "server-port"))
                        .filter(|p| !p.trim().is_empty())
                        .unwrap_or_else(|| "25565".to_string());
                    ports.insert(item.path.clone(), port);
                }
                self.instance_ports = ports;
                self.items = items;
                self.error = warnings.join("\n");
            }
            Err(e) => {
                self.items.clear();
                self.instance_ports.clear();
                self.error = format!("{e:#}");
            }
        }
        cx.emit(ServerSignal::ServersRefreshed);
        cx.notify();
    }

    /// 发起后台查询指定 MC 版本与服务端核心的可用构建版本列表。
    pub fn fetch_core_versions(
        &mut self,
        mc_version: String,
        core: Core,
        mirror: MirrorSource,
        cx: &mut Context<Self>,
    ) {
        if mc_version.is_empty() {
            return;
        }
        self.core_ver_req_seq = self.core_ver_req_seq.wrapping_add(1);
        let req_id = self.core_ver_req_seq;
        self.core_ver_mc = mc_version.clone();
        self.core_ver_core = core;
        self.core_ver_loading = true;
        self.core_ver_error = None;
        self.core_versions.clear();
        self.bridge.send(CoreCommand::FetchServerCoreVersions {
            request_id: req_id,
            mc_version,
            core,
            mirror,
        });
        cx.notify();
    }

    /// 重置核心版本查询状态（新建向导空闲进入或返回 Step 1 时调用）。
    pub fn reset_core_version_query(&mut self, cx: &mut Context<Self>) {
        self.core_ver_req_seq = self.core_ver_req_seq.wrapping_add(1);
        self.core_ver_mc.clear();
        self.core_ver_loading = false;
        self.core_ver_error = None;
        self.core_versions.clear();
        cx.notify();
    }

    /// 发起新建服务器后台下载安装。
    #[allow(clippy::too_many_arguments)]
    pub fn start_install_server(
        &mut self,
        root: PathBuf,
        name: String,
        settings: Settings,
        agreed: bool,
        mirror: MirrorSource,
        java: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.installing = true;
        self.installing_meta = Some(ServerInstallMeta {
            name: name.clone(),
            mc_version: settings.version.clone(),
            core: settings.core,
            loader_version: settings.loader.clone(),
        });
        self.install_progress = Some(ServerInstallProgressState {
            name: name.clone(),
            mc_version: settings.version.clone(),
            core: settings.core,
            loader_version: settings.loader.clone(),
            stage: "正在准备下载安装环境...".to_string(),
            percent: 0,
            downloaded_bytes: 0,
            total_bytes: None,
            speed_bps: 0,
            paused: false,
            cancelling: false,
            can_pause: true,
        });
        self.error.clear();
        self.bridge.send(CoreCommand::InstallServer {
            root,
            name,
            settings,
            agreed,
            mirror,
            java,
        });
        cx.notify();
    }

    /// 切换服务端下载安装暂停 / 继续状态。
    pub fn toggle_pause_install(&mut self, cx: &mut Context<Self>) {
        let Some(prog) = &mut self.install_progress else {
            return;
        };
        if prog.cancelling {
            return;
        }
        if prog.paused {
            prog.paused = false;
            self.bridge.send(CoreCommand::ResumeServerInstall);
        } else {
            if !prog.can_pause {
                return;
            }
            prog.paused = true;
            prog.speed_bps = 0;
            self.bridge.send(CoreCommand::PauseServerInstall);
        }
        cx.notify();
    }

    /// 取消正在进行的服务端下载安装。
    pub fn cancel_install(&mut self, cx: &mut Context<Self>) {
        if let Some(prog) = &mut self.install_progress {
            if prog.cancelling {
                return;
            }
            prog.cancelling = true;
            prog.paused = false;
            prog.speed_bps = 0;
            prog.stage = "正在取消下载并清理临时文件...".to_string();
        }
        self.bridge.send(CoreCommand::CancelServerInstall);
        cx.notify();
    }

    /// 启动单个服务端实例。
    pub fn start_server(
        &mut self,
        instance: Instance,
        default_java: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let path = instance.path.clone();
        if self.live.get(&path).is_some_and(ServerLiveState::is_active) {
            return;
        }
        let (tx, rx) = async_channel::unbounded();
        let live = self.live.entry(path).or_default();
        live.sender = Some(tx);
        live.ready = false;
        live.stopping = false;
        live.online = None;
        live.room = None;
        live.room_error = None;
        live.connecting = false;
        live.log(format!("[Hatchy] 正在启动服务器「{}」...", instance.name));
        self.bridge.send(CoreCommand::StartServer {
            instance,
            java: default_java,
            commands: rx,
        });
        cx.notify();
    }

    /// 停止单个运行中的服务端实例。
    pub fn stop_server(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(live) = self.live.get_mut(path)
            && let Some(sender) = &live.sender
        {
            let _ = sender.try_send(Control::Stop);
            live.stopping = true;
            cx.notify();
        }
    }

    /// 向运行中的服务端发送控制台指令。
    pub fn send_console_command(
        &mut self,
        path: &Path,
        line: String,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        ensure!(
            self.live.get(path).is_some_and(|l| l.ready && !l.stopping),
            "请等待服务端启动完成"
        );
        ensure!(
            !line.is_empty() && line.len() <= 32767,
            "请输入长度不超过 32767 字节的指令"
        );
        let live = self.live.get_mut(path).context("服务端未运行")?;
        let sender = live.sender.as_ref().context("服务端未运行")?;
        if line.trim() == "stop" {
            sender.try_send(Control::Stop)?;
            live.stopping = true;
        } else {
            sender.try_send(Control::Line(line.clone()))?;
        }
        live.log(format!("[CMD] > {line}"));
        self.console_log_epoch = self.console_log_epoch.wrapping_add(1);
        self.last_logged_server = Some(path.to_path_buf());
        cx.notify();
        Ok(())
    }

    /// 控制台快捷发送 `stop` 指令并回显到控制台日志。
    pub fn send_stop_with_echo(&mut self, path: &Path, cx: &mut Context<Self>) -> Result<()> {
        if let Some(live) = self.live.get_mut(path)
            && let Some(tx) = &live.sender
        {
            tx.try_send(Control::Stop)?;
            live.stopping = true;
            live.log("[CMD] > stop".into());
            self.console_log_epoch = self.console_log_epoch.wrapping_add(1);
            self.last_logged_server = Some(path.to_path_buf());
            cx.notify();
        }
        Ok(())
    }

    /// 实例重命名导致路径变更时，迁移内存运行态与日志缓冲的键。
    pub fn migrate_live_path(&mut self, old: &Path, new: PathBuf) {
        if old != new
            && let Some(live) = self.live.remove(old)
        {
            self.live.insert(new, live);
        }
    }

    /// 清空指定实例的控制台日志显示缓存。
    pub fn clear_console_logs(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(live) = self.live.get_mut(path) {
            live.logs.clear();
            cx.notify();
        }
    }

    /// 开启指定运行中服务端的 EasyTier 联机分享。
    #[allow(clippy::too_many_arguments)]
    pub fn share_server(
        &mut self,
        path: &Path,
        room_name: String,
        password: Option<String>,
        extra_ports: Vec<hatchy_core::multiplayer::ExtraPortSpec>,
        max_players: u8,
        signaling_url: Option<String>,
        runtime_dir: PathBuf,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        validate_extra_ports(&extra_ports).map_err(|e| anyhow::anyhow!("{e}"))?;
        let params = HostRoomParams {
            local_mc_port: 0,
            room_name,
            max_players,
            password,
            extra_ports,
            signaling_url,
            runtime_dir,
        };
        let live = self.live.get_mut(path).context("实例已停止")?;
        live.sender
            .as_ref()
            .context("实例已停止")?
            .try_send(Control::Share(params))?;
        live.room_error = None;
        live.connecting = true;
        cx.notify();
        Ok(())
    }

    /// 关闭指定服务端的 EasyTier 联机分享。
    pub fn unshare_server(&mut self, path: &Path, cx: &mut Context<Self>) -> Result<()> {
        let live = self.live.get_mut(path).context("实例已停止")?;
        live.sender
            .as_ref()
            .context("实例已停止")?
            .try_send(Control::Unshare)?;
        if live.room.is_some() {
            live.connecting = true;
        }
        cx.notify();
        Ok(())
    }

    /// 更新缓存中某个实例的 Settings（供设置/联机配置保存后同步内存列表）。
    pub fn update_cached_instance_settings(
        &mut self,
        path: &Path,
        new_name: Option<String>,
        updated: Settings,
        cx: &mut Context<Self>,
    ) {
        if let Some(item) = self.items.iter_mut().find(|i| i.path == path) {
            if let Some(n) = new_name {
                item.name = n;
            }
            item.settings = updated;
            cx.notify();
        }
    }

    /// 更新缓存中某个实例的端口显示值。
    pub fn update_cached_port(&mut self, path: PathBuf, port: String, cx: &mut Context<Self>) {
        self.instance_ports.insert(path, port);
        cx.notify();
    }

    // ========================================================================
    // CoreEvent 响应处理
    // ========================================================================

    /// 处理单条服务端后台事件；返回是否刚刚进入 `Ready` 就绪态。
    pub fn on_server_event(&mut self, path: PathBuf, event: Event, cx: &mut Context<Self>) -> bool {
        let live = self.live.entry(path.clone()).or_default();
        let mut became_ready = false;
        let mut appended_log = false;
        match event {
            Event::Log(line) => {
                live.log(line);
                appended_log = true;
            }
            Event::Ready => {
                if !live.ready {
                    became_ready = true;
                }
                live.ready = true;
            }
            Event::Stopping => live.stopping = true,
            Event::Online(count) => live.online = count,
            Event::Room(code) => {
                live.connecting = false;
                live.room_error = None;
                live.room = code;
            }
            Event::RoomFailed(message) => {
                live.connecting = false;
                live.room = None;
                live.log(format!("[ERROR] {message}"));
                live.room_error = Some(message);
                appended_log = true;
            }
            Event::Exit(line) => {
                live.log(line);
                live.room_error = None;
                live.sender = None;
                live.room = None;
                live.ready = false;
                live.connecting = false;
                live.stopping = false;
                live.online = None;
                appended_log = true;
            }
        }
        if appended_log {
            self.console_log_epoch = self.console_log_epoch.wrapping_add(1);
            self.last_logged_server = Some(path);
        }
        cx.notify();
        became_ready
    }

    pub fn on_server_install_progress(
        &mut self,
        progress: ServerInstallProgress,
        cx: &mut Context<Self>,
    ) {
        if !self.installing {
            return;
        }
        if let Some(state) = &mut self.install_progress {
            if !state.cancelling {
                state.stage = progress.stage;
                state.percent = progress.percent.min(100);
                state.downloaded_bytes = progress.downloaded_bytes;
                state.total_bytes = progress.total_bytes;
                state.can_pause = progress.can_pause;
                if !progress.can_pause {
                    state.paused = false;
                }
                state.speed_bps = if state.paused { 0 } else { progress.speed_bps };
            }
            cx.notify();
        }
    }

    pub fn on_server_install_cancelled(&mut self, cx: &mut Context<Self>) {
        self.installing = false;
        self.installing_meta = None;
        self.install_progress = None;
        self.error.clear();
        cx.emit(ServerSignal::InstallCancelled);
        cx.notify();
    }

    pub fn on_server_installed(
        &mut self,
        result: Result<(), String>,
        server_root: Result<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.installing = false;
        self.installing_meta = None;
        self.install_progress = None;
        self.last_install_epoch = self.last_install_epoch.wrapping_add(1);
        match result {
            Ok(()) => {
                self.last_install_succeeded = true;
                self.error.clear();
                self.refresh_servers(server_root, cx);
                cx.emit(ServerSignal::InstallFinished(true));
            }
            Err(e) => {
                self.last_install_succeeded = false;
                self.error = e;
                cx.emit(ServerSignal::InstallFinished(false));
                cx.notify();
            }
        }
    }

    pub fn on_core_versions_loaded(
        &mut self,
        request_id: u64,
        mc_version: String,
        core: Core,
        versions: Vec<CoreVersionOption>,
        cx: &mut Context<Self>,
    ) {
        if self.core_ver_req_seq != request_id
            || self.core_ver_mc != mc_version
            || self.core_ver_core != core
        {
            return;
        }
        self.core_ver_loading = false;
        self.core_ver_error = None;
        self.core_versions = versions;
        cx.emit(ServerSignal::CoreVersionsUpdated);
        cx.notify();
    }

    pub fn on_core_versions_failed(
        &mut self,
        request_id: u64,
        mc_version: String,
        core: Core,
        error: String,
        cx: &mut Context<Self>,
    ) {
        if self.core_ver_req_seq != request_id
            || self.core_ver_mc != mc_version
            || self.core_ver_core != core
        {
            return;
        }
        self.core_ver_loading = false;
        self.core_versions.clear();
        self.core_ver_error = Some(error);
        cx.notify();
    }
}
