//! 核心 **`Hatch! 启动游戏`** 破壳按钮与 GPUI `AnimationExt` 动效状态机。

use std::f32::consts::TAU;
use std::time::Duration;

use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, Context, FontWeight, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement as _, Styled, Window, div,
    prelude::FluentBuilder as _, px, relative,
};

use crate::components::motion::animated_ratio;
use crate::components::pixel_art::{pixel_chick_hatched, pixel_egg_crack, pixel_egg_idle};
use crate::state::HatchLaunchState;
use crate::views::home::HomePage;

/// 渲染右下角标志性破壳启动按钮（含悬停/破壳动画、按压微反馈与 Launching 贴边平滑进度条）。
pub fn render_hatch_button(
    page: &HomePage,
    window: &mut Window,
    cx: &mut Context<HomePage>,
) -> AnyElement {
    let (colors, icon_pack, launch_ratio, launch_state, current) = {
        let store = page.store.read(cx);
        let launch_ratio = match &store.state.launch_state {
            HatchLaunchState::Launching { progress, .. } => Some(*progress),
            _ => None,
        };
        (
            store.state.colors(),
            store.state.config.icon_pack,
            launch_ratio,
            store.state.launch_state.clone(),
            store.state.current_version().cloned(),
        )
    };
    let hovered = page.hatch_hovered;
    let smooth_btn_progress = animated_ratio(
        "hatch-btn-launch-progress",
        launch_ratio.unwrap_or(0.0),
        window,
        cx,
    );

    let (btn_bg, btn_hover_bg, btn_fg, title, subtitle) = match &launch_state {
        HatchLaunchState::Idle => {
            let sub = if let Some(ver) = current.as_ref() {
                format!("{} · {} · 晓基!启动!", ver.mc_version, ver.loader_display())
            } else {
                "前往下载中心或添加游戏目录".to_string()
            };
            (
                colors.accent,
                colors.accent_hover,
                colors.accent_fg,
                "Hatch! 启动游戏".to_string(),
                sub,
            )
        }
        HatchLaunchState::Launching { progress, .. } => (
            colors.accent,
            colors.accent,
            colors.accent_fg,
            "正在破壳中...".to_string(),
            format!(
                "准备依赖与 JVM 参数 · {}%",
                (*progress * 100.0).round() as u32
            ),
        ),
        HatchLaunchState::Running { pid, version_name } => (
            colors.mint,
            colors.mint.opacity(0.9),
            colors.mint_fg,
            "游戏运行中（点击停止）".to_string(),
            format!("PID {pid} · {version_name}"),
        ),
        HatchLaunchState::Stopping { pid, version_name } => (
            colors.beak,
            colors.beak.opacity(0.9),
            colors.mint_fg,
            "正在关闭（再次点击强制终止）".to_string(),
            format!("PID {pid} · {version_name}"),
        ),
    };

    let icon_element = match &launch_state {
        HatchLaunchState::Idle => {
            let base = div()
                .w(px(38.))
                .h(px(38.))
                .flex()
                .items_center()
                .justify_center()
                .child(pixel_egg_idle(icon_pack, 34.0));

            if hovered {
                base.with_animation(
                    "hatch-egg-hover-wobble",
                    Animation::new(Duration::from_millis(650)).repeat(),
                    |el, delta| {
                        let swing = (delta * TAU * 2.0).sin() * 2.5;
                        let lift = -((delta * TAU * 2.0).sin().abs()) * 1.5;
                        el.ml(px(swing)).mt(px(lift))
                    },
                )
                .into_any_element()
            } else {
                base.into_any_element()
            }
        }
        HatchLaunchState::Launching { .. } => div()
            .w(px(38.))
            .h(px(38.))
            .flex()
            .items_center()
            .justify_center()
            .child(pixel_egg_crack(icon_pack, 34.0))
            .with_animation(
                "hatch-egg-fast-shake",
                Animation::new(Duration::from_millis(320)).repeat(),
                |el, delta| {
                    let shake_x = (delta * TAU * 3.0).sin() * 3.2;
                    let hop_y = -((delta * TAU * 2.0).cos().abs()) * 2.5;
                    el.ml(px(shake_x)).mt(px(hop_y))
                },
            )
            .into_any_element(),
        HatchLaunchState::Running { .. } | HatchLaunchState::Stopping { .. } => div()
            .w(px(38.))
            .h(px(38.))
            .flex()
            .items_center()
            .justify_center()
            .child(pixel_chick_hatched(icon_pack, 34.0))
            .with_animation(
                "hatch-chick-pop",
                Animation::new(Duration::from_millis(420)),
                |el, delta| {
                    let eased = ease_out_back(delta);
                    let offset_y = (1.0 - eased) * 8.0;
                    el.mt(px(offset_y)).opacity(delta.clamp(0.15, 1.0))
                },
            )
            .into_any_element(),
    };

    div()
        .id("hatch-launch-btn")
        .relative()
        .overflow_hidden()
        .px(px(22.))
        .py(px(11.))
        .rounded(px(15.))
        .bg(btn_bg)
        .text_color(btn_fg)
        .shadow_sm()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(11.))
        .cursor_pointer()
        .hover(move |s| s.bg(btn_hover_bg))
        .active(|s| s.opacity(0.9).top(px(1.)))
        .on_hover(cx.listener(|this, is_hovered, _, cx| {
            if this.hatch_hovered != *is_hovered {
                this.hatch_hovered = *is_hovered;
                cx.notify();
            }
        }))
        .on_click(cx.listener(|this, _, _, cx| {
            this.on_hatch_click(cx);
        }))
        .when(launch_ratio.is_some(), |this| {
            this.child(
                div()
                    .absolute()
                    .left_0()
                    .bottom_0()
                    .h(px(3.))
                    .w(relative(smooth_btn_progress.clamp(0.05, 1.0)))
                    .bg(gpui_kit::white().opacity(0.65)),
            )
        })
        .child(icon_element)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .opacity(0.82)
                        .child(subtitle),
                ),
        )
        .into_any_element()
}

fn ease_out_back(t: f32) -> f32 {
    let c1 = 1.70158;
    let c3 = c1 + 1.0;
    let p = t.clamp(0.0, 1.0) - 1.0;
    1.0 + c3 * p * p * p + c1 * p * p
}
