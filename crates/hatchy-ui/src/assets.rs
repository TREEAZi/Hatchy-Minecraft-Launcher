//! Hatchy 内嵌 SVG 资产源与中文字体注册。
//!
//! - `HatchyAssets` 组合了 Hatchy 自定义像素图标 SVG 与 `gpui-kit-assets` 内置 Lucide 图标
//! - `register_cjk_fonts` 在 Windows 显式加载微软雅黑（常规/粗体），确保中文清晰锐利渲染

use std::borrow::Cow;
use std::path::Path;

use gpui_kit::{App, AssetSource, Result, SharedString};
use tracing::{debug, info, warn};

const ICON_LOGO: (&str, &[u8]) = (
    "hatchy/icons/hatchy-logo.svg",
    include_bytes!("../../../assets/icons/hatchy-logo.svg"),
);
const ICON_EGG_IDLE: (&str, &[u8]) = (
    "hatchy/icons/egg-idle.svg",
    include_bytes!("../../../assets/icons/egg-idle.svg"),
);
const ICON_EGG_CRACK: (&str, &[u8]) = (
    "hatchy/icons/egg-crack.svg",
    include_bytes!("../../../assets/icons/egg-crack.svg"),
);
const ICON_CHICK_HATCHED: (&str, &[u8]) = (
    "hatchy/icons/chick-hatched.svg",
    include_bytes!("../../../assets/icons/chick-hatched.svg"),
);
const ICON_LOADER_VANILLA: (&str, &[u8]) = (
    "hatchy/icons/loaders/vanilla.svg",
    include_bytes!("../../../assets/icons/loaders/vanilla.svg"),
);
const ICON_LOADER_FABRIC: (&str, &[u8]) = (
    "hatchy/icons/loaders/fabric.svg",
    include_bytes!("../../../assets/icons/loaders/fabric.svg"),
);
const ICON_LOADER_QUILT: (&str, &[u8]) = (
    "hatchy/icons/loaders/quilt.svg",
    include_bytes!("../../../assets/icons/loaders/quilt.svg"),
);
const ICON_LOADER_NEOFORGE: (&str, &[u8]) = (
    "hatchy/icons/loaders/neoforge.svg",
    include_bytes!("../../../assets/icons/loaders/neoforge-highlight.svg"),
);
const ICON_LOADER_FORGE: (&str, &[u8]) = (
    "hatchy/icons/loaders/forge.svg",
    include_bytes!("../../../assets/icons/loaders/forge.svg"),
);

const CUSTOM_ASSETS: &[(&str, &[u8])] = &[
    ICON_LOGO,
    ICON_EGG_IDLE,
    ICON_EGG_CRACK,
    ICON_CHICK_HATCHED,
    ICON_LOADER_VANILLA,
    ICON_LOADER_FABRIC,
    ICON_LOADER_QUILT,
    ICON_LOADER_NEOFORGE,
    ICON_LOADER_FORGE,
];

/// Hatchy 复合资产源：优先返回项目自绘 SVG，其余回退至 `gpui-kit` 默认图标库。
#[derive(Clone, Copy, Default)]
pub struct HatchyAssets;

impl AssetSource for HatchyAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        for (asset_path, bytes) in CUSTOM_ASSETS {
            if path == *asset_path {
                return Ok(Some(Cow::Borrowed(bytes)));
            }
        }
        gpui_kit::assets::AllAssets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut items = gpui_kit::assets::AllAssets.list(path)?;
        for (asset_path, _) in CUSTOM_ASSETS {
            if asset_path.starts_with(path) {
                items.push(SharedString::from(*asset_path));
            }
        }
        Ok(items)
    }
}

/// 加载并注册清晰的中文字体，返回推荐应用的字体家族名。
pub fn register_cjk_fonts(cx: &mut App) -> Option<&'static str> {
    #[cfg(windows)]
    {
        const FONT_CANDIDATES: &[&str] =
            &[r"C:\Windows\Fonts\msyh.ttc", r"C:\Windows\Fonts\msyhbd.ttc"];

        let mut loaded_fonts = Vec::new();
        for font_path in FONT_CANDIDATES {
            let path = Path::new(font_path);
            if path.is_file() {
                match std::fs::read(path) {
                    Ok(bytes) => {
                        debug!(path = font_path, bytes = bytes.len(), "已读取系统中文字体");
                        loaded_fonts.push(Cow::Owned(bytes));
                    }
                    Err(err) => {
                        warn!(path = font_path, error = %err, "读取系统字体失败");
                    }
                }
            }
        }

        if !loaded_fonts.is_empty() {
            if let Err(err) = cx.text_system().add_fonts(loaded_fonts) {
                warn!(error = %err, "向 GPUI 注册中文字体失败，将回退系统默认字体");
            } else {
                info!("已向 GPUI 注册 Windows 微软雅黑中文字体");
                return Some("Microsoft YaHei");
            }
        }
    }

    #[cfg(not(windows))]
    let _ = cx;

    None
}
