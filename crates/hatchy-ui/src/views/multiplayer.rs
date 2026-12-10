//! 内置联机视图（EasyTier `--no-tun` 沙箱 + Hatchy 魔数认证 + L7 MC 协议守卫）。

use gpui_kit::assets::IconName;
use gpui_kit::component::input::Input;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder as _, px,
};
use hatchy_core::multiplayer::{
    ActiveRoomSummary, ExtraPortProtocol, MAX_EXTRA_PORTS, MultiplayerRole,
    format_room_code_display,
};

use crate::app::HatchyApp;
use crate::components::motion::{
    SegmentedItem, SegmentedStyle, loading_spinner, page_enter, pulsing_status_dot,
    sliding_segmented_bar,
};
use crate::components::scroll_box::isolated_scroll_y_with_reset;
use crate::state::MultiplayerSetupTab;

/// 渲染内置联机主视图（顶部标题栏与页签切换条固定，仅下方内容区滚动）。
pub fn render_multiplayer_view(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let colors = app.state.colors();
    let mp = &app.state.multiplayer;
    let active_room = mp.active_room.clone();
    let error = mp.error.clone();

    let scroll_reset_epoch = mp.setup_tab_seq;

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
                    .child(render_setup_tab_bar(app, window, cx)),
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
                                this.state.multiplayer.error = None;
                                cx.notify();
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
                render_connected_panel(app, &room, cx).into_any_element()
            } else {
                render_setup_panels(app, cx).into_any_element()
            });

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(fixed_header)
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .child(isolated_scroll_y_with_reset(
                    "multiplayer-scroll",
                    scroll_reset_epoch,
                    scroll_body,
                )),
        )
}

fn render_connected_panel(
    app: &HatchyApp,
    room: &ActiveRoomSummary,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let colors = app.state.colors();
    let mp = &app.state.multiplayer;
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
            let peers = mp.host_metrics.connected_peers.clone();
            let blocked = mp.host_metrics.blocked_connections;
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
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let colors = app.state.colors();
    let active_index = match app.state.multiplayer.setup_tab {
        MultiplayerSetupTab::Host => 0,
        MultiplayerSetupTab::Join => 1,
    };

    sliding_segmented_bar(
        "mp-setup-tabs",
        active_index,
        vec![
            SegmentedItem {
                id: "mp-tab-host",
                label: "创建房间（房主）",
                width_px: 152.0,
                on_click: Box::new(cx.listener(|this, _, _, cx| {
                    if this.state.multiplayer.setup_tab != MultiplayerSetupTab::Host {
                        this.state.multiplayer.setup_tab = MultiplayerSetupTab::Host;
                        this.state.multiplayer.setup_tab_seq =
                            this.state.multiplayer.setup_tab_seq.wrapping_add(1);
                        cx.notify();
                    }
                })),
            },
            SegmentedItem {
                id: "mp-tab-join",
                label: "加入房间（访客）",
                width_px: 152.0,
                on_click: Box::new(cx.listener(|this, _, _, cx| {
                    if this.state.multiplayer.setup_tab != MultiplayerSetupTab::Join {
                        this.state.multiplayer.setup_tab = MultiplayerSetupTab::Join;
                        this.state.multiplayer.setup_tab_seq =
                            this.state.multiplayer.setup_tab_seq.wrapping_add(1);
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

fn render_setup_panels(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> impl IntoElement {
    let mp = &app.state.multiplayer;
    let active_tab = mp.setup_tab;
    let tab_seq = mp.setup_tab_seq;
    let reduce_motion = app.state.config.reduce_motion;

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
        MultiplayerSetupTab::Host => render_host_setup_page(app, cx),
        MultiplayerSetupTab::Join => render_join_setup_page(app, cx),
    };

    div().w_full().overflow_hidden().child(page_enter(
        ("mp-setup-panel-slide", tab_seq),
        slide_offset_x,
        px(0.),
        reduce_motion,
        active_page,
    ))
}

/// 创建房间（房主）整页布局：左侧探测卡 + 表单卡，右侧开房指南 + 安全说明。
fn render_host_setup_page(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> gpui_kit::Div {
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
                .child(render_host_setup_card(app, cx)),
        )
        .child(
            div()
                .w(px(268.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(render_guide_card(app, MultiplayerSetupTab::Host))
                .child(render_security_card_compact(app)),
        )
}

/// 加入房间（访客）整页布局：上行左右严格等高（输入房间码卡 + 加入指南卡），下行通栏安全与网络说明卡。
fn render_join_setup_page(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> gpui_kit::Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(16.))
        // 第一行：左侧输入房间码卡与右侧加入指南卡严格等高对齐
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_stretch()
                .gap(px(16.))
                .child(render_join_setup_card(app, cx))
                .child(
                    div()
                        .w(px(268.))
                        .flex_shrink_0()
                        .flex()
                        .child(render_guide_card(app, MultiplayerSetupTab::Join)),
                ),
        )
        // 第二行：通栏 2×2 安全与网络说明卡片，视觉平衡无左下留白
        .child(render_security_card_wide(app))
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

fn render_host_setup_card(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> gpui_kit::Div {
    let colors = app.state.colors();
    let mp = &app.state.multiplayer;
    let busy = mp.busy;
    let reduce_motion = app.state.config.reduce_motion;
    let lan_count = mp.lan_worlds.len();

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
                .child(if mp.lan_worlds.is_empty() {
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
                    for world in &mp.lan_worlds {
                        let port = world.port;
                        let motd = world.motd.clone();
                        let selected = mp.selected_lan_port == Some(port);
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
                                        .child(world.motd.clone()),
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
                        .child(Input::new(&app.mp_room_name_input)),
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
                                .child(Input::new(&app.mp_host_port_input)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(render_field_label("房间密码", Some("可选"), &colors))
                                .child(Input::new(&app.mp_host_password_input)),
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
                                let active = mp.max_players == count;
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
                                            this.state.multiplayer.max_players = count;
                                            this.state.config.mp_default_max_players = count;
                                            this.state.save_config();
                                            cx.notify();
                                        }))
                                        .child(format!("{count} 人")),
                                );
                            }
                            row
                        }),
                )
                // 可折叠：高级可选附加端口（最多 2 个）
                .child(render_extra_ports_section(app, cx))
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
                            if !this.state.multiplayer.busy {
                                this.start_host_multiplayer_room(cx);
                            }
                        }))
                        .when(busy, |d| d.child(loading_spinner(colors.accent_fg)))
                        .child(if busy {
                            mp.busy_label.clone()
                        } else {
                            "创建联机房间".to_string()
                        }),
                ),
        )
}

fn render_join_setup_card(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> gpui_kit::Div {
    let colors = app.state.colors();
    let mp = &app.state.multiplayer;
    let busy = mp.busy;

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
                                .child(Input::new(&app.mp_join_code_input)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(render_field_label("房间密码", Some("可选"), &colors))
                                .child(Input::new(&app.mp_join_password_input)),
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
                    if !this.state.multiplayer.busy {
                        this.join_multiplayer_room(cx);
                    }
                }))
                .when(busy, |d| d.child(loading_spinner(colors.bg)))
                .child(if busy {
                    mp.busy_label.clone()
                } else {
                    "加入联机房间".to_string()
                }),
        )
}

/// 开房 / 加入 3 步指引卡片（随页签切换内容，支持在等高行内自动拉伸）。
fn render_guide_card(app: &HatchyApp, active_tab: MultiplayerSetupTab) -> gpui_kit::Div {
    let colors = app.state.colors();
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
fn render_security_card_compact(app: &HatchyApp) -> gpui_kit::Div {
    let colors = app.state.colors();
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
fn render_security_card_wide(app: &HatchyApp) -> gpui_kit::Div {
    let colors = app.state.colors();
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

fn render_extra_ports_section(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> impl IntoElement {
    let colors = app.state.colors();
    let mp = &app.state.multiplayer;
    let expanded = mp.advanced_open;
    let extra_ports = mp.extra_ports.clone();
    let proto = mp.extra_port_proto;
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
                    this.state.multiplayer.advanced_open = !this.state.multiplayer.advanced_open;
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
                                            this.state.multiplayer.extra_port_proto =
                                                match this.state.multiplayer.extra_port_proto {
                                                    ExtraPortProtocol::Udp => {
                                                        ExtraPortProtocol::Tcp
                                                    }
                                                    ExtraPortProtocol::Tcp => {
                                                        ExtraPortProtocol::Udp
                                                    }
                                                };
                                            cx.notify();
                                        }))
                                        .child(proto.as_str().to_uppercase()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .child(Input::new(&app.mp_extra_port_input)),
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
                                                if idx < this.state.multiplayer.extra_ports.len() {
                                                    this.state.multiplayer.extra_ports.remove(idx);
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
