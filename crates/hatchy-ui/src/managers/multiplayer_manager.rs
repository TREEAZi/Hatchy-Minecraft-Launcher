//! 内置联机长期存活业务状态管理器 `MultiplayerManager`。
//!
//! 负责维护 P2P 联机会话（EasyTier 子进程与房主守卫）、连接/退出过渡态及局域网世界扫描结果。
//! 切换页面离开联机页时，已建立的联机房间持续在后台存活，仅停止局域网广播监听。

use std::net::Ipv4Addr;

use gpui_kit::Context;
use hatchy_core::multiplayer::{
    ActiveRoomSummary, HostGuardMetrics, HostRoomParams, JoinRoomParams, LanWorldInfo,
};

use crate::runtime::{CoreBridge, CoreCommand};

/// 内置联机长期业务状态管理器。
pub struct MultiplayerManager {
    bridge: CoreBridge,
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
    /// 最近一次联机错误或被动退房提示
    pub error: Option<String>,
    /// 标记当前 `error` 是否为被动断开（如房主关房/离线）产生的待读提示，防止切回联机页时被误清除
    sticky_notice: bool,
}

impl MultiplayerManager {
    pub fn new(bridge: CoreBridge) -> Self {
        Self {
            bridge,
            busy: false,
            busy_label: String::new(),
            active_room: None,
            host_metrics: HostGuardMetrics::default(),
            lan_worlds: Vec::new(),
            error: None,
            sticky_notice: false,
        }
    }

    /// 是否存在进行中的联机会话或建房/加房任务。
    pub fn is_session_active(&self) -> bool {
        self.active_room.is_some() || self.busy
    }

    /// 进入联机页面时调用：若空闲且无未读的被动退房提示，则清除上次遗留错误，并开启本地局域网世界扫描。
    pub fn on_page_enter(&mut self, cx: &mut Context<Self>) {
        if !self.is_session_active() && !self.sticky_notice {
            self.error = None;
        }
        self.bridge.send(CoreCommand::StartLanDiscovery);
        cx.notify();
    }

    /// 离开联机页面时调用：仅停止局域网监听，绝不中断活跃房间。
    pub fn on_page_leave(&mut self) {
        self.bridge.send(CoreCommand::StopLanDiscovery);
    }

    pub fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.sticky_notice = false;
        cx.notify();
    }

    pub fn set_error(&mut self, msg: String, cx: &mut Context<Self>) {
        self.error = Some(msg);
        self.sticky_notice = false;
        cx.notify();
    }

    pub fn start_host(&mut self, params: HostRoomParams, cx: &mut Context<Self>) {
        if self.busy || self.active_room.is_some() {
            return;
        }
        self.busy = true;
        self.busy_label = "正在探活本地世界并建立 P2P 隧道...".to_string();
        self.error = None;
        self.sticky_notice = false;
        self.bridge
            .send(CoreCommand::HostMultiplayerRoom { params });
        cx.notify();
    }

    pub fn join_room(&mut self, params: JoinRoomParams, cx: &mut Context<Self>) {
        if self.busy || self.active_room.is_some() {
            return;
        }
        self.busy = true;
        self.busy_label = "正在通过房间码查询并建立直连...".to_string();
        self.error = None;
        self.sticky_notice = false;
        self.bridge
            .send(CoreCommand::JoinMultiplayerRoom { params });
        cx.notify();
    }

    pub fn leave_room(&mut self, cx: &mut Context<Self>) {
        if self.active_room.is_none() && !self.busy {
            return;
        }
        self.busy = true;
        self.busy_label = "正在安全关闭联机隧道...".to_string();
        self.bridge.send(CoreCommand::LeaveMultiplayerRoom);
        cx.notify();
    }

    pub fn kick_peer(&mut self, guest_ip: Ipv4Addr) {
        self.bridge
            .send(CoreCommand::KickMultiplayerPeer { guest_ip });
    }

    // ========================================================================
    // CoreEvent 响应处理
    // ========================================================================

    pub fn on_lan_worlds_updated(&mut self, worlds: Vec<LanWorldInfo>, cx: &mut Context<Self>) {
        self.lan_worlds = worlds;
        cx.notify();
    }

    pub fn on_connected(&mut self, summary: ActiveRoomSummary, cx: &mut Context<Self>) {
        self.busy = false;
        self.busy_label.clear();
        self.error = None;
        self.sticky_notice = false;
        self.host_metrics = HostGuardMetrics::default();
        self.active_room = Some(summary);
        cx.notify();
    }

    pub fn on_host_metrics_updated(&mut self, metrics: HostGuardMetrics, cx: &mut Context<Self>) {
        self.host_metrics = metrics;
        cx.notify();
    }

    pub fn on_disconnected(&mut self, reason: Option<String>, cx: &mut Context<Self>) {
        self.busy = false;
        self.busy_label.clear();
        self.active_room = None;
        self.host_metrics = HostGuardMetrics::default();
        if let Some(msg) = reason {
            self.error = Some(msg);
            self.sticky_notice = true;
        } else {
            self.sticky_notice = false;
        }
        cx.notify();
    }

    pub fn on_failed(&mut self, err: String, cx: &mut Context<Self>) {
        self.busy = false;
        self.busy_label.clear();
        self.error = Some(err);
        self.sticky_notice = false;
        cx.notify();
    }
}
