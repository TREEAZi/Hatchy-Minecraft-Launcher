//! 实时运行日志视图（独立页面实体 `LogsPage`）。
//!
//! 状态分离设计：
//! - 全局 5000 行环形日志缓冲区与崩溃诊断归 `AppStore` 长期持有；
//! - 级别筛选器 `log_filter`、`UniformListScrollHandle`、`FocusHandle` 与滚底序号归 `LogsPage` 持有，
//!   每次切入日志页自动重建并重置为「全部」筛选与初始滚动位置。

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    Context, Entity, EventEmitter, FocusHandle, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollStrategy, StatefulInteractiveElement as _, Styled, Subscription,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};

use crate::components::scroll_box::smooth_uniform_list_wrap_with_bottom;
use crate::managers::{AppStore, NavAction, next_page_instance_id};
use crate::state::{LogFilter, LogLevel, MAX_LOG_LINES};
use crate::theme::hex;

/// 实时运行日志独立页面视图。
pub struct LogsPage {
    page_id: u64,
    store: Entity<AppStore>,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    scroll_bottom_epoch: u64,
    log_filter: LogFilter,
    last_log_epoch: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavAction> for LogsPage {}

impl LogsPage {
    pub fn new(store: Entity<AppStore>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let initial_log_epoch = store.read(cx).log_append_epoch;
        let sub = cx.observe(&store, |this, store, cx| {
            let next_epoch = store.read(cx).log_append_epoch;
            if next_epoch != this.last_log_epoch {
                this.last_log_epoch = next_epoch;
                let count = store
                    .read(cx)
                    .state
                    .filtered_logs_with(this.log_filter)
                    .len();
                if count > 0 {
                    this.scroll_handle
                        .scroll_to_item(count - 1, ScrollStrategy::Bottom);
                }
            }
            cx.notify();
        });
        Self {
            page_id: next_page_instance_id(),
            store,
            focus_handle: cx.focus_handle(),
            scroll_handle: UniformListScrollHandle::new(),
            scroll_bottom_epoch: 0,
            log_filter: LogFilter::All,
            last_log_epoch: initial_log_epoch,
            _subscriptions: vec![sub],
        }
    }
}

impl Render for LogsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let colors = store.state.colors();
        let total = store.state.logs.len();
        let active_filter = self.log_filter;

        let info_count = store
            .state
            .logs
            .iter()
            .filter(|e| e.level == LogLevel::Info)
            .count();
        let warn_count = store
            .state
            .logs
            .iter()
            .filter(|e| e.level == LogLevel::Warn)
            .count();
        let err_count = store
            .state
            .logs
            .iter()
            .filter(|e| e.level == LogLevel::Error)
            .count();

        let filtered = store.state.filtered_logs_with(active_filter);
        let filtered_len = filtered.len();
        let last_crash_diag = store.state.last_crash_diagnosis.clone();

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
                        this.log_filter = filter;
                        cx.notify();
                    }))
                    .child(label)
            };

        div()
            .id(("page-logs", self.page_id))
            .track_focus(&self.focus_handle)
            .w_full()
            .h_full()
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
                                        this.store
                                            .update(cx, |s, cx| s.open_launcher_logs_dir(cx));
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
                                        let filter = this.log_filter;
                                        this.store
                                            .update(cx, |s, cx| s.copy_filtered_logs(filter, cx));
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
                                        let has_logs = !this
                                            .store
                                            .read(cx)
                                            .state
                                            .filtered_logs_with(this.log_filter)
                                            .is_empty();
                                        if has_logs {
                                            this.scroll_bottom_epoch =
                                                this.scroll_bottom_epoch.wrapping_add(1);
                                            cx.notify();
                                        }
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
                                        this.store.update(cx, |s, cx| s.clear_logs(cx));
                                    }))
                                    .child("清空"),
                            ),
                    ),
            )
            .when_some(last_crash_diag, |this, diag| {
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
                                            this.store
                                                .update(cx, |s, cx| s.dismiss_crash_diagnosis(cx));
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
                    .child(smooth_uniform_list_wrap_with_bottom(
                        ("logs-terminal-wrap", self.page_id),
                        &self.scroll_handle,
                        self.scroll_bottom_epoch,
                        uniform_list(
                            ("logs-virtual-list", self.page_id),
                            filtered_len,
                            move |range, _, _| {
                                range
                                    .map(|idx| {
                                        let entry = &filtered[idx];
                                        let (badge_text, badge_color, line_color) = match entry.level
                                        {
                                            LogLevel::Error => {
                                                ("ERR", hex(0xFB7185), hex(0xFDA4AF))
                                            }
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
                            },
                        )
                        .track_scroll(&self.scroll_handle)
                        .size_full(),
                    )),
            )
    }
}
