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
    KeyDownEvent, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};

use crate::components::scroll_box::smooth_scroll_y_with_bottom;
use crate::components::selectable_log::{
    LogLineEntry, SelectableLogCanvas, SelectableLogController,
};
use crate::managers::{AppStore, NavAction, next_page_instance_id};
use crate::state::{LogFilter, LogLevel, MAX_LOG_LINES};
use crate::theme::hex;

/// 实时运行日志独立页面视图。
pub struct LogsPage {
    page_id: u64,
    store: Entity<AppStore>,
    focus_handle: FocusHandle,
    log_focus: FocusHandle,
    log_controller: SelectableLogController,
    scroll_handle: ScrollHandle,
    scroll_bottom_epoch: u64,
    log_filter: LogFilter,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavAction> for LogsPage {}

impl LogsPage {
    pub fn new(store: Entity<AppStore>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&store, |_, _, cx| {
            cx.notify();
        });
        Self {
            page_id: next_page_instance_id(),
            store,
            focus_handle: cx.focus_handle(),
            log_focus: cx.focus_handle(),
            log_controller: SelectableLogController::new(),
            scroll_handle: ScrollHandle::new(),
            scroll_bottom_epoch: 1,
            log_filter: LogFilter::All,
            _subscriptions: vec![sub],
        }
    }

    fn copy_selected_logs(&self, cx: &mut Context<Self>) -> bool {
        let Some(selected) = self.log_controller.selected_text() else {
            return false;
        };
        self.store.update(cx, |s, cx| {
            s.copy_text(&selected, "已复制选中日志到剪贴板", cx);
        });
        true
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
        let log_seq = store.state.next_log_seq;
        let has_selection = self.log_controller.has_selection();
        let auto_stick_bottom = !has_selection && !self.log_controller.is_dragging();
        let last_crash_diag = store.state.last_crash_diagnosis.clone();

        let log_entries: Vec<LogLineEntry> = filtered
            .into_iter()
            .map(|entry| {
                let (badge, badge_color, text_color) = match entry.level {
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
                LogLineEntry {
                    seq: entry.seq,
                    badge,
                    badge_color,
                    text_color,
                    text: SharedString::from(entry.line),
                }
            })
            .collect();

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
                                        "自动换行 · 支持拖选与 Ctrl+C 复制（当前 {total} / {MAX_LOG_LINES} 行）"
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
                                    .bg(if has_selection {
                                        colors.beak_soft
                                    } else {
                                        colors.card
                                    })
                                    .border_1()
                                    .border_color(if has_selection {
                                        colors.beak
                                    } else {
                                        colors.border
                                    })
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.))
                                    .text_size(px(12.))
                                    .text_color(if has_selection {
                                        colors.beak
                                    } else {
                                        colors.text
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.copy_selected_logs(cx) {
                                            return;
                                        }
                                        let filter = this.log_filter;
                                        this.store
                                            .update(cx, |s, cx| s.copy_filtered_logs(filter, cx));
                                    }))
                                    .child(Icon::new(IconName::Copy).xsmall())
                                    .child(if has_selection {
                                        "复制选中"
                                    } else {
                                        "复制日志"
                                    }),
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
                                        this.log_controller.clear_selection();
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
                    .id(("logs-terminal-box", self.page_id))
                    .track_focus(&self.log_focus)
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                        let primary_mod =
                            ev.keystroke.modifiers.control || ev.keystroke.modifiers.platform;
                        let key = ev.keystroke.key.as_str();
                        if primary_mod && key.eq_ignore_ascii_case("c") {
                            this.copy_selected_logs(cx);
                        } else if primary_mod && key.eq_ignore_ascii_case("a") {
                            if this.log_controller.select_all() {
                                cx.notify();
                            }
                        } else if key == "escape" && this.log_controller.has_selection() {
                            this.log_controller.clear_selection();
                            cx.notify();
                        }
                    }))
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .p(px(12.))
                    .rounded(px(12.))
                    .bg(colors.terminal_bg)
                    .border_1()
                    .border_color(colors.border)
                    .child(smooth_scroll_y_with_bottom(
                        ("logs-terminal-wrap", self.page_id),
                        &self.scroll_handle,
                        self.scroll_bottom_epoch,
                        auto_stick_bottom,
                        log_seq,
                        SelectableLogCanvas::new(
                            ("logs-selectable-canvas", self.page_id),
                            self.log_controller.clone(),
                            self.log_focus.clone(),
                            log_entries,
                            px(11.5),
                            colors.accent.opacity(0.34),
                        ),
                    )),
            )
    }
}
