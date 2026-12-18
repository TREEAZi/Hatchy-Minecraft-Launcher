//! 120fps 指数阻尼平滑滚动 + 原生垂直滚动条 + 防嵌套滚动穿透组件。
//!
//! 解决 GPUI 在 Windows 桌面端的两大滚动体验痛点：
//! 1. **滚轮瞬移不丝滑**：Windows 传统鼠标滚轮发送离散 `ScrollDelta::Lines`，GPUI 默认直接一步瞬移；
//!    本组件在 Capture 阶段拦截离散滚轮并维护目标偏移，借助 `window.request_animation_frame()` 以
//!    帧率无关的指数阻尼公式 `1 - exp(-16 * dt)` 平滑插值至目标位置，连续滚动自然叠加动量，静止后零开销。
//! 2. **嵌套滚动穿透**：通过显式 `cx.stop_propagation()` 阻断滚轮事件向外层滚动容器传播。
//! 3. **原生滚动条**：内置 `gpui-component` 原生可拖拽垂直滚动条，拖拽滚动条时自动让位跟手不打架。

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::scroll::{ScrollableElement as _, ScrollbarHandle};
use gpui_kit::{
    AnyElement, App, Bounds, DispatchPhase, Div, Element, ElementId, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, InteractiveElement as _, IntoElement, LayoutId,
    ParentElement as _, Pixels, ScrollDelta, ScrollEvent, ScrollHandle,
    StatefulInteractiveElement as _, Styled as _, Window, div, point, px,
};

/// 单个平滑滚动实例的跨帧状态。
struct SmoothScrollState {
    current_y: f32,
    target_y: f32,
    last_written_y: f32,
    /// 当前阻尼系数（滚轮默认 `16.0` 跟手，程序聚焦滚动 `11.0` 更柔和顺滑）
    damping: f32,
    last_frame: Option<Instant>,
    animating: bool,
    /// 上一次触发触底加载回调时的最大可滚高度（防止同一内容高度反复触发）
    last_triggered_max_scroll: Option<f32>,
    /// 最近一次已处理的外部回顶复位序号（变化时立即刹停惯性并重置至 `y = 0`）
    last_reset_epoch: u64,
    /// 最近一次已处理的平滑滚底请求序号（变化时以 120fps 指数阻尼平滑过渡到底部）
    last_bottom_epoch: u64,
    /// 上一帧记录的最大可滚高度（用于在内容增长前判断是否处于底部或接近底部）
    last_max_scroll: Option<f32>,
    /// 最近一次观测到的外部内容追加序号（用于满容量环形缓冲等高替换时识别新日志）
    last_content_epoch: u64,
}

impl Default for SmoothScrollState {
    fn default() -> Self {
        Self {
            current_y: 0.0,
            target_y: 0.0,
            last_written_y: 0.0,
            damping: 16.0,
            last_frame: None,
            animating: false,
            last_triggered_max_scroll: None,
            last_reset_epoch: 0,
            last_bottom_epoch: 0,
            last_max_scroll: None,
            last_content_epoch: 0,
        }
    }
}

/// 判定滚动位置「在底部或接近底部」的像素阈值（约 3 行日志高度）。
const STICK_TO_BOTTOM_THRESHOLD_PX: f32 = 64.0;

/// 聚焦锚点对齐模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FocusAlign {
    /// 最小距离平滑阻尼滚动（适合展开隐藏确认按钮时丝滑滚入视野）
    #[default]
    Nearest,
    /// 将目标元素对齐到可视区域正中央（适合打开下拉/上拉选单时直接定位到当前选中项）
    CenterImmediate,
}

#[derive(Default)]
struct SmoothFocusAnchorInner {
    /// 目标元素最近一次 `prepaint` 的真实窗口矩形坐标
    target_bounds: Option<Bounds<Pixels>>,
    /// 聚焦追踪截止时刻（覆盖 `MotionReveal` 展开或弹出层首帧布局测量的窗口期）
    active_until: Option<Instant>,
    /// 本次聚焦的对齐模式
    align: FocusAlign,
}

/// 可控的平滑滚动聚焦锚点：挂载到任意目标元素后，调用 `request_focus()` 即可让所属
/// `isolated_scroll_y_with_focus_anchor` 在展开期间精准计算最小滚动距离，以 120fps 指数阻尼曲线
/// 将目标元素丝滑聚焦到可视区域舒适位置（而非盲目滚动到底部）。
#[derive(Clone, Default)]
pub struct SmoothFocusAnchor {
    inner: Rc<RefCell<SmoothFocusAnchorInner>>,
}

impl SmoothFocusAnchor {
    /// 请求将已挂载的目标元素丝滑滚动聚焦到可视区域内（并在 `MotionReveal` 展开窗口内持续追随最新位置）。
    pub fn request_focus(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.target_bounds = None;
        inner.align = FocusAlign::Nearest;
        inner.active_until = Some(Instant::now() + Duration::from_millis(280));
    }

    /// 请求在列表首次弹出时将已挂载的当前选中项直接居中定位到可视区域中央。
    pub fn request_focus_center(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.target_bounds = None;
        inner.align = FocusAlign::CenterImmediate;
        inner.active_until = Some(Instant::now() + Duration::from_millis(160));
    }

    /// 用户手动滚轮或拖拽滚动条时立即中止自动聚焦追随，确保绝不与用户抢控制权。
    pub fn cancel_focus(&self) {
        self.inner.borrow_mut().active_until = None;
    }

    /// 包装目标元素，在每次 `prepaint` 阶段零开销记录其真实屏幕矩形供聚焦计算使用。
    pub fn track(&self, child: impl IntoElement) -> impl IntoElement {
        FocusBoundsTracker {
            anchor: self.clone(),
            child: child.into_any_element(),
        }
    }

    fn poll_active_target(&self) -> Option<(Bounds<Pixels>, FocusAlign)> {
        let mut inner = self.inner.borrow_mut();
        let deadline = inner.active_until?;
        if Instant::now() > deadline {
            inner.active_until = None;
            return None;
        }
        inner.target_bounds.map(|b| (b, inner.align))
    }
}

/// 极轻量布局矩形追踪包装器（透明透传布局、绘制与鼠标事件）。
struct FocusBoundsTracker {
    anchor: SmoothFocusAnchor,
    child: AnyElement,
}

impl IntoElement for FocusBoundsTracker {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl Element for FocusBoundsTracker {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.anchor.inner.borrow_mut().target_bounds = Some(bounds);
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

type ReachBottomCallback = Box<dyn Fn(&mut App) + 'static>;

/// 驱动任意 `ScrollbarHandle` 实现 120fps 阻尼平滑滚动、防穿透拦截、锚点聚焦与可选触底回调的自定义 GPUI Element。
struct SmoothWheelDriver<H: ScrollbarHandle + Clone> {
    id: ElementId,
    handle: H,
    on_reach_bottom: Option<ReachBottomCallback>,
    focus_anchor: Option<SmoothFocusAnchor>,
    reset_epoch: u64,
    scroll_bottom_epoch: u64,
    /// 是否在底部或接近底部收到新内容时自动对齐到底部
    auto_stick_to_bottom: bool,
    /// 外部内容追加序号（如日志最新 `seq`），配合 `auto_stick_to_bottom` 使用
    content_epoch: u64,
    child: AnyElement,
}

impl<H: ScrollbarHandle + Clone> SmoothWheelDriver<H> {
    fn new(id: impl Into<ElementId>, handle: H, child: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            handle,
            on_reach_bottom: None,
            focus_anchor: None,
            reset_epoch: 0,
            scroll_bottom_epoch: 0,
            auto_stick_to_bottom: false,
            content_epoch: 0,
            child: child.into_any_element(),
        }
    }

    fn with_reach_bottom(mut self, cb: Option<ReachBottomCallback>) -> Self {
        self.on_reach_bottom = cb;
        self
    }

    fn with_focus_anchor(mut self, anchor: Option<SmoothFocusAnchor>) -> Self {
        self.focus_anchor = anchor;
        self
    }

    fn with_reset_epoch(mut self, reset_epoch: u64) -> Self {
        self.reset_epoch = reset_epoch;
        self
    }

    fn with_scroll_bottom_epoch(mut self, scroll_bottom_epoch: u64) -> Self {
        self.scroll_bottom_epoch = scroll_bottom_epoch;
        self
    }

    fn with_auto_stick_to_bottom(mut self, enabled: bool, content_epoch: u64) -> Self {
        self.auto_stick_to_bottom = enabled;
        self.content_epoch = content_epoch;
        self
    }
}

impl<H: ScrollbarHandle + Clone> IntoElement for SmoothWheelDriver<H> {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

struct SmoothDriverPrepaint {
    state: Rc<RefCell<SmoothScrollState>>,
    hitbox: Hitbox,
}

impl<H: ScrollbarHandle + Clone> Element for SmoothWheelDriver<H> {
    type RequestLayoutState = ();
    type PrepaintState = SmoothDriverPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let state = window.with_element_state(
            id.expect("SmoothWheelDriver must have an ElementId"),
            |prev: Option<Rc<RefCell<SmoothScrollState>>>, _| {
                let s = prev.unwrap_or_default();
                (s.clone(), s)
            },
        );

        // 检测外部回顶请求（如重新搜索/切换筛选），立即刹停残留惯性并复位至顶端
        {
            let mut st = state.borrow_mut();
            if st.last_reset_epoch != self.reset_epoch {
                st.last_reset_epoch = self.reset_epoch;
                st.current_y = 0.0;
                st.target_y = 0.0;
                st.last_written_y = 0.0;
                st.animating = false;
                st.last_frame = None;
                st.last_triggered_max_scroll = None;
                let offset = self.handle.offset();
                self.handle.set_offset(point(offset.x, px(0.0)));
                if let Some(anchor) = &self.focus_anchor {
                    anchor.cancel_focus();
                }
            }
        }

        // 每帧推进平滑阻尼插值
        {
            let mut st = state.borrow_mut();
            if st.animating {
                let offset = self.handle.offset();
                let actual_y: f32 = offset.y.into();
                let max_scroll = max_scroll_px(&self.handle);

                // 若用户直接拖动了滚动条或外部代码大幅改变了滚动位置，立即放弃惯性避免打架
                if (actual_y - st.last_written_y).abs() > 2.5 {
                    st.animating = false;
                    st.current_y = actual_y;
                    st.target_y = actual_y;
                    st.last_frame = None;
                } else {
                    let now = Instant::now();
                    let dt = st
                        .last_frame
                        .replace(now)
                        .map_or(1.0 / 60.0, |t| now.duration_since(t).as_secs_f32())
                        .clamp(0.001, 0.05);

                    st.target_y = st.target_y.clamp(-max_scroll, 0.0);
                    let alpha = 1.0 - (-st.damping * dt).exp();
                    let next_y = st.current_y + (st.target_y - st.current_y) * alpha;

                    if (st.target_y - next_y).abs() < 0.35 {
                        st.current_y = st.target_y;
                        st.last_written_y = st.target_y;
                        st.animating = false;
                        st.last_frame = None;
                        self.handle.set_offset(point(offset.x, px(st.target_y)));
                    } else {
                        st.current_y = next_y;
                        st.last_written_y = next_y;
                        self.handle.set_offset(point(offset.x, px(next_y)));
                        window.request_animation_frame();
                    }
                }
            }
        }

        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        self.child.prepaint(window, cx);

        // 检测显式滚底请求或「在底部/接近底部输出新日志时自动贴底」：
        // 在子元素完成最新布局测量后，按最新 max_scroll 对齐到底部。
        {
            let mut st = state.borrow_mut();
            let content_h: f32 = self.handle.content_size().height.into();
            let view_h: f32 = self.handle.viewport_bounds().size.height.into();
            let layout_ready = view_h > 0.5 && content_h > 0.5;
            let new_max = (content_h - view_h).max(0.0);
            let target_y = -new_max;
            let offset = self.handle.offset();
            let actual_y: f32 = offset.y.into();

            let explicit_bottom = st.last_bottom_epoch != self.scroll_bottom_epoch;
            let is_first_layout = st.last_max_scroll.is_none();
            let prev_max = st.last_max_scroll.unwrap_or(0.0);
            let content_grew = new_max > prev_max + 0.5;
            let content_appended = st.last_content_epoch != self.content_epoch;

            let auto_stick_triggered = if self.auto_stick_to_bottom
                && layout_ready
                && !is_first_layout
                && (content_grew || content_appended)
            {
                // 判断新日志到来前，用户滚动条是否处于旧底部或接近旧底部
                let dist_from_prev_bottom = (actual_y + prev_max).max(0.0);
                let sliding_to_bottom =
                    st.animating && (st.target_y + prev_max) <= STICK_TO_BOTTOM_THRESHOLD_PX;
                dist_from_prev_bottom <= STICK_TO_BOTTOM_THRESHOLD_PX || sliding_to_bottom
            } else {
                false
            };

            if explicit_bottom {
                if !layout_ready {
                    // 首帧视口或内容尺寸尚未就绪时暂不消费滚底请求，等下一帧拿到真实高度后再对齐到底部
                    window.request_animation_frame();
                } else {
                    st.last_bottom_epoch = self.scroll_bottom_epoch;
                    let moved = (target_y - actual_y).abs() > 0.5;
                    if is_first_layout || cx.reduce_motion() || !moved {
                        self.handle.set_offset(point(offset.x, px(target_y)));
                        st.current_y = target_y;
                        st.target_y = target_y;
                        st.last_written_y = target_y;
                        st.animating = false;
                        st.last_frame = None;
                        // 本帧 child.prepaint 已使用旧偏移完成排版，写入新偏移后必须请求下一帧重绘生效
                        if moved {
                            window.request_animation_frame();
                        }
                    } else {
                        if !st.animating {
                            st.current_y = actual_y;
                            st.last_written_y = actual_y;
                            st.last_frame = Some(Instant::now());
                        }
                        st.target_y = target_y;
                        st.damping = 11.5;
                        st.animating = true;
                        window.request_animation_frame();
                    }
                }
            } else if auto_stick_triggered && (target_y - actual_y).abs() > 0.5 {
                if cx.reduce_motion() {
                    self.handle.set_offset(point(offset.x, px(target_y)));
                    st.current_y = target_y;
                    st.target_y = target_y;
                    st.last_written_y = target_y;
                    st.animating = false;
                    st.last_frame = None;
                    window.request_animation_frame();
                } else {
                    if !st.animating {
                        st.current_y = actual_y;
                        st.last_written_y = actual_y;
                        st.last_frame = Some(Instant::now());
                    }
                    st.target_y = target_y;
                    st.damping = 18.0;
                    st.animating = true;
                    window.request_animation_frame();
                }
            }

            if layout_ready {
                st.last_max_scroll = Some(new_max);
            }
            st.last_content_epoch = self.content_epoch;
        }

        // 若有活跃的平滑聚焦锚点，在子元素完成最新布局测量后精准计算目标偏移并启动/更新定位
        if let Some(anchor) = &self.focus_anchor
            && let Some((target_bounds, align)) = anchor.poll_active_target()
        {
            let viewport = self.handle.viewport_bounds();
            let view_top: f32 = viewport.top().into();
            let view_bottom: f32 = viewport.bottom().into();
            let view_h = (view_bottom - view_top).max(1.0);
            let btn_top: f32 = target_bounds.top().into();
            let btn_bottom: f32 = target_bounds.bottom().into();
            let actual_y: f32 = self.handle.offset().y.into();
            let max_scroll = max_scroll_px(&self.handle);

            match align {
                FocusAlign::Nearest => {
                    let margin = (view_h * 0.14).clamp(16.0, 32.0);
                    let desired_y = if btn_bottom > view_bottom - margin {
                        let delta = btn_bottom - (view_bottom - margin);
                        Some((actual_y - delta).clamp(-max_scroll, 0.0))
                    } else if btn_top < view_top + margin {
                        let delta = (view_top + margin) - btn_top;
                        Some((actual_y + delta).clamp(-max_scroll, 0.0))
                    } else {
                        None
                    };

                    if let Some(target_y) = desired_y
                        && (target_y - actual_y).abs() > 0.5
                    {
                        if cx.reduce_motion() {
                            let offset = self.handle.offset();
                            self.handle.set_offset(point(offset.x, px(target_y)));
                            let mut st = state.borrow_mut();
                            st.current_y = target_y;
                            st.target_y = target_y;
                            st.last_written_y = target_y;
                            st.animating = false;
                            anchor.cancel_focus();
                        } else {
                            let mut st = state.borrow_mut();
                            if !st.animating {
                                st.current_y = actual_y;
                                st.last_written_y = actual_y;
                                st.last_frame = Some(Instant::now());
                            }
                            st.target_y = target_y;
                            // 聚焦滚动采用更柔和的指数阻尼系数，起步轻快、收尾细腻丝滑
                            st.damping = 11.0;
                            st.animating = true;
                            window.request_animation_frame();
                        }
                    }
                }
                FocusAlign::CenterImmediate => {
                    let view_center = (view_top + view_bottom) * 0.5;
                    let item_center = (btn_top + btn_bottom) * 0.5;
                    let delta = item_center - view_center;
                    let desired_y = (actual_y - delta).clamp(-max_scroll, 0.0);

                    if (desired_y - actual_y).abs() > 0.5 {
                        let offset = self.handle.offset();
                        self.handle.set_offset(point(offset.x, px(desired_y)));
                        let mut st = state.borrow_mut();
                        st.current_y = desired_y;
                        st.target_y = desired_y;
                        st.last_written_y = desired_y;
                        st.animating = false;
                        st.last_frame = None;
                        window.request_animation_frame();
                    } else if max_scroll > 0.0 || view_h > 10.0 {
                        anchor.cancel_focus();
                    }
                }
            }
        }

        // 触底检测（同时覆盖鼠标滚轮、触控板与拖拽原生滚动条）：距底部 <= 180px 时安全延后触发加载下一页
        if let Some(cb) = self.on_reach_bottom.take() {
            let max_scroll = max_scroll_px(&self.handle);
            let actual_y: f32 = self.handle.offset().y.into();
            let remaining = max_scroll + actual_y;
            let mut st = state.borrow_mut();
            if max_scroll > 40.0 && remaining <= 180.0 {
                let already_triggered = st
                    .last_triggered_max_scroll
                    .is_some_and(|prev| (max_scroll - prev).abs() <= 20.0);
                if !already_triggered {
                    st.last_triggered_max_scroll = Some(max_scroll);
                    drop(st);
                    cx.defer(move |cx| cb(cx));
                }
            } else if remaining > 260.0 || max_scroll <= 40.0 {
                st.last_triggered_max_scroll = None;
            }
        }

        SmoothDriverPrepaint { state, hitbox }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);

        let state = prepaint.state.clone();
        let hitbox = prepaint.hitbox.clone();
        let handle = self.handle.clone();
        let focus_anchor = self.focus_anchor.clone();
        let view = window.current_view();

        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if !hitbox.should_handle_scroll(window) {
                return;
            }
            if let Some(anchor) = &focus_anchor {
                anchor.cancel_focus();
            }

            match event.delta {
                // Windows 鼠标滚轮离散步进：在 Capture 阶段接管，阻断 GPUI 默认瞬移并启动平滑阻尼动画
                ScrollDelta::Lines(lines) => {
                    if phase == DispatchPhase::Capture {
                        let max_scroll = max_scroll_px(&handle);
                        if max_scroll > 0.0 {
                            let step_px = lines.y * 40.0;
                            let actual_y: f32 = handle.offset().y.into();
                            let mut st = state.borrow_mut();
                            if !st.animating {
                                st.current_y = actual_y;
                                st.target_y = actual_y;
                                st.last_written_y = actual_y;
                                st.last_frame = Some(Instant::now());
                            }
                            st.target_y = (st.target_y + step_px).clamp(-max_scroll, 0.0);
                            st.damping = 16.0;
                            st.animating = true;
                            // 事件回调外已捕获 view，此处仅 notify 触发下一帧 prepaint，由 prepaint 阶段安全调用 request_animation_frame
                            cx.notify(view);
                        }
                        // 彻底阻断冒泡与默认瞬移，同时消灭嵌套滚动穿透
                        cx.stop_propagation();
                    }
                }
                // 精密触控板逐像素滚动：保持原生跟手体验，仅在 Bubble 阶段截断防止外层穿透
                ScrollDelta::Pixels(_) => {
                    if phase == DispatchPhase::Bubble {
                        let mut st = state.borrow_mut();
                        st.animating = false;
                        st.last_frame = None;
                        cx.stop_propagation();
                    }
                }
            }
        });
    }
}

fn max_scroll_px<H: ScrollbarHandle>(handle: &H) -> f32 {
    let content_h: f32 = handle.content_size().height.into();
    let view_h: f32 = handle.viewport_bounds().size.height.into();
    (content_h - view_h).max(0.0)
}

/// 常规页面滚动条向右外移距离：滚动条落入页面右侧 `20px` 留白槽正中（距内容边框 ~6px，距窗口右边缘 ~8px），
/// 同时通过等量 `pr` 保持原版内容边框宽度与左右对称边距完全不变。
const PAGE_SCROLLBAR_OUTSET_PX: f32 = 14.0;
/// 日志终端卡片内边距（`p(12.)`），与页面外移量叠加后令滚动条同样落在终端黑框外侧 `6px` 处。
const TERMINAL_CARD_PAD_PX: f32 = 12.0;
/// 弹窗 / 下拉菜单等独立限高盒子内部的右侧缓冲（不越过盒子边界）。
const BOX_SCROLLBAR_GUTTER_PX: f32 = 12.0;

/// 跨帧持久保存 `ScrollHandle` 的内部包装器，避免父视图每次 `render` 重建 `ScrollHandle` 丢失滚动位置。
#[derive(gpui_kit::IntoElement)]
struct PersistentSmoothScroll {
    id: ElementId,
    box_style: Option<Box<dyn FnOnce(Div) -> Div>>,
    on_reach_bottom: Option<ReachBottomCallback>,
    focus_anchor: Option<SmoothFocusAnchor>,
    reset_epoch: u64,
    content: AnyElement,
}

impl gpui_kit::RenderOnce for PersistentSmoothScroll {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = window
            .use_keyed_state(self.id.clone(), cx, |_, _| ScrollHandle::default())
            .read(cx)
            .clone();

        let area_id = (self.id.clone(), "smooth-area");
        let driver_id = (self.id.clone(), "smooth-driver");
        let wrap_id = (self.id, "smooth-wrap");
        let is_box = self.box_style.is_some();
        let (outset_px, content_pr) = if is_box {
            (0.0, BOX_SCROLLBAR_GUTTER_PX)
        } else {
            (PAGE_SCROLLBAR_OUTSET_PX, PAGE_SCROLLBAR_OUTSET_PX)
        };

        let scroll_area = div()
            .id(area_id)
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&handle)
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .pr(px(content_pr))
                    .child(self.content),
            );

        let mut inner = div()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .overflow_hidden()
            .child(scroll_area)
            .vertical_scrollbar(&handle);
        if outset_px > 0.0 {
            inner = inner.mr(px(-outset_px));
        } else {
            inner = inner.w_full();
        }

        let driven = SmoothWheelDriver::new(driver_id, handle, inner)
            .with_reach_bottom(self.on_reach_bottom)
            .with_focus_anchor(self.focus_anchor)
            .with_reset_epoch(self.reset_epoch);

        let outer = match self.box_style {
            Some(f) => f(div()).overflow_hidden(),
            None => div().flex_1().min_h(px(0.)).w_full().h_full(),
        };

        outer.id(wrap_id).flex().flex_col().child(driven)
    }
}

/// 占满可用剩余高度（`flex-1 min-h-0`）的 120fps 平滑阻尼滚动容器，自带原生垂直滚动条且绝对防穿透。
pub fn isolated_scroll_y(id: impl Into<ElementId>, content: impl IntoElement) -> impl IntoElement {
    isolated_scroll_y_with_reset(id, 0, content)
}

/// 带外部回顶复位序号（`reset_epoch` 变化时立即刹停惯性并回到顶部）的平滑阻尼滚动容器。
pub fn isolated_scroll_y_with_reset(
    id: impl Into<ElementId>,
    reset_epoch: u64,
    content: impl IntoElement,
) -> impl IntoElement {
    PersistentSmoothScroll {
        id: id.into(),
        box_style: None,
        on_reach_bottom: None,
        focus_anchor: None,
        reset_epoch,
        content: content.into_any_element(),
    }
}

/// 带可控平滑聚焦锚点的 120fps 平滑阻尼滚动容器（展开内容后可丝滑聚焦到指定按钮/控件）。
pub fn isolated_scroll_y_with_focus_anchor(
    id: impl Into<ElementId>,
    focus_anchor: SmoothFocusAnchor,
    content: impl IntoElement,
) -> impl IntoElement {
    PersistentSmoothScroll {
        id: id.into(),
        box_style: None,
        on_reach_bottom: None,
        focus_anchor: Some(focus_anchor),
        reset_epoch: 0,
        content: content.into_any_element(),
    }
}

/// 带触底自动回调（无限滚动加载更多）与外部回顶复位序号的 120fps 平滑阻尼滚动容器。
pub fn isolated_scroll_y_with_reach_bottom_and_reset(
    id: impl Into<ElementId>,
    reset_epoch: u64,
    on_reach_bottom: impl Fn(&mut App) + 'static,
    content: impl IntoElement,
) -> impl IntoElement {
    PersistentSmoothScroll {
        id: id.into(),
        box_style: None,
        on_reach_bottom: Some(Box::new(on_reach_bottom)),
        focus_anchor: None,
        reset_epoch,
        content: content.into_any_element(),
    }
}

/// 定高 / 限高的 120fps 平滑阻尼滚动容器，自带原生垂直滚动条且绝对防穿透。
pub fn isolated_scroll_y_box(
    id: impl Into<ElementId>,
    configure_box: impl FnOnce(Div) -> Div + 'static,
    content: impl IntoElement,
) -> impl IntoElement {
    PersistentSmoothScroll {
        id: id.into(),
        box_style: Some(Box::new(configure_box)),
        on_reach_bottom: None,
        focus_anchor: None,
        reset_epoch: 0,
        content: content.into_any_element(),
    }
}

/// 带可控聚焦锚点的定高 / 限高平滑阻尼滚动容器（用于上拉/下拉选单打开时自动定位聚焦到当前选中项）。
pub fn isolated_scroll_y_box_with_focus_anchor(
    id: impl Into<ElementId>,
    configure_box: impl FnOnce(Div) -> Div + 'static,
    focus_anchor: SmoothFocusAnchor,
    content: impl IntoElement,
) -> impl IntoElement {
    PersistentSmoothScroll {
        id: id.into(),
        box_style: Some(Box::new(configure_box)),
        on_reach_bottom: None,
        focus_anchor: Some(focus_anchor),
        reset_epoch: 0,
        content: content.into_any_element(),
    }
}

/// 使用调用方页面自有 `ScrollHandle` 的平滑滚动容器包装器。
///
/// 与 `PersistentSmoothScroll` 不同，本组件不向 `Window` 缓存 `ScrollHandle`，
/// 滚动句柄生命周期严格绑定到所属页面视图实体：页面销毁即释放，页面重建即归零。
#[derive(gpui_kit::IntoElement)]
struct OwnedSmoothScroll {
    id: ElementId,
    handle: ScrollHandle,
    box_style: Option<Box<dyn FnOnce(Div) -> Div>>,
    on_reach_bottom: Option<ReachBottomCallback>,
    focus_anchor: Option<SmoothFocusAnchor>,
    reset_epoch: u64,
    scroll_bottom_epoch: u64,
    auto_stick_to_bottom: bool,
    content_epoch: u64,
    /// 滚动条向右外移像素数（`0.0` 表示保持在当前容器内部）
    outset_px: f32,
    /// 内容区右侧为滚动条预留的间距（等于 `outset_px` 时内容原版宽度不变）
    content_pr_px: f32,
    content: AnyElement,
}

impl gpui_kit::RenderOnce for OwnedSmoothScroll {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let handle = self.handle;
        let area_id = (self.id.clone(), "owned-smooth-area");
        let driver_id = (self.id.clone(), "owned-smooth-driver");
        let wrap_id = (self.id, "owned-smooth-wrap");

        let scroll_area = div()
            .id(area_id)
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&handle)
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .pr(px(self.content_pr_px))
                    .child(self.content),
            );

        let mut inner = div()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .overflow_hidden()
            .child(scroll_area)
            .vertical_scrollbar(&handle);
        if self.outset_px > 0.0 {
            inner = inner.mr(px(-self.outset_px));
        } else {
            inner = inner.w_full();
        }

        let driven = SmoothWheelDriver::new(driver_id, handle, inner)
            .with_reach_bottom(self.on_reach_bottom)
            .with_focus_anchor(self.focus_anchor)
            .with_reset_epoch(self.reset_epoch)
            .with_scroll_bottom_epoch(self.scroll_bottom_epoch)
            .with_auto_stick_to_bottom(self.auto_stick_to_bottom, self.content_epoch);

        let outer = match self.box_style {
            Some(f) => f(div()).overflow_hidden(),
            None => div().flex_1().min_h(px(0.)).w_full().h_full(),
        };

        outer.id(wrap_id).flex().flex_col().child(driven)
    }
}

/// 使用页面自有 `ScrollHandle` 的平滑滚动容器（占满剩余高度，页面重建即归零）。
pub fn smooth_scroll_y(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    content: impl IntoElement,
) -> impl IntoElement {
    smooth_scroll_y_with_reset(id, handle, 0, content)
}

/// 使用页面自有 `ScrollHandle` 且支持外部回顶复位序号的平滑滚动容器。
pub fn smooth_scroll_y_with_reset(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    reset_epoch: u64,
    content: impl IntoElement,
) -> impl IntoElement {
    OwnedSmoothScroll {
        id: id.into(),
        handle: handle.clone(),
        box_style: None,
        on_reach_bottom: None,
        focus_anchor: None,
        reset_epoch,
        scroll_bottom_epoch: 0,
        auto_stick_to_bottom: false,
        content_epoch: 0,
        outset_px: PAGE_SCROLLBAR_OUTSET_PX,
        content_pr_px: PAGE_SCROLLBAR_OUTSET_PX,
        content: content.into_any_element(),
    }
}

/// 使用页面自有 `ScrollHandle`、位于带边框大卡片内部的平滑滚动容器。
///
/// 滚动条向右外移 `card_pad_px + PAGE_SCROLLBAR_OUTSET_PX`，落在大卡片右边框外侧（与页面级滚动条处于同一基准线），
/// 同时通过等量 `pr` 保持卡片内列表项与左右内边距完全对称不变（调用方大卡片需省略 `.overflow_hidden()`）。
pub fn smooth_scroll_y_in_card(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    card_pad_px: f32,
    content: impl IntoElement,
) -> impl IntoElement {
    let outset = card_pad_px + PAGE_SCROLLBAR_OUTSET_PX;
    OwnedSmoothScroll {
        id: id.into(),
        handle: handle.clone(),
        box_style: None,
        on_reach_bottom: None,
        focus_anchor: None,
        reset_epoch: 0,
        scroll_bottom_epoch: 0,
        auto_stick_to_bottom: false,
        content_epoch: 0,
        outset_px: outset,
        content_pr_px: outset,
        content: content.into_any_element(),
    }
}

/// 使用页面自有 `ScrollHandle`、位于带边框大卡片内且支持触底回调与回顶复位的滚动容器。
pub fn smooth_scroll_y_in_card_with_reach_bottom_and_reset(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    card_pad_px: f32,
    reset_epoch: u64,
    on_reach_bottom: impl Fn(&mut App) + 'static,
    content: impl IntoElement,
) -> impl IntoElement {
    let outset = card_pad_px + PAGE_SCROLLBAR_OUTSET_PX;
    OwnedSmoothScroll {
        id: id.into(),
        handle: handle.clone(),
        box_style: None,
        on_reach_bottom: Some(Box::new(on_reach_bottom)),
        focus_anchor: None,
        reset_epoch,
        scroll_bottom_epoch: 0,
        auto_stick_to_bottom: false,
        content_epoch: 0,
        outset_px: outset,
        content_pr_px: outset,
        content: content.into_any_element(),
    }
}

/// 使用页面自有 `ScrollHandle`、支持平滑滚底与「底部附近自动贴底」的平滑滚动容器（适合自动换行的日志终端）。
pub fn smooth_scroll_y_with_bottom(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    scroll_bottom_epoch: u64,
    auto_stick_to_bottom: bool,
    content_epoch: u64,
    content: impl IntoElement,
) -> impl IntoElement {
    let outset = TERMINAL_CARD_PAD_PX + PAGE_SCROLLBAR_OUTSET_PX;
    OwnedSmoothScroll {
        id: id.into(),
        handle: handle.clone(),
        box_style: None,
        on_reach_bottom: None,
        focus_anchor: None,
        reset_epoch: 0,
        scroll_bottom_epoch,
        auto_stick_to_bottom,
        content_epoch,
        outset_px: outset,
        content_pr_px: outset,
        content: content.into_any_element(),
    }
}

/// 使用页面自有 `ScrollHandle` 且带可控平滑聚焦锚点的滚动容器。
pub fn smooth_scroll_y_with_focus_anchor(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    focus_anchor: SmoothFocusAnchor,
    content: impl IntoElement,
) -> impl IntoElement {
    OwnedSmoothScroll {
        id: id.into(),
        handle: handle.clone(),
        box_style: None,
        on_reach_bottom: None,
        focus_anchor: Some(focus_anchor),
        reset_epoch: 0,
        scroll_bottom_epoch: 0,
        auto_stick_to_bottom: false,
        content_epoch: 0,
        outset_px: PAGE_SCROLLBAR_OUTSET_PX,
        content_pr_px: PAGE_SCROLLBAR_OUTSET_PX,
        content: content.into_any_element(),
    }
}

/// 使用页面自有 `ScrollHandle`、支持触底回调与回顶复位的滚动容器。
pub fn smooth_scroll_y_with_reach_bottom_and_reset(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    reset_epoch: u64,
    on_reach_bottom: impl Fn(&mut App) + 'static,
    content: impl IntoElement,
) -> impl IntoElement {
    OwnedSmoothScroll {
        id: id.into(),
        handle: handle.clone(),
        box_style: None,
        on_reach_bottom: Some(Box::new(on_reach_bottom)),
        focus_anchor: None,
        reset_epoch,
        scroll_bottom_epoch: 0,
        auto_stick_to_bottom: false,
        content_epoch: 0,
        outset_px: PAGE_SCROLLBAR_OUTSET_PX,
        content_pr_px: PAGE_SCROLLBAR_OUTSET_PX,
        content: content.into_any_element(),
    }
}

/// 使用页面自有 `ScrollHandle` 的定高 / 限高平滑滚动容器。
pub fn smooth_scroll_y_box(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    configure_box: impl FnOnce(Div) -> Div + 'static,
    content: impl IntoElement,
) -> impl IntoElement {
    OwnedSmoothScroll {
        id: id.into(),
        handle: handle.clone(),
        box_style: Some(Box::new(configure_box)),
        on_reach_bottom: None,
        focus_anchor: None,
        reset_epoch: 0,
        scroll_bottom_epoch: 0,
        auto_stick_to_bottom: false,
        content_epoch: 0,
        outset_px: 0.0,
        content_pr_px: BOX_SCROLLBAR_GUTTER_PX,
        content: content.into_any_element(),
    }
}

/// 使用页面自有 `ScrollHandle` 且带聚焦锚点的定高 / 限高平滑滚动容器。
pub fn smooth_scroll_y_box_with_focus_anchor(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    configure_box: impl FnOnce(Div) -> Div + 'static,
    focus_anchor: SmoothFocusAnchor,
    content: impl IntoElement,
) -> impl IntoElement {
    OwnedSmoothScroll {
        id: id.into(),
        handle: handle.clone(),
        box_style: Some(Box::new(configure_box)),
        on_reach_bottom: None,
        focus_anchor: Some(focus_anchor),
        reset_epoch: 0,
        scroll_bottom_epoch: 0,
        auto_stick_to_bottom: false,
        content_epoch: 0,
        outset_px: 0.0,
        content_pr_px: BOX_SCROLLBAR_GUTTER_PX,
        content: content.into_any_element(),
    }
}

/// 为 `uniform_list` 虚拟列表包裹 120fps 平滑阻尼滚轮动画 + 原生垂直滚动条 + 防嵌套滚动穿透。
pub fn smooth_uniform_list_wrap<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    handle: &H,
    list: impl IntoElement,
) -> impl IntoElement {
    smooth_uniform_list_wrap_with_reset(id, handle, 0, list)
}

/// 为 `uniform_list` 虚拟列表包裹平滑滚动与外部回顶复位能力（`reset_epoch` 递增时立即回到顶端）。
pub fn smooth_uniform_list_wrap_with_reset<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    handle: &H,
    reset_epoch: u64,
    list: impl IntoElement,
) -> impl IntoElement {
    smooth_uniform_list_wrap_outset(id, handle, PAGE_SCROLLBAR_OUTSET_PX, reset_epoch, 0, list)
}

/// 为位于带边框大卡片内的 `uniform_list` 虚拟列表包裹平滑滚动与回顶复位，
/// 并将垂直滚动条向右外移至大卡片外侧 `6px` 留白槽（不压缩卡片内列表项原有边距）。
pub fn smooth_uniform_list_wrap_in_card_with_reset<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    handle: &H,
    card_pad_px: f32,
    reset_epoch: u64,
    list: impl IntoElement,
) -> impl IntoElement {
    smooth_uniform_list_wrap_outset(
        id,
        handle,
        card_pad_px + PAGE_SCROLLBAR_OUTSET_PX,
        reset_epoch,
        0,
        list,
    )
}

/// 为 `uniform_list` 虚拟列表包裹平滑滚动与平滑滚底过渡能力（`scroll_bottom_epoch` 递增时以指数阻尼平滑滑到底部）。
pub fn smooth_uniform_list_wrap_with_bottom<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    handle: &H,
    scroll_bottom_epoch: u64,
    list: impl IntoElement,
) -> impl IntoElement {
    smooth_uniform_list_wrap_outset(
        id,
        handle,
        PAGE_SCROLLBAR_OUTSET_PX,
        0,
        scroll_bottom_epoch,
        list,
    )
}

fn smooth_uniform_list_wrap_outset<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    handle: &H,
    outset_px: f32,
    reset_epoch: u64,
    scroll_bottom_epoch: u64,
    list: impl IntoElement,
) -> impl IntoElement {
    let base_id: ElementId = id.into();
    let list_slot = div().size_full().pr(px(outset_px)).child(list);
    let inner = div()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .overflow_hidden()
        .mr(px(-outset_px))
        .child(list_slot)
        .vertical_scrollbar(handle);

    let driven =
        SmoothWheelDriver::new((base_id.clone(), "ul-smooth-driver"), handle.clone(), inner)
            .with_reset_epoch(reset_epoch)
            .with_scroll_bottom_epoch(scroll_bottom_epoch);

    div()
        .id((base_id, "ul-smooth-wrap"))
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .child(driven)
}
