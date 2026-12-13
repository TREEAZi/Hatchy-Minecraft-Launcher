//! 内置联机独立页面视图 `MultiplayerPage`（EasyTier `--no-tun` 沙箱 + Hatchy 魔数认证 + L7 MC 协议守卫）。
//!
//! 状态分离设计：
//! - 已建立的联机房间、建房/加房过渡态、房主守卫实时指标与局域网世界扫描结果托管于长期存活的 `MultiplayerManager`；
//! - 本页仅保存未连接时的临时表单输入框、页签切换状态、高级端口折叠态与自有 `ScrollHandle` / `FocusHandle`；
//! - 切走时不中断活跃房间；再次切回时，若房间仍在连接/过渡中则直接恢复实时视图，若空闲则重置表单并重启局域网发现。

use std::net::Ipv4Addr;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Render, ScrollHandle, StatefulInteractiveElement as _, Styled,
    Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use hatchy_core::multiplayer::{
    ActiveRoomSummary, ExtraPortProtocol, ExtraPortSpec, HostRoomParams, JoinRoomParams,
    MAX_EXTRA_PORTS, MultiplayerRole, format_room_code_display,
};

use crate::components::motion::{
    SegmentedItem, SegmentedStyle, loading_spinner, page_enter, pulsing_status_dot,
    sliding_segmented_bar,
};
use crate::components::scroll_box::smooth_scroll_y_with_reset;
use crate::managers::{AppStore, MultiplayerManager, NavAction, next_page_instance_id};
use crate::state::MultiplayerSetupTab;

/// 内置联机独立页面视图实体。
pub struct MultiplayerPage {
    page_id: u64,
    store: Entity<AppStore>,
    multiplayer: Entity<MultiplayerManager>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    mp_room_name_input: Entity<InputState>,
    mp_host_port_input: Entity<InputState>,
    mp_host_password_input: Entity<InputState>,
    mp_extra_port_input: Entity<InputState>,
    mp_join_code_input: Entity<InputState>,
    mp_join_password_input: Entity<InputState>,
    setup_tab: MultiplayerSetupTab,
    setup_tab_seq: u64,
    advanced_open: bool,
    extra_ports: Vec<ExtraPortSpec>,
    extra_port_proto: ExtraPortProtocol,
    selected_lan_port: Option<u16>,
    max_players: u8,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavAction> for MultiplayerPage {}

impl MultiplayerPage {
    pub fn new(
        store: Entity<AppStore>,
        multiplayer: Entity<MultiplayerManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let default_max_players = store.read(cx).state.config.mp_default_max_players;
        multiplayer.update(cx, |m, cx| m.on_page_enter(cx));

        let mp_room_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("例如：周末生存小窝（留空自动生成）"));
        let mp_host_port_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("如 54321（或点击上方世界自动填充）")
        });
        let mp_host_password_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("留空则无需密码");
            s.set_masked(true, window, cx);
            s
        });
        let mp_extra_port_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("例如：24454（语音模组端口）"));
        let mp_join_code_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("例如：AB3K9P"));
        let mp_join_password_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("如房主设了密码请填写");
            s.set_masked(true, window, cx);
            s
        });

        let sub_store = cx.observe(&store, |_, _, cx| cx.notify());
        let sub_mp = cx.observe(&multiplayer, |_, _, cx| cx.notify());

        Self {
            page_id: next_page_instance_id(),
            store,
            multiplayer,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            mp_room_name_input,
            mp_host_port_input,
            mp_host_password_input,
            mp_extra_port_input,
            mp_join_code_input,
            mp_join_password_input,
            setup_tab: MultiplayerSetupTab::Host,
            setup_tab_seq: 0,
            advanced_open: false,
            extra_ports: Vec::new(),
            extra_port_proto: ExtraPortProtocol::Udp,
            selected_lan_port: None,
            max_players: default_max_players,
            _subscriptions: vec![sub_store, sub_mp],
        }
    }

    /// 点选自动发现的本地局域网世界，自动回填端口与房间标题。
    fn select_lan_world(
        &mut self,
        port: u16,
        motd: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_lan_port = Some(port);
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

    /// 读取输入框端口并添加到高级附加端口列表。
    fn submit_extra_port_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.mp_extra_port_input.read(cx).value().trim().to_string();
        let Ok(port) = raw.parse::<u16>() else {
            self.store
                .update(cx, |s, cx| s.show_toast("请输入有效的端口号（1024~65535）", cx));
            return;
        };
        if port < 1024 {
            self.store
                .update(cx, |s, cx| s.show_toast("端口号必须位于 1024~65535 之间", cx));
            return;
        }
        if self.extra_ports.len() >= MAX_EXTRA_PORTS {
            self.store.update(cx, |s, cx| {
                s.show_toast(format!("最多仅支持附加 {MAX_EXTRA_PORTS} 个模组端口"), cx);
            });
            return;
        }
        let spec = ExtraPortSpec {
            protocol: self.extra_port_proto,
            service_port: port,
        };
        if self
            .extra_ports
            .iter()
            .any(|p| p.protocol == spec.protocol && p.service_port == spec.service_port)
        {
            self.store
                .update(cx, |s, cx| s.show_toast("该附加端口已在列表中", cx));
            return;
        }
        self.extra_ports.push(spec);
        self.mp_extra_port_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        cx.notify();
    }

    /// 房主发起建房（开房前由后端执行本地 MC SLP 探活）。
    fn start_host_multiplayer_room(&mut self, cx: &mut Context<Self>) {
        if self.multiplayer.read(cx).busy {
            return;
        }
        let port_raw = self.mp_host_port_input.read(cx).value().trim().to_string();
        let port = if port_raw.is_empty() {
            self.selected_lan_port.or_else(|| {
                self.multiplayer
                    .read(cx)
                    .lan_worlds
                    .first()
                    .map(|w| w.port)
            })
        } else {
            port_raw.parse::<u16>().ok()
        };
        let Some(local_mc_port) = port.filter(|&p| p >= 1024) else {
            self.multiplayer.update(cx, |m, cx| {
                m.set_error(
                    "请先在游戏中开启「对局域网开放」，或手动输入有效的本地 MC 端口（1024~65535）"
                        .into(),
                    cx,
                );
            });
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

        let (signaling_url, runtime_dir) = {
            let store = self.store.read(cx);
            (
                store.state.config.mp_signaling_url.clone(),
                store.state.runtimes_dir(),
            )
        };

        let params = HostRoomParams {
            local_mc_port,
            room_name,
            max_players: self.max_players,
            password,
            extra_ports: self.extra_ports.clone(),
            signaling_url,
            runtime_dir,
        };
        self.multiplayer
            .update(cx, |m, cx| m.start_host(params, cx));
    }

    /// 访客输入 6 位房间码加入房间。
    fn join_multiplayer_room(&mut self, cx: &mut Context<Self>) {
        if self.multiplayer.read(cx).busy {
            return;
        }
        let room_code = self.mp_join_code_input.read(cx).value().trim().to_string();
        if room_code.is_empty() {
            self.multiplayer.update(cx, |m, cx| {
                m.set_error("请输入房主分享的 6 位房间码".into(), cx);
            });
            return;
        }
        let password_raw = self
            .mp_join_password_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let password = (!password_raw.is_empty()).then_some(password_raw);

        let (signaling_url, runtime_dir) = {
            let store = self.store.read(cx);
            (
                store.state.config.mp_signaling_url.clone(),
                store.state.runtimes_dir(),
            )
        };

        let params = JoinRoomParams {
            room_code,
            password,
            signaling_url,
            runtime_dir,
        };
        self.multiplayer.update(cx, |m, cx| m.join_room(params, cx));
    }

    fn leave_multiplayer_room(&mut self, cx: &mut Context<Self>) {
        self.multiplayer.update(cx, |m, cx| m.leave_room(cx));
    }

    fn kick_multiplayer_peer(&mut self, guest_ip: Ipv4Addr, cx: &mut Context<Self>) {
        self.multiplayer.update(cx, |m, _| m.kick_peer(guest_ip));
        self.store
            .update(cx, |s, cx| s.show_toast(format!("已踢出并封禁访客 {guest_ip}"), cx));
    }

    fn copy_text_with_toast(&mut self, text: String, msg: &'static str, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.copy_text(&text, msg, cx));
    }
}

impl Render for MultiplayerPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        render_multiplayer_view(self, window, cx)
    }
}

/// 渲染内置联机主视图（顶部标题栏与页签切换条固定，仅下方内容区滚动）。
fn render_multiplayer_view(
    page: &MultiplayerPage,
    window: &mut Window,
    cx: &mut Context<MultiplayerPage>,
) -> impl IntoElement {
    let colors = page.store.read(cx).state.colors();
    let mp = page.multiplayer.read(cx);
    let active_room = mp.active_room.clone();
    let error = mp.error.clone();
    let scroll_reset_epoch = page.setup_tab_seq;

    let fixed_header = div()
        .w_full()
        .flex_shrink_0()
        .px(px(24.))
        .pt(px(20.))
        .pb(px(14.))
        .border_b_1()
        .border_color(colors.border.opacity(0.6))
        .flex()
        .flex_col()
        .gap(px(12.))
        // 顶部标题栏
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(22.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("内置联机"),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(colors.muted)
                                .child("纯 P2P 直连不中继"),
                        ),
                )
                .child(
                    div()
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(999.))
                        .bg(colors.mint_soft)
                        .border_1()
                        .border_color(colors.mint)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.mint)
                        .child("纯 P2P 零中继"),
                ),
        )
        // 未连接态：固定在顶栏下方的左右滑动页签切换条
        .when(active_room.is_none(), |header| {
            header.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(render_setup_tab_bar(page, window, cx)),
            )
        })
        // 错误横幅
        .when_some(error, |this, err| {
            this.child(
                div()
                    .w_full()
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(px(11.))
                    .bg(colors.wattle.opacity(0.12))
                    .border_1()
                    .border_color(colors.wattle)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(12.5))
                            .text_color(colors.wattle)
                            .child(err),
                    )
                    .child(
                        div()
                            .id("mp-dismiss-error")
                            .cursor_pointer()
                            .text_color(colors.wattle)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.multiplayer.update(cx, |m, cx| m.dismiss_error(cx));
                            }))
                            .child(Icon::new(IconName::X).xsmall()),
                    ),
            )
        });

    let scroll_body =
        div()
            .w_full()
            .px(px(24.))
            .py(px(18.))
            .child(if let Some(room) = active_room {
                render_connected_panel(page, &room, cx).into_any_element()
            } else {
                render_setup_panels(page, cx).into_any_element()
            });

    div()
        .id(("multiplayer-page-root", page.page_id))
        .track_focus(&page.focus_handle)
        .size_full()
        .flex()
        .flex_col()
        .child(fixed_header)
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .child(smooth_scroll_y_with_reset(
                    ("multiplayer-scroll", page.page_id),
                    &page.scroll_handle,
                    scroll_reset_epoch,
                    scroll_body,
                )),
        )
}

fn render_connected_panel(
    page: &MultiplayerPage,
    room: &ActiveRoomSummary,
    cx: &mut Context<MultiplayerPage>,
) -> impl IntoElement {
    let colors = page.store.read(cx).state.colors();
    let host_metrics = page.multiplayer.read(cx).host_metrics.clone();
    let display_code = format_room_code_display(&room.room_code);
    let copy_code = display_code.clone();
    let is_host = room.role == MultiplayerRole::Host;
    let connect_addr = format!("127.0.0.1:{}", room.local_connect_port);
    let copy_addr = connect_addr.clone();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(16.))
        // 房间核心信息卡
        .child(
            div()
                .w_full()
                .p(px(20.))
                .rounded(px(16.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .gap(px(16.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(px(8.))
                                        .bg(colors.accent_soft)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.accent_fg)
                                        .child(if is_host { "房主" } else { "访客" }),
                                )
                                .child(
                                    div()
                                        .text_size(px(17.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child(room.room_name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(colors.muted)
                                        .child(format!("MC {}", room.mc_version)),
                                ),
                        )
                        .child(
                            div()
                                .id("mp-leave-btn")
                                .px(px(14.))
                                .py(px(8.))
                                .rounded(px(10.))
                                .bg(colors.wattle.opacity(0.12))
                                .border_1()
                                .border_color(colors.wattle)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.wattle)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.85))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.leave_multiplayer_room(cx);
                                }))
                                .child(if is_host { "关闭房间" } else { "退出房间" }),
                        ),
                )
                // 房间码大号展示 + 一键复制
                .child(
                    div()
                        .w_full()
                        .p(px(14.))
                        .rounded(px(12.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(colors.muted)
                                        .child("联机房间码（分享给好友加入）"),
                                )
                                .child(
                                    div()
                                        .text_size(px(26.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child(display_code),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.))
                                .when_some(room.peer_rtt_ms, |this, rtt| {
                                    this.child(
                                        div()
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded(px(8.))
                                            .bg(colors.mint_soft)
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(colors.mint)
                                            .child(format!("引导延迟 {rtt} ms")),
                                    )
                                })
                                .child(
                                    div()
                                        .id("mp-copy-code")
                                        .px(px(12.))
                                        .py(px(8.))
                                        .rounded(px(10.))
                                        .bg(colors.accent)
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.accent_fg)
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.copy_text_with_toast(
                                                copy_code.clone(),
                                                "房间码已复制到剪贴板",
                                                cx,
                                            );
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(Icon::new(IconName::Copy).xsmall())
                                        .child("复制房间码"),
                                ),
                        ),
                ),
        )
        // 房主专属：安全守卫统计与在线玩家管理
        .when(is_host, |this| {
            let peers = host_metrics.connected_peers.clone();
            let blocked = host_metrics.blocked_connections;
            let extra_summary = if room.extra_ports.is_empty() {
                "仅放行游戏主端口".to_string()
            } else {
                let list = room
                    .extra_ports
                    .iter()
                    .map(|(p, port)| format!("{}/{}", port, p.as_str().to_uppercase()))
                    .collect::<Vec<_>>()
                    .join("、");
                format!("已附加模组端口：{list}")
            };

            this.child(
                div()
                    .w_full()
                    .p(px(16.))
                    .rounded(px(14.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .gap(px(10.))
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
                                    .text_color(colors.text)
                                    .child("联机安全状态"),
                            )
                            .child(
                                div()
                                    .px(px(10.))
                                    .py(px(3.))
                                    .rounded(px(999.))
                                    .bg(colors.mint_soft)
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.mint)
                                    .child(format!("已拦截异常连接：{blocked} 次")),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(colors.muted)
                            .child(format!(
                                "本机游戏端口 {} · {extra_summary}",
                                room.local_connect_port
                            )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .p(px(16.))
                    .rounded(px(14.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(colors.text)
                            .child(format!(
                                "在线访客（{} / {}）",
                                peers.len(),
                                room.max_players
                            )),
                    )
                    .child(if peers.is_empty() {
                        div()
                            .py(px(12.))
                            .text_size(px(12.5))
                            .text_color(colors.muted)
                            .child("暂无访客进入游戏，将上方房间码分享给好友即可加入。")
                            .into_any_element()
                    } else {
                        let mut list = div().flex().flex_col().gap(px(8.));
                        for peer in peers {
                            let ip = peer.guest_ip;
                            list = list.child(
                                div()
                                    .w_full()
                                    .px(px(12.))
                                    .py(px(9.))
                                    .rounded(px(10.))
                                    .bg(colors.sidebar)
                                    .border_1()
                                    .border_color(colors.border)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(
                                                div()
                                                    .w(px(7.))
                                                    .h(px(7.))
                                                    .rounded(px(999.))
                                                    .bg(if peer.active_connections > 0 {
                                                        colors.mint
                                                    } else {
                                                        colors.accent
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(colors.text)
                                                    .child(peer.player_name),
                                            )
                                            .child(
                                                div()
                                                    .px(px(6.))
                                                    .py(px(1.5))
                                                    .rounded(px(6.))
                                                    .bg(if peer.active_connections > 0 {
                                                        colors.mint_soft
                                                    } else {
                                                        colors.accent_soft
                                                    })
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if peer.active_connections > 0 {
                                                        colors.mint
                                                    } else {
                                                        colors.accent_fg
                                                    })
                                                    .child(if peer.active_connections > 0 {
                                                        "游戏中"
                                                    } else {
                                                        "等待进服"
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(colors.muted)
                                                    .child(ip.to_string()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(("mp-kick-peer", u32::from(ip)))
                                            .px(px(10.))
                                            .py(px(4.))
                                            .rounded(px(8.))
                                            .bg(colors.wattle.opacity(0.12))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(colors.wattle)
                                            .cursor_pointer()
                                            .hover(|s| s.opacity(0.85))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.kick_multiplayer_peer(ip, cx);
                                            }))
                                            .child("踢出并封禁"),
                                    ),
                            );
                        }
                        list.into_any_element()
                    }),
            )
        })
        // 访客专属：自动局域网发现 + 兜底直连地址
        .when(!is_host, |this| {
            this.child(
                div()
                    .w_full()
                    .p(px(18.))
                    .rounded(px(14.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(14.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(colors.text)
                            .child("如何进入房主世界"),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(colors.muted)
                            .child("1. 打开 Minecraft → 「多人游戏」，底部局域网列表将自动显示「[Hatchy联机]」房间，双击即可进入。"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .p(px(12.))
                            .rounded(px(10.))
                            .bg(colors.sidebar)
                            .border_1()
                            .border_color(colors.border)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(colors.muted)
                                            .child("2. 若未自动刷新，可使用「直接连接」输入以下本机映射地址："),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.text)
                                            .child(connect_addr),
                                    ),
                            )
                            .child(
                                div()
                                    .id("mp-copy-local-addr")
                                    .flex_shrink_0()
                                    .px(px(12.))
                                    .py(px(7.))
                                    .rounded(px(9.))
                                    .bg(colors.card)
                                    .border_1()
                                    .border_color(colors.border)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.text)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text_with_toast(
                                            copy_addr.clone(),
                                            "本地直连地址已复制",
                                            cx,
                                        );
                                    }))
                                    .child("复制地址"),
                            ),
                    )
                    .when(!room.extra_ports.is_empty(), |card| {
                        let list = room
                            .extra_ports
                            .iter()
                            .map(|(p, port)| format!("{}/{}", port, p.as_str().to_uppercase()))
                            .collect::<Vec<_>>()
                            .join("、");
                        card.child(
                            div()
                                .text_size(px(12.))
                                .text_color(colors.mint)
                                .child(format!("已自动映射附加模组端口：{list}（进入 MC 游戏后自动生效）")),
                        )
                    }),
            )
        })
}

fn render_setup_tab_bar(
    page: &MultiplayerPage,
    window: &mut Window,
    cx: &mut Context<MultiplayerPage>,
) -> impl IntoElement {
    let colors = page.store.read(cx).state.colors();
    let active_index = match page.setup_tab {
        MultiplayerSetupTab::Host => 0,
        MultiplayerSetupTab::Join => 1,
    };

    sliding_segmented_bar(
        ("mp-setup-tabs", page.page_id),
        active_index,
        vec![
            SegmentedItem {
                id: "mp-tab-host",
                label: "创建房间（房主）",
                width_px: 152.0,
                on_click: Box::new(cx.listener(|this, _, _, cx| {
                    if this.setup_tab != MultiplayerSetupTab::Host {
                        this.setup_tab = MultiplayerSetupTab::Host;
                        this.setup_tab_seq = this.setup_tab_seq.wrapping_add(1);
                        cx.notify();
                    }
                })),
            },
            SegmentedItem {
                id: "mp-tab-join",
                label: "加入房间（访客）",
                width_px: 152.0,
                on_click: Box::new(cx.listener(|this, _, _, cx| {
                    if this.setup_tab != MultiplayerSetupTab::Join {
                        this.setup_tab = MultiplayerSetupTab::Join;
                        this.setup_tab_seq = this.setup_tab_seq.wrapping_add(1);
                        cx.notify();
                    }
                })),
            },
        ],
        SegmentedStyle {
            pad_px: 4.0,
            gap_px: 4.0,
            item_height_px: 34.0,
            text_size_px: 13.0,
            outer_radius_px: 12.0,
            pill_radius_px: 9.0,
            track_bg: colors.sidebar,
            border_color: colors.border,
            pill_bg: colors.accent,
            active_text: colors.accent_fg,
            inactive_text: colors.muted,
            hover_text: colors.text,
        },
        window,
        cx,
    )
}

fn render_setup_panels(
    page: &MultiplayerPage,
    cx: &mut Context<MultiplayerPage>,
) -> impl IntoElement {
    let active_tab = page.setup_tab;
    let tab_seq = page.setup_tab_seq;
    let reduce_motion = page.store.read(cx).state.config.reduce_motion;

    // 首次进入无横向位移；切换至「加入房间」从右侧滑入，切回「创建房间」从左侧滑入
    let slide_offset_x = if tab_seq == 0 {
        px(0.)
    } else {
        match active_tab {
            MultiplayerSetupTab::Host => px(-32.),
            MultiplayerSetupTab::Join => px(32.),
        }
    };

    let active_page = match active_tab {
        MultiplayerSetupTab::Host => render_host_setup_page(page, cx),
        MultiplayerSetupTab::Join => render_join_setup_page(page, cx),
    };

    div().w_full().overflow_hidden().child(page_enter(
        ("mp-setup-panel-slide", page.page_id.wrapping_mul(31).wrapping_add(tab_seq)),
        slide_offset_x,
        px(0.),
        reduce_motion,
        active_page,
    ))
}

/// 创建房间（房主）整页布局：左侧探测卡 + 表单卡，右侧开房指南 + 安全说明。
fn render_host_setup_page(
    page: &MultiplayerPage,
    cx: &mut Context<MultiplayerPage>,
) -> gpui_kit::Div {
    let colors = page.store.read(cx).state.colors();
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(16.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .child(render_host_setup_card(page, cx)),
        )
        .child(
            div()
                .w(px(268.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(render_guide_card(&colors, MultiplayerSetupTab::Host))
                .child(render_security_card_compact(&colors)),
        )
}

/// 加入房间（访客）整页布局：上行左右严格等高（输入房间码卡 + 加入指南卡），下行通栏安全与网络说明卡。
fn render_join_setup_page(
    page: &MultiplayerPage,
    cx: &mut Context<MultiplayerPage>,
) -> gpui_kit::Div {
    let colors = page.store.read(cx).state.colors();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_stretch()
                .gap(px(16.))
                .child(render_join_setup_card(page, cx))
                .child(
                    div()
                        .w(px(268.))
                        .flex_shrink_0()
                        .flex()
                        .child(render_guide_card(&colors, MultiplayerSetupTab::Join)),
                ),
        )
        .child(render_security_card_wide(&colors))
}

/// 表单字段上方小标题（支持右侧轻量标注如「可选」）。
fn render_field_label(
    label: &'static str,
    hint: Option<&'static str>,
    colors: &crate::theme::HatchyColors,
) -> gpui_kit::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.text)
                .child(label),
        )
        .when_some(hint, |el, text| {
            el.child(
                div()
                    .text_size(px(11.))
                    .text_color(colors.muted)
                    .child(text),
            )
        })
}

fn render_host_setup_card(
    page: &MultiplayerPage,
    cx: &mut Context<MultiplayerPage>,
) -> gpui_kit::Div {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let reduce_motion = store.state.config.reduce_motion;
    let mp = page.multiplayer.read(cx);
    let busy = mp.busy;
    let busy_label = mp.busy_label.clone();
    let lan_worlds = mp.lan_worlds.clone();
    let lan_count = lan_worlds.len();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(14.))
        // 卡片 1：本机局域网世界自动探测卡（带动态状态点）
        .child(
            div()
                .w_full()
                .p(px(16.))
                .rounded(px(16.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("本机局域网世界"),
                        )
                        .child(
                            div()
                                .px(px(9.))
                                .py(px(3.5))
                                .rounded(px(999.))
                                .bg(if lan_count > 0 {
                                    colors.mint_soft
                                } else {
                                    colors.accent_soft
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(if lan_count > 0 {
                                    pulsing_status_dot(
                                        "mp-lan-found-dot",
                                        7.0,
                                        colors.mint,
                                        false,
                                        reduce_motion,
                                    )
                                } else {
                                    pulsing_status_dot(
                                        "mp-lan-scan-dot",
                                        7.0,
                                        colors.accent,
                                        true,
                                        reduce_motion,
                                    )
                                })
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if lan_count > 0 {
                                            colors.mint
                                        } else {
                                            colors.accent_fg
                                        })
                                        .child(if lan_count > 0 {
                                            format!("已发现 {lan_count} 个")
                                        } else {
                                            "监听中 · UDP 4445".to_string()
                                        }),
                                ),
                        ),
                )
                .child(if lan_worlds.is_empty() {
                    div()
                        .px(px(11.))
                        .py(px(9.))
                        .rounded(px(10.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .child("在单人世界中点击「对局域网开放」即可自动识别，也可在下方手动填写本地端口。")
                        .into_any_element()
                } else {
                    let mut list = div().flex().flex_col().gap(px(6.));
                    for world in lan_worlds {
                        let port = world.port;
                        let motd = world.motd.clone();
                        let selected = page.selected_lan_port == Some(port);
                        list = list.child(
                            div()
                                .id(("mp-lan-world", u32::from(port)))
                                .px(px(11.))
                                .py(px(8.))
                                .rounded(px(10.))
                                .bg(if selected {
                                    colors.accent_soft
                                } else {
                                    colors.sidebar
                                })
                                .border_1()
                                .border_color(if selected {
                                    colors.accent
                                } else {
                                    colors.border
                                })
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_lan_world(port, motd.clone(), window, cx);
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.text)
                                        .truncate()
                                        .child(world.motd),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(11.5))
                                        .text_color(colors.muted)
                                        .child(format!("端口 {port}")),
                                ),
                        );
                    }
                    list.into_any_element()
                }),
        )
        // 卡片 2：房间参数紧凑表单卡
        .child(
            div()
                .w_full()
                .p(px(18.))
                .rounded(px(16.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .gap(px(14.))
                // 第 1 行：房间名称
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(render_field_label("房间名称", Some("可选"), &colors))
                        .child(Input::new(&page.mp_room_name_input)),
                )
                // 第 2 行双列：本地 MC 端口 + 房间密码
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(render_field_label("本地 MC 端口", None, &colors))
                                .child(Input::new(&page.mp_host_port_input)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(render_field_label("房间密码", Some("可选"), &colors))
                                .child(Input::new(&page.mp_host_password_input)),
                        ),
                )
                // 第 3 行：最大人数上限
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child("最大人数上限"),
                        )
                        .child({
                            let mut row = div().flex().flex_row().gap(px(6.));
                            for count in [4u8, 8, 12, 16] {
                                let active = page.max_players == count;
                                row = row.child(
                                    div()
                                        .id(("mp-max-p", u32::from(count)))
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(px(8.))
                                        .bg(if active {
                                            colors.accent_soft
                                        } else {
                                            colors.sidebar
                                        })
                                        .border_1()
                                        .border_color(if active {
                                            colors.accent
                                        } else {
                                            colors.border
                                        })
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if active {
                                            colors.accent_fg
                                        } else {
                                            colors.muted
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.max_players = count;
                                            this.store.update(cx, |s, cx| {
                                                s.set_mp_default_max_players(count, cx);
                                            });
                                            cx.notify();
                                        }))
                                        .child(format!("{count} 人")),
                                );
                            }
                            row
                        }),
                )
                // 可折叠：高级可选附加端口（最多 2 个）
                .child(render_extra_ports_section(page, cx))
                // 开房主按钮
                .child(
                    div()
                        .id("mp-start-host-btn")
                        .w_full()
                        .py(px(10.))
                        .rounded(px(11.))
                        .bg(colors.accent)
                        .text_size(px(13.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.accent_fg)
                        .cursor_pointer()
                        .when(busy, |d| d.opacity(0.65))
                        .hover(|s| s.opacity(0.92))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_host_multiplayer_room(cx);
                        }))
                        .when(busy, |d| d.child(loading_spinner(colors.accent_fg)))
                        .child(if busy {
                            busy_label
                        } else {
                            "创建联机房间".to_string()
                        }),
                ),
        )
}

fn render_join_setup_card(
    page: &MultiplayerPage,
    cx: &mut Context<MultiplayerPage>,
) -> gpui_kit::Div {
    let colors = page.store.read(cx).state.colors();
    let mp = page.multiplayer.read(cx);
    let busy = mp.busy;
    let busy_label = mp.busy_label.clone();

    div()
        .flex_1()
        .min_w(px(0.))
        .p(px(18.))
        .rounded(px(16.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .justify_between()
        .gap(px(14.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(14.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("输入房间码加入"),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(colors.muted)
                                .child("输入房主分享的 6 位房间码，自动建立加密 P2P 隧道并映射至本机。"),
                        ),
                )
                // 双列紧凑输入：房间码 + 可选房间密码
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(render_field_label("房间码", None, &colors))
                                .child(Input::new(&page.mp_join_code_input)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(render_field_label("房间密码", Some("可选"), &colors))
                                .child(Input::new(&page.mp_join_password_input)),
                        ),
                )
                // 进服方式提示条
                .child(
                    div()
                        .w_full()
                        .px(px(12.))
                        .py(px(9.))
                        .rounded(px(10.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(8.))
                        .child(
                            div()
                                .w(px(6.))
                                .h(px(6.))
                                .mt(px(5.))
                                .flex_shrink_0()
                                .rounded(px(999.))
                                .bg(colors.mint),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(11.5))
                                .text_color(colors.muted)
                                .child("连接后将在 Minecraft「多人游戏」局域网列表自动显示 [Hatchy联机] 房间，也支持使用本地地址直连。"),
                        ),
                ),
        )
        .child(
            div()
                .id("mp-join-room-btn")
                .w_full()
                .py(px(10.))
                .rounded(px(11.))
                .bg(colors.mint)
                .text_size(px(13.5))
                .font_weight(FontWeight::BOLD)
                .text_color(colors.bg)
                .cursor_pointer()
                .when(busy, |d| d.opacity(0.65))
                .hover(|s| s.opacity(0.92))
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.join_multiplayer_room(cx);
                }))
                .when(busy, |d| d.child(loading_spinner(colors.bg)))
                .child(if busy {
                    busy_label
                } else {
                    "加入联机房间".to_string()
                }),
        )
}

/// 开房 / 加入 3 步指引卡片（随页签切换内容，支持在等高行内自动拉伸）。
fn render_guide_card(
    colors: &crate::theme::HatchyColors,
    active_tab: MultiplayerSetupTab,
) -> gpui_kit::Div {
    let (guide_title, steps): (&str, [(&str, &str); 3]) = match active_tab {
        MultiplayerSetupTab::Host => (
            "开房指南",
            [
                ("开放局域网", "进入单人世界后点击「对局域网开放」"),
                ("创建联机房间", "自动识别已开放的本地游戏端口"),
                ("分享房间码", "将 6 位房间码发给好友即可直连进服"),
            ],
        ),
        MultiplayerSetupTab::Join => (
            "加入指南",
            [
                ("输入房间码", "填入房主分享的 6 位房间码与密码"),
                ("建立 P2P 隧道", "自动完成打洞并映射本地联机端口"),
                ("进入多人游戏", "在局域网列表双击「[Hatchy联机]」进服"),
            ],
        ),
    };

    let mut steps_list = div().flex().flex_col().gap(px(10.));
    for (idx, (title, desc)) in steps.into_iter().enumerate() {
        steps_list = steps_list.child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(9.))
                .child(
                    div()
                        .w(px(20.))
                        .h(px(20.))
                        .mt(px(1.))
                        .flex_shrink_0()
                        .rounded(px(999.))
                        .bg(colors.accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.accent_fg)
                        .child(format!("{}", idx + 1)),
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
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(colors.muted)
                                .child(desc),
                        ),
                ),
        );
    }

    div()
        .w_full()
        .p(px(16.))
        .rounded(px(16.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(FontWeight::BOLD)
                .text_color(colors.text)
                .child(guide_title),
        )
        .child(steps_list)
}

/// 侧栏竖排「安全与网络说明」卡片（用于创建房间页右侧）。
fn render_security_card_compact(colors: &crate::theme::HatchyColors) -> gpui_kit::Div {
    div()
        .w_full()
        .p(px(16.))
        .rounded(px(16.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap(px(7.))
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(FontWeight::BOLD)
                .text_color(colors.text)
                .child("安全与网络说明"),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(colors.muted)
                .child("• 纯 P2P 点对点直连，服务器不中继游戏流量。"),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(colors.muted)
                .child("• 仅允许游戏联机访问，自动拦截异常连接。"),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(colors.muted)
                .child("• 账号验证完全由游戏本体处理。"),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(colors.muted)
                .child("• 若连接超时，建议开启 IPv6 或将光猫改为桥接模式。"),
        )
}

/// 通栏 2×2「安全与网络说明」卡片（用于加入房间页下方，平衡整页视觉重心）。
fn render_security_card_wide(colors: &crate::theme::HatchyColors) -> gpui_kit::Div {
    let item = |title: &'static str, desc: &'static str| {
        div()
            .flex_1()
            .min_w(px(0.))
            .p(px(11.))
            .rounded(px(10.))
            .bg(colors.sidebar)
            .border_1()
            .border_color(colors.border)
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(colors.text)
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(colors.muted)
                    .child(desc),
            )
    };

    div()
        .w_full()
        .p(px(16.))
        .rounded(px(16.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(FontWeight::BOLD)
                .text_color(colors.text)
                .child("安全与网络说明"),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_stretch()
                .gap(px(10.))
                .child(item(
                    "纯 P2P 直连",
                    "玩家之间点对点加密直连，不经第三方服务器中继流量。",
                ))
                .child(item(
                    "联机安全防护",
                    "仅放行联机游戏流量，自动拦截外部异常扫描与非法访问。",
                )),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_stretch()
                .gap(px(10.))
                .child(item(
                    "账号验证零干涉",
                    "正版或离线账号校验完全由游戏本体处理，启动器不做额外干预。",
                ))
                .child(item(
                    "网络连接建议",
                    "若双方网络受限导致连接超时，建议开启 IPv6 或将光猫改为桥接。",
                )),
        )
}

fn render_extra_ports_section(
    page: &MultiplayerPage,
    cx: &mut Context<MultiplayerPage>,
) -> impl IntoElement {
    let colors = page.store.read(cx).state.colors();
    let expanded = page.advanced_open;
    let extra_ports = page.extra_ports.clone();
    let proto = page.extra_port_proto;
    let can_add = extra_ports.len() < MAX_EXTRA_PORTS;

    div()
        .w_full()
        .rounded(px(11.))
        .bg(colors.sidebar)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .child(
            div()
                .id("mp-toggle-advanced")
                .px(px(11.))
                .py(px(8.))
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.advanced_open = !this.advanced_open;
                    cx.notify();
                }))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child(format!(
                            "高级选项：附加模组端口（{}/{MAX_EXTRA_PORTS}）",
                            extra_ports.len()
                        )),
                )
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall()
                    .text_color(colors.muted),
                ),
        )
        .when(expanded, |box_el| {
            box_el.child(
                div()
                    .px(px(11.))
                    .pb(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(colors.muted)
                            .child("仅用于语音等需要额外端口的模组，仅对已进入游戏的访客开放。"),
                    )
                    // 手动添加行
                    .when(can_add, |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id("mp-extra-proto-toggle")
                                        .px(px(9.))
                                        .py(px(6.))
                                        .rounded(px(8.))
                                        .bg(colors.card)
                                        .border_1()
                                        .border_color(colors.border)
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.extra_port_proto = match this.extra_port_proto {
                                                ExtraPortProtocol::Udp => ExtraPortProtocol::Tcp,
                                                ExtraPortProtocol::Tcp => ExtraPortProtocol::Udp,
                                            };
                                            cx.notify();
                                        }))
                                        .child(proto.as_str().to_uppercase()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .child(Input::new(&page.mp_extra_port_input)),
                                )
                                .child(
                                    div()
                                        .id("mp-add-extra-port-btn")
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(8.))
                                        .bg(colors.accent)
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.accent_fg)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_extra_port_input(window, cx);
                                        }))
                                        .child("添加"),
                                ),
                        )
                    })
                    // 已添加列表
                    .when(!extra_ports.is_empty(), |this| {
                        let mut tags = div().flex().flex_row().flex_wrap().gap(px(6.));
                        for (idx, spec) in extra_ports.iter().enumerate() {
                            let label = format!(
                                "{}/{}",
                                spec.service_port,
                                spec.protocol.as_str().to_uppercase()
                            );
                            tags = tags.child(
                                div()
                                    .id(("mp-extra-tag", idx))
                                    .px(px(9.))
                                    .py(px(4.))
                                    .rounded(px(8.))
                                    .bg(colors.card)
                                    .border_1()
                                    .border_color(colors.border)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(11.5))
                                    .text_color(colors.text)
                                    .child(label)
                                    .child(
                                        div()
                                            .id(("mp-extra-rm", idx))
                                            .cursor_pointer()
                                            .text_color(colors.wattle)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if idx < this.extra_ports.len() {
                                                    this.extra_ports.remove(idx);
                                                    cx.notify();
                                                }
                                            }))
                                            .child(Icon::new(IconName::X).xsmall()),
                                    ),
                            );
                        }
                        this.child(tags)
                    }),
            )
        })
}
