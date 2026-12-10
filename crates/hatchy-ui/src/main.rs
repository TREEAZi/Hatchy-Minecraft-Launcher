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
pub mod runtime;
pub mod state;
pub mod theme;
pub mod tray;
pub mod views;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Entity, QuitMode, SharedString, Window,
    WindowBounds, WindowOptions, px, size,
};
use tracing::{info, warn};

use hatchy_core::logging::init_launcher_logging;
use hatchy_core::updater::{
    StartupAction, parse_current_startup_action, run_headless_apply_update,
    spawn_post_update_cleanup,
};

use crate::app::HatchyApp;
use crate::assets::{HatchyAssets, register_cjk_fonts};
use crate::tray::TrayAction;

/// 构造 Hatchy 主窗口配置（首次启动与从托盘重新显示时复用）。
fn build_main_window_options(cx: &mut App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(1040.), px(660.)), cx);
    let mut options = TitleBar::window_options();
    options.window_bounds = Some(WindowBounds::Windowed(bounds));
    options.window_min_size = Some(size(px(880.), px(560.)));
    if let Some(titlebar) = options.titlebar.as_mut() {
        // 设置原生窗口标题，确保 Windows 任务栏、缩略图预览与 Alt+Tab 正确显示应用名称
        titlebar.title = Some(SharedString::from("Hatchy"));
    }
    options
}

/// 绑定主窗口关闭钩子：有系统托盘时关闭即隐藏（销毁窗口但保留应用在后台运行），无托盘时直接退出。
fn attach_window_close_hook(
    window: &mut Window,
    app_entity: &Entity<HatchyApp>,
    active_window: &Arc<Mutex<Option<AnyWindowHandle>>>,
    has_tray: bool,
    cx: &mut App,
) {
    let active_window_clone = Arc::clone(active_window);
    let app_for_close = app_entity.clone();
    window.on_window_should_close(cx, move |_window, cx| {
        if has_tray {
            if let Ok(mut slot) = active_window_clone.lock() {
                *slot = None;
            }
            app_for_close.update(cx, |app, _| app.note_hidden_to_tray());
            // 返回 true 让 GPUI 直接移除窗口（任务栏图标消失、显存释放），
            // App 级托盘循环仍持有 `Entity<HatchyApp>` 强引用，游戏与联机继续后台运行。
            true
        } else {
            cx.quit();
            true
        }
    });
}

/// 显示已有主窗口，若主窗口此前已隐藏到系统托盘则重新创建并挂载同一 `HatchyApp` 实体。
fn show_or_reopen_main_window(
    app_holder: &Entity<HatchyApp>,
    active_window: &Arc<Mutex<Option<AnyWindowHandle>>>,
    has_tray: bool,
    cx: &mut gpui_kit::AsyncApp,
) {
    let existing = active_window.lock().ok().and_then(|slot| *slot);
    let mut activated = false;
    if let Some(handle) = existing {
        let res = cx.update_window(handle, |_, window, cx| {
            window.activate_window();
            cx.activate(true);
        });
        activated = res.is_ok();
    }
    if !activated {
        let app_reopen = app_holder.clone();
        let active_slot = Arc::clone(active_window);
        let _ = cx.update(|cx| {
            let opts = build_main_window_options(cx);
            match gpui_kit::open_window(opts, cx, |window, cx| {
                window.set_window_title("Hatchy");
                app_reopen.update(cx, |app, cx| {
                    app.on_window_reopened(window, cx);
                });
                app_reopen.clone()
            }) {
                Ok((new_handle, _)) => {
                    if let Ok(mut slot) = active_slot.lock() {
                        *slot = Some(new_handle);
                    }
                    let _ = cx.update_window(new_handle, |_, window, cx| {
                        attach_window_close_hook(window, &app_reopen, &active_slot, has_tray, cx);
                        window.activate_window();
                    });
                    cx.activate(true);
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "重新打开主窗口失败"
                    );
                }
            }
        });
    }
}

/// 当用户通过将文件拖放到 `hatchy.exe` 上冷启动时，Windows 可能会把工作目录设为被拖文件所在目录。
/// 若当前工作目录没有 `.hatchy` 而可执行文件目录存在 `.hatchy`（或常规部署目录），自动切回可执行文件目录，
/// 避免在下载目录或桌面误建新的空配置目录。
fn normalize_working_dir_for_file_launch(has_open_paths: bool) {
    if !has_open_paths {
        return;
    }
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    let Some(exe_dir) = exe_path.parent() else {
        return;
    };
    let cwd_has_data = std::env::current_dir()
        .map(|d| d.join(".hatchy").is_dir())
        .unwrap_or(false);
    if cwd_has_data {
        return;
    }
    if exe_dir.join(".hatchy").is_dir() || !cfg!(debug_assertions) {
        let _ = std::env::set_current_dir(exe_dir);
    }
}

fn main() -> Result<()> {
    // 优先拦截阶段 2 无头自举更新模式（跳过 GPUI 窗口初始化）
    let startup_notice = match parse_current_startup_action() {
        StartupAction::ApplyUpdate(args) => {
            let exit_code = run_headless_apply_update(args);
            std::process::exit(exit_code);
        }
        StartupAction::Normal(notice) => notice,
    };

    // 拖放文件到 exe 冷启动时修正工作目录，确保读取原启动器配置
    normalize_working_dir_for_file_launch(!startup_notice.open_paths.is_empty());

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

            let options = build_main_window_options(cx);
            let notice_for_app = startup_notice.clone();
            let (first_window, app_entity) = gpui_kit::open_window(options, cx, |window, cx| {
                window.set_window_title("Hatchy");
                cx.new(|cx| HatchyApp::new(font_family, notice_for_app, window, cx))
            })
            .expect("打开 Hatchy 原生主窗口失败");

            let tray_rx = app_entity.update(cx, |app, _| app.take_tray_rx());
            let has_tray = tray_rx.is_some();
            if has_tray {
                // 启用显式退出模式：关闭主窗口时仅销毁窗口（任务栏消失），不自动退出进程，
                // 保持系统托盘图标与后台联机/游戏监控继续运行；仅在托盘「完全退出」时显式 cx.quit()。
                cx.set_quit_mode(QuitMode::Explicit);
            }
            let active_window = Arc::new(Mutex::new(Some(first_window)));

            let _ = cx.update_window(first_window, |_, window, cx| {
                attach_window_close_hook(window, &app_entity, &active_window, has_tray, cx);
            });

            if let Some(tray_rx) = tray_rx {
                let app_holder = app_entity.clone();
                let active_window_for_tray = Arc::clone(&active_window);
                cx.spawn(async move |cx| {
                    while let Ok(action) = tray_rx.recv().await {
                        match action {
                            TrayAction::ShowWindow => {
                                show_or_reopen_main_window(
                                    &app_holder,
                                    &active_window_for_tray,
                                    true,
                                    cx,
                                );
                            }
                            TrayAction::QuitApp => {
                                let mut need_wait_game = false;
                                let mut need_wait_mp = false;
                                let _ = cx.update(|cx| {
                                    let (wg, wm) =
                                        app_holder.update(cx, |app, cx| app.prepare_quit(cx));
                                    need_wait_game = wg;
                                    need_wait_mp = wm;
                                });

                                // 等待游戏与联机会话结束再退出进程（游戏最多等 10 秒覆盖 8 秒超时兜底强杀，仅联机最多等 1 秒）
                                let max_wait = if need_wait_game {
                                    Duration::from_secs(10)
                                } else if need_wait_mp {
                                    Duration::from_secs(1)
                                } else {
                                    Duration::ZERO
                                };
                                if !max_wait.is_zero() {
                                    let deadline = std::time::Instant::now() + max_wait;
                                    while std::time::Instant::now() < deadline {
                                        let mut all_done = true;
                                        let _ = cx.update(|cx| {
                                            all_done = app_holder.read(cx).is_quit_ready();
                                        });
                                        if all_done {
                                            break;
                                        }
                                        cx.background_executor()
                                            .timer(Duration::from_millis(100))
                                            .await;
                                    }
                                }

                                let _ = cx.update(|cx| {
                                    cx.quit();
                                });
                                break;
                            }
                        }
                    }
                })
                .detach();
            }

            cx.activate(true);
        });

    Ok(())
}
