//! 无边框自定义标题栏组件（原生拖拽、窗口控制、后台下载实时速率胶囊与主题热切换）。
//!
//! 关键设计：仅对左侧品牌与中间空白区施加 `WindowControlArea::Drag`，
//! 将右侧交互按钮（下载进度胶囊、主题快捷切换按钮）置于独立非拖拽区域，
//! 避免 Windows 下 `WM_NCHITTEST` 返回 `HTCAPTION` 拦截按钮点击事件。

use gpui_kit::assets::IconName as AssetIconName;
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::{
    AnyElement, Context, Decorations, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, StatefulInteractiveElement as _, Styled, Window, WindowControlArea, div,
    prelude::FluentBuilder as _, px,
};
use hatchy_storage::ThemeMode;

use crate::app::HatchyApp;
use crate::components::motion::{animated_theme_icon, animated_toggle_icon};
use crate::components::pixel_art::pixel_chick_logo;
use crate::state::{AppRoute, AppUpdateState};
use crate::theme::hex;

/// 渲染 Hatchy 定制无边框标题栏。
pub fn render_title_bar(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let (colors, is_dark, icon_pack, theme_label, update_pill) = {
        let store = app.store.read(cx);
        let colors = store.state.colors();
        let is_dark = store.state.effective_theme_mode() == ThemeMode::Dark;
        let icon_pack = store.state.config.icon_pack;
        let theme_label = store
            .state
            .active_custom_theme()
            .map(|spec| spec.name.clone())
            .unwrap_or_else(|| {
                if !is_dark {
                    "蛋壳奶白".to_string()
                } else {
                    "暖巢碳黑".to_string()
                }
            });
        let update_pill: Option<(String, bool)> = match &store.state.app_update_state {
            AppUpdateState::Available(u) => Some((format!("发现新版本 v{}", u.version), false)),
            AppUpdateState::Downloading {
                downloaded, total, ..
            } => {
                let pct = match total {
                    Some(t) if *t > 0 => ((*downloaded).saturating_mul(100) / *t).min(100),
                    _ => 0,
                };
                Some((format!("更新下载中 {pct}%"), false))
            }
            AppUpdateState::ReadyToInstall { update, .. } => {
                Some((format!("重启更新 v{}", update.version), true))
            }
            _ => None,
        };
        (colors, is_dark, icon_pack, theme_label, update_pill)
    };
    let is_server_mode = app.server_mode;
    let theme_icon = animated_theme_icon(
        "titlebar-theme-icon",
        is_dark,
        colors.beak,
        colors.accent,
        window,
        cx,
    );
    let mode_icon = animated_toggle_icon(
        "titlebar-mode-icon",
        is_server_mode,
        AssetIconName::Gamepad2,
        AssetIconName::Server,
        colors.beak,
        colors.mint,
        window,
        cx,
    );
    let download_pill = app
        .download
        .read(cx)
        .active_download
        .as_ref()
        .map(|snap| (snap.pill_text(), snap.paused));
    let server_download_pill = app
        .servers
        .read(cx)
        .install_progress
        .as_ref()
        .map(|snap| (snap.pill_text(), snap.paused, snap.cancelling));

    let is_macos = cfg!(target_os = "macos");
    let is_windows = cfg!(target_os = "windows");
    let is_linux = cfg!(target_os = "linux");
    let show_window_controls = !is_macos
        && (!is_linux || matches!(window.window_decorations(), Decorations::Client { .. }));
    let supported_controls = window.window_controls();
    let is_maximized = window.is_maximized();
    let left_pad = if is_macos && !window.is_fullscreen() {
        px(80.)
    } else {
        px(12.)
    };

    div()
        .id("hatchy-title-bar")
        .flex_shrink_0()
        .w_full()
        .h(px(40.))
        .pl(left_pad)
        .bg(colors.sidebar)
        .border_b_1()
        .border_color(colors.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        // 1. 左侧品牌 + 中间空白区：唯一承担原生窗口拖拽与双击最大化的区域
        .child(
            div()
                .id("titlebar-drag-region")
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .window_control_area(WindowControlArea::Drag)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .when(is_linux || is_macos, |el| {
                    el.on_mouse_down(MouseButton::Left, |ev, window, _| {
                        if ev.click_count >= 2 {
                            if cfg!(target_os = "macos") {
                                window.titlebar_double_click();
                            } else {
                                window.zoom_window();
                            }
                        } else {
                            window.start_window_move();
                        }
                    })
                })
                .child(pixel_chick_logo(icon_pack, 26.0))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.text)
                        .child("Hatchy"),
                )
                .child(
                    div()
                        .px(px(7.))
                        .py(px(2.))
                        .rounded(px(6.))
                        .bg(colors.accent_soft)
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.text)
                        .child("晓基!"),
                ),
        )
        // 2. 右侧独立交互区（脱离 Drag 区域，保证 Windows 下左键点击正常派发）
        .child(
            div()
                .flex_shrink_0()
                .h_full()
                .pr(px(8.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .when_some(update_pill, |this, (text, is_ready)| {
                    this.child(
                        div()
                            .id("titlebar-update-pill")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .px(px(10.))
                            .py(px(3.))
                            .rounded(px(999.))
                            .bg(colors.card)
                            .border_1()
                            .border_color(if is_ready { colors.mint } else { colors.accent })
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.card_hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |s, cx| s.open_update_modal(cx));
                            }))
                            .child(
                                div()
                                    .w(px(7.))
                                    .h(px(7.))
                                    .rounded(px(999.))
                                    .bg(if is_ready { colors.mint } else { colors.accent }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.text)
                                    .child(text),
                            ),
                    )
                })
                .when_some(download_pill, |this, (text, is_paused)| {
                    this.child(
                        div()
                            .id("titlebar-download-pill")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .px(px(10.))
                            .py(px(3.))
                            .rounded(px(999.))
                            .bg(colors.card)
                            .border_1()
                            .border_color(colors.border)
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.card_hover))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.switch_route(AppRoute::Download, window, cx);
                            }))
                            .child(
                                div()
                                    .w(px(7.))
                                    .h(px(7.))
                                    .rounded(px(999.))
                                    .bg(if is_paused { colors.muted } else { colors.beak }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.text)
                                    .child(text),
                            ),
                    )
                })
                .when_some(server_download_pill, |this, (text, is_paused, is_cancelling)| {
                    this.child(
                        div()
                            .id("titlebar-server-download-pill")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .px(px(10.))
                            .py(px(3.))
                            .rounded(px(999.))
                            .bg(colors.card)
                            .border_1()
                            .border_color(colors.border)
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.card_hover))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_server_create_page(window, cx);
                            }))
                            .child(
                                div()
                                    .w(px(7.))
                                    .h(px(7.))
                                    .rounded(px(999.))
                                    .bg(if is_cancelling {
                                        colors.wattle
                                    } else if is_paused {
                                        colors.beak
                                    } else {
                                        colors.mint
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.text)
                                    .child(text),
                            ),
                    )
                })
                .child(
                    div()
                        .id("titlebar-mode-toggle")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .px(px(9.))
                        .py(px(4.))
                        .rounded(px(8.))
                        .bg(colors.card)
                        .border_1()
                        .border_color(colors.border)
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.text)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_server_mode(window, cx);
                        }))
                        .child(mode_icon)
                        .child(if is_server_mode { "开服" } else { "游玩" }),
                )
                .child(
                    div()
                        .id("titlebar-theme-toggle")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .px(px(9.))
                        .py(px(4.))
                        .rounded(px(8.))
                        .bg(colors.card)
                        .border_1()
                        .border_color(colors.border)
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.text)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.store.update(cx, |s, cx| s.toggle_theme(window, cx));
                        }))
                        .child(theme_icon)
                        .child(theme_label),
                ),
        )
        // 3. 最右侧原生窗口控制按钮（Windows / Linux CSD）
        .when(show_window_controls, |bar| {
            bar.child(
                div()
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .when(supported_controls.minimize, |row| {
                        row.child(
                            div()
                                .id("win-ctrl-min")
                                .w(px(38.))
                                .h_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(colors.text)
                                .hover(|s| s.bg(colors.card_hover))
                                .when(is_windows, |el| {
                                    el.window_control_area(WindowControlArea::Min)
                                })
                                .when(is_linux, |el| {
                                    el.on_click(|_, window, _| window.minimize_window())
                                })
                                .child(Icon::new(IconName::WindowMinimize).small()),
                        )
                    })
                    .when(supported_controls.maximize, |row| {
                        row.child(
                            div()
                                .id("win-ctrl-max")
                                .w(px(38.))
                                .h_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(colors.text)
                                .hover(|s| s.bg(colors.card_hover))
                                .when(is_windows, |el| {
                                    el.window_control_area(WindowControlArea::Max)
                                })
                                .when(is_linux, |el| {
                                    el.on_click(|_, window, _| window.zoom_window())
                                })
                                .child(
                                    Icon::new(if is_maximized {
                                        IconName::WindowRestore
                                    } else {
                                        IconName::WindowMaximize
                                    })
                                    .small(),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id("win-ctrl-close")
                            .w(px(40.))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(colors.text)
                            .hover(|s| s.bg(hex(0xE81123)).text_color(hex(0xFFFFFF)))
                            .when(is_windows, |el| {
                                el.window_control_area(WindowControlArea::Close)
                            })
                            .when(is_linux, |el| {
                                el.on_click(|_, window, _| window.remove_window())
                            })
                            .child(Icon::new(IconName::WindowClose).small()),
                    ),
            )
        })
        .into_any_element()
}
