//! 用户自定义主题配置（`.hatchy/theme/<主题名>.toml`）解析与扫描。
//!
//! 设计原则：
//! - 配置文件仅定义界面风格颜色（十六进制 `#RRGGBB` / `#RGB`），文件名（不含 `.toml` 后缀）即为主题名；
//! - 所有颜色字段均为可选，未填写的字段自动按基底明暗主题（`base`，缺省时依据 `bg` 亮度自动推断）回退；
//! - 扫描时跳过非 `.toml` 文件与解析失败的损坏文件，保证启动器稳定运行。

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::config::ThemeMode;

/// 用户自定义主题中可覆盖的界面风格颜色（24 位 RGB 整数 `0xRRGGBB`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomThemeColors {
    pub bg: Option<u32>,
    pub sidebar: Option<u32>,
    pub card: Option<u32>,
    pub card_hover: Option<u32>,
    pub border: Option<u32>,
    pub text: Option<u32>,
    pub muted: Option<u32>,
    pub accent: Option<u32>,
    pub accent_hover: Option<u32>,
    pub accent_fg: Option<u32>,
    pub beak: Option<u32>,
    pub wattle: Option<u32>,
    pub wattle_fg: Option<u32>,
    pub mint: Option<u32>,
    pub mint_fg: Option<u32>,
    pub hero_from: Option<u32>,
    pub hero_to: Option<u32>,
    pub pill_active: Option<u32>,
    pub terminal_bg: Option<u32>,
    pub terminal_text: Option<u32>,
    pub terminal_muted: Option<u32>,
    pub terminal_info: Option<u32>,
    pub terminal_warn: Option<u32>,
    pub terminal_error: Option<u32>,
    pub surface_white: Option<u32>,
}

/// 扫描并解析成功的一套自定义主题规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomThemeSpec {
    /// 主题名（对应配置文件名，不含 `.toml` 扩展名）
    pub name: String,
    /// 配置文件完整路径
    pub file_path: PathBuf,
    /// 基底明暗模式（未显式声明时依据 `bg` 亮度自动推断）
    pub base: ThemeMode,
    /// 用户覆写的风格颜色集合
    pub colors: CustomThemeColors,
}

/// TOML 原始反序列化结构（只接受风格颜色与可选基底模式）。
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawCustomThemeFile {
    base: Option<ThemeMode>,
    bg: Option<String>,
    sidebar: Option<String>,
    card: Option<String>,
    card_hover: Option<String>,
    border: Option<String>,
    text: Option<String>,
    muted: Option<String>,
    accent: Option<String>,
    accent_hover: Option<String>,
    accent_fg: Option<String>,
    beak: Option<String>,
    wattle: Option<String>,
    wattle_fg: Option<String>,
    mint: Option<String>,
    mint_fg: Option<String>,
    hero_from: Option<String>,
    hero_to: Option<String>,
    pill_active: Option<String>,
    terminal_bg: Option<String>,
    terminal_text: Option<String>,
    terminal_muted: Option<String>,
    terminal_info: Option<String>,
    terminal_warn: Option<String>,
    terminal_error: Option<String>,
    surface_white: Option<String>,
}

/// 将 `#RRGGBB`、`RRGGBB`、`#RGB` 或 `RGB` 字符串解析为 24 位 RGB 整数。
pub fn parse_hex_rgb(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    let hex_part = trimmed.strip_prefix('#').unwrap_or(trimmed);
    match hex_part.len() {
        6 => u32::from_str_radix(hex_part, 16)
            .map_err(|_| format!("无效的十六进制颜色值 `{raw}`")),
        3 => {
            let short = u32::from_str_radix(hex_part, 16)
                .map_err(|_| format!("无效的十六进制颜色值 `{raw}`"))?;
            let r = (short >> 8) & 0xF;
            let g = (short >> 4) & 0xF;
            let b = short & 0xF;
            Ok((r << 20) | (r << 16) | (g << 12) | (g << 8) | (b << 4) | b)
        }
        _ => Err(format!(
            "颜色值 `{raw}` 格式错误，应为 #RRGGBB 或 #RGB"
        )),
    }
}

/// 根据 24 位 RGB 颜色的感知亮度推断明暗基底主题。
#[inline]
pub fn infer_theme_mode_from_bg(rgb: u32) -> ThemeMode {
    let r = ((rgb >> 16) & 0xFF) as f32;
    let g = ((rgb >> 8) & 0xFF) as f32;
    let b = (rgb & 0xFF) as f32;
    let luma = 0.299 * r + 0.587 * g + 0.114 * b;
    if luma < 128.0 {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    }
}

fn parse_opt_color(field: &str, value: Option<String>) -> Result<Option<u32>, String> {
    match value {
        Some(raw) => parse_hex_rgb(&raw)
            .map(Some)
            .map_err(|err| format!("字段 `{field}` 解析失败：{err}")),
        None => Ok(None),
    }
}

/// 解析单个自定义主题 TOML 文本内容。
pub fn parse_custom_theme_str(
    name: String,
    file_path: PathBuf,
    raw_toml: &str,
) -> Result<CustomThemeSpec, String> {
    let raw: RawCustomThemeFile =
        toml::from_str(raw_toml).map_err(|err| format!("TOML 语法错误：{err}"))?;

    let colors = CustomThemeColors {
        bg: parse_opt_color("bg", raw.bg)?,
        sidebar: parse_opt_color("sidebar", raw.sidebar)?,
        card: parse_opt_color("card", raw.card)?,
        card_hover: parse_opt_color("card_hover", raw.card_hover)?,
        border: parse_opt_color("border", raw.border)?,
        text: parse_opt_color("text", raw.text)?,
        muted: parse_opt_color("muted", raw.muted)?,
        accent: parse_opt_color("accent", raw.accent)?,
        accent_hover: parse_opt_color("accent_hover", raw.accent_hover)?,
        accent_fg: parse_opt_color("accent_fg", raw.accent_fg)?,
        beak: parse_opt_color("beak", raw.beak)?,
        wattle: parse_opt_color("wattle", raw.wattle)?,
        wattle_fg: parse_opt_color("wattle_fg", raw.wattle_fg)?,
        mint: parse_opt_color("mint", raw.mint)?,
        mint_fg: parse_opt_color("mint_fg", raw.mint_fg)?,
        hero_from: parse_opt_color("hero_from", raw.hero_from)?,
        hero_to: parse_opt_color("hero_to", raw.hero_to)?,
        pill_active: parse_opt_color("pill_active", raw.pill_active)?,
        terminal_bg: parse_opt_color("terminal_bg", raw.terminal_bg)?,
        terminal_text: parse_opt_color("terminal_text", raw.terminal_text)?,
        terminal_muted: parse_opt_color("terminal_muted", raw.terminal_muted)?,
        terminal_info: parse_opt_color("terminal_info", raw.terminal_info)?,
        terminal_warn: parse_opt_color("terminal_warn", raw.terminal_warn)?,
        terminal_error: parse_opt_color("terminal_error", raw.terminal_error)?,
        surface_white: parse_opt_color("surface_white", raw.surface_white)?,
    };

    let base = raw
        .base
        .or_else(|| colors.bg.map(infer_theme_mode_from_bg))
        .unwrap_or(ThemeMode::Light);

    Ok(CustomThemeSpec {
        name,
        file_path,
        base,
        colors,
    })
}

/// 扫描自定义主题目录（`.hatchy/theme/`）下全部 `.toml` 主题文件，返回 `(有效主题列表, 警告列表)`。
pub fn scan_custom_themes(theme_dir: &Path) -> (Vec<CustomThemeSpec>, Vec<String>) {
    let mut themes = Vec::new();
    let mut warnings = Vec::new();

    let Ok(entries) = std::fs::read_dir(theme_dir) else {
        return (themes, warnings);
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_toml = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
        if !is_toml {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let name = stem.trim().to_string();
        if name.is_empty() {
            continue;
        }

        match std::fs::read_to_string(&path) {
            Ok(content) => match parse_custom_theme_str(name, path.clone(), &content) {
                Ok(spec) => themes.push(spec),
                Err(err) => warnings.push(format!(
                    "忽略无效自定义主题 `{}`：{}",
                    path.display(),
                    err
                )),
            },
            Err(err) => warnings.push(format!(
                "读取自定义主题 `{}` 失败：{}",
                path.display(),
                err
            )),
        }
    }

    themes.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });

    (themes, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_rgb_supports_6_and_3_digits() {
        assert_eq!(parse_hex_rgb("#FCFBF7").unwrap(), 0xFCFBF7);
        assert_eq!(parse_hex_rgb("181715").unwrap(), 0x181715);
        assert_eq!(parse_hex_rgb("  #abc  ").unwrap(), 0xAABBCC);
        assert_eq!(parse_hex_rgb("fff").unwrap(), 0xFFFFFF);
        assert!(parse_hex_rgb("#12345").is_err());
        assert!(parse_hex_rgb("#GGGGGG").is_err());
    }

    #[test]
    fn infer_mode_from_bg_luma() {
        assert_eq!(infer_theme_mode_from_bg(0xFCFBF7), ThemeMode::Light);
        assert_eq!(infer_theme_mode_from_bg(0x0F172A), ThemeMode::Dark);
    }

    #[test]
    fn scan_custom_themes_loads_valid_and_skips_invalid() {
        let dir = std::env::temp_dir().join(format!("hatchy-theme-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("深海蓝.toml"),
            r##"
bg = "#0F172A"
sidebar = "#1E293B"
card = "#1E293B"
text = "#F8FAFC"
accent = "#38BDF8"
"##,
        )
        .unwrap();

        std::fs::write(
            dir.join("sakura.toml"),
            r##"
base = "light"
bg = "#FFF5F7"
accent = "#F472B6"
"##,
        )
        .unwrap();

        // 非 toml 文件应被忽略
        std::fs::write(dir.join("README.txt"), "说明文档").unwrap();
        // 损坏文件应产生警告且不影响其他主题
        std::fs::write(dir.join("broken.toml"), "bg = \"not-a-color\"").unwrap();

        let (themes, warnings) = scan_custom_themes(&dir);
        assert_eq!(themes.len(), 2);
        assert_eq!(warnings.len(), 1);
        assert_eq!(themes[0].name, "sakura");
        assert_eq!(themes[0].base, ThemeMode::Light);
        assert_eq!(themes[0].colors.accent, Some(0xF472B6));

        assert_eq!(themes[1].name, "深海蓝");
        assert_eq!(themes[1].base, ThemeMode::Dark);
        assert_eq!(themes[1].colors.bg, Some(0x0F172A));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
