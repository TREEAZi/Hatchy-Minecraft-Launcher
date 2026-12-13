//! 启动器自动更新详情与下载进度弹窗组件。
//!
//! 功能：
//! - 展示新旧版本对比、发布日期、压缩包体积与多行更新日志
//! - 展示下载与 SHA-256 校验实时进度条、已下载字节数与速率，支持随时取消
//! - 下载就绪后检测游戏是否运行：运行中友好提示先退出游戏，空闲时一键「立即重启并更新」
//! - 支持「跳过此版本」与「稍后提醒」

use gpui_kit::assets::IconName;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, Context, FontWeight, HighlightStyle, InteractiveElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder as _, px,
    relative, rems,
};

use crate::app::HatchyApp;
use crate::components::motion::{animated_ratio, loading_spinner, modal_presence};
use crate::runtime::format_speed;
use crate::state::{AppUpdateState, HatchLaunchState};

/// 渲染全局启动器自动更新弹窗（支持 `Presence` 双向平滑进出场）。
pub fn render_update_modal(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> Option<AnyElement> {
    let store = app.store.read(cx);
    let colors = store.state.colors();
    let update_state = store.state.app_update_state.clone();
    let open = store.state.update_modal_open && update_state.available_update().is_some();

    let Some(update) = update_state.available_update().cloned() else {
        // 即使没有关联更新信息也保持 Presence key 稳定，确保关闭后平滑离场
        let on_empty_close = cx.listener(|this, _, _, cx| {
            this.store.update(cx, |s, cx| s.close_update_modal(cx));
        });
        return modal_presence(
            "app-update-modal-presence",
            false,
            window,
            cx,
            on_empty_close,
            move || div().w(px(460.)),
        );
    };

    let game_active = !matches!(store.state.launch_state, HatchLaunchState::Idle);
    let bg_download_active =
        app.download.read(cx).is_installing_busy() || store.state.java_download.is_some();

    let (is_downloading, is_ready, error_msg, dl_ratio, dl_stage, dl_detail) = match &update_state {
        AppUpdateState::Downloading {
            downloaded,
            total,
            speed_bps,
            stage,
            ..
        } => {
            let ratio = match total {
                Some(t) if *t > 0 => (*downloaded as f32 / *t as f32).clamp(0.02, 1.0),
                _ => 0.15,
            };
            let pct = match total {
                Some(t) if *t > 0 => ((*downloaded).saturating_mul(100) / *t).min(100),
                _ => 0,
            };
            let size_text = match total {
                Some(t) if *t > 0 => {
                    format!("{} / {}", format_bytes(*downloaded), format_bytes(*t))
                }
                _ => format_bytes(*downloaded),
            };
            let speed_text = if *speed_bps > 0 {
                format!(" · {}", format_speed(*speed_bps))
            } else {
                String::new()
            };
            (
                true,
                false,
                None,
                ratio,
                stage.clone(),
                format!("{pct}% · {size_text}{speed_text}"),
            )
        }
        AppUpdateState::ReadyToInstall { .. } => (
            false,
            true,
            None,
            1.0,
            "更新包已通过 SHA-256 校验并解压就绪".to_string(),
            String::new(),
        ),
        AppUpdateState::Error { message, .. } => (
            false,
            false,
            Some(message.clone()),
            0.0,
            String::new(),
            String::new(),
        ),
        _ => (false, false, None, 0.0, String::new(), String::new()),
    };

    let smooth_ratio = animated_ratio("app-update-dl-ratio", dl_ratio, window, cx);

    let title_text = if is_ready {
        "更新包已就绪"
    } else if is_downloading {
        "正在下载新版本"
    } else {
        "发现 Hatchy 新版本"
    };

    let notes_markdown = if update.notes.trim().is_empty() {
        "本次更新包含功能优化与稳定性改进。".to_string()
    } else {
        update.notes.trim().to_string()
    };

    // 针对弹窗紧凑空间微调 Markdown 排版间距与标题字号
    let notes_style = TextViewStyle::default()
        .paragraph_gap(rems(0.45))
        .heading_font_size(|level, _| match level {
            1 => px(15.),
            2 => px(14.),
            3 => px(13.),
            _ => px(12.5),
        })
        .inline_code(HighlightStyle {
            background_color: Some(colors.card),
            ..Default::default()
        });

    let size_badge = if update.size > 0 {
        Some(format_bytes(update.size))
    } else {
        None
    };

    let on_backdrop_close = cx.listener(|this, _, _, cx| {
        this.store.update(cx, |s, cx| s.close_update_modal(cx));
    });
    let on_close_btn = cx.listener(|this, _, _, cx| {
        this.store.update(cx, |s, cx| s.close_update_modal(cx));
    });
    let on_hide_bg_btn = cx.listener(|this, _, _, cx| {
        this.store.update(cx, |s, cx| s.close_update_modal(cx));
    });
    let on_ready_later_btn = cx.listener(|this, _, _, cx| {
        this.store.update(cx, |s, cx| s.close_update_modal(cx));
    });
    let on_later_btn = cx.listener(|this, _, _, cx| {
        this.store.update(cx, |s, cx| s.close_update_modal(cx));
    });
    let on_skip_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.skip_available_update_version(cx));
    });
    let on_download_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.start_app_update_download(cx));
    });
    let on_cancel_dl_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.cancel_app_update_download(cx));
    });
    let on_restart_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.restart_and_apply_update(cx));
    });

    modal_presence(
        "app-update-modal-presence",
        open,
        window,
        cx,
        on_backdrop_close,
        move || {
            div()
                .w(px(480.))
                .p(px(20.))
                .rounded(px(16.))
                .bg(colors.modal_surface())
                .border_1()
                .border_color(colors.border)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(14.))
                // 1. 顶部标题行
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
                                .gap(px(8.))
                                .child(
                                    Icon::new(if is_ready {
                                        IconName::Check
                                    } else {
                                        IconName::ArrowDown
                                    })
                                    .small()
                                    .text_color(if is_ready {
                                        colors.mint
                                    } else {
                                        colors.beak
                                    }),
                                )
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child(title_text),
                                ),
                        )
                        .child(
                            div()
                                .id("update-modal-close")
                                .w(px(28.))
                                .h(px(28.))
                                .rounded(px(8.))
                                .bg(colors.sidebar)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(on_close_btn)
                                .child(Icon::new(IconName::X).xsmall().text_color(colors.muted)),
                        ),
                )
                // 2. 版本对比、日期与包体积信息条
                .child(
                    div()
                        .p(px(11.))
                        .rounded(px(11.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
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
                                .gap(px(7.))
                                .child(
                                    div()
                                        .px(px(7.))
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .bg(colors.card)
                                        .border_1()
                                        .border_color(colors.border)
                                        .text_size(px(11.5))
                                        .text_color(colors.muted)
                                        .child(format!("v{}", update.current_version)),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(colors.muted)
                                        .child("→"),
                                )
                                .child(
                                    div()
                                        .px(px(8.))
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .bg(colors.accent_soft)
                                        .border_1()
                                        .border_color(colors.accent)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child(format!("v{}", update.version)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .when(!update.pub_date.is_empty(), |row| {
                                    row.child(format!("发布于 {}", update.pub_date))
                                })
                                .when_some(size_badge, |row, sz| row.child(format!("· {sz}"))),
                        ),
                )
                // 3. 更新日志正文区（带高度上限防止超长日志溢出）
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child("更新内容"),
                        )
                        .child(
                            div()
                                .id("update-modal-notes")
                                .w_full()
                                .max_h(px(210.))
                                .overflow_y_scroll()
                                .p(px(11.))
                                .rounded(px(10.))
                                .bg(colors.sidebar)
                                .border_1()
                                .border_color(colors.border)
                                .child(
                                    TextView::markdown("update-modal-notes-md", notes_markdown)
                                        .style(notes_style)
                                        .selectable(true)
                                        .w_full()
                                        .text_size(px(12.))
                                        .text_color(colors.text),
                                ),
                        ),
                )
                // 4. 下载进度条（下载中显示）
                .when(is_downloading, |el| {
                    el.child(
                        div()
                            .p(px(11.))
                            .rounded(px(10.))
                            .bg(colors.sidebar)
                            .border_1()
                            .border_color(colors.border)
                            .flex()
                            .flex_col()
                            .gap(px(7.))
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
                                            .gap(px(6.))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(colors.text)
                                            .child(loading_spinner(colors.accent))
                                            .child(dl_stage.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(colors.muted)
                                            .child(dl_detail.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(8.))
                                    .rounded(px(999.))
                                    .bg(colors.card)
                                    .border_1()
                                    .border_color(colors.border)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(smooth_ratio))
                                            .bg(colors.accent),
                                    ),
                            ),
                    )
                })
                // 5. 就绪提示条（含游戏运行中或后台下载中保护提醒）
                .when(is_ready, |el| {
                    el.child(
                        div()
                            .p(px(10.))
                            .rounded(px(10.))
                            .bg(colors.sidebar)
                            .border_1()
                            .border_color(if game_active || bg_download_active {
                                colors.beak
                            } else {
                                colors.mint
                            })
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if game_active || bg_download_active {
                                        colors.beak
                                    } else {
                                        colors.mint
                                    })
                                    .child(if game_active {
                                        "更新包已就绪，请先退出当前运行中的游戏后再重启更新"
                                    } else if bg_download_active {
                                        "更新包已就绪，请等待当前资源下载任务完成后再重启更新"
                                    } else {
                                        "更新包已通过 SHA-256 校验，正在自动重启完成更新（也可点击下方按钮立即重启）"
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .child("原版本将自动备份为 .bak，若替换异常会自动回滚并保留全部数据。"),
                            ),
                    )
                })
                // 6. 简短友好错误提示条
                .when_some(error_msg, |el, msg| {
                    el.child(
                        div()
                            .p(px(10.))
                            .rounded(px(10.))
                            .bg(colors.sidebar)
                            .border_1()
                            .border_color(colors.wattle)
                            .text_size(px(12.))
                            .text_color(colors.wattle)
                            .child(msg),
                    )
                })
                // 7. 底部操作按钮区
                .child(
                    div()
                        .pt(px(6.))
                        .border_t_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div().when(!is_downloading && !is_ready, |slot| {
                                slot.child(
                                    div()
                                        .id("update-modal-skip")
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(8.))
                                        .text_size(px(11.5))
                                        .text_color(colors.muted)
                                        .cursor_pointer()
                                        .hover(|s| {
                                            s.bg(colors.sidebar).text_color(colors.text)
                                        })
                                        .on_click(on_skip_btn)
                                        .child("跳过此版本"),
                                )
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .when(is_downloading, |row| {
                                    row.child(
                                        div()
                                            .id("update-modal-hide-bg")
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(colors.sidebar)
                                            .border_1()
                                            .border_color(colors.border)
                                            .text_size(px(12.))
                                            .text_color(colors.text)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.card_hover))
                                            .on_click(on_hide_bg_btn)
                                            .child("后台下载"),
                                    )
                                    .child(
                                        div()
                                            .id("update-modal-cancel-dl")
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(colors.sidebar)
                                            .border_1()
                                            .border_color(colors.wattle)
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(colors.wattle)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.card_hover))
                                            .on_click(on_cancel_dl_btn)
                                            .child("取消下载"),
                                    )
                                })
                                .when(is_ready, |row| {
                                    let blocked = game_active || bg_download_active;
                                    row.child(
                                        div()
                                            .id("update-modal-ready-later")
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(colors.sidebar)
                                            .border_1()
                                            .border_color(colors.border)
                                            .text_size(px(12.))
                                            .text_color(colors.muted)
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.bg(colors.card_hover).text_color(colors.text)
                                            })
                                            .on_click(on_ready_later_btn)
                                            .child("稍后重启"),
                                    )
                                    .child(
                                        div()
                                            .id("update-modal-restart-now")
                                            .px(px(14.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(if blocked {
                                                colors.sidebar
                                            } else {
                                                colors.accent
                                            })
                                            .border_1()
                                            .border_color(if blocked {
                                                colors.border
                                            } else {
                                                colors.accent
                                            })
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if blocked {
                                                colors.muted
                                            } else {
                                                colors.accent_fg
                                            })
                                            .cursor_pointer()
                                            .when(!blocked, |el| {
                                                el.hover(|s| s.bg(colors.accent_hover))
                                            })
                                            .on_click(on_restart_btn)
                                            .child("立即重启并更新"),
                                    )
                                })
                                .when(!is_downloading && !is_ready, |row| {
                                    row.child(
                                        div()
                                            .id("update-modal-later")
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(colors.sidebar)
                                            .border_1()
                                            .border_color(colors.border)
                                            .text_size(px(12.))
                                            .text_color(colors.muted)
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.bg(colors.card_hover).text_color(colors.text)
                                            })
                                            .on_click(on_later_btn)
                                            .child("稍后提醒"),
                                    )
                                    .child(
                                        div()
                                            .id("update-modal-download-now")
                                            .px(px(14.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(colors.accent)
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.accent_fg)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.accent_hover))
                                            .on_click(on_download_btn)
                                            .child("立即下载更新"),
                                    )
                                }),
                        ),
                )
        },
    )
}

fn format_bytes(bytes: u64) -> String {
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
