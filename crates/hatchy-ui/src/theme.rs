//! Hatchy 双主题色板定义与 `gpui-component` 主题热切换同步。
//!
//! 精确对齐 `docs/PLAN.md` 与 `docs/hatchy_prototype.html`：
//! - 蛋壳浅色（Light）
//! - 暖巢深色（Dark）

use gpui_kit::component::{Theme, ThemeMode as ComponentThemeMode};
use gpui_kit::{App, Hsla, SharedString, Window, px, rgb};
use hatchy_storage::{CustomThemeSpec, ThemeMode};

/// Hatchy 界面语义色板（提供十六进制字符串与 GPUI `Hsla` 双形态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HatchyPalette {
    /// 主背景（`--h-bg`）
    pub bg: &'static str,
    /// 侧边栏 / 次级表面（`--h-sidebar`）
    pub sidebar: &'static str,
    /// 卡片表面（`--h-card`）
    pub card: &'static str,
    /// 卡片悬停背景（`--h-card-hover`）
    pub card_hover: &'static str,
    /// 边框线（`--h-border`）
    pub border: &'static str,
    /// 主正文（`--h-text`）
    pub text: &'static str,
    /// 弱化说明文字（`--h-muted`）
    pub muted: &'static str,
    /// 主强调色：小鸡嫩黄（`--h-accent`）
    pub accent: &'static str,
    /// 主强调色悬停态（`--h-accent-hover`）
    pub accent_hover: &'static str,
    /// 主强调色前景色（`--h-accent-fg`）
    pub accent_fg: &'static str,
    /// 交互高亮：扁嘴橘（`--h-beak`）
    pub beak: &'static str,
    /// 告警 / 错误：红肉垂（`--h-wattle`）
    pub wattle: &'static str,
    /// 成功 / 运行中：薄荷绿（`--h-mint`）
    pub mint: &'static str,
    /// Hero 横幅渐变起始色（`--h-hero-from`）
    pub hero_from: &'static str,
    /// Hero 横幅渐变结束色（`--h-hero-to`）
    pub hero_to: &'static str,
    /// 侧边栏激活胶囊背景（`--h-pill-active`）
    pub pill_active: &'static str,
    /// 日志终端背景（`--h-terminal-bg`）
    pub terminal_bg: &'static str,
}

/// 供 GPUI 样式系统直接使用的 `Hsla` 主题颜色集合。
#[derive(Debug, Clone, Copy)]
pub struct HatchyColors {
    pub bg: Hsla,
    pub sidebar: Hsla,
    pub card: Hsla,
    pub card_hover: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_fg: Hsla,
    pub accent_soft: Hsla,
    pub beak: Hsla,
    pub beak_soft: Hsla,
    pub wattle: Hsla,
    pub wattle_soft: Hsla,
    pub wattle_fg: Hsla,
    pub mint: Hsla,
    pub mint_soft: Hsla,
    pub mint_fg: Hsla,
    pub muted_soft: Hsla,
    pub hero_from: Hsla,
    pub hero_to: Hsla,
    pub pill_active: Hsla,
    pub terminal_bg: Hsla,
    pub terminal_text: Hsla,
    pub terminal_muted: Hsla,
    pub terminal_info: Hsla,
    pub terminal_warn: Hsla,
    pub terminal_error: Hsla,
    /// 服务端核心徽章语义色（Vanilla/Paper/Purpur/Folia/Leaves/Fabric/NeoForge/Forge/Quilt）
    pub core_vanilla: Hsla,
    pub core_vanilla_soft: Hsla,
    pub core_paper: Hsla,
    pub core_paper_soft: Hsla,
    pub core_purpur: Hsla,
    pub core_purpur_soft: Hsla,
    pub core_folia: Hsla,
    pub core_folia_soft: Hsla,
    pub core_leaves: Hsla,
    pub core_leaves_soft: Hsla,
    pub core_fabric: Hsla,
    pub core_fabric_soft: Hsla,
    pub core_neoforge: Hsla,
    pub core_neoforge_soft: Hsla,
    pub core_forge: Hsla,
    pub core_forge_soft: Hsla,
    pub core_quilt: Hsla,
    pub core_quilt_soft: Hsla,
    /// 通用开关滑块等纯白高亮表面（随主题统一管理）
    pub surface_white: Hsla,
}

impl HatchyPalette {
    /// 蛋壳浅色主题（Light）。
    pub const LIGHT: Self = Self {
        bg: "#FCFBF7",
        sidebar: "#F4F1E8",
        card: "#FFFFFF",
        card_hover: "#FAF7EF",
        border: "#E7E1D3",
        text: "#292524",
        muted: "#78716C",
        accent: "#FACC15",
        accent_hover: "#EAB308",
        accent_fg: "#292524",
        beak: "#FB923C",
        wattle: "#F43F5E",
        mint: "#10B981",
        hero_from: "#FEF9C3",
        hero_to: "#FFEDD5",
        pill_active: "#FFFFFF",
        terminal_bg: "#1E1D1B",
    };

    /// 暖巢深色主题（Dark）。
    pub const DARK: Self = Self {
        bg: "#181715",
        sidebar: "#1F1D1A",
        card: "#262420",
        card_hover: "#2E2B26",
        border: "#36322C",
        text: "#F5F2EB",
        muted: "#A8A29E",
        accent: "#FDE047",
        accent_hover: "#FACC15",
        accent_fg: "#1C1917",
        beak: "#FB923C",
        wattle: "#FB7185",
        mint: "#34D399",
        hero_from: "#2C271B",
        hero_to: "#2B2118",
        pill_active: "#2E2B26",
        terminal_bg: "#121110",
    };

    /// 按当前主题模式获取对应色板。
    pub const fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self::LIGHT,
            ThemeMode::Dark => Self::DARK,
        }
    }
}

impl HatchyColors {
    /// 根据当前主题模式构造 GPUI 颜色集。
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self {
                bg: hex(0xFCFBF7),
                sidebar: hex(0xF4F1E8),
                card: hex(0xFFFFFF),
                card_hover: hex(0xFAF7EF),
                border: hex(0xE7E1D3),
                text: hex(0x292524),
                muted: hex(0x78716C),
                accent: hex(0xFACC15),
                accent_hover: hex(0xEAB308),
                accent_fg: hex(0x292524),
                accent_soft: hex(0xFACC15).opacity(0.25),
                beak: hex(0xFB923C),
                beak_soft: hex(0xFB923C).opacity(0.16),
                wattle: hex(0xF43F5E),
                wattle_soft: hex(0xF43F5E).opacity(0.12),
                wattle_fg: hex(0xFFFFFF),
                mint: hex(0x10B981),
                mint_soft: hex(0x10B981).opacity(0.16),
                mint_fg: hex(0x064E3B),
                muted_soft: hex(0x78716C).opacity(0.14),
                hero_from: hex(0xFEF9C3),
                hero_to: hex(0xFFEDD5),
                pill_active: hex(0xFFFFFF),
                terminal_bg: hex(0x1E1D1B),
                terminal_text: hex(0xE7E5E4),
                terminal_muted: hex(0xA8A29E),
                terminal_info: hex(0x34D399),
                terminal_warn: hex(0xFDE047),
                terminal_error: hex(0xFDA4AF),
                core_vanilla: hex(0x10B981),
                core_vanilla_soft: hex(0x10B981).opacity(0.14),
                core_paper: hex(0x0EA5E9),
                core_paper_soft: hex(0x0EA5E9).opacity(0.14),
                core_purpur: hex(0x9333EA),
                core_purpur_soft: hex(0x9333EA).opacity(0.14),
                core_folia: hex(0x0D9488),
                core_folia_soft: hex(0x0D9488).opacity(0.14),
                core_leaves: hex(0x16A34A),
                core_leaves_soft: hex(0x16A34A).opacity(0.14),
                core_fabric: hex(0xD97706),
                core_fabric_soft: hex(0xD97706).opacity(0.15),
                core_neoforge: hex(0xE11D48),
                core_neoforge_soft: hex(0xE11D48).opacity(0.14),
                core_forge: hex(0xEA580C),
                core_forge_soft: hex(0xEA580C).opacity(0.14),
                core_quilt: hex(0x7C3AED),
                core_quilt_soft: hex(0x7C3AED).opacity(0.14),
                surface_white: hex(0xFFFFFF),
            },
            ThemeMode::Dark => Self {
                bg: hex(0x181715),
                sidebar: hex(0x1F1D1A),
                card: hex(0x262420),
                card_hover: hex(0x2E2B26),
                border: hex(0x36322C),
                text: hex(0xF5F2EB),
                muted: hex(0xA8A29E),
                accent: hex(0xFDE047),
                accent_hover: hex(0xFACC15),
                accent_fg: hex(0x1C1917),
                accent_soft: hex(0xFACC15).opacity(0.24),
                beak: hex(0xFB923C),
                beak_soft: hex(0xFB923C).opacity(0.20),
                wattle: hex(0xFB7185),
                wattle_soft: hex(0xFB7185).opacity(0.16),
                wattle_fg: hex(0x1C1917),
                mint: hex(0x34D399),
                mint_soft: hex(0x34D399).opacity(0.20),
                mint_fg: hex(0x064E3B),
                muted_soft: hex(0xA8A29E).opacity(0.16),
                hero_from: hex(0x2C271B),
                hero_to: hex(0x2B2118),
                pill_active: hex(0x2E2B26),
                terminal_bg: hex(0x121110),
                terminal_text: hex(0xE7E5E4),
                terminal_muted: hex(0xA8A29E),
                terminal_info: hex(0x34D399),
                terminal_warn: hex(0xFDE047),
                terminal_error: hex(0xFDA4AF),
                core_vanilla: hex(0x34D399),
                core_vanilla_soft: hex(0x34D399).opacity(0.18),
                core_paper: hex(0x38BDF8),
                core_paper_soft: hex(0x38BDF8).opacity(0.18),
                core_purpur: hex(0xC084FC),
                core_purpur_soft: hex(0xC084FC).opacity(0.18),
                core_folia: hex(0x2DD4BF),
                core_folia_soft: hex(0x2DD4BF).opacity(0.18),
                core_leaves: hex(0x4ADE80),
                core_leaves_soft: hex(0x4ADE80).opacity(0.18),
                core_fabric: hex(0xFBBF24),
                core_fabric_soft: hex(0xFBBF24).opacity(0.18),
                core_neoforge: hex(0xFB7185),
                core_neoforge_soft: hex(0xFB7185).opacity(0.18),
                core_forge: hex(0xFB923C),
                core_forge_soft: hex(0xFB923C).opacity(0.18),
                core_quilt: hex(0xA78BFA),
                core_quilt_soft: hex(0xA78BFA).opacity(0.18),
                surface_white: hex(0xFFFFFF),
            },
        }
    }

    /// 基于用户自定义主题配置构建 GPUI 颜色集（未定义的颜色字段自动沿用基底明暗主题）。
    pub fn from_custom_theme(spec: &CustomThemeSpec) -> Self {
        let mut colors = Self::for_mode(spec.base);
        let c = &spec.colors;
        let is_dark = spec.base == ThemeMode::Dark;

        if let Some(v) = c.bg {
            colors.bg = hex(v);
        }
        if let Some(v) = c.sidebar {
            colors.sidebar = hex(v);
        }
        if let Some(v) = c.card {
            colors.card = hex(v);
        }
        if let Some(v) = c.card_hover {
            colors.card_hover = hex(v);
        }
        if let Some(v) = c.border {
            colors.border = hex(v);
        }
        if let Some(v) = c.text {
            colors.text = hex(v);
        }
        if let Some(v) = c.muted {
            colors.muted = hex(v);
            colors.muted_soft = colors.muted.opacity(if is_dark { 0.16 } else { 0.14 });
        }
        if let Some(v) = c.accent {
            colors.accent = hex(v);
            colors.accent_soft = colors.accent.opacity(if is_dark { 0.24 } else { 0.25 });
            if c.accent_hover.is_none() {
                colors.accent_hover = colors.accent.opacity(0.88);
            }
        }
        if let Some(v) = c.accent_hover {
            colors.accent_hover = hex(v);
        }
        if let Some(v) = c.accent_fg {
            colors.accent_fg = hex(v);
        }
        if let Some(v) = c.beak {
            colors.beak = hex(v);
            colors.beak_soft = colors.beak.opacity(if is_dark { 0.20 } else { 0.16 });
        }
        if let Some(v) = c.wattle {
            colors.wattle = hex(v);
            colors.wattle_soft = colors.wattle.opacity(if is_dark { 0.16 } else { 0.12 });
        }
        if let Some(v) = c.wattle_fg {
            colors.wattle_fg = hex(v);
        }
        if let Some(v) = c.mint {
            colors.mint = hex(v);
            colors.mint_soft = colors.mint.opacity(if is_dark { 0.20 } else { 0.16 });
        }
        if let Some(v) = c.mint_fg {
            colors.mint_fg = hex(v);
        }
        if let Some(v) = c.hero_from {
            colors.hero_from = hex(v);
        }
        if let Some(v) = c.hero_to {
            colors.hero_to = hex(v);
        }
        if let Some(v) = c.pill_active {
            colors.pill_active = hex(v);
        }
        if let Some(v) = c.terminal_bg {
            colors.terminal_bg = hex(v);
        }
        if let Some(v) = c.terminal_text {
            colors.terminal_text = hex(v);
        }
        if let Some(v) = c.terminal_muted {
            colors.terminal_muted = hex(v);
        }
        if let Some(v) = c.terminal_info {
            colors.terminal_info = hex(v);
        }
        if let Some(v) = c.terminal_warn {
            colors.terminal_warn = hex(v);
        }
        if let Some(v) = c.terminal_error {
            colors.terminal_error = hex(v);
        }
        if let Some(v) = c.surface_white {
            colors.surface_white = hex(v);
        }

        colors
    }

    /// 启用自定义壁纸时，将全界面表面背景令牌统一切换为半透明通透层级，
    /// 保留主文字、图标与强调色的 100% 不透明度以确保清晰可读。
    pub fn with_wallpaper_translucency(mut self) -> Self {
        self.sidebar = self.sidebar.opacity(0.66);
        self.card = self.card.opacity(0.74);
        self.card_hover = self.card_hover.opacity(0.84);
        self.pill_active = self.pill_active.opacity(0.82);
        self.hero_from = self.hero_from.opacity(0.74);
        self.hero_to = self.hero_to.opacity(0.74);
        self.terminal_bg = self.terminal_bg.opacity(0.78);
        self.border = self.border.opacity(0.72);
        self
    }

    /// 模态弹窗与浮动菜单主表面色（壁纸激活时保持较高不透明度，避免与底层页面文字重叠）。
    #[inline]
    pub fn modal_surface(&self) -> Hsla {
        if self.card.a < 0.99 {
            let mut c = self.card;
            c.a = 0.94;
            c
        } else {
            self.card
        }
    }
}

/// 将 24 位十六进制 RGB 整数转换为 GPUI `Hsla`。
#[inline]
pub fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

/// 仅同步表面颜色到 `gpui-component` 全局主题（供壁纸开关热切换时更新输入框与内置控件）。
pub fn sync_hatchy_theme_surface_colors(colors: HatchyColors, cx: &mut App) {
    let theme = Theme::global_mut(cx);
    theme.background = colors.modal_surface();
    theme.foreground = colors.text;
    theme.muted_foreground = colors.muted;
    theme.border = colors.border;
    theme.title_bar = colors.sidebar;
    theme.title_bar_border = colors.border;
    theme.primary = colors.accent;
    theme.primary_hover = colors.accent_hover;
    theme.primary_foreground = colors.accent_fg;
    theme.secondary = colors.card;
    theme.secondary_hover = colors.card_hover;
    theme.secondary_foreground = colors.text;
    theme.danger = colors.wattle;
}

/// 实时同步 Hatchy 主题（含自定义主题色板）到 `gpui-component` 全局主题。
pub fn apply_hatchy_theme_colors(
    mode: ThemeMode,
    colors: HatchyColors,
    font_family: Option<&str>,
    window: Option<&mut Window>,
    cx: &mut App,
) {
    let comp_mode = match mode {
        ThemeMode::Light => ComponentThemeMode::Light,
        ThemeMode::Dark => ComponentThemeMode::Dark,
    };
    Theme::change(comp_mode, window, cx);

    sync_hatchy_theme_surface_colors(colors, cx);
    let theme = Theme::global_mut(cx);
    theme.font_size = px(13.5);

    if let Some(family) = font_family {
        theme.font_family = SharedString::from(family.to_string());
    }
}

/// 实时同步 Hatchy 双主题到 `gpui-component` 全局主题（包含标题栏、按钮与中文字体）。
pub fn apply_hatchy_theme(
    mode: ThemeMode,
    font_family: Option<&str>,
    window: Option<&mut Window>,
    cx: &mut App,
) {
    apply_hatchy_theme_colors(mode, HatchyColors::for_mode(mode), font_family, window, cx);
}
