//! 主页视图（基于实时扫描 `versions/` 发现的版本与多游戏目录架构）。

use std::f32::consts::TAU;
use std::path::Path;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::animation::ease_out_cubic;
use gpui_kit::base::motion::{Presence, Transition};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, Context, Entity, EventEmitter, FocusHandle,
    FontWeight, InteractiveElement, IntoElement, ParentElement, Render, ScrollHandle,
    StatefulInteractiveElement as _, Styled, Subscription, Window, deferred, div,
    linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, relative,
};
use hatchy_storage::ThemeMode;

use crate::components::hatch_button::render_hatch_button;
use crate::components::motion::{
    DUR_FAST, DUR_NORMAL, animated_chevron, animated_ratio, pulsing_status_dot, reveal_panel,
};
use crate::components::pixel_art::{loader_icon_badge, pixel_clouds};
use crate::components::scroll_box::{SmoothFocusAnchor, smooth_scroll_y_box_with_focus_anchor};
use crate::managers::{AppStore, NavAction, next_page_instance_id};
use crate::state::{AppRoute, HatchLaunchState, PendingGameDirAction, VersionManageTab};
use crate::theme::hex;

/// 主页独立页面视图（每次切入主页自动重建，版本选择弹窗与悬停态归零）。
pub struct HomePage {
    page_id: u64,
    pub store: Entity<AppStore>,
    focus_handle: FocusHandle,
    picker_scroll_handle: ScrollHandle,
    pub picker_focus_anchor: SmoothFocusAnchor,
    pub instance_picker_open: bool,
    pub picker_dismissed_at: Option<std::time::Instant>,
    pub hatch_hovered: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavAction> for HomePage {}

impl HomePage {
    pub fn new(store: Entity<AppStore>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            page_id: next_page_instance_id(),
            store,
            focus_handle: cx.focus_handle(),
            picker_scroll_handle: ScrollHandle::new(),
            picker_focus_anchor: SmoothFocusAnchor::default(),
            instance_picker_open: false,
            picker_dismissed_at: None,
            hatch_hovered: false,
            _subscriptions: vec![sub],
        }
    }

    pub fn on_hatch_click(&mut self, cx: &mut Context<Self>) {
        self.instance_picker_open = false;
        self.store.update(cx, |s, cx| s.on_hatch_button_click(cx));
    }

    fn open_current_version_directory(&mut self, cx: &mut Context<Self>) {
        let target_dir = {
            let s = &self.store.read(cx).state;
            s.current_version()
                .map(|v| v.version_dir.clone())
                .or_else(|| s.config.active_game_dir.clone())
        };
        if let Some(dir) = target_dir {
            self.store
                .update(cx, |s, cx| s.open_path_in_explorer(&dir, cx));
        } else {
            cx.emit(NavAction::PromptEmptyGameDir(
                PendingGameDirAction::SetupOnly,
            ));
        }
    }

    fn open_current_version_manage(&mut self, cx: &mut Context<Self>) {
        let cur = self
            .store
            .read(cx)
            .state
            .current_version_with_dir()
            .map(|(dir, ver)| (dir, ver.name.clone()));
        if let Some((game_dir, ver_name)) = cur {
            cx.emit(NavAction::EnterVersionManage {
                game_dir,
                ver_name,
                tab: VersionManageTab::Overview,
                return_route: AppRoute::Home,
            });
        } else {
            cx.emit(NavAction::SwitchRoute(AppRoute::Instances));
        }
    }
}

impl Render for HomePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        render_home_view(self, window, cx)
    }
}

/// 渲染主页视图。
fn render_home_view(
    page: &HomePage,
    window: &mut Window,
    cx: &mut Context<HomePage>,
) -> impl IntoElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let reduce_motion = store.state.config.reduce_motion;
    let current_with_dir = store.state.current_version_with_dir();
    let is_dark = store.state.effective_theme_mode() == ThemeMode::Dark;
    let has_any_game_dir = !store.state.config.game_dirs.is_empty();
    let is_game_active = !matches!(store.state.launch_state, HatchLaunchState::Idle);

    let hero_loader_kind = current_with_dir.as_ref().map(|(_, v)| v.loader_kind);

    let (hero_title, hero_mc_ver, has_version, hero_tag, hero_desc) =
        if let Some((ver_dir, ver)) = &current_with_dir {
            let dir_str = ver_dir.display().to_string();
            let desc = if ver.has_mods_dir() {
                format!(
                    "已启用 {} 个 Mod · {} 个存档 · 游戏目录：{}",
                    ver.stats.enabled_mods, ver.stats.saves_count, dir_str
                )
            } else {
                format!("{} 个存档 · 游戏目录：{}", ver.stats.saves_count, dir_str)
            };
            (
                ver.name.clone(),
                ver.mc_version.clone(),
                true,
                format!(
                    "{} · MC {} · 版本隔离",
                    ver.loader_display(),
                    ver.mc_version
                ),
                desc,
            )
        } else if has_any_game_dir {
            (
                "暂无已安装版本".to_string(),
                "1.21.4".to_string(),
                false,
                "实时扫描 versions/ 目录".to_string(),
                format!(
                    "已添加的 {} 个游戏目录中暂未找到版本，前往「下载中心」安装或添加其他游戏目录",
                    store.state.config.game_dirs.len()
                ),
            )
        } else {
            (
                "尚未添加游戏目录".to_string(),
                "1.21.4".to_string(),
                false,
                "引导配置".to_string(),
                "未检测到默认 .minecraft 目录，请前往「实例管理」添加已有游戏目录".to_string(),
            )
        };

    let is_manual_java = store.state.effective_manual_java_path().is_some();
    let (java_badge, java_title, java_sub, java_ok) = if store.state.java_installations.is_empty() {
        (
            "扫描中",
            "正在探测本机 Java...".to_string(),
            "自动扫描注册表与 PATH".to_string(),
            false,
        )
    } else if let Some(matched) = store.state.resolved_java() {
        (
            if is_manual_java {
                "已指定"
            } else {
                "已匹配"
            },
            matched.display_label(),
            if is_manual_java {
                "使用设置页手动指定路径".to_string()
            } else {
                format!("自动适配 MC {hero_mc_ver}")
            },
            true,
        )
    } else {
        (
            "需安装",
            "未匹配到合适 Java".to_string(),
            format!("当前版本 {hero_mc_ver} 需要匹配 JDK"),
            false,
        )
    };

    let sys_mem = store.state.system_memory;
    let total_mem_mb = sys_mem.total_mb.max(1024);
    let used_mem_mb = sys_mem.used_mb.min(total_mem_mb);
    let alloc_max_mb = sys_mem.allocatable_max_mb();
    let mem_mb = store.state.effective_current_memory_mb().min(alloc_max_mb);
    let mem_gb = (mem_mb as f32) / 1024.0;
    let used_mem_gb = (used_mem_mb as f32) / 1024.0;
    let total_mem_gb = (total_mem_mb as f32) / 1024.0;
    let used_ratio = (used_mem_mb as f32 / total_mem_mb as f32).clamp(0.0, 1.0);
    let alloc_ratio = (mem_mb as f32 / total_mem_mb as f32).clamp(0.0, 1.0 - used_ratio);
    let combined_pct = ((used_ratio + alloc_ratio) * 100.0).round() as u32;

    let (asset_badge, asset_title, asset_sub, asset_ok) = if let Some((_, ver)) = &current_with_dir
    {
        let st = ver.stats;
        let total_mods = st.enabled_mods + st.disabled_mods;
        let badge = if ver.supports_mods() {
            if total_mods > 0 {
                format!("共 {total_mods} 模组")
            } else {
                "支持模组".to_string()
            }
        } else {
            "纯净原版".to_string()
        };
        let title = if ver.supports_mods() {
            format!("{} 启用 · {} 存档", st.enabled_mods, st.saves_count)
        } else {
            format!("{} 个世界存档", st.saves_count)
        };
        let mut extras: Vec<String> = Vec::new();
        if st.disabled_mods > 0 {
            extras.push(format!("{} 已禁用", st.disabled_mods));
        }
        if st.resourcepacks_count > 0 {
            extras.push(format!("{} 资源包", st.resourcepacks_count));
        }
        if st.shaderpacks_count > 0 {
            extras.push(format!("{} 光影", st.shaderpacks_count));
        }
        let sub = if extras.is_empty() {
            "点击管理模组、存档与资源".to_string()
        } else {
            extras.join(" · ")
        };
        (badge, title, sub, true)
    } else {
        let total_versions = store.state.all_versions().len();
        (
            format!("{total_versions} 实例"),
            if total_versions > 0 {
                format!("已扫描 {total_versions} 个版本")
            } else {
                "暂无版本资产".to_string()
            },
            "点击前往管理游戏实例".to_string(),
            total_versions > 0,
        )
    };

    let launch_progress = match &store.state.launch_state {
        HatchLaunchState::Launching { stage, progress } => Some((stage.clone(), *progress)),
        HatchLaunchState::Running { version_name, .. } => {
            Some((format!("破壳成功！{version_name} 正在运行中"), 1.0))
        }
        HatchLaunchState::Stopping { version_name, .. } => Some((
            format!("正在关闭 {version_name}（等待游戏保存退出）..."),
            1.0,
        )),
        HatchLaunchState::Idle => None,
    };

    let smooth_used_ratio = animated_ratio("home-mem-used-ratio", used_ratio, window, cx);
    let smooth_alloc_ratio = animated_ratio("home-mem-alloc-ratio", alloc_ratio, window, cx);
    let smooth_launch_progress = animated_ratio(
        "home-launch-progress-ratio",
        launch_progress.as_ref().map_or(0.0, |(_, p)| *p),
        window,
        cx,
    );
    let launch_progress_panel = reveal_panel(
        "home-launch-progress-reveal",
        launch_progress.is_some(),
        window,
        cx,
        |_cx| {
            let (stage_text, raw_p) = launch_progress
                .clone()
                .unwrap_or_else(|| ("准备启动...".to_string(), 0.0));
            let pct = (raw_p.clamp(0.0, 1.0) * 100.0).round() as u32;
            div()
                .w_full()
                .p(px(14.))
                .rounded(px(12.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child(stage_text),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child(format!("{pct}%")),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(9.))
                        .rounded(px(999.))
                        .bg(colors.sidebar)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(smooth_launch_progress.clamp(0.04, 1.0)))
                                .rounded(px(999.))
                                .bg(linear_gradient(
                                    90.,
                                    linear_color_stop(hex(0xFACC15), 0.),
                                    linear_color_stop(hex(0xFB923C), 1.),
                                )),
                        ),
                )
        },
    );
    let quick_picker_el = render_version_quick_picker(page, window, cx);
    let hatch_btn_el = render_hatch_button(page, window, cx);

    let cloud_opacity = if is_dark { 0.14 } else { 0.72 };

    div()
        .id(("page-home", page.page_id))
        .track_focus(&page.focus_handle)
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .justify_between()
        .gap(px(16.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(14.))
                // === 1. Hero 场景横幅 ===
                .child(
                    div()
                        .relative()
                        .w_full()
                        .p(px(20.))
                        .rounded(px(16.))
                        .overflow_hidden()
                        .border_1()
                        .border_color(colors.border)
                        .bg(linear_gradient(
                            135.,
                            linear_color_stop(colors.hero_from, 0.),
                            linear_color_stop(colors.hero_to, 1.),
                        ))
                        .child({
                            let clouds = div()
                                .absolute()
                                .right(px(24.))
                                .top(px(14.))
                                .child(pixel_clouds(cloud_opacity));
                            if reduce_motion {
                                clouds.into_any_element()
                            } else {
                                clouds
                                    .with_animation(
                                        "hero-cloud-float",
                                        Animation::new(Duration::from_millis(5200)).repeat(),
                                        |el, delta| {
                                            let drift = ((delta * TAU).sin() * 0.5 + 0.5) * 10.0;
                                            el.mr(px(drift))
                                        },
                                    )
                                    .into_any_element()
                            }
                        })
                        .child(
                            div()
                                .relative()
                                .flex()
                                .flex_row()
                                .items_end()
                                .justify_between()
                                .gap(px(16.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(14.))
                                        .when_some(hero_loader_kind, |row, kind| {
                                            row.child(loader_icon_badge(kind, 48.0, 0.0))
                                        })
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex()
                                                .flex_col()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap(px(6.))
                                                        .px(px(10.))
                                                        .py(px(4.))
                                                        .rounded(px(999.))
                                                        .bg(colors.card)
                                                        .border_1()
                                                        .border_color(colors.border)
                                                        .child(pulsing_status_dot(
                                                            "home-hero-status-dot",
                                                            8.0,
                                                            if has_version {
                                                                colors.mint
                                                            } else {
                                                                colors.beak
                                                            },
                                                            is_game_active,
                                                            reduce_motion,
                                                        ))
                                                        .child(
                                                            div()
                                                                .text_size(px(12.))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(colors.text)
                                                                .child(hero_tag),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(24.))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(colors.text)
                                                        .truncate()
                                                        .child(hero_title),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(12.))
                                                        .text_color(colors.muted)
                                                        .truncate()
                                                        .child(hero_desc),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.))
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .id("hero-open-dir-btn")
                                                .px(px(12.))
                                                .py(px(7.))
                                                .rounded(px(11.))
                                                .bg(colors.card)
                                                .border_1()
                                                .border_color(colors.border)
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.))
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(colors.text)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.card_hover))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_current_version_directory(cx);
                                                }))
                                                .child(Icon::new(IconName::FolderOpen).xsmall())
                                                .child("打开目录"),
                                        )
                                        .child(
                                            div()
                                                .id("hero-manage-mods-btn")
                                                .px(px(12.))
                                                .py(px(7.))
                                                .rounded(px(11.))
                                                .bg(colors.card)
                                                .border_1()
                                                .border_color(colors.border)
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.))
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(colors.text)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.card_hover))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if has_version {
                                                        this.open_current_version_manage(cx);
                                                    } else {
                                                        cx.emit(NavAction::SwitchRoute(
                                                            AppRoute::Download,
                                                        ));
                                                    }
                                                }))
                                                .child(
                                                    Icon::new(if has_version {
                                                        IconName::Settings
                                                    } else {
                                                        IconName::ArrowDown
                                                    })
                                                    .xsmall(),
                                                )
                                                .child(if has_version {
                                                    "管理版本"
                                                } else {
                                                    "下载游戏"
                                                }),
                                        ),
                                ),
                        ),
                )
                // === 2. 三联快捷状态卡 ===
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .p(px(14.))
                                .rounded(px(12.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .text_size(px(12.))
                                                .text_color(colors.muted)
                                                .child(Icon::new(IconName::Coffee).xsmall())
                                                .child("Java 运行时"),
                                        )
                                        .child(
                                            div()
                                                .px(px(6.))
                                                .py(px(2.))
                                                .rounded(px(5.))
                                                .bg(if java_ok {
                                                    colors.mint_soft
                                                } else {
                                                    colors.accent_soft
                                                })
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if java_ok {
                                                    colors.mint
                                                } else {
                                                    colors.beak
                                                })
                                                .child(java_badge),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .truncate()
                                        .child(java_title),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .truncate()
                                        .child(java_sub),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .p(px(14.))
                                .rounded(px(12.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_col()
                                .gap(px(6.))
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
                                                .gap(px(5.))
                                                .text_size(px(12.))
                                                .text_color(colors.muted)
                                                .child(Icon::new(IconName::Zap).xsmall())
                                                .child("内存分配"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(colors.muted)
                                                .child(format!("{combined_pct}%")),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_baseline()
                                        .gap(px(5.))
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(colors.text)
                                                .child(format!("{mem_gb:.1} GB")),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(colors.muted)
                                                .truncate()
                                                .child(format!(
                                                    "已用 {used_mem_gb:.1}G / {total_mem_gb:.0}G"
                                                )),
                                        ),
                                )
                                // 设备已使用 + 将分配内存双段百分比条（与设置页一致，实时更新）
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(7.))
                                        .rounded(px(999.))
                                        .bg(colors.sidebar)
                                        .border_1()
                                        .border_color(colors.border)
                                        .overflow_hidden()
                                        .flex()
                                        .flex_row()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(relative(smooth_used_ratio))
                                                .bg(hex(0x94A3B8)),
                                        )
                                        .child(
                                            div()
                                                .h_full()
                                                .w(relative(smooth_alloc_ratio))
                                                .bg(colors.accent),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(10.))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(4.))
                                                .text_size(px(10.5))
                                                .text_color(colors.muted)
                                                .child(
                                                    div()
                                                        .w(px(6.))
                                                        .h(px(6.))
                                                        .rounded(px(999.))
                                                        .bg(hex(0x94A3B8)),
                                                )
                                                .child(format!("已用 {used_mem_gb:.1}G")),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(4.))
                                                .text_size(px(10.5))
                                                .text_color(colors.text)
                                                .child(
                                                    div()
                                                        .w(px(6.))
                                                        .h(px(6.))
                                                        .rounded(px(999.))
                                                        .bg(colors.accent),
                                                )
                                                .child(format!("分配 {mem_gb:.1}G")),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("home-version-assets-card")
                                .flex_1()
                                .min_w(px(0.))
                                .p(px(14.))
                                .rounded(px(12.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if has_version {
                                        this.open_current_version_manage(cx);
                                    } else {
                                        cx.emit(NavAction::SwitchRoute(AppRoute::Instances));
                                    }
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .text_size(px(12.))
                                                .text_color(colors.muted)
                                                .child(Icon::new(IconName::Blocks).xsmall())
                                                .child("版本资产"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if asset_ok {
                                                    colors.mint
                                                } else {
                                                    colors.muted
                                                })
                                                .child(asset_badge),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .truncate()
                                        .child(asset_title),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .truncate()
                                        .child(asset_sub),
                                ),
                        ),
                )
                // === 3. 启动进度条（平滑高度展开 + 进度条丝滑插值） ===
                .when_some(launch_progress_panel, |this, panel| this.child(panel)),
        )
        // === 4. 底部核心操作栏 ===
        .child(
            div()
                .relative()
                .pt(px(14.))
                .border_t_1()
                .border_color(colors.border)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(quick_picker_el)
                .child(hatch_btn_el),
        )
}

fn render_version_quick_picker(
    page: &HomePage,
    window: &mut Window,
    cx: &mut Context<HomePage>,
) -> AnyElement {
    let (
        colors,
        current_name,
        current_loader_kind,
        active_dir,
        active_name,
        all_versions,
        multi_dir,
    ) = {
        let store = page.store.read(cx);
        let colors = store.state.colors();
        let current_with_dir = store.state.current_version_with_dir();
        let current_name = current_with_dir
            .as_ref()
            .map(|(_, v)| v.name.clone())
            .unwrap_or_else(|| "暂无可用版本".to_string());
        let current_loader_kind = current_with_dir.as_ref().map(|(_, v)| v.loader_kind);
        let active_dir = current_with_dir.as_ref().map(|(d, _)| d.clone());
        let active_name = current_with_dir.as_ref().map(|(_, v)| v.name.clone());
        let all_versions: Vec<_> = store
            .state
            .all_versions()
            .into_iter()
            .map(|(d, v)| (d.clone(), v.clone()))
            .collect();
        let multi_dir = store.state.config.game_dirs.len() > 1;
        (
            colors,
            current_name,
            current_loader_kind,
            active_dir,
            active_name,
            all_versions,
            multi_dir,
        )
    };
    let has_versions = !all_versions.is_empty();
    let picker_open = page.instance_picker_open;
    let picker_visible = picker_open && has_versions;
    let picker_presence = Presence::new("home-version-picker-presence", picker_visible)
        .transition(
            Transition::new(if picker_visible { DUR_NORMAL } else { DUR_FAST })
                .ease(ease_out_cubic),
        )
        .sample(window, cx);
    let chevron_el = animated_chevron(
        "home-version-picker-chevron",
        IconName::ChevronDown,
        picker_open,
        0.5,
        colors.muted,
        window,
        cx,
    );

    div()
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(colors.muted)
                .child("当前版本"),
        )
        .child(
            div()
                .id("quick-instance-trigger")
                .w(px(260.))
                .px(px(12.))
                .py(px(9.))
                .rounded(px(12.))
                .bg(colors.card)
                .border_1()
                .border_color(if picker_open {
                    colors.accent
                } else {
                    colors.border
                })
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .cursor_pointer()
                .hover(|s| s.bg(colors.card_hover))
                .on_click(cx.listener(|this, _, _, cx| {
                    if this.store.read(cx).state.all_versions().is_empty() {
                        cx.emit(NavAction::SwitchRoute(AppRoute::Instances));
                    } else if let Some(at) = this.picker_dismissed_at
                        && at.elapsed() < Duration::from_millis(180)
                    {
                        this.picker_dismissed_at = None;
                    } else {
                        let will_open = !this.instance_picker_open;
                        this.instance_picker_open = will_open;
                        if will_open {
                            this.picker_focus_anchor.request_focus_center();
                        } else {
                            this.picker_focus_anchor.cancel_focus();
                        }
                        cx.notify();
                    }
                }))
                .when_some(current_loader_kind, |row, kind| {
                    row.child(loader_icon_badge(kind, 24.0, 0.0))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.text)
                        .truncate()
                        .child(current_name),
                )
                .child(chevron_el),
        )
        .when(picker_presence.should_render() && has_versions, |this| {
            let p = picker_presence.progress.clamp(0.0, 1.0);
            let bottom_y = 46.0 - (1.0 - p) * 10.0;
            let items: Vec<_> = all_versions
                .into_iter()
                .enumerate()
                .map(|(idx, (dir, ver))| {
                    let selected = active_dir.as_ref() == Some(&dir)
                        && active_name.as_deref() == Some(ver.name.as_str());
                    let dir_click = dir.clone();
                    let name_click = ver.name.clone();
                    let subtitle = if multi_dir {
                        format!(
                            "{} · MC {} · {}",
                            ver.loader_display(),
                            ver.mc_version,
                            short_game_dir_label(&dir)
                        )
                    } else {
                        format!("{} · MC {}", ver.loader_display(), ver.mc_version)
                    };

                    let item = div()
                        .id(("quick-inst-item", idx))
                        .flex_shrink_0()
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(9.))
                        .bg(if selected {
                            colors.accent_soft
                        } else {
                            colors.sidebar
                        })
                        .border_1()
                        .border_color(if selected {
                            colors.accent
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.instance_picker_open = false;
                            this.store.update(cx, |s, cx| {
                                s.select_version(dir_click.clone(), &name_click, cx)
                            });
                            cx.notify();
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .child(loader_icon_badge(ver.loader_kind, 32.0, 0.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.text)
                                        .truncate()
                                        .child(ver.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .truncate()
                                        .child(subtitle),
                                ),
                        )
                        .when(selected, |row| {
                            row.child(Icon::new(IconName::Check).xsmall().text_color(colors.beak))
                        });

                    if selected {
                        page.picker_focus_anchor.track(item).into_any_element()
                    } else {
                        item.into_any_element()
                    }
                })
                .collect();

            // 按条目数显式计算固定可视高度，确保超过 4 项时内部 scroll_area 正确溢出并丝滑滚动
            let item_count = items.len();
            let list_h = ((item_count as f32) * 52.0 + 4.0).clamp(54.0, 260.0);

            this.child(
                deferred(
                    div()
                        .id("home-version-picker-popover")
                        .absolute()
                        .left(px(58.))
                        .bottom(px(bottom_y))
                        .opacity(p)
                        .w(px(310.))
                        .p(px(8.))
                        .rounded(px(12.))
                        .bg(colors.modal_surface())
                        .border_1()
                        .border_color(colors.border)
                        .shadow_lg()
                        .occlude()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            if this.instance_picker_open {
                                this.instance_picker_open = false;
                                this.picker_dismissed_at = Some(std::time::Instant::now());
                                cx.notify();
                            }
                        }))
                        .child(smooth_scroll_y_box_with_focus_anchor(
                            ("home-version-picker-scroll", page.page_id),
                            &page.picker_scroll_handle,
                            move |b| b.w_full().h(px(list_h)),
                            page.picker_focus_anchor.clone(),
                            div().w_full().flex().flex_col().gap(px(4.)).children(items),
                        )),
                )
                .with_priority(1),
            )
        })
        .into_any_element()
}

/// 为多游戏目录场景生成简明且可区分的目录标签（如 `Games/.minecraft`）。
fn short_game_dir_label(dir: &Path) -> String {
    let leaf = dir.file_name().and_then(|n| n.to_str());
    let parent = dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str());
    match (parent, leaf) {
        (Some(p), Some(l)) if l.eq_ignore_ascii_case(".minecraft") => format!("{p}/{l}"),
        (_, Some(l)) => l.to_string(),
        _ => dir.display().to_string(),
    }
}
