//! Hatchy GPUI 原生桌面界面入口。
//!
//! 视觉与交互设计严格参考 `docs/hatchy_prototype.html` 与 `docs/PLAN.md`：
//! - 自定义无边框原生窗口与标题栏（`TitleBar::window_options()`）
//! - 蛋壳浅色 / 暖巢深色双主题热切换与微软雅黑中文清晰渲染
//! - 后台 Tokio 核心异步桥接与 GPUI `AnimationExt` 破壳启动动效

// Debug 构建保留控制台窗口方便查看实时日志；Release 构建使用 Windows GUI 子系统隐藏黑框。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub mod app;
pub mod assets;
pub mod components;
pub mod error_text;
pub mod logging;
pub mod runtime;
pub mod state;
pub mod theme;
pub mod updater;
pub mod views;

use anyhow::Result;
use gpui_kit::component::TitleBar;
use gpui_kit::{AppContext as _, Bounds, SharedString, WindowBounds, px, size};
use tracing::info;

use crate::app::HatchyApp;
use crate::assets::{HatchyAssets, register_cjk_fonts};
use crate::logging::init_launcher_logging;
use crate::updater::{
    StartupAction, parse_current_startup_action, run_headless_apply_update,
    spawn_post_update_cleanup,
};

fn main() -> Result<()> {
    // 优先拦截阶段 2 无头自举更新模式（跳过 GPUI 窗口初始化）
    let startup_notice = match parse_current_startup_action() {
        StartupAction::ApplyUpdate(args) => {
            let exit_code = run_headless_apply_update(args);
            std::process::exit(exit_code);
        }
        StartupAction::Normal(notice) => notice,
    };

    let _logs_dir = init_launcher_logging();
    spawn_post_update_cleanup(
        startup_notice.cleanup_dir.clone(),
        startup_notice.cleanup_bak.clone(),
    );
    info!(
        core_version = hatchy_core::core_version(),
        "正在启动 Hatchy GPUI 原生桌面应用..."
    );

    gpui_kit::application()
        .with_assets(HatchyAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let font_family = register_cjk_fonts(cx);

            let bounds = Bounds::centered(None, size(px(1040.), px(660.)), cx);
            let mut options = TitleBar::window_options();
            options.window_bounds = Some(WindowBounds::Windowed(bounds));
            options.window_min_size = Some(size(px(880.), px(560.)));
            if let Some(titlebar) = options.titlebar.as_mut() {
                // 设置原生窗口标题，确保 Windows 任务栏、缩略图预览与 Alt+Tab 正确显示应用名称
                titlebar.title = Some(SharedString::from("Hatchy"));
            }

            let notice_for_app = startup_notice.clone();
            gpui_kit::open_window(options, cx, |window, cx| {
                window.set_window_title("Hatchy");
                cx.new(|cx| HatchyApp::new(font_family, notice_for_app, window, cx))
            })
            .expect("打开 Hatchy 原生主窗口失败");

            cx.activate(true);
        });

    Ok(())
}
