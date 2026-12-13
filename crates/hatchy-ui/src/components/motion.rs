//! Hatchy 统一 UI 动效语言与 120fps 高性能动效原语。
//!
//! 全部基于 `gpui-kit` 内置 `base::motion` / `base::animation` / `component::spinner` 构建：
//! - 零新增外部依赖、零 `unsafe`；
//! - 利落桌面风节奏（入场 `160~210ms`、离场 `120~150ms`、临界近阻尼弹簧）；
//! - 自动遵循 `App::reduce_motion()`（可在「设置 → 外观与主题」切换），动画静止后零 CPU/GPU 开销。

use std::f32::consts::TAU;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::animation::{EffectTransition, ease_in_out_cubic, ease_out_cubic};
use gpui_kit::base::motion::{MotionReveal, Presence, Spring, Transition, spring, transition};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, Div, ElementId, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, Pixels, StatefulInteractiveElement as _,
    Styled, Transformation, Window, div, percentage, prelude::FluentBuilder as _, px,
};

use crate::theme::{HatchyColors, hex};

/// 轻快微交互时长（离场 / 小组件状态翻转）。
pub const DUR_FAST: Duration = Duration::from_millis(140);
/// 标准桌面入场与展开时长（路由切换 / 面板展开 / 弹窗入场）。
pub const DUR_NORMAL: Duration = Duration::from_millis(190);
/// 连续数值与进度条平滑插值时长（内存条 / 下载进度条）。
pub const DUR_SMOOTH: Duration = Duration::from_millis(230);

/// 利落桌面风像素级弹簧（用于侧边栏激活指示条、开关圆点滑块）。
pub const fn spring_snappy_px() -> Spring {
    Spring::new(Duration::from_millis(210))
        .with_damping(0.86)
        .with_epsilon(0.15)
}

/// 路由/页签内容区入场轻量位移动画（位移 `offset_x/offset_y → 0` + 淡入 `0 → 1`）。
///
/// 传入随路由/页签变化的唯一 `id`，即可在每次切换时触发丝滑入场过渡；
/// 若开启了「减弱界面动效」则自动零帧跳过。
pub fn page_enter(
    id: impl Into<ElementId>,
    offset_x: Pixels,
    offset_y: Pixels,
    reduce_motion: bool,
    element: Div,
) -> AnyElement {
    if reduce_motion {
        return element.into_any_element();
    }
    let mut tr = EffectTransition::new(DUR_NORMAL)
        .ease(ease_out_cubic)
        .fade(0.0, 1.0);
    if f32::from(offset_x).abs() > 0.1 {
        tr = tr.slide_x(offset_x, px(0.));
    }
    if f32::from(offset_y).abs() > 0.1 {
        tr = tr.slide_y(offset_y, px(0.));
    }
    tr.apply(element.relative(), id).into_any_element()
}

/// 双向可逆的垂直高度展开/收起面板（基于 `Presence` + `MotionReveal`）。
///
/// 相比 `.when(open, ...)` 瞬间撑开/消失，本组件会真实测量子元素高度并裁剪：
/// - 展开使用 `ease_out_cubic (210ms)` 轻快舒展，收起使用 `ease_in_out_cubic (180ms)` 柔和收拢，
///   避免收起开头瞬间砸落过半造成的生硬变矮感；
/// - 外层加 `flex_shrink_0()` 防止被父 Flex 挤压，内容带 `4px` 微滑移与透明度渐变；
/// - 当完全关闭（`Absent`）时不调用 `content(cx)`，零子树构建开销、零布局占位。
pub fn reveal_panel<C>(
    id: impl Into<ElementId>,
    open: bool,
    window: &mut Window,
    cx: &mut C,
    content: impl FnOnce(&mut C) -> Div,
) -> Option<AnyElement>
where
    C: std::ops::DerefMut<Target = App>,
{
    let elem_id: ElementId = id.into();
    let tr = if open {
        Transition::new(Duration::from_millis(210)).ease(ease_out_cubic)
    } else {
        Transition::new(Duration::from_millis(180)).ease(ease_in_out_cubic)
    };
    let sample = Presence::new(elem_id.clone(), open)
        .transition(tr)
        .sample(window, cx);
    if !sample.should_render() {
        return None;
    }
    let p = sample.progress.clamp(0.0, 1.0);
    let inner = content(cx)
        .w_full()
        .flex_shrink_0()
        .relative()
        .top(px((1.0 - p) * -4.0))
        .opacity(p.powf(0.8))
        .into_any_element();
    Some(
        div()
            .w_full()
            .flex_shrink_0()
            .child(MotionReveal::new((elem_id, "reveal"), p, inner))
            .into_any_element(),
    )
}

/// 双向可逆的居中模态弹窗包装器（遮罩层透明度 + 弹窗卡片上浮淡入，关闭时完整播完退场动画）。
///
/// `on_backdrop_click` 仅在弹窗未处于退场阶段时响应关闭。
pub fn modal_presence<F, C>(
    id: impl Into<ElementId>,
    open: bool,
    window: &mut Window,
    cx: &mut App,
    on_backdrop_click: C,
    card_builder: F,
) -> Option<AnyElement>
where
    F: FnOnce() -> Div,
    C: Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
{
    let elem_id: ElementId = id.into();
    let dur = if open { DUR_NORMAL } else { DUR_FAST };
    let sample = Presence::new(elem_id.clone(), open)
        .transition(Transition::new(dur).ease(ease_out_cubic))
        .sample(window, cx);
    if !sample.should_render() {
        return None;
    }
    let p = sample.progress.clamp(0.0, 1.0);
    let slide_y = (1.0 - p) * 12.0;

    Some(
        div()
            .id((elem_id.clone(), "backdrop"))
            .absolute()
            .inset_0()
            .bg(hex(0x000000).opacity(0.48 * p))
            .flex()
            .items_center()
            .justify_center()
            .when(open, |el| el.on_click(on_backdrop_click))
            .child(
                card_builder()
                    .id((elem_id, "card"))
                    .relative()
                    .top(px(slide_y))
                    .opacity(p)
                    .on_click(|_, _, cx| cx.stop_propagation()),
            )
            .into_any_element(),
    )
}

/// 平滑插值 `[0.0, 1.0]` 比例值（用于内存条、下载进度条、启动进度条，彻底消除阶梯跳变）。
pub fn animated_ratio(
    id: impl Into<ElementId>,
    target: f32,
    window: &mut Window,
    cx: &mut App,
) -> f32 {
    let clamped = target.clamp(0.0, 1.0);
    transition(
        id.into(),
        clamped,
        Transition::new(DUR_SMOOTH).ease(ease_out_cubic),
        window,
        cx,
    )
    .clamp(0.0, 1.0)
}

/// 弹簧平滑插值像素位置（用于侧边栏激活指示条纵坐标、开关滑块横坐标）。
pub fn spring_px(
    id: impl Into<ElementId>,
    target_px: f32,
    window: &mut Window,
    cx: &mut App,
) -> Pixels {
    px(spring(id.into(), target_px, spring_snappy_px(), window, cx))
}

/// 带平滑旋转角度过渡的折叠/展开小箭头图标（如 `0° ↔ 90°` 或 `0° ↔ 180°`）。
pub fn animated_chevron(
    id: impl Into<ElementId>,
    icon: IconName,
    rotated: bool,
    target_turns: f32,
    color: Hsla,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let target = if rotated { target_turns } else { 0.0 };
    let turns = transition(
        id.into(),
        target,
        Transition::new(DUR_NORMAL).ease(ease_in_out_cubic),
        window,
        cx,
    );
    Icon::new(icon)
        .xsmall()
        .text_color(color)
        .transform(Transformation::rotate(percentage(turns)))
        .into_any_element()
}

/// 双态交错旋转缩放变形图标（弹簧物理驱动，自动遵循 `reduce_motion`）。
///
/// 切换为 `toggled = true` 时，`off_icon` 顺时针旋出缩隐、`on_icon` 从反角轻盈旋入舒展；
/// 切换回 `false` 时平滑逆向回旋。
#[allow(clippy::too_many_arguments)]
pub fn animated_toggle_icon(
    id: impl Into<ElementId>,
    toggled: bool,
    off_icon: IconName,
    on_icon: IconName,
    off_color: Hsla,
    on_color: Hsla,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let target = if toggled { 1.0 } else { 0.0 };
    // 轻微过冲的弹性弹簧，让双图标交错落位时带一丝精致灵动感
    let raw_t = spring(
        id.into(),
        target,
        Spring::new(Duration::from_millis(340))
            .with_damping(0.76)
            .with_epsilon(0.003),
        window,
        cx,
    );
    let p = raw_t.clamp(0.0, 1.0);
    let off_opacity = (1.0 - p * 1.45).clamp(0.0, 1.0);
    let on_opacity = ((p - 0.30) / 0.70).clamp(0.0, 1.0);
    let off_turns = raw_t * 0.35;
    let on_turns = (raw_t - 1.0) * 0.35;
    let off_size = 7.5 + 6.0 * (1.0 - p);
    let on_size = 7.5 + 6.0 * p;

    div()
        .w(px(15.))
        .h(px(15.))
        .relative()
        .flex_shrink_0()
        .when(off_opacity > 0.01, |el| {
            el.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .opacity(off_opacity)
                    .child(
                        Icon::new(off_icon)
                            .size(px(off_size))
                            .text_color(off_color)
                            .transform(Transformation::rotate(percentage(off_turns))),
                    ),
            )
        })
        .when(on_opacity > 0.01, |el| {
            el.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .opacity(on_opacity)
                    .child(
                        Icon::new(on_icon)
                            .size(px(on_size))
                            .text_color(on_color)
                            .transform(Transformation::rotate(percentage(on_turns))),
                    ),
            )
        })
        .into_any_element()
}

/// 主题切换太阳 ↔ 月亮交错旋转缩放变形图标（弹簧物理驱动，自动遵循 `reduce_motion`）。
///
/// 切换至深色时，太阳顺时针旋出缩隐、月亮从反角轻盈旋入舒展；切换至浅色时平滑逆向回旋。
pub fn animated_theme_icon(
    id: impl Into<ElementId>,
    is_dark: bool,
    sun_color: Hsla,
    moon_color: Hsla,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    animated_toggle_icon(
        id,
        is_dark,
        IconName::Sun,
        IconName::Moon,
        sun_color,
        moon_color,
        window,
        cx,
    )
}

/// 现代带弹簧滑动圆点的开关胶囊按钮（保留清晰中文状态文案 + 弹性滑块动效）。
#[allow(clippy::too_many_arguments)]
pub fn animated_switch_pill<F>(
    id: impl Into<ElementId>,
    checked: bool,
    label_on: &'static str,
    label_off: &'static str,
    colors: &HatchyColors,
    window: &mut Window,
    cx: &mut App,
    on_click: F,
) -> AnyElement
where
    F: Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
{
    let elem_id: ElementId = id.into();
    let knob_x = spring_px(
        (elem_id.clone(), "knob"),
        if checked { 14.0 } else { 2.0 },
        window,
        cx,
    );
    let track_bg = if checked {
        colors.accent
    } else {
        colors.border
    };

    div()
        .id(elem_id)
        .flex_shrink_0()
        .px(px(10.))
        .py(px(5.))
        .rounded(px(9.))
        .bg(if checked {
            colors.accent_soft
        } else {
            colors.sidebar
        })
        .border_1()
        .border_color(if checked {
            colors.accent.opacity(0.55)
        } else {
            colors.border
        })
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .hover(|s| s.opacity(0.92))
        .on_click(on_click)
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if checked { colors.beak } else { colors.muted })
                .child(if checked { label_on } else { label_off }),
        )
        .child(
            div()
                .relative()
                .w(px(30.))
                .h(px(16.))
                .rounded(px(999.))
                .bg(track_bg)
                .child(
                    div()
                        .absolute()
                        .top(px(2.))
                        .left(knob_x)
                        .w(px(12.))
                        .h(px(12.))
                        .rounded(px(999.))
                        .bg(gpui_kit::white())
                        .shadow_xs(),
                ),
        )
        .into_any_element()
}

/// 统一加载旋转指示器（底层原生尊重 `App::reduce_motion()`）。
pub fn loading_spinner(color: Hsla) -> AnyElement {
    Spinner::new().xsmall().color(color).into_any_element()
}

/// 分段滑块选项点击回调类型别名。
pub type ClickHandler = Box<dyn Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static>;

/// 弹性分段滑块单个选项配置。
pub struct SegmentedItem {
    /// 选项唯一元素 ID。
    pub id: &'static str,
    /// 展示文案。
    pub label: &'static str,
    /// 选项槽位固定宽度（用于精确驱动底层高亮滑块坐标与宽度弹簧插值）。
    pub width_px: f32,
    /// 点击回调。
    pub on_click: ClickHandler,
}

/// 弹性分段滑块视觉样式配置。
#[derive(Clone, Copy)]
pub struct SegmentedStyle {
    /// 外框内边距（px）。
    pub pad_px: f32,
    /// 选项间距（px）。
    pub gap_px: f32,
    /// 选项槽高度（px）。
    pub item_height_px: f32,
    /// 文本字号（px）。
    pub text_size_px: f32,
    /// 外框圆角（px）。
    pub outer_radius_px: f32,
    /// 滑动高亮胶囊圆角（px）。
    pub pill_radius_px: f32,
    /// 轨道背景色。
    pub track_bg: Hsla,
    /// 轨道边框色。
    pub border_color: Hsla,
    /// 高亮滑块背景色。
    pub pill_bg: Hsla,
    /// 选中项文字颜色。
    pub active_text: Hsla,
    /// 未选中项文字颜色。
    pub inactive_text: Hsla,
    /// 未选中项悬停文字颜色。
    pub hover_text: Hsla,
}

/// 弹性滑动分段控制器（底层高亮胶囊随选中项通过物理弹簧平滑滑移并自动适配槽宽）。
pub fn sliding_segmented_bar(
    id: impl Into<ElementId>,
    active_index: usize,
    items: Vec<SegmentedItem>,
    style: SegmentedStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let elem_id: ElementId = id.into();
    let clamped_idx = active_index.min(items.len().saturating_sub(1));
    let mut target_x = style.pad_px;
    for item in items.iter().take(clamped_idx) {
        target_x += item.width_px + style.gap_px;
    }
    let target_w = items.get(clamped_idx).map_or(0.0, |i| i.width_px);

    let pill_x = spring_px((elem_id.clone(), "seg-x"), target_x, window, cx);
    let pill_w = spring_px((elem_id.clone(), "seg-w"), target_w, window, cx);

    div()
        .id(elem_id)
        .relative()
        .flex_shrink_0()
        .p(px(style.pad_px))
        .rounded(px(style.outer_radius_px))
        .bg(style.track_bg)
        .border_1()
        .border_color(style.border_color)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(style.gap_px))
        // 底层弹性滑动高亮胶囊（先绘制以确保文字始终清晰位于滑块上方）
        .child(
            div()
                .absolute()
                .top(px(style.pad_px))
                .left(pill_x)
                .w(pill_w)
                .h(px(style.item_height_px))
                .rounded(px(style.pill_radius_px))
                .bg(style.pill_bg)
                .shadow_xs(),
        )
        .children(items.into_iter().enumerate().map(|(idx, item)| {
            let active = idx == clamped_idx;
            let on_click = item.on_click;
            div()
                .id(item.id)
                .relative()
                .w(px(item.width_px))
                .h(px(style.item_height_px))
                .rounded(px(style.pill_radius_px))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(style.text_size_px))
                .font_weight(if active {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active {
                    style.active_text
                } else {
                    style.inactive_text
                })
                .cursor_pointer()
                .when(!active, |el| el.hover(|s| s.text_color(style.hover_text)))
                .on_click(move |ev, window, cx| on_click(ev, window, cx))
                .child(item.label)
        }))
        .into_any_element()
}

/// 柔和呼吸脉动小圆点（用于游戏运行中 / 后台下载活跃态指示，减弱动效时自动保持静止）。
pub fn pulsing_status_dot(
    id: impl Into<ElementId>,
    size_px: f32,
    color: Hsla,
    active: bool,
    reduce_motion: bool,
) -> AnyElement {
    let base = div()
        .w(px(size_px))
        .h(px(size_px))
        .rounded(px(999.))
        .bg(color);

    if active && !reduce_motion {
        base.with_animation(
            id,
            Animation::new(Duration::from_millis(1600)).repeat(),
            |el, delta| {
                let wave = 0.5 + 0.5 * (delta * TAU).sin();
                el.opacity(0.42 + 0.58 * wave)
            },
        )
        .into_any_element()
    } else {
        base.into_any_element()
    }
}

/// 柔和呼吸骨架占位条（用于下载中心首屏加载占位，避免大面积空白闪烁）。
pub fn skeleton_bar(
    id: impl Into<ElementId>,
    width: impl Into<gpui_kit::Length>,
    height_px: f32,
    base_color: Hsla,
    reduce_motion: bool,
) -> AnyElement {
    let bar = div()
        .w(width.into())
        .h(px(height_px))
        .rounded(px(6.))
        .bg(base_color);
    if reduce_motion {
        return bar.opacity(0.55).into_any_element();
    }
    bar.with_animation(
        id,
        Animation::new(Duration::from_millis(1400)).repeat(),
        |el, delta| {
            let wave = 0.5 + 0.5 * (delta * TAU).sin();
            el.opacity(0.32 + 0.45 * wave)
        },
    )
    .into_any_element()
}
