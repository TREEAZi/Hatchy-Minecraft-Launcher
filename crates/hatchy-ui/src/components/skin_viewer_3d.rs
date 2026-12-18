//! 实时交互式 3D Minecraft 皮肤与披风舞台组件。
//!
//! 特点：
//! - 基于 `hatchy_core::auth::skin_3d` 纯 Rust 零 `unsafe` 软光栅直出 BGRA8 帧，
//!   以 `Arc<RenderImage>` 零 PNG 编解码直传 GPUI 渲染；
//! - 每次替换新帧前自动调用 `window.drop_image(prev)` 释放旧 GPU 纹理，杜绝显存泄漏；
//! - 支持鼠标左键 360° 拖拽旋转 + 松手阻尼惯性滑行、滚轮平滑缩放（阻断页面滚动穿透）、
//!   待机呼吸 / 行走摆臂 / 静止三种动画模式、外层显隐开关与一键正/背面平滑转向。

use std::cell::RefCell;
use std::f32::consts::{PI, TAU};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, App, Bounds, Context, DispatchPhase, Element, FontWeight, GlobalElementId,
    InspectorElementId, InteractiveElement as _, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement as _, Pixels, Point,
    RenderImage, ScrollDelta, ScrollEvent, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Window, div, img, prelude::FluentBuilder as _, px,
};
use hatchy_core::auth::{
    BackEquipmentMode, CapeTextureData, Skin3dAnimMode, Skin3dCamera, SkinTextureData,
    SkinVariant3d, convert_rgba_to_bgra_in_place, render_skin_3d_rgba,
};
use hatchy_storage::SkinModelVariant;

use crate::components::motion::{SegmentedItem, SegmentedStyle, sliding_segmented_bar};
use crate::views::wardrobe::WardrobePage;

/// 3D 预览逻辑显示尺寸（物理输出分辨率将按窗口 DPI 动态倍增，并配合内部 2×2 SSAA 抗锯齿）。
const DISPLAY_WIDTH: f32 = 280.0;
const DISPLAY_HEIGHT: f32 = 350.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Skin3dFrameKey {
    out_w: u32,
    out_h: u32,
    texture_epoch: u64,
    has_cape: bool,
    back_mode: BackEquipmentMode,
    variant: SkinVariant3d,
    show_outer_layer: bool,
    anim_mode: Skin3dAnimMode,
    yaw_q: i32,
    pitch_q: i32,
    zoom_q: i32,
    time_q: i32,
}

struct Skin3dViewerInner {
    yaw_rad: f32,
    pitch_rad: f32,
    zoom: f32,
    /// 平滑视角补间目标（点击「正面 / 背面 / 重置」时触发）
    target_yaw: Option<f32>,
    target_pitch: Option<f32>,
    target_zoom: Option<f32>,
    /// 拖拽松手后的角速度惯性（rad/s）
    vel_yaw: f32,
    show_outer_layer: bool,
    /// 背部装备形态预览（披风 / 鞘翅 / 隐藏）
    back_mode: BackEquipmentMode,
    anim_mode: Skin3dAnimMode,
    anim_time_secs: f32,
    last_frame: Option<Instant>,
    dragging: bool,
    last_mouse_pos: Option<Point<Pixels>>,
    cached_key: Option<Skin3dFrameKey>,
    cached_image: Option<Arc<RenderImage>>,
}

impl Default for Skin3dViewerInner {
    fn default() -> Self {
        let cam = Skin3dCamera::default();
        Self {
            yaw_rad: cam.yaw_rad,
            pitch_rad: cam.pitch_rad,
            zoom: cam.zoom,
            target_yaw: None,
            target_pitch: None,
            target_zoom: None,
            vel_yaw: 0.0,
            show_outer_layer: cam.show_outer_layer,
            back_mode: cam.back_mode,
            anim_mode: cam.anim_mode,
            anim_time_secs: 0.0,
            last_frame: None,
            dragging: false,
            last_mouse_pos: None,
            cached_key: None,
            cached_image: None,
        }
    }
}

/// 3D 皮肤预览器跨帧交互控制器（由 `HatchyApp` 持有，内部使用 `Rc<RefCell<...>>` 零借用冲突）。
#[derive(Clone, Default)]
pub struct Skin3dViewerController {
    inner: Rc<RefCell<Skin3dViewerInner>>,
}

impl Skin3dViewerController {
    /// 切换动画模式（待机 / 行走 / 静止）。
    pub fn set_anim_mode(&self, mode: Skin3dAnimMode) {
        let mut s = self.inner.borrow_mut();
        s.anim_mode = mode;
        s.last_frame = Some(Instant::now());
        if mode == Skin3dAnimMode::Static {
            s.anim_time_secs = 0.0;
        }
    }

    /// 切换皮肤第二层（帽子/外套/袖子/裤腿）显隐。
    pub fn toggle_outer_layer(&self) {
        let mut s = self.inner.borrow_mut();
        s.show_outer_layer = !s.show_outer_layer;
    }

    /// 切换背部装备预览形态（披风 / 鞘翅 / 隐藏）；切至披风或鞘翅且正处于正面视角时自动转至背面预览。
    pub fn set_back_mode(&self, mode: BackEquipmentMode) {
        let mut s = self.inner.borrow_mut();
        let changed = s.back_mode != mode;
        s.back_mode = mode;
        if changed && mode != BackEquipmentMode::None && s.yaw_rad.abs() < PI * 0.5 {
            s.vel_yaw = 0.0;
            s.target_yaw = Some(shortest_angle_target(s.yaw_rad, PI - 0.30));
            s.target_pitch = Some(0.14);
            s.last_frame = Some(Instant::now());
        }
    }

    pub fn back_mode(&self) -> BackEquipmentMode {
        self.inner.borrow().back_mode
    }

    /// 平滑旋转至正面微侧视角（最佳展示皮肤正面）。
    pub fn focus_front(&self) {
        let mut s = self.inner.borrow_mut();
        s.vel_yaw = 0.0;
        s.target_yaw = Some(shortest_angle_target(s.yaw_rad, -0.35));
        s.target_pitch = Some(0.14);
        s.last_frame = Some(Instant::now());
    }

    /// 平滑旋转至背面视角（最佳展示 3D 披风）。
    pub fn focus_back(&self) {
        let mut s = self.inner.borrow_mut();
        s.vel_yaw = 0.0;
        s.target_yaw = Some(shortest_angle_target(s.yaw_rad, PI - 0.30));
        s.target_pitch = Some(0.14);
        s.last_frame = Some(Instant::now());
    }

    /// 平滑恢复默认相机角度与缩放。
    pub fn reset_view(&self) {
        let mut s = self.inner.borrow_mut();
        let def = Skin3dCamera::default();
        s.vel_yaw = 0.0;
        s.target_yaw = Some(shortest_angle_target(s.yaw_rad, def.yaw_rad));
        s.target_pitch = Some(def.pitch_rad);
        s.target_zoom = Some(def.zoom);
        s.last_frame = Some(Instant::now());
    }

    pub fn anim_mode(&self) -> Skin3dAnimMode {
        self.inner.borrow().anim_mode
    }

    pub fn show_outer_layer(&self) -> bool {
        self.inner.borrow().show_outer_layer
    }

    fn on_mouse_down(&self, ev: &MouseDownEvent) {
        let mut s = self.inner.borrow_mut();
        s.dragging = true;
        s.last_mouse_pos = Some(ev.position);
        s.vel_yaw = 0.0;
        s.target_yaw = None;
        s.target_pitch = None;
        s.last_frame = Some(Instant::now());
    }

    fn on_mouse_move(&self, ev: &MouseMoveEvent) -> bool {
        let mut s = self.inner.borrow_mut();
        if !s.dragging {
            return false;
        }
        let Some(prev) = s.last_mouse_pos else {
            s.last_mouse_pos = Some(ev.position);
            return false;
        };
        let dx = f32::from(ev.position.x - prev.x);
        let dy = f32::from(ev.position.y - prev.y);
        s.last_mouse_pos = Some(ev.position);

        if dx.abs() < 0.01 && dy.abs() < 0.01 {
            return false;
        }
        // 左右拖动控制水平 360° 旋转，上下拖动控制温和俯仰角
        let yaw_delta = dx * 0.0125;
        let pitch_delta = dy * 0.0085;
        s.yaw_rad = wrap_angle(s.yaw_rad + yaw_delta);
        s.pitch_rad = (s.pitch_rad + pitch_delta).clamp(-0.78, 0.78);
        s.vel_yaw = (yaw_delta * 38.0).clamp(-6.0, 6.0);
        s.last_frame = Some(Instant::now());
        true
    }

    fn on_mouse_up(&self) -> bool {
        let mut s = self.inner.borrow_mut();
        if !s.dragging {
            return false;
        }
        s.dragging = false;
        s.last_mouse_pos = None;
        s.last_frame = Some(Instant::now());
        true
    }

    fn on_scroll_wheel(&self, ev: &ScrollEvent) -> bool {
        let mut s = self.inner.borrow_mut();
        let dy = match ev.delta {
            ScrollDelta::Lines(p) => p.y * 0.09,
            ScrollDelta::Pixels(p) => f32::from(p.y) * 0.0022,
        };
        if dy.abs() < 0.0001 {
            return false;
        }
        let next = (s.target_zoom.unwrap_or(s.zoom) + dy).clamp(0.68, 1.55);
        s.target_zoom = Some(next);
        s.last_frame = Some(Instant::now());
        true
    }

    /// 推进一帧动画/惯性/补间并在必要时重绘 BGRA8 帧，自动回收旧 GPU 纹理。
    fn step_and_render(
        &self,
        skin: &SkinTextureData,
        texture_epoch: u64,
        cape: Option<&CapeTextureData>,
        variant: SkinVariant3d,
        reduce_motion: bool,
        window: &mut Window,
    ) -> Arc<RenderImage> {
        let mut s = self.inner.borrow_mut();
        let now = Instant::now();
        let dt = s
            .last_frame
            .map(|prev| now.duration_since(prev).as_secs_f32().clamp(0.0, 0.05))
            .unwrap_or(0.0);

        let mut needs_next_frame = false;

        // 1. 视角补间（正面/背面/重置/缩放）
        let lerp_factor = if reduce_motion || dt <= 0.0 {
            1.0
        } else {
            1.0 - (-12.0 * dt).exp()
        };
        if let Some(ty) = s.target_yaw {
            let diff = ty - s.yaw_rad;
            if diff.abs() < 0.005 || lerp_factor >= 0.999 {
                s.yaw_rad = wrap_angle(ty);
                s.target_yaw = None;
            } else {
                s.yaw_rad += diff * lerp_factor;
                needs_next_frame = true;
            }
        }
        if let Some(tp) = s.target_pitch {
            let diff = tp - s.pitch_rad;
            if diff.abs() < 0.004 || lerp_factor >= 0.999 {
                s.pitch_rad = tp;
                s.target_pitch = None;
            } else {
                s.pitch_rad += diff * lerp_factor;
                needs_next_frame = true;
            }
        }
        if let Some(tz) = s.target_zoom {
            let diff = tz - s.zoom;
            if diff.abs() < 0.004 || lerp_factor >= 0.999 {
                s.zoom = tz;
                s.target_zoom = None;
            } else {
                s.zoom += diff * lerp_factor;
                needs_next_frame = true;
            }
        }

        // 2. 松手惯性阻尼旋转
        if !s.dragging && s.target_yaw.is_none() && s.vel_yaw.abs() > 0.02 {
            if reduce_motion {
                s.vel_yaw = 0.0;
            } else {
                s.yaw_rad = wrap_angle(s.yaw_rad + s.vel_yaw * dt);
                s.vel_yaw *= (-6.5 * dt).exp();
                if s.vel_yaw.abs() <= 0.02 {
                    s.vel_yaw = 0.0;
                } else {
                    needs_next_frame = true;
                }
            }
        }

        // 3. 角色待机 / 行走姿态推进（减弱动效或静止模式时不消耗帧率）
        let active_anim_mode = if reduce_motion {
            Skin3dAnimMode::Static
        } else {
            s.anim_mode
        };
        if active_anim_mode != Skin3dAnimMode::Static {
            s.anim_time_secs = (s.anim_time_secs + dt) % 3600.0;
            needs_next_frame = true;
        }

        if needs_next_frame {
            s.last_frame = Some(now);
            window.request_animation_frame();
        } else {
            s.last_frame = None;
        }

        // 根据窗口真实 DPI 缩放因子动态提升物理输出分辨率（再叠加引擎内部 2×2 SSAA 抗锯齿）
        // Release 满血支持最高 2.0×（560×700 输出 / 1120×1400 SSAA）；Debug 限制至 1.25× 兼顾帧率
        let max_dpr = if cfg!(debug_assertions) { 1.25 } else { 2.0 };
        let dpr = window.scale_factor().clamp(1.0, max_dpr);
        let out_w = (DISPLAY_WIDTH * dpr).round() as u32;
        let out_h = (DISPLAY_HEIGHT * dpr).round() as u32;

        let key = Skin3dFrameKey {
            out_w,
            out_h,
            texture_epoch,
            has_cape: cape.is_some(),
            back_mode: s.back_mode,
            variant,
            show_outer_layer: s.show_outer_layer,
            anim_mode: active_anim_mode,
            yaw_q: (s.yaw_rad * 180.0).round() as i32,
            pitch_q: (s.pitch_rad * 180.0).round() as i32,
            zoom_q: (s.zoom * 120.0).round() as i32,
            time_q: if active_anim_mode == Skin3dAnimMode::Static {
                0
            } else {
                (s.anim_time_secs * 60.0).round() as i32
            },
        };

        if s.cached_key == Some(key)
            && let Some(cached) = &s.cached_image
        {
            return cached.clone();
        }

        let camera = Skin3dCamera {
            yaw_rad: s.yaw_rad,
            pitch_rad: s.pitch_rad,
            zoom: s.zoom,
            show_outer_layer: s.show_outer_layer,
            back_mode: s.back_mode,
            anim_mode: active_anim_mode,
            anim_time_secs: s.anim_time_secs,
        };
        let mut rgba = render_skin_3d_rgba(out_w, out_h, skin, cape, variant, &camera);
        convert_rgba_to_bgra_in_place(&mut rgba);
        let next_img = Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
            rgba
        )]));

        if let Some(prev) = s.cached_image.replace(next_img.clone()) {
            let _ = window.drop_image(prev);
        }
        s.cached_key = Some(key);
        next_img
    }
}

/// 渲染完整 3D 皮肤与披风预览舞台卡片（画布 + 鼠标旋转/缩放 + 底部姿态与视角控制栏）。
pub fn render_skin_viewer_3d_card(
    page: &WardrobePage,
    window: &mut Window,
    cx: &mut Context<WardrobePage>,
) -> AnyElement {
    let (colors, reduce_motion) = {
        let store = page.store.read(cx);
        (store.state.colors(), store.state.config.reduce_motion)
    };
    let (frame_img, selected_variant, active_cape_alias, previewing_local_name) = {
        let wm = page.wardrobe.read(cx);
        let wardrobe = &wm.state;
        let selected_variant = wardrobe.selected_variant;
        let variant_3d = match selected_variant {
            SkinModelVariant::Classic => SkinVariant3d::Classic,
            SkinModelVariant::Slim => SkinVariant3d::Slim,
        };
        let frame_img = page.skin_viewer.step_and_render(
            &wardrobe.skin_texture,
            wardrobe.texture_epoch,
            wardrobe.cape_texture.as_deref(),
            variant_3d,
            reduce_motion,
            window,
        );
        let active_cape_alias = wardrobe
            .profile
            .as_ref()
            .and_then(|p| p.active_cape())
            .map(|c| c.alias.clone());
        let previewing_local_name = wardrobe.previewing_local_skin_id.as_deref().and_then(|id| {
            wm.saved_skins
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.name.clone())
        });
        (
            frame_img,
            selected_variant,
            active_cape_alias,
            previewing_local_name,
        )
    };

    let anim_mode = page.skin_viewer.anim_mode();
    let show_outer = page.skin_viewer.show_outer_layer();
    let back_mode = page.skin_viewer.back_mode();
    let anim_idx = match anim_mode {
        Skin3dAnimMode::Idle => 0,
        Skin3dAnimMode::Walk => 1,
        Skin3dAnimMode::Static => 2,
    };
    let anim_items = [
        ("skin3d-anim-idle", "待机", 54.0, Skin3dAnimMode::Idle),
        ("skin3d-anim-walk", "行走", 54.0, Skin3dAnimMode::Walk),
        ("skin3d-anim-static", "静止", 54.0, Skin3dAnimMode::Static),
    ]
    .into_iter()
    .map(|(id, label, width_px, mode)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |this, _, _, cx| {
            this.skin_viewer.set_anim_mode(mode);
            cx.notify();
        })),
    })
    .collect();

    let seg_style = SegmentedStyle {
        pad_px: 3.0,
        gap_px: 3.0,
        item_height_px: 26.0,
        text_size_px: 11.5,
        outer_radius_px: 9.0,
        pill_radius_px: 7.0,
        track_bg: colors.sidebar,
        border_color: colors.border,
        pill_bg: colors.accent,
        active_text: colors.accent_fg,
        inactive_text: colors.muted,
        hover_text: colors.text,
    };

    let anim_bar = sliding_segmented_bar(
        "skin3d-anim-seg",
        anim_idx,
        anim_items,
        seg_style,
        window,
        cx,
    );

    let back_idx = match back_mode {
        BackEquipmentMode::Cape => 0,
        BackEquipmentMode::Elytra => 1,
        BackEquipmentMode::None => 2,
    };
    let back_items = [
        ("skin3d-back-cape", "披风", 62.0, BackEquipmentMode::Cape),
        (
            "skin3d-back-elytra",
            "鞘翅",
            62.0,
            BackEquipmentMode::Elytra,
        ),
        ("skin3d-back-none", "隐藏", 56.0, BackEquipmentMode::None),
    ]
    .into_iter()
    .map(|(id, label, width_px, mode)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |this, _, _, cx| {
            this.skin_viewer.set_back_mode(mode);
            cx.notify();
        })),
    })
    .collect();

    let back_mode_bar = sliding_segmented_bar(
        "skin3d-back-mode-seg",
        back_idx,
        back_items,
        seg_style,
        window,
        cx,
    );

    let back_badge: Option<String> = match back_mode {
        BackEquipmentMode::Cape => active_cape_alias.map(|alias| format!("披风 · {alias}")),
        BackEquipmentMode::Elytra => Some(match active_cape_alias {
            Some(alias) => format!("鞘翅 · {alias}"),
            None => "鞘翅 · 默认".to_string(),
        }),
        BackEquipmentMode::None => None,
    };

    let drag_listener = Skin3dGlobalDragListener {
        controller: page.skin_viewer.clone(),
    };

    div()
        .w_full()
        .h_full()
        .p(px(14.))
        .rounded(px(16.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap(px(10.))
        // 顶部状态徽章栏
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .px(px(8.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .bg(colors.accent_soft)
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child(selected_variant.display_zh()),
                        )
                        .when_some(back_badge, |el, badge| {
                            el.child(
                                div()
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(colors.mint_soft)
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.mint)
                                    .truncate()
                                    .child(badge),
                            )
                        }),
                )
                .when_some(previewing_local_name, |el, name| {
                    el.child(
                        div()
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .bg(colors.sidebar)
                            .border_1()
                            .border_color(colors.border)
                            .text_size(px(10.5))
                            .text_color(colors.beak)
                            .truncate()
                            .child(format!("预览：{name}")),
                    )
                }),
        )
        // 3D 交互画布舞台
        .child(
            div()
                .id("skin-3d-canvas-stage")
                .relative()
                .flex_1()
                .min_h(px(300.))
                .w_full()
                .rounded(px(14.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border)
                .overflow_hidden()
                .cursor_grab()
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        this.skin_viewer.on_mouse_down(ev);
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
                    if this.skin_viewer.on_scroll_wheel(ev) {
                        cx.notify();
                    }
                    cx.stop_propagation();
                }))
                .child(drag_listener)
                .child(
                    img(frame_img)
                        .w(px(DISPLAY_WIDTH))
                        .h(px(DISPLAY_HEIGHT))
                        .object_fit(ObjectFit::Contain),
                )
                // 右下角轻量手势提示
                .child(
                    div()
                        .absolute()
                        .right(px(10.))
                        .bottom(px(8.))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(6.))
                        .bg(colors.card.opacity(0.84))
                        .border_1()
                        .border_color(colors.border.opacity(0.75))
                        .text_size(px(10.5))
                        .text_color(colors.muted)
                        .child("左键拖拽旋转 · 滚轮缩放"),
                ),
        )
        // 底部控制栏：动画滑块 + 外层开关
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(anim_bar)
                .child(
                    div()
                        .id("skin3d-toggle-outer")
                        .px(px(10.))
                        .h(px(32.))
                        .rounded(px(9.))
                        .bg(if show_outer {
                            colors.accent_soft
                        } else {
                            colors.sidebar
                        })
                        .border_1()
                        .border_color(if show_outer {
                            colors.accent
                        } else {
                            colors.border
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.92))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.skin_viewer.toggle_outer_layer();
                            cx.notify();
                        }))
                        .child(
                            div()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded(px(999.))
                                .bg(if show_outer { colors.beak } else { colors.muted }),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child("外层装饰"),
                        ),
                ),
        )
        // 背部形态切换行：披风 / 鞘翅 / 隐藏
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.muted)
                        .child("背部形态"),
                )
                .child(back_mode_bar),
        )
        // 视角快捷按钮行：正面 / 背面（看披风） / 重置视角
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(view_angle_btn(
                    "skin3d-view-front",
                    "正面视角",
                    &colors,
                    cx.listener(|this, _, _, cx| {
                        this.skin_viewer.focus_front();
                        cx.notify();
                    }),
                ))
                .child(view_angle_btn(
                    "skin3d-view-back",
                    "背面看披风",
                    &colors,
                    cx.listener(|this, _, _, cx| {
                        this.skin_viewer.focus_back();
                        cx.notify();
                    }),
                ))
                .child(
                    div()
                        .id("skin3d-view-reset")
                        .px(px(10.))
                        .h(px(28.))
                        .rounded(px(8.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(4.))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.muted)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover).text_color(colors.text))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.skin_viewer.reset_view();
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::RefreshCw).xsmall())
                        .child("重置"),
                ),
        )
        .into_any_element()
}

fn view_angle_btn<F>(
    id: &'static str,
    label: &'static str,
    colors: &crate::theme::HatchyColors,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
{
    div()
        .id(id)
        .flex_1()
        .h(px(28.))
        .rounded(px(8.))
        .bg(colors.sidebar)
        .border_1()
        .border_color(colors.border)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(colors.text)
        .cursor_pointer()
        .hover(|s| s.bg(colors.card_hover))
        .on_click(on_click)
        .child(label)
}

/// 将角度归一化至 `[-PI, PI]`。
#[inline]
fn wrap_angle(mut a: f32) -> f32 {
    while a > PI {
        a -= TAU;
    }
    while a < -PI {
        a += TAU;
    }
    a
}

/// 计算从 `current` 旋转到 `target` 的最短连续目标角（避免跨过 ±PI 绕远路）。
#[inline]
fn shortest_angle_target(current: f32, target: f32) -> f32 {
    let diff = wrap_angle(target - current);
    current + diff
}

/// 窗口级全局鼠标拖拽监听器（零布局占位）：
/// 在 3D 画布按下左键开始拖拽后，即使鼠标移出预览框边界（一直往左/右拖到窗口其他区域），
/// 依然通过 `window.on_mouse_event` 持续追踪坐标差值实现 360° 无边界连续旋转，直至松开左键。
struct Skin3dGlobalDragListener {
    controller: Skin3dViewerController,
}

impl IntoElement for Skin3dGlobalDragListener {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Skin3dGlobalDragListener {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui_kit::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let layout_id = window.request_layout(gpui_kit::Style::default(), [], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        let view = window.current_view();
        let ctrl_move = self.controller.clone();
        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture && ctrl_move.on_mouse_move(ev) {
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
