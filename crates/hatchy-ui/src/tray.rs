//! Windows / 跨平台系统托盘图标与右键菜单管理（纯 safe Rust，零 `unsafe`）。
//!
//! - 点击主窗口右上角关闭按钮时，启动器最小化到后台托盘继续保持联机与游戏时长统计；
//! - 左键单击/双击托盘图标或点击菜单「显示 Hatchy 主窗口」可随时恢复主窗口；
//! - 右键菜单点击「完全退出 Hatchy」会先关闭运行中的游戏与联机会话再退出启动器。

use async_channel::Receiver;
use hatchy_storage::IconPack;
use image::imageops::FilterType;
use tracing::{info, warn};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// 内嵌新版坐姿小黄鸡 40x40 紧裁图标（PNG，默认后台托盘使用）。
const TRAY_ICON_NEW_PNG: &[u8] =
    include_bytes!("../../../assets/icons/new_icon/hatchy_sit_noshadow_40x40.png");
/// 内嵌旧版 48x48 Hatchy 像素小鸡图标（PNG，旧版图标组对比使用）。
const TRAY_ICON_LEGACY_PNG: &[u8] = include_bytes!("../../../assets/icons/hatchy-48.png");

/// 托盘发往 GPUI 主线程的交互指令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// 恢复并置顶 Hatchy 主窗口
    ShowWindow,
    /// 关闭运行中的游戏与联机会话并完全退出 Hatchy
    QuitApp,
}

/// 系统托盘句柄（需在整个应用生命周期内持有，Drop 时自动移除托盘图标）。
pub struct TrayController {
    tray: TrayIcon,
}

impl TrayController {
    /// 动态切换系统托盘图标（与设置页图标组保持一致）。
    pub fn set_icon_pack(&self, pack: IconPack) {
        match load_tray_icon(pack) {
            Ok(icon) => {
                if let Err(e) = self.tray.set_icon(Some(icon)) {
                    warn!("更新系统托盘图标失败: {e}");
                }
            }
            Err(e) => warn!("加载新托盘图标失败: {e}"),
        }
    }
}

/// 在主线程初始化系统托盘图标与菜单，返回托盘句柄与异步事件接收通道。
pub fn init_system_tray(pack: IconPack) -> Option<(TrayController, Receiver<TrayAction>)> {
    let icon = match load_tray_icon(pack) {
        Ok(icon) => icon,
        Err(e) => {
            warn!("加载系统托盘图标失败，将回退为常规窗口关闭模式: {e}");
            return None;
        }
    };

    let show_item = MenuItem::new("显示 Hatchy 主窗口", true, None);
    let quit_item = MenuItem::new("完全退出 Hatchy", true, None);
    let show_id = show_item.id().clone();
    let quit_id = quit_item.id().clone();

    let menu = Menu::new();
    if let Err(e) = menu.append(&show_item) {
        warn!("构建系统托盘菜单失败: {e}");
        return None;
    }
    let _ = menu.append(&PredefinedMenuItem::separator());
    if let Err(e) = menu.append(&quit_item) {
        warn!("构建系统托盘菜单失败: {e}");
        return None;
    }

    let tray = match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Hatchy 晓基启动器")
        .with_icon(icon)
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            warn!("创建系统托盘图标失败，将回退为常规窗口关闭模式: {e}");
            return None;
        }
    };

    let (tx, rx) = async_channel::unbounded();

    // 托盘图标左键点击或双击：恢复主窗口
    let click_tx = tx.clone();
    TrayIconEvent::set_event_handler(Some(move |event| match event {
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
        | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => {
            let _ = click_tx.try_send(TrayAction::ShowWindow);
        }
        _ => {}
    }));

    // 托盘右键菜单项点击事件
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if event.id == show_id {
            let _ = tx.try_send(TrayAction::ShowWindow);
        } else if event.id == quit_id {
            let _ = tx.try_send(TrayAction::QuitApp);
        }
    }));

    info!("系统托盘图标已就绪（点击窗口关闭将隐藏至后台托盘）");
    Some((TrayController { tray }, rx))
}

fn load_tray_icon(pack: IconPack) -> Result<Icon, String> {
    let bytes = match pack {
        IconPack::New => TRAY_ICON_NEW_PNG,
        IconPack::Legacy => TRAY_ICON_LEGACY_PNG,
    };
    let mut img = image::load_from_memory(bytes)
        .map_err(|e| format!("解码托盘 PNG 失败: {e}"))?
        .into_rgba8();
    // 若原图小于 64px，按最小整数倍最近邻放大（如 40x40 -> 80x80），兼顾像素均匀与高 DPI 清晰度
    let (w, h) = img.dimensions();
    let min_side = w.min(h).max(1);
    if min_side < 64 {
        let scale = 64u32.div_ceil(min_side);
        img = image::imageops::resize(&img, w * scale, h * scale, FilterType::Nearest);
    }
    let (width, height) = img.dimensions();
    Icon::from_rgba(img.into_raw(), width, height)
        .map_err(|e| format!("生成系统托盘 Icon 失败: {e}"))
}
