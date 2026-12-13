//! 「游戏时间」独立统计页（SQLite 持久化 + 26 周日历热力图 + 实例排行 + 近期游玩会话）。

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use hatchy_storage::{HeatmapDayCell, PlaytimeDashboardSnapshot, PlaytimeRange, ThemeMode};

use crate::components::motion::{
    SegmentedItem, SegmentedStyle, animated_ratio, pulsing_status_dot, sliding_segmented_bar,
};
use crate::components::scroll_box::smooth_scroll_y_box;
use crate::managers::{AppStore, NavAction, next_page_instance_id};
use crate::state::{AppRoute, HatchLaunchState, VersionManageTab};
use crate::theme::{HatchyColors, hex};

/// 「游戏时间」独立统计页面视图（每次切入自动重建并从 SQLite 刷新统计快照）。
pub struct PlaytimePage {
    page_id: u64,
    store: Entity<AppStore>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    range: PlaytimeRange,
    dashboard: PlaytimeDashboardSnapshot,
    selected_date: Option<String>,
    confirming_clear: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavAction> for PlaytimePage {}

impl PlaytimePage {
    pub fn new(store: Entity<AppStore>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let range = PlaytimeRange::Last30Days;
        let dashboard = store
            .read(cx)
            .state
            .playtime_repo()
            .query_dashboard(range)
            .unwrap_or_default();
        let sub = cx.observe(&store, |this, store, cx| {
            // 游戏运行心跳或退出封口时自动刷新当前窗口统计
            if let Ok(snap) = store
                .read(cx)
                .state
                .playtime_repo()
                .query_dashboard(this.range)
            {
                this.dashboard = snap;
            }
            cx.notify();
        });
        Self {
            page_id: next_page_instance_id(),
            store,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            range,
            dashboard,
            selected_date: None,
            confirming_clear: false,
            _subscriptions: vec![sub],
        }
    }

    fn reload_dashboard(&mut self, cx: &mut Context<Self>) {
        match self
            .store
            .read(cx)
            .state
            .playtime_repo()
            .query_dashboard(self.range)
        {
            Ok(snap) => {
                self.dashboard = snap;
                cx.notify();
            }
            Err(err) => {
                self.store.update(cx, |s, _| {
                    s.state.push_log(
                        true,
                        format!("[Playtime/WARN] 查询 SQLite 游戏时间快照失败：{err}"),
                    );
                });
            }
        }
    }

    fn set_playtime_range(&mut self, range: PlaytimeRange, cx: &mut Context<Self>) {
        if self.range == range {
            return;
        }
        self.range = range;
        self.reload_dashboard(cx);
    }

    fn delete_playtime_session(&mut self, session_id: i64, cx: &mut Context<Self>) {
        let ok = self
            .store
            .update(cx, |s, cx| s.delete_playtime_session(session_id, cx));
        if ok {
            self.reload_dashboard(cx);
        }
    }

    fn clear_all_playtime(&mut self, cx: &mut Context<Self>) {
        self.confirming_clear = false;
        let ok = self.store.update(cx, |s, cx| s.clear_all_playtime(cx));
        if ok {
            self.selected_date = None;
            self.reload_dashboard(cx);
        }
    }

    fn open_version_in_instances(
        &mut self,
        game_dir: std::path::PathBuf,
        ver_name: String,
        cx: &mut Context<Self>,
    ) {
        if self
            .store
            .read(cx)
            .state
            .version_exists(&game_dir, &ver_name)
        {
            cx.emit(NavAction::EnterVersionManage {
                game_dir,
                ver_name,
                tab: VersionManageTab::Overview,
                return_route: AppRoute::Playtime,
            });
        } else {
            self.store.update(cx, |s, cx| {
                s.show_toast("该实例当前未在已添加的游戏目录中找到", cx);
            });
        }
    }
}

impl Render for PlaytimePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        render_playtime_view(self, window, cx)
    }
}

/// 渲染「游戏时间」独立主页面。
fn render_playtime_view(
    page: &PlaytimePage,
    window: &mut Window,
    cx: &mut Context<PlaytimePage>,
) -> AnyElement {
    let (colors, theme_mode, reduce_motion, live_running_info) = {
        let store = page.store.read(cx);
        let live_running_info = match &store.state.launch_state {
            HatchLaunchState::Running { pid, version_name }
            | HatchLaunchState::Stopping { pid, version_name } => Some((
                *pid,
                version_name.clone(),
                store.state.active_playtime_live_secs(),
            )),
            _ => None,
        };
        (
            store.state.colors(),
            store.state.effective_theme_mode(),
            store.state.config.reduce_motion,
            live_running_info,
        )
    };
    let dash = &page.dashboard;
    let range = page.range;

    let range_idx = match range {
        PlaytimeRange::Last7Days => 0,
        PlaytimeRange::Last30Days => 1,
        PlaytimeRange::AllTime => 2,
    };
    let range_items = [
        ("pt-range-7d", "近 7 天", 68.0, PlaytimeRange::Last7Days),
        ("pt-range-30d", "近 30 天", 74.0, PlaytimeRange::Last30Days),
        ("pt-range-all", "全部时间", 74.0, PlaytimeRange::AllTime),
    ]
    .into_iter()
    .map(|(id, label, width_px, r)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |this, _, _, cx| {
            this.set_playtime_range(r, cx);
        })),
    })
    .collect();

    let range_bar = sliding_segmented_bar(
        "playtime-range-seg",
        range_idx,
        range_items,
        SegmentedStyle {
            pad_px: 3.0,
            gap_px: 3.0,
            item_height_px: 28.0,
            text_size_px: 12.0,
            outer_radius_px: 10.0,
            pill_radius_px: 8.0,
            track_bg: colors.sidebar,
            border_color: colors.border,
            pill_bg: colors.accent,
            active_text: colors.accent_fg,
            inactive_text: colors.muted,
            hover_text: colors.text,
        },
        window,
        cx,
    );

    let live_running_banner = live_running_info.map(|(pid, version_name, live_secs)| {
        div()
            .w_full()
            .px(px(14.))
            .py(px(10.))
            .rounded(px(12.))
            .bg(colors.mint_soft)
            .border_1()
            .border_color(colors.mint.opacity(0.45))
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
                    .gap(px(9.))
                    .child(pulsing_status_dot(
                        SharedString::from("playtime-live-dot"),
                        8.0,
                        colors.mint,
                        true,
                        reduce_motion,
                    ))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.text)
                            .child(format!("正在游玩：{version_name}（PID {pid}）")),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(colors.mint)
                    .child(format!(
                        "本次已计 {} · 每 60 秒自动写入 SQLite",
                        format_duration_zh(live_secs)
                    )),
            )
    });

    let heatmap_card = render_heatmap_card(page, theme_mode, &colors, cx);
    let ranking_card = render_version_ranking_card(page, &colors, window, cx);
    let recent_card = render_recent_sessions_card(page, &colors, cx);

    let confirming_clear = page.confirming_clear;
    let has_any_records = !dash.recent_sessions.is_empty() || dash.total_secs > 0;

    let body = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(14.))
        .pb(px(16.))
        .when_some(live_running_banner, |this, banner| this.child(banner))
        // 4 张 KPI 概览卡
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .gap(px(12.))
                .child(kpi_card(
                    "累计游玩时长",
                    format_duration_zh(dash.total_secs),
                    format!("{} 有效累计", range.display_zh()),
                    colors.accent,
                    &colors,
                ))
                .child(kpi_card(
                    "活跃天数",
                    format!("{} 天", dash.active_days),
                    if dash.longest_session_secs > 0 {
                        format!("最长单次 {}", format_duration_zh(dash.longest_session_secs))
                    } else {
                        "等待首次破壳启程".to_string()
                    },
                    colors.mint,
                    &colors,
                ))
                .child(kpi_card(
                    "有效启动次数",
                    format!("{} 次", dash.launch_count),
                    if dash.avg_session_secs > 0 {
                        format!("平均每次 {}", format_duration_zh(dash.avg_session_secs))
                    } else {
                        "自动过滤 <5s 闪退".to_string()
                    },
                    colors.beak,
                    &colors,
                ))
                .child(kpi_card(
                    "最常游玩实例",
                    dash.top_version_name
                        .clone()
                        .unwrap_or_else(|| "暂无记录".to_string()),
                    if dash.top_version_secs > 0 {
                        format!("累计 {}", format_duration_zh(dash.top_version_secs))
                    } else {
                        "启动游戏后自动统计".to_string()
                    },
                    colors.accent_hover,
                    &colors,
                )),
        )
        // 26 周游玩热力图卡片
        .child(heatmap_card)
        // 实例排行卡片
        .child(ranking_card)
        // 近期会话明细卡片
        .child(recent_card);

    div()
        .id(("page-playtime", page.page_id))
        .track_focus(&page.focus_handle)
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(14.))
        .overflow_hidden()
        // 顶部标题与筛选栏
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(20.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("游戏时间"),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(colors.muted)
                                .child("每次启程的方块时光均由 SQLite 实时记录与聚合"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(range_bar)
                        .child(
                            div()
                                .id("pt-refresh-btn")
                                .w(px(34.))
                                .h(px(34.))
                                .rounded(px(9.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reload_dashboard(cx);
                                    this.store
                                        .update(cx, |s, cx| s.show_toast("已刷新游戏时间统计", cx));
                                }))
                                .child(
                                    Icon::new(IconName::RefreshCw)
                                        .xsmall()
                                        .text_color(colors.muted),
                                ),
                        )
                        .when(has_any_records && !confirming_clear, |el| {
                            el.child(
                                div()
                                    .id("pt-clear-ask-btn")
                                    .px(px(10.))
                                    .h(px(34.))
                                    .rounded(px(9.))
                                    .bg(colors.card)
                                    .border_1()
                                    .border_color(colors.border)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.muted)
                                    .cursor_pointer()
                                    .hover(|s| {
                                        s.bg(colors.card_hover).text_color(colors.wattle)
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirming_clear = true;
                                        cx.notify();
                                    }))
                                    .child(Icon::new(IconName::Trash).xsmall())
                                    .child("清空"),
                            )
                        })
                        .when(confirming_clear, |el| {
                            el.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .id("pt-clear-confirm-btn")
                                            .px(px(10.))
                                            .h(px(34.))
                                            .rounded(px(9.))
                                            .bg(colors.wattle)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(hex(0xFFFFFF))
                                            .cursor_pointer()
                                            .hover(|s| s.opacity(0.9))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.clear_all_playtime(cx);
                                            }))
                                            .child("确认清空全部"),
                                    )
                                    .child(
                                        div()
                                            .id("pt-clear-cancel-btn")
                                            .px(px(9.))
                                            .h(px(34.))
                                            .rounded(px(9.))
                                            .bg(colors.card)
                                            .border_1()
                                            .border_color(colors.border)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(12.))
                                            .text_color(colors.muted)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.card_hover))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirming_clear = false;
                                                cx.notify();
                                            }))
                                            .child("取消"),
                                    ),
                            )
                        }),
                ),
        )
        // 主滚动内容区
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .child(smooth_scroll_y_box(
                    ("playtime-main-scroll", page.page_id),
                    &page.scroll_handle,
                    |b| b.size_full().pr(px(6.)),
                    body,
                )),
        )
        .into_any_element()
}

/// 单张 KPI 概览卡片。
fn kpi_card(
    title: &'static str,
    value: String,
    subtitle: String,
    accent_bar: Hsla,
    colors: &HatchyColors,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(0.))
        .p(px(14.))
        .rounded(px(14.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(div().w(px(8.)).h(px(8.)).rounded(px(999.)).bg(accent_bar))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.muted)
                        .child(title),
                ),
        )
        .child(
            div()
                .text_size(px(18.))
                .font_weight(FontWeight::BOLD)
                .text_color(colors.text)
                .truncate()
                .child(value),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(colors.muted)
                .truncate()
                .child(subtitle),
        )
}

/// 渲染 26 周日历热力图卡片（横向 26 列 × 纵向周一至周日 7 行 + 月份标签 + 点击日详情 + 5 级图例）。
fn render_heatmap_card(
    page: &PlaytimePage,
    theme_mode: ThemeMode,
    colors: &HatchyColors,
    cx: &mut Context<PlaytimePage>,
) -> AnyElement {
    let dash = &page.dashboard;
    let weeks = &dash.heatmap_weeks;

    // 确定当前高亮详情展示的日期格子（优先用户点击日期，否则展示今日，最后回退最后一个非未来日期）
    let selected_cell: Option<&HeatmapDayCell> = page
        .selected_date
        .as_deref()
        .and_then(|target| {
            weeks
                .iter()
                .flat_map(|w| w.iter())
                .find(|c| c.date == target && !c.is_future)
        })
        .or_else(|| {
            weeks
                .iter()
                .rev()
                .flat_map(|w| w.iter().rev())
                .find(|c| !c.is_future)
        });

    let selected_date_str = selected_cell.map(|c| c.date.clone());
    let detail_text = match selected_cell {
        Some(cell) if cell.duration_secs > 0 => format!(
            "{} · 游玩 {}（{} 次启动）",
            cell.date,
            format_duration_zh(cell.duration_secs),
            cell.session_count
        ),
        Some(cell) => format!("{} · 当日无游玩记录", cell.date),
        None => "暂无热力图数据".to_string(),
    };

    // 生成每一列的顶部月份标签（仅当某列出现新月份时标注）
    let mut prev_month: Option<u32> = None;
    let month_labels: Vec<String> = weeks
        .iter()
        .map(|week| {
            // 取该周内第一个非未来格子的月份，若本周包含 1 号则优先显示该新月份
            let picked_month = week
                .iter()
                .find(|c| !c.is_future && c.day == 1)
                .or_else(|| week.iter().find(|c| !c.is_future))
                .map(|c| c.month);
            match picked_month {
                Some(m) if prev_month != Some(m) => {
                    prev_month = Some(m);
                    format!("{m}月")
                }
                _ => String::new(),
            }
        })
        .collect();

    const CELL_SIZE: f32 = 15.0;
    const CELL_GAP: f32 = 4.0;
    let weekday_labels = ["一", "", "三", "", "五", "", "日"];

    let mut week_columns = Vec::with_capacity(weeks.len());
    for (col_idx, week) in weeks.iter().enumerate() {
        let m_label = month_labels.get(col_idx).cloned().unwrap_or_default();
        let mut day_cells = Vec::with_capacity(7);
        for (row_idx, cell) in week.iter().enumerate() {
            let is_selected = selected_date_str.as_deref() == Some(cell.date.as_str());
            let fill = heatmap_level_color(cell.level, cell.is_future, theme_mode);
            let date_for_click = cell.date.clone();
            let is_future = cell.is_future;

            day_cells.push(
                div()
                    .id(("pt-hm-cell", col_idx * 7 + row_idx))
                    .w(px(CELL_SIZE))
                    .h(px(CELL_SIZE))
                    .rounded(px(3.5))
                    .bg(fill)
                    .border_1()
                    .border_color(if is_selected {
                        colors.text
                    } else if cell.is_future {
                        colors.border.opacity(0.25)
                    } else if cell.level == 0 {
                        colors.border.opacity(0.6)
                    } else {
                        fill.opacity(0.9)
                    })
                    .when(!is_future, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.border_color(colors.text.opacity(0.8)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_date = Some(date_for_click.clone());
                                cx.notify();
                            }))
                    }),
            );
        }

        week_columns.push(
            div()
                .flex()
                .flex_col()
                .gap(px(CELL_GAP))
                .child(
                    div()
                        .h(px(16.))
                        .w(px(CELL_SIZE))
                        .text_size(px(10.))
                        .text_color(colors.muted)
                        .whitespace_nowrap()
                        .child(m_label),
                )
                .children(day_cells),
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
        // 卡片标题行 + 选中日期详情胶囊
        .child(
            div()
                .w_full()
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
                        .child(
                            div()
                                .text_size(px(14.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("近 26 周游玩热力图"),
                        )
                        .child(
                            div()
                                .px(px(8.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .bg(colors.sidebar)
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child(format!(
                                    "半年累计 {}",
                                    format_duration_zh(dash.heatmap_total_secs)
                                )),
                        ),
                )
                .child(
                    div()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded(px(8.))
                        .bg(colors.accent_soft)
                        .border_1()
                        .border_color(colors.accent.opacity(0.45))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child(detail_text),
                ),
        )
        // 热力图主体矩阵
        .child(
            div()
                .w_full()
                .p(px(12.))
                .rounded(px(12.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border.opacity(0.7))
                .flex()
                .flex_row()
                .items_start()
                .gap(px(8.))
                .overflow_hidden()
                // 左侧星期刻度
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(CELL_GAP))
                        .child(div().h(px(16.)))
                        .children(weekday_labels.into_iter().map(|lbl| {
                            div()
                                .w(px(18.))
                                .h(px(CELL_SIZE))
                                .flex()
                                .items_center()
                                .justify_end()
                                .text_size(px(10.))
                                .text_color(colors.muted)
                                .child(lbl)
                        })),
                )
                // 26 周列阵
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .justify_between()
                        .gap(px(CELL_GAP))
                        .children(week_columns),
                ),
        )
        // 底部提示与 5 级强度图例
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(colors.muted)
                        .child(if dash.heatmap_max_day_secs > 0 {
                            format!(
                                "点击任意方块查看当日详情 · 单日最高 {}",
                                format_duration_zh(dash.heatmap_max_day_secs)
                            )
                        } else {
                            "点击任意方块查看当日详情 · 颜色越暖越深代表当日游玩时间越长"
                                .to_string()
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(div().text_size(px(11.)).text_color(colors.muted).child("少"))
                        .children((0u8..=4).map(|lv| {
                            let c = heatmap_level_color(lv, false, theme_mode);
                            div()
                                .w(px(12.))
                                .h(px(12.))
                                .rounded(px(3.))
                                .bg(c)
                                .border_1()
                                .border_color(if lv == 0 {
                                    colors.border.opacity(0.65)
                                } else {
                                    c.opacity(0.9)
                                })
                        }))
                        .child(div().text_size(px(11.)).text_color(colors.muted).child("多")),
                ),
        )
        .into_any_element()
}

/// 渲染按实例游玩时长排行卡片。
fn render_version_ranking_card(
    page: &PlaytimePage,
    colors: &HatchyColors,
    window: &mut Window,
    cx: &mut Context<PlaytimePage>,
) -> AnyElement {
    let rankings = &page.dashboard.version_rankings;
    let max_secs = rankings.first().map(|r| r.total_secs).unwrap_or(1).max(1);
    let exists_flags: Vec<bool> = {
        let store = page.store.read(cx);
        rankings
            .iter()
            .map(|item| {
                store
                    .state
                    .version_exists(&item.game_dir, &item.version_name)
            })
            .collect()
    };

    let content = if rankings.is_empty() {
        div()
            .w_full()
            .py(px(22.))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.5))
            .text_color(colors.muted)
            .child("当前时间范围内还没有实例游玩记录，去主页点击 Hatch! 开启一段冒险吧")
            .into_any_element()
    } else {
        let mut rows = Vec::with_capacity(rankings.len());
        for (idx, item) in rankings.iter().enumerate() {
            let ratio = animated_ratio(
                ("pt-rank-bar", idx),
                (item.total_secs as f32 / max_secs as f32).clamp(0.04, 1.0),
                window,
                cx,
            );
            let exists_locally = exists_flags[idx];
            let game_dir_jump = item.game_dir.clone();
            let ver_name_jump = item.version_name.clone();

            rows.push(
                div()
                    .w_full()
                    .p(px(11.))
                    .rounded(px(11.))
                    .bg(colors.sidebar)
                    .border_1()
                    .border_color(colors.border.opacity(0.8))
                    .flex()
                    .flex_col()
                    .gap(px(7.))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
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
                                            .w(px(22.))
                                            .h(px(22.))
                                            .rounded(px(6.))
                                            .bg(if idx == 0 {
                                                colors.accent
                                            } else {
                                                colors.card
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if idx == 0 {
                                                colors.accent_fg
                                            } else {
                                                colors.muted
                                            })
                                            .child(format!("{}", idx + 1)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.text)
                                            .truncate()
                                            .child(item.version_name.clone()),
                                    )
                                    .when(!item.mc_version.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded(px(5.))
                                                .bg(colors.card)
                                                .border_1()
                                                .border_color(colors.border)
                                                .text_size(px(10.5))
                                                .text_color(colors.muted)
                                                .child(if item.loader_label.is_empty() {
                                                    format!("MC {}", item.mc_version)
                                                } else {
                                                    format!(
                                                        "MC {} · {}",
                                                        item.mc_version, item.loader_label
                                                    )
                                                }),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(colors.muted)
                                            .child(format!("{} 次启动", item.launch_count)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.text)
                                            .child(format_duration_zh(item.total_secs)),
                                    )
                                    .when(exists_locally, |el| {
                                        el.child(
                                            div()
                                                .id(("pt-rank-open", idx))
                                                .px(px(8.))
                                                .py(px(3.))
                                                .rounded(px(7.))
                                                .bg(colors.card)
                                                .border_1()
                                                .border_color(colors.border)
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(colors.text)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.card_hover))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_version_in_instances(
                                                        game_dir_jump.clone(),
                                                        ver_name_jump.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("管理"),
                                        )
                                    }),
                            ),
                    )
                    // 占比进度条
                    .child(
                        div()
                            .w_full()
                            .h(px(6.))
                            .rounded(px(999.))
                            .bg(colors.card)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui_kit::relative(ratio))
                                    .rounded(px(999.))
                                    .bg(if idx == 0 {
                                        colors.accent
                                    } else {
                                        colors.beak.opacity(0.85)
                                    }),
                            ),
                    ),
            );
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.))
            .children(rows)
            .into_any_element()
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
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.text)
                        .child("按实例游玩时长排行"),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(colors.muted)
                        .child(format!("共 {} 个活跃实例", rankings.len())),
                ),
        )
        .child(content)
        .into_any_element()
}

/// 渲染近期游玩会话明细列表卡片。
fn render_recent_sessions_card(
    page: &PlaytimePage,
    colors: &HatchyColors,
    cx: &mut Context<PlaytimePage>,
) -> AnyElement {
    let sessions = &page.dashboard.recent_sessions;

    let content = if sessions.is_empty() {
        div()
            .w_full()
            .py(px(18.))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.5))
            .text_color(colors.muted)
            .child("暂无近期启动会话明细")
            .into_any_element()
    } else {
        let mut rows = Vec::with_capacity(sessions.len().min(40));
        for (idx, rec) in sessions.iter().take(40).enumerate() {
            let rec_id = rec.id;
            let is_crash = rec.is_short_crash();
            let (badge_text, badge_bg, badge_fg) = if rec.in_progress {
                ("游玩中".to_string(), colors.mint_soft, colors.mint)
            } else if is_crash {
                (
                    "启动异常".to_string(),
                    colors.wattle.opacity(0.16),
                    colors.wattle,
                )
            } else if rec.exit_code == Some(0) || rec.exit_code.is_none() {
                ("正常结束".to_string(), colors.card, colors.muted)
            } else {
                (
                    format!("退出码 {}", rec.exit_code.unwrap_or(-1)),
                    colors.beak.opacity(0.18),
                    colors.beak,
                )
            };

            rows.push(
                div()
                    .w_full()
                    .px(px(11.))
                    .py(px(9.))
                    .rounded(px(10.))
                    .bg(colors.sidebar)
                    .border_1()
                    .border_color(colors.border.opacity(0.75))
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
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(colors.card)
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.muted)
                                    .child(rec.local_date.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.text)
                                    .truncate()
                                    .child(rec.version_name.clone()),
                            )
                            .when(!rec.account_name.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .truncate()
                                        .child(format!("· {}", rec.account_name)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(badge_bg)
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(badge_fg)
                                    .child(badge_text),
                            )
                            .child(
                                div()
                                    .min_w(px(72.))
                                    .text_right()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(if is_crash { colors.muted } else { colors.text })
                                    .child(format_duration_zh(rec.duration_secs)),
                            )
                            .when(!rec.in_progress, |el| {
                                el.child(
                                    div()
                                        .id(("pt-del-sess", idx))
                                        .w(px(24.))
                                        .h(px(24.))
                                        .rounded(px(6.))
                                        .bg(colors.card)
                                        .border_1()
                                        .border_color(colors.border)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.delete_playtime_session(rec_id, cx);
                                        }))
                                        .child(
                                            Icon::new(IconName::Trash)
                                                .xsmall()
                                                .text_color(colors.muted),
                                        ),
                                )
                            }),
                    ),
            );
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .children(rows)
            .into_any_element()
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
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.text)
                        .child("近期游玩记录"),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(colors.muted)
                        .child("少于 5 秒的闪退启动标注为「启动异常」，不计入有效总时长"),
                ),
        )
        .child(content)
        .into_any_element()
}

/// 按热力等级（0..=4）与当前明暗主题返回暖阳色阶。
fn heatmap_level_color(level: u8, is_future: bool, mode: ThemeMode) -> Hsla {
    match mode {
        ThemeMode::Light => {
            if is_future {
                return hex(0xF3EFE4).opacity(0.5);
            }
            match level {
                0 => hex(0xECE7DA),
                1 => hex(0xFEF08A),
                2 => hex(0xFACC15),
                3 => hex(0xFB923C),
                _ => hex(0xEA580C),
            }
        }
        ThemeMode::Dark => {
            if is_future {
                return hex(0x23211D).opacity(0.45);
            }
            match level {
                0 => hex(0x2B2823),
                1 => hex(0x524620),
                2 => hex(0x8C6D1F),
                3 => hex(0xD97706),
                _ => hex(0xFACC15),
            }
        }
    }
}

/// 将游玩秒数格式化为清晰中文时长（如 `12 小时 38 分`、`24 分 10 秒`、`42 秒`）。
pub fn format_duration_zh(total_secs: u64) -> String {
    if total_secs == 0 {
        return "0 分钟".to_string();
    }
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        if mins > 0 {
            format!("{hours} 小时 {mins} 分")
        } else {
            format!("{hours} 小时")
        }
    } else if mins > 0 {
        if secs > 0 && mins < 10 {
            format!("{mins} 分 {secs} 秒")
        } else {
            format!("{mins} 分钟")
        }
    } else {
        format!("{secs} 秒")
    }
}
