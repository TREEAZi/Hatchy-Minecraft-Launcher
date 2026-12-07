//! 实时运行日志视图（Phase 3 完整实现）。
//!
//! 特性：
//! - 5000 行环形缓冲区 + GPUI `uniform_list` 虚拟列表渲染，高刷长日志零卡顿
//! - INFO / WARN / ERROR 级别着色与实时筛选统计
//! - 一键复制筛选后日志到系统剪贴板、一键滚动到底部与清空缓冲区

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, div, prelude::FluentBuilder as _, px, uniform_list,
};

use crate::app::HatchyApp;
use crate::components::scroll_box::smooth_uniform_list_wrap;
use crate::state::{LogFilter, LogLevel, MAX_LOG_LINES};
use crate::theme::hex;

/// 渲染实时运行日志页。
pub fn render_logs_view(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> impl IntoElement {
    let colors = app.state.colors();
    let total = app.state.logs.len();
    let active_filter = app.state.log_filter;

    let info_count = app
        .state
        .logs
        .iter()
        .filter(|e| e.level == LogLevel::Info)
        .count();
    let warn_count = app
        .state
        .logs
        .iter()
        .filter(|e| e.level == LogLevel::Warn)
        .count();
    let err_count = app
        .state
        .logs
        .iter()
        .filter(|e| e.level == LogLevel::Error)
        .count();

    let filtered = app.state.filtered_logs();
    let filtered_len = filtered.len();

    let filter_pill =
        |id: &'static str, label: String, filter: LogFilter, accent: gpui_kit::Hsla| {
            let active = filter == active_filter;
            div()
                .id(id)
                .px(px(10.))
                .py(px(4.))
                .rounded(px(8.))
                .bg(if active { accent } else { colors.card })
                .border_1()
                .border_color(if active { accent } else { colors.border })
                .text_size(px(11.5))
                .font_weight(if active {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active { hex(0x1C1917) } else { colors.muted })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.log_filter = filter;
                    cx.notify();
                }))
                .child(label)
        };

    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        // 标题与操作按钮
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
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(18.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("实时运行日志"),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(colors.muted)
                                .child(format!(
                                    "GPUI 虚拟列表 + 环形缓冲区（当前 {total} / {MAX_LOG_LINES} 行）"
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("logs-open-launcher-dir-btn")
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(12.))
                                .text_color(colors.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_launcher_logs_dir(cx);
                                }))
                                .child(Icon::new(IconName::FolderOpen).xsmall())
                                .child("启动器日志目录"),
                        )
                        .child(
                            div()
                                .id("logs-copy-btn")
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(12.))
                                .text_color(colors.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.copy_filtered_logs(cx);
                                }))
                                .child(Icon::new(IconName::Copy).xsmall())
                                .child("复制日志"),
                        )
                        .child(
                            div()
                                .id("logs-scroll-bottom-btn")
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .text_size(px(12.))
                                .text_color(colors.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.scroll_logs_to_bottom(cx);
                                }))
                                .child("回到底部"),
                        )
                        .child(
                            div()
                                .id("logs-clear-btn")
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .text_size(px(12.))
                                .text_color(colors.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.logs.clear();
                                    this.state
                                        .push_log(false, "[Hatchy/INFO] 已清空当前日志显示缓冲区");
                                    cx.notify();
                                }))
                                .child("清空"),
                        ),
                ),
        )
        // 自动崩溃诊断中文友好提示卡片（仅在游戏非零退出诊断命中时展示）
        .when_some(app.state.last_crash_diagnosis.clone(), |this, diag| {
            this.child(
                div()
                    .flex_shrink_0()
                    .p(px(13.))
                    .rounded(px(12.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.wattle)
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.wattle)
                                    .child(format!("崩溃自动诊断：{}", diag.title)),
                            )
                            .child(
                                div()
                                    .id("logs-dismiss-crash-diag")
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(colors.sidebar)
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.last_crash_diagnosis = None;
                                        cx.notify();
                                    }))
                                    .child("收起"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(colors.text)
                            .child(diag.summary),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .children(diag.suggestions.into_iter().enumerate().map(|(i, s)| {
                                div()
                                    .text_size(px(11.5))
                                    .text_color(colors.muted)
                                    .child(format!("{}. {s}", i + 1))
                            })),
                    )
                    .when_some(diag.matched_line, |el, matched| {
                        el.child(
                            div()
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(6.))
                                .bg(colors.sidebar)
                                .text_size(px(11.))
                                .text_color(colors.wattle)
                                .truncate()
                                .child(format!("关键日志：{matched}")),
                        )
                    }),
            )
        })
        // 级别筛选条
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(filter_pill(
                    "log-filter-all",
                    format!("全部 ({total})"),
                    LogFilter::All,
                    colors.accent,
                ))
                .child(filter_pill(
                    "log-filter-info",
                    format!("INFO ({info_count})"),
                    LogFilter::Info,
                    hex(0x34D399),
                ))
                .child(filter_pill(
                    "log-filter-warn",
                    format!("WARN ({warn_count})"),
                    LogFilter::Warn,
                    hex(0xFDE047),
                ))
                .child(filter_pill(
                    "log-filter-error",
                    format!("ERROR ({err_count})"),
                    LogFilter::Error,
                    hex(0xFB7185),
                )),
        )
        // 虚拟列表终端区域（120fps 平滑阻尼滚动 + 原生垂直滚动条 + 防穿透）
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .p(px(12.))
                .rounded(px(12.))
                .bg(colors.terminal_bg)
                .border_1()
                .border_color(colors.border)
                .overflow_hidden()
                .child(smooth_uniform_list_wrap(
                    "logs-terminal-wrap",
                    &app.logs_scroll_handle,
                    uniform_list("logs-virtual-list", filtered_len, move |range, _, _| {
                        range
                            .map(|idx| {
                                let entry = &filtered[idx];
                                let (badge_text, badge_color, line_color) = match entry.level {
                                    LogLevel::Error => ("ERR", hex(0xFB7185), hex(0xFDA4AF)),
                                    LogLevel::Warn => ("WRN", hex(0xFDE047), hex(0xFEF08A)),
                                    LogLevel::Info => {
                                        if entry.line.contains("[Hatchy/INFO]")
                                            || entry.line.contains("[Launch/INFO]")
                                        {
                                            ("INF", hex(0x34D399), hex(0xD1FAE5))
                                        } else {
                                            ("INF", hex(0x94A3B8), hex(0xE7E5E4))
                                        }
                                    }
                                };

                                div()
                                    .id(("log-vrow", idx))
                                    .w_full()
                                    .h(px(20.))
                                    .pr(px(10.))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .w(px(34.))
                                            .flex_shrink_0()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(badge_color)
                                            .child(badge_text),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(11.5))
                                            .text_color(line_color)
                                            .truncate()
                                            .child(entry.line.clone()),
                                    )
                            })
                            .collect()
                    })
                    .track_scroll(&app.logs_scroll_handle)
                    .size_full(),
                )),
        )
}
