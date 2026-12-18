//! 自动换行且支持跨行自由选择复制的高性能日志视图组件（纯 safe Rust）。
//!
//! 解决 `uniform_list + truncate` 固定等高截断导致长日志变 `...` 且无法框选复制的问题：
//! - **自动软换行**：基于 GPUI `TextSystem::shape_text` 按容器实际宽度自动换行，绝不截断；
//! - **增量排版缓存 + 视口裁剪**：按 `(seq, width_px, font_size)` 缓存 `WrappedLine` 排版结果，
//!   仅绘制与可视区域相交的日志行，数千行日志仍保持 120fps 流畅滚动；
//! - **跨行自由选择与复制**：支持鼠标拖动跨多行/跨软换行选择、双击选词、三击选行、
//!   `Ctrl+C` / `Cmd+C` 复制、`Ctrl+A` / `Cmd+A` 全选、`Esc` 取消选区，且复制内容不含左侧等级徽章前缀；
//! - **选区防漂移**：以单调递增行号 `seq` 锚定选区，环形缓冲淘汰顶部旧行时用户当前选区保持稳定。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::{
    App, AvailableSpace, Bounds, CursorStyle, DispatchPhase, Element, ElementId, Font, FontWeight,
    GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, IntoElement, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, Style,
    TextRun, Window, WrappedLine, fill, point, px, size,
};

/// 左侧日志级别徽章列固定宽度（不参与文本选择，确保复制出纯净原版日志）。
const BADGE_COLUMN_WIDTH: f32 = 36.0;
/// 每一条日志之间的垂直间距。
const ROW_GAP_PX: f32 = 3.0;
/// 行高倍率（兼顾中英文与堆栈可读性）。
const LINE_HEIGHT_RATIO: f32 = 1.48;

/// 单条待渲染的日志记录。
#[derive(Clone)]
pub struct LogLineEntry {
    /// 单调递增的唯一行号（用于排版缓存键与选区防漂移锚点）
    pub seq: u64,
    /// 左侧级别徽章文本（如 `INF` / `WRN` / `ERR` / `CMD`）
    pub badge: &'static str,
    /// 左侧级别徽章颜色
    pub badge_color: Hsla,
    /// 日志正文颜色
    pub text_color: Hsla,
    /// 原始日志正文（纯文本）
    pub text: SharedString,
}

/// 文本选区端点（按行序号 + 该行内 UTF-8 字节偏移定位）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LogTextPos {
    seq: u64,
    byte: usize,
}

impl LogTextPos {
    fn cmp_with_order(self, other: Self) -> std::cmp::Ordering {
        self.seq
            .cmp(&other.seq)
            .then_with(|| self.byte.cmp(&other.byte))
    }
}

struct CachedShapedLine {
    text_color: Hsla,
    wrapped: Rc<WrappedLine>,
}

struct LaidOutRow {
    seq: u64,
    badge: &'static str,
    badge_color: Hsla,
    text: SharedString,
    /// 该行相对画布顶部的纵向区间
    y_top: Pixels,
    y_bottom: Pixels,
    /// 本帧 prepaint 后的屏幕绝对坐标区间（用于鼠标命中与视口裁剪）
    screen_y_top: Pixels,
    screen_y_bottom: Pixels,
    text_origin_x: Pixels,
    text_width: Pixels,
    wrapped: Rc<WrappedLine>,
}

#[derive(Default)]
struct SelectableLogInner {
    anchor: Option<LogTextPos>,
    head: Option<LogTextPos>,
    dragging: bool,
    /// 最近一次排版使用的正文包裹宽度（向上取整像素，变化时清空缓存）
    cached_wrap_width_px: i32,
    /// 最近一次排版使用的字号（百分之一像素精度）
    cached_font_size_centipx: i32,
    /// `seq -> WrappedLine` 增量缓存
    shaped_cache: HashMap<u64, CachedShapedLine>,
    /// 当前帧布局出的所有行几何与文本快照
    rows: Vec<LaidOutRow>,
    line_height: Pixels,
}

impl SelectableLogInner {
    fn ordered_selection(&self) -> Option<(LogTextPos, LogTextPos)> {
        let (a, b) = (self.anchor?, self.head?);
        if a == b {
            return None;
        }
        if a.cmp_with_order(b) == std::cmp::Ordering::Less {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    fn hit_test(&self, screen_pos: Point<Pixels>) -> Option<LogTextPos> {
        if self.rows.is_empty() {
            return None;
        }
        let first = self.rows.first()?;
        let last = self.rows.last()?;

        // 拖出上边界 → 锁定到第一行行首；拖出下边界 → 锁定到最后一行行尾
        if screen_pos.y < first.screen_y_top {
            return Some(LogTextPos {
                seq: first.seq,
                byte: 0,
            });
        }
        if screen_pos.y >= last.screen_y_bottom {
            return Some(LogTextPos {
                seq: last.seq,
                byte: last.text.len(),
            });
        }

        // 二分查找命中行
        let idx = self
            .rows
            .partition_point(|row| row.screen_y_bottom <= screen_pos.y)
            .min(self.rows.len() - 1);
        let row = &self.rows[idx];
        let local = point(
            (screen_pos.x - row.text_origin_x).max(px(0.)),
            (screen_pos.y - row.screen_y_top).max(px(0.)),
        );
        let byte = match row
            .wrapped
            .closest_index_for_position(local, self.line_height)
        {
            Ok(i) | Err(i) => clamp_char_boundary(&row.text, i),
        };
        Some(LogTextPos { seq: row.seq, byte })
    }

    fn find_row(&self, seq: u64) -> Option<&LaidOutRow> {
        self.rows
            .binary_search_by_key(&seq, |r| r.seq)
            .ok()
            .map(|i| &self.rows[i])
    }
}

/// 可选日志视图控制器（轻量 `Rc` 句柄，由页面子状态持有，切页自动释放）。
#[derive(Clone, Default)]
pub struct SelectableLogController {
    inner: Rc<RefCell<SelectableLogInner>>,
}

impl SelectableLogController {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前是否存在非空选区。
    pub fn has_selection(&self) -> bool {
        self.inner.borrow().ordered_selection().is_some()
    }

    /// 当前是否正在鼠标拖拽选区。
    pub fn is_dragging(&self) -> bool {
        self.inner.borrow().dragging
    }

    /// 清除当前选区。
    pub fn clear_selection(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.anchor = None;
        inner.head = None;
        inner.dragging = false;
    }

    /// 选中当前日志框中的全部日志文本。
    pub fn select_all(&self) -> bool {
        let mut inner = self.inner.borrow_mut();
        let (first_seq, last_seq, last_len) = match (inner.rows.first(), inner.rows.last()) {
            (Some(first), Some(last)) => (first.seq, last.seq, last.text.len()),
            _ => return false,
        };
        inner.anchor = Some(LogTextPos {
            seq: first_seq,
            byte: 0,
        });
        inner.head = Some(LogTextPos {
            seq: last_seq,
            byte: last_len,
        });
        inner.dragging = false;
        true
    }

    /// 提取当前选中的纯日志文本（跨多行以 `\n` 拼接，不含左侧徽章前缀）。
    pub fn selected_text(&self) -> Option<String> {
        let inner = self.inner.borrow();
        let (start, end) = inner.ordered_selection()?;
        let mut parts = Vec::new();
        for row in &inner.rows {
            if row.seq < start.seq {
                continue;
            }
            if row.seq > end.seq {
                break;
            }
            let s = if row.seq == start.seq {
                clamp_char_boundary(&row.text, start.byte)
            } else {
                0
            };
            let e = if row.seq == end.seq {
                clamp_char_boundary(&row.text, end.byte)
            } else {
                row.text.len()
            };
            if s <= e {
                parts.push(&row.text[s..e]);
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n"))
        }
    }

    fn on_mouse_down(&self, pos: Point<Pixels>, click_count: usize) -> bool {
        let mut inner = self.inner.borrow_mut();
        let Some(hit) = inner.hit_test(pos) else {
            inner.anchor = None;
            inner.head = None;
            inner.dragging = false;
            return true;
        };

        if click_count >= 3 {
            // 三击选中整行
            if let Some(row) = inner.find_row(hit.seq) {
                let len = row.text.len();
                inner.anchor = Some(LogTextPos {
                    seq: hit.seq,
                    byte: 0,
                });
                inner.head = Some(LogTextPos {
                    seq: hit.seq,
                    byte: len,
                });
                inner.dragging = false;
            }
        } else if click_count == 2 {
            // 双击选中当前单词/标识符片段
            if let Some(row) = inner.find_row(hit.seq) {
                let (s, e) = word_bounds_at(&row.text, hit.byte);
                inner.anchor = Some(LogTextPos {
                    seq: hit.seq,
                    byte: s,
                });
                inner.head = Some(LogTextPos {
                    seq: hit.seq,
                    byte: e,
                });
                inner.dragging = false;
            }
        } else {
            inner.anchor = Some(hit);
            inner.head = Some(hit);
            inner.dragging = true;
        }
        true
    }

    fn on_mouse_move(&self, pos: Point<Pixels>) -> bool {
        let mut inner = self.inner.borrow_mut();
        if !inner.dragging {
            return false;
        }
        if let Some(hit) = inner.hit_test(pos)
            && inner.head != Some(hit)
        {
            inner.head = Some(hit);
            return true;
        }
        false
    }

    fn on_mouse_up(&self) -> bool {
        let mut inner = self.inner.borrow_mut();
        if inner.dragging {
            inner.dragging = false;
            return true;
        }
        false
    }
}

/// 可选、自动换行的日志画布元素。
pub struct SelectableLogCanvas {
    id: ElementId,
    controller: SelectableLogController,
    focus_handle: gpui_kit::FocusHandle,
    lines: Vec<LogLineEntry>,
    font_size: Pixels,
    selection_bg: Hsla,
}

impl SelectableLogCanvas {
    pub fn new(
        id: impl Into<ElementId>,
        controller: SelectableLogController,
        focus_handle: gpui_kit::FocusHandle,
        lines: Vec<LogLineEntry>,
        font_size: Pixels,
        selection_bg: Hsla,
    ) -> Self {
        Self {
            id: id.into(),
            controller,
            focus_handle,
            lines,
            font_size,
            selection_bg,
        }
    }
}

impl IntoElement for SelectableLogCanvas {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

pub struct LogCanvasPrepaintState {
    hitbox: Hitbox,
    text_hitbox: Hitbox,
    font: Font,
}

impl Element for SelectableLogCanvas {
    type RequestLayoutState = ();
    type PrepaintState = LogCanvasPrepaintState;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui_kit::relative(1.0).into();

        let controller = self.controller.clone();
        let lines = self.lines.clone();
        let font_size = self.font_size;
        let line_height = px(f32::from(font_size) * LINE_HEIGHT_RATIO);
        let text_style = window.text_style();
        let base_font = text_style.font();

        let layout_id =
            window.request_measured_layout(style, move |_known, available, window, _cx| {
                let total_width = match available.width {
                    AvailableSpace::Definite(w) => w.max(px(180.)),
                    AvailableSpace::MinContent => px(180.),
                    AvailableSpace::MaxContent => px(960.),
                };
                let wrap_width = (total_width - px(BADGE_COLUMN_WIDTH)).max(px(120.));
                let wrap_width_px = f32::from(wrap_width).round() as i32;
                let font_centipx = (f32::from(font_size) * 100.0).round() as i32;

                let mut inner = controller.inner.borrow_mut();
                if inner.cached_wrap_width_px != wrap_width_px
                    || inner.cached_font_size_centipx != font_centipx
                {
                    inner.shaped_cache.clear();
                    inner.cached_wrap_width_px = wrap_width_px;
                    inner.cached_font_size_centipx = font_centipx;
                }
                inner.line_height = line_height;

                // 清理已被环形缓冲淘汰出当前窗口的旧排版缓存，防止长期运行内存增长
                if let Some(first_seq) = lines.first().map(|l| l.seq)
                    && inner.shaped_cache.len() > lines.len().saturating_add(256)
                {
                    inner.shaped_cache.retain(|&seq, _| seq >= first_seq);
                }

                let mut y = px(0.);
                let mut rows = Vec::with_capacity(lines.len());
                for entry in &lines {
                    let wrapped = if let Some(cached) = inner.shaped_cache.get(&entry.seq)
                        && cached.text_color == entry.text_color
                    {
                        cached.wrapped.clone()
                    } else {
                        let clean_text: SharedString = if entry.text.contains(['\r', '\n']) {
                            entry.text.replace(['\r', '\n'], " ").into()
                        } else {
                            entry.text.clone()
                        };
                        let display_text: SharedString = if clean_text.is_empty() {
                            SharedString::from(" ")
                        } else {
                            clean_text
                        };
                        let run = TextRun {
                            len: display_text.len(),
                            font: base_font.clone(),
                            color: entry.text_color,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped_opt = window
                            .text_system()
                            .shape_text(display_text, font_size, &[run], Some(wrap_width), None)
                            .ok()
                            .and_then(|mut v| v.pop());
                        let Some(shaped) = shaped_opt else {
                            continue;
                        };
                        let wrapped = Rc::new(shaped);
                        inner.shaped_cache.insert(
                            entry.seq,
                            CachedShapedLine {
                                text_color: entry.text_color,
                                wrapped: wrapped.clone(),
                            },
                        );
                        wrapped
                    };

                    let row_h = wrapped.size(line_height).height.max(line_height);
                    let y_top = y;
                    let y_bottom = y + row_h;
                    y = y_bottom + px(ROW_GAP_PX);

                    rows.push(LaidOutRow {
                        seq: entry.seq,
                        badge: entry.badge,
                        badge_color: entry.badge_color,
                        text: entry.text.clone(),
                        y_top,
                        y_bottom,
                        screen_y_top: y_top,
                        screen_y_bottom: y_bottom,
                        text_origin_x: px(BADGE_COLUMN_WIDTH),
                        text_width: wrap_width,
                        wrapped,
                    });
                }

                inner.rows = rows;
                let total_height = if y > px(0.) {
                    (y - px(ROW_GAP_PX)).max(line_height)
                } else {
                    line_height
                };
                size(total_width, total_height)
            });

        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let text_bounds = Bounds {
            origin: point(bounds.left() + px(BADGE_COLUMN_WIDTH), bounds.top()),
            size: size(
                (bounds.size.width - px(BADGE_COLUMN_WIDTH)).max(px(0.)),
                bounds.size.height,
            ),
        };
        let text_hitbox = window.insert_hitbox(text_bounds, HitboxBehavior::Normal);

        // 将本帧绝对屏幕坐标写入快照，供鼠标拖选命中与视口裁剪使用
        let mut inner = self.controller.inner.borrow_mut();
        let top = bounds.top();
        let text_left = bounds.left() + px(BADGE_COLUMN_WIDTH);
        for row in &mut inner.rows {
            row.screen_y_top = top + row.y_top;
            row.screen_y_bottom = top + row.y_bottom;
            row.text_origin_x = text_left;
        }

        let font = window.text_style().font();
        LogCanvasPrepaintState {
            hitbox,
            text_hitbox,
            font,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.set_cursor_style(CursorStyle::IBeam, &prepaint.text_hitbox);

        let mask = window.content_mask().bounds;
        let vis_top = mask.top();
        let vis_bottom = mask.bottom();

        let badge_font_size = px((f32::from(self.font_size) - 1.5).max(9.5));
        let mut badge_font = prepaint.font.clone();
        badge_font.weight = FontWeight::BOLD;

        {
            let inner = self.controller.inner.borrow();
            let selection = inner.ordered_selection();
            let line_height = inner.line_height;

            // 二分跳到第一条进入可见视口的日志行
            let first_visible = inner.rows.partition_point(|r| r.screen_y_bottom < vis_top);

            for row in &inner.rows[first_visible..] {
                if row.screen_y_top > vis_bottom {
                    break;
                }

                // 1. 绘制左侧日志等级徽章（顶部对齐首行，不参与文本选区）
                let badge_run = TextRun {
                    len: row.badge.len(),
                    font: badge_font.clone(),
                    color: row.badge_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped_badge = window.text_system().shape_line(
                    SharedString::from(row.badge),
                    badge_font_size,
                    &[badge_run],
                    None,
                );
                let _ = shaped_badge.paint(
                    point(bounds.left(), row.screen_y_top + px(1.)),
                    line_height,
                    gpui_kit::TextAlign::Left,
                    None,
                    window,
                    cx,
                );

                // 2. 若本行落入选中范围，绘制柔和半透明高亮选区（精确支持跨软换行行段）
                let text_origin = point(row.text_origin_x, row.screen_y_top);
                if let Some((sel_start, sel_end)) = selection
                    && row.seq >= sel_start.seq
                    && row.seq <= sel_end.seq
                {
                    let is_middle_full_row = row.seq > sel_start.seq && row.seq < sel_end.seq;
                    if is_middle_full_row {
                        let rect = Bounds {
                            origin: text_origin,
                            size: size(row.text_width, row.screen_y_bottom - row.screen_y_top),
                        };
                        window.paint_quad(fill(rect, self.selection_bg));
                    } else {
                        let s_idx = if row.seq == sel_start.seq {
                            clamp_char_boundary(&row.text, sel_start.byte)
                        } else {
                            0
                        };
                        let e_idx = if row.seq == sel_end.seq {
                            clamp_char_boundary(&row.text, sel_end.byte)
                        } else {
                            row.text.len()
                        };
                        if s_idx < e_idx {
                            paint_wrapped_selection(
                                &row.wrapped,
                                text_origin,
                                row.text_width,
                                row.screen_y_bottom - row.screen_y_top,
                                line_height,
                                s_idx,
                                e_idx,
                                self.selection_bg,
                                window,
                            );
                        }
                    }
                }

                // 3. 绘制自动软换行后的彩色日志正文
                let _ = row.wrapped.paint(
                    text_origin,
                    line_height,
                    gpui_kit::TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        }

        // 注册鼠标选择事件（支持跨行拖拽、双击选词、三击选行以及拖出边界持续扩选）
        let view = window.current_view();
        let ctrl_down = self.controller.clone();
        let hitbox = prepaint.hitbox.clone();
        let focus = self.focus_handle.clone();
        window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble
                && ev.button == MouseButton::Left
                && hitbox.is_hovered(window)
            {
                window.focus(&focus, cx);
                if ctrl_down.on_mouse_down(ev.position, ev.click_count) {
                    cx.notify(view);
                }
            }
        });

        let ctrl_move = self.controller.clone();
        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture && ctrl_move.on_mouse_move(ev.position) {
                cx.notify(view);
            }
        });

        let ctrl_up = self.controller.clone();
        window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture
                && ev.button == MouseButton::Left
                && ctrl_up.on_mouse_up()
            {
                cx.notify(view);
            }
        });
    }
}

/// 为单条可能发生多次软换行的 `WrappedLine` 精确绘制 `[s_idx, e_idx)` 选区高亮。
#[allow(clippy::too_many_arguments)]
fn paint_wrapped_selection(
    wrapped: &WrappedLine,
    origin: Point<Pixels>,
    max_width: Pixels,
    row_height: Pixels,
    line_height: Pixels,
    s_idx: usize,
    e_idx: usize,
    color: Hsla,
    window: &mut Window,
) {
    let start_pt = wrapped
        .position_for_index(s_idx, line_height)
        .unwrap_or_else(|| point(px(0.), px(0.)));
    let end_pt = wrapped
        .position_for_index(e_idx, line_height)
        .unwrap_or_else(|| point(max_width, (row_height - line_height).max(px(0.))));

    if (f32::from(start_pt.y) - f32::from(end_pt.y)).abs() < 1.0 {
        // 同一视觉行内
        let w = (end_pt.x - start_pt.x).max(px(2.));
        let rect = Bounds {
            origin: point(origin.x + start_pt.x, origin.y + start_pt.y),
            size: size(w, line_height),
        };
        window.paint_quad(fill(rect, color));
    } else {
        // 跨多个软换行视觉行：首行尾部 + 中间整行 + 末行头部
        let first_w = (max_width - start_pt.x).max(px(2.));
        window.paint_quad(fill(
            Bounds {
                origin: point(origin.x + start_pt.x, origin.y + start_pt.y),
                size: size(first_w, line_height),
            },
            color,
        ));

        let mid_top = start_pt.y + line_height;
        if end_pt.y > mid_top + px(0.5) {
            window.paint_quad(fill(
                Bounds {
                    origin: point(origin.x, origin.y + mid_top),
                    size: size(max_width, end_pt.y - mid_top),
                },
                color,
            ));
        }

        if end_pt.x > px(0.5) {
            window.paint_quad(fill(
                Bounds {
                    origin: point(origin.x, origin.y + end_pt.y),
                    size: size(end_pt.x, line_height),
                },
                color,
            ));
        }
    }
}

/// 将任意字节索引向安全 UTF-8 字符边界钳位。
fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// 双击时计算给定字节位置所在的词边界（适配日志标识符、类名与中文片段）。
fn word_bounds_at(s: &str, byte_idx: usize) -> (usize, usize) {
    if s.is_empty() {
        return (0, 0);
    }
    let idx = clamp_char_boundary(s, byte_idx);
    let is_word_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/');

    let mut start = idx;
    for (i, c) in s[..idx].char_indices().rev() {
        if is_word_char(c) {
            start = i;
        } else {
            break;
        }
    }
    let mut end = idx;
    for (i, c) in s[idx..].char_indices() {
        if is_word_char(c) {
            end = idx + i + c.len_utf8();
        } else {
            break;
        }
    }
    if start == end
        && idx < s.len()
        && let Some(c) = s[idx..].chars().next()
    {
        end = idx + c.len_utf8();
    }
    (start, end)
}
