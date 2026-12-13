//! 左侧导航栏组件（Phase 6：支持在「全局导航」与「版本独立管理专属菜单」之间动态切换）。

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, Pixels, SharedString, Stateful, StatefulInteractiveElement as _, Styled,
    StyledImage as _, Window, div, img, prelude::FluentBuilder as _, px,
};
use hatchy_storage::{IconPack, StoredAccountKind};

use crate::app::HatchyApp;
use crate::components::motion::{page_enter, pulsing_status_dot, spring_px};
use crate::components::pixel_art::{
    pixel_chick_napping, pixel_chick_running_mascot, pixel_player_avatar,
};
use crate::state::{AppRoute, HatchLaunchState, VersionManageTab};

/// 渲染侧边栏贴左边框激活指示条（右上/右下圆角）。
pub(crate) fn sidebar_active_indicator(top: Pixels, accent: Hsla) -> Div {
    div()
        .absolute()
        .left(px(0.))
        .top(top)
        .w(px(4.))
        .h(px(20.))
        .rounded_tr(px(4.))
        .rounded_br(px(4.))
        .bg(accent)
}

/// 构造侧边栏通用半圆胶囊菜单项骨架（供全局导航与版本独立管理菜单复用）。
pub(crate) fn sidebar_pill_base(
    id: &'static str,
    label: &'static str,
    icon: IconName,
    is_active: bool,
    colors: &crate::theme::HatchyColors,
) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .h(px(38.))
        .pl(px(14.))
        .pr(px(12.))
        .rounded_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .border_1()
        .cursor_pointer()
        .when(is_active, |this| {
            this.bg(colors.pill_active)
                .border_color(colors.border)
                .text_color(colors.text)
        })
        .when(!is_active, |this| {
            this.border_color(gpui_kit::transparent_black())
                .text_color(colors.muted)
                .hover(|s| s.bg(colors.card_hover).text_color(colors.text))
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(9.))
                .child(Icon::new(icon).small())
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .child(label),
                ),
        )
}

/// 渲染左侧边栏：当进入某版本的独立管理模式时，自动切换为该版本的专属管理菜单（带平滑切入过渡）。
pub fn render_sidebar(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    if let Some(nav) = &app.managing_version
        && let Some(ver) = app
            .store
            .read(cx)
            .state
            .find_version(&nav.game_dir, &nav.ver_name)
            .cloned()
    {
        return render_version_manage_sidebar(app, ver, nav.tab, nav.return_route, window, cx)
            .into_any_element();
    }
    render_global_sidebar(app, window, cx).into_any_element()
}

/// 版本独立管理模式下的左侧专属菜单。
fn render_version_manage_sidebar(
    app: &HatchyApp,
    ver: hatchy_core::instance::ScannedVersion,
    active_tab: VersionManageTab,
    return_route: AppRoute,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let store = app.store.read(cx);
    let colors = store.state.colors();
    let reduce_motion = store.state.config.reduce_motion;
    let has_mods_dir = ver.has_mods_dir();
    let total_mods = ver.stats.enabled_mods + ver.stats.disabled_mods;
    let saves_count = ver.stats.saves_count;

    // 计算当前激活标签在可见菜单中的行索引，用于驱动左侧弹簧激活指示条（每行 38px + 4px 间距 = 42px）
    let active_idx: usize = match active_tab {
        VersionManageTab::Overview => 0,
        VersionManageTab::Mods => usize::from(has_mods_dir),
        VersionManageTab::Content => {
            if has_mods_dir {
                2
            } else {
                1
            }
        }
        VersionManageTab::Settings => {
            if has_mods_dir {
                3
            } else {
                2
            }
        }
    };
    let indicator_top = spring_px(
        "sidebar-ver-active-indicator",
        (active_idx as f32) * 42.0 + 9.0,
        window,
        cx,
    );

    let tab_item = |id: &'static str,
                    label: &'static str,
                    icon: IconName,
                    tab: VersionManageTab,
                    badge: Option<String>| {
        let is_active = tab == active_tab;
        sidebar_pill_base(id, label, icon, is_active, &colors)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.switch_version_manage_tab(tab, window, cx);
            }))
            .when_some(badge, |this, text| {
                this.child(
                    div()
                        .px(px(6.))
                        .py(px(1.))
                        .rounded(px(6.))
                        .bg(colors.accent_soft)
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child(text),
                )
            })
    };

    div()
        .w(px(224.))
        .h_full()
        .flex_shrink_0()
        .py(px(12.))
        .bg(colors.sidebar)
        .border_r_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .justify_between()
        .gap(px(12.))
        .overflow_hidden()
        .child(page_enter(
            "sidebar-mode-version-manage",
            px(-10.),
            px(0.),
            reduce_motion,
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                // 顶部返回按钮
                .child(
                    div()
                        .px(px(12.))
                        .child(
                            div()
                                .id("ver-sidebar-back")
                                .w_full()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(10.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.exit_version_manage(window, cx);
                                }))
                                .child(Icon::new(IconName::ChevronLeft).xsmall())
                                .child(match return_route {
                                    AppRoute::Home => "返回主页",
                                    AppRoute::Playtime => "返回游戏时间",
                                    _ => "返回实例列表",
                                }),
                        ),
                )
                // 当前管理版本标识卡
                .child(
                    div()
                        .px(px(12.))
                        .child(
                            div()
                                .w_full()
                                .p(px(10.))
                                .rounded(px(11.))
                                .bg(colors.accent_soft)
                                .border_1()
                                .border_color(colors.accent)
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.muted)
                                        .child("正在独立管理版本"),
                                )
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .truncate()
                                        .child(ver.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .truncate()
                                        .child(format!("MC {} · {}", ver.mc_version, ver.loader_display())),
                                ),
                        ),
                )
                // 版本独立管理菜单项（胶囊按钮 + 贴左边框右上/右下圆角指示条）
                .child(
                    div()
                        .relative()
                        .px(px(12.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(tab_item(
                            "ver-nav-overview",
                            "版本概览",
                            IconName::LayoutDashboard,
                            VersionManageTab::Overview,
                            None,
                        ))
                        .when(has_mods_dir, |this| {
                            this.child(tab_item(
                                "ver-nav-mods",
                                "模组管理",
                                IconName::Blocks,
                                VersionManageTab::Mods,
                                Some(total_mods.to_string()),
                            ))
                        })
                        .child(tab_item(
                            "ver-nav-content",
                            "存档与资源",
                            IconName::Folder,
                            VersionManageTab::Content,
                            Some(saves_count.to_string()),
                        ))
                        .child(tab_item(
                            "ver-nav-settings",
                            "版本设置",
                            IconName::Settings,
                            VersionManageTab::Settings,
                            None,
                        ))
                        .child(sidebar_active_indicator(indicator_top, colors.accent)),
                ),
        ))
}

/// 全局主导航侧边栏。
fn render_global_sidebar(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let (colors, reduce_motion, icon_pack, version_count, launch_state, acc_info) = {
        let store = app.store.read(cx);
        let colors = store.state.colors();
        let reduce_motion = store.state.config.reduce_motion;
        let icon_pack = store.state.config.icon_pack;
        let version_count = store.state.total_versions_count().to_string();
        let launch_state = store.state.launch_state.clone();
        let acc_info = if let Some(acc) = store.state.active_account() {
            let (sub, dot) = match acc.kind {
                StoredAccountKind::Microsoft => ("微软正版账号".to_string(), colors.mint),
                StoredAccountKind::AuthlibInjector => {
                    let server = acc
                        .auth_server_name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("皮肤站");
                    (format!("外置 · {server}"), colors.beak)
                }
                StoredAccountKind::Offline => ("离线本地账号".to_string(), colors.muted),
            };
            let avatar = if let Some(path) = &acc.avatar_path
                && path.is_file()
            {
                img(path.clone())
                    .w(px(36.))
                    .h(px(36.))
                    .rounded(px(9.))
                    .object_fit(ObjectFit::Contain)
                    .with_fallback(|| pixel_player_avatar(36.0).into_any_element())
                    .into_any_element()
            } else {
                pixel_player_avatar(36.0).into_any_element()
            };
            (acc.username.clone(), sub, dot, avatar)
        } else {
            (
                store.state.config.player_name.clone(),
                "离线本地账号".to_string(),
                colors.muted,
                pixel_player_avatar(36.0).into_any_element(),
            )
        };
        (
            colors,
            reduce_motion,
            icon_pack,
            version_count,
            launch_state,
            acc_info,
        )
    };
    let active_route = app.active_route;
    let is_running = matches!(
        launch_state,
        HatchLaunchState::Running { .. } | HatchLaunchState::Stopping { .. }
    );
    let has_bg_download = app.download.read(cx).is_installing_busy();
    let is_mp_connected = app.multiplayer.read(cx).active_room.is_some();

    // 计算当前激活导航项在可见列表中的索引（每行 38px + 4px 间距 = 42px）
    let active_idx: usize = match active_route {
        AppRoute::Home => 0,
        AppRoute::Multiplayer => 1,
        AppRoute::Playtime => 2,
        AppRoute::Wardrobe => 3,
        AppRoute::Instances => 4,
        AppRoute::Download => 5,
        #[cfg(debug_assertions)]
        AppRoute::Logs => 6,
        #[cfg(not(debug_assertions))]
        AppRoute::Logs => 0,
        #[cfg(debug_assertions)]
        AppRoute::Settings => 7,
        #[cfg(not(debug_assertions))]
        AppRoute::Settings => 6,
    };
    let indicator_top = spring_px(
        "sidebar-global-active-indicator",
        (active_idx as f32) * 42.0 + 9.0,
        window,
        cx,
    );

    let (acc_name, acc_sub, acc_dot, acc_avatar) = acc_info;

    let nap_anim_id = match icon_pack {
        IconPack::New => "sidebar-chick-nap-new",
        IconPack::Legacy => "sidebar-chick-nap-legacy",
    };
    let (mascot_title, mascot_sub, mascot_icon) = match &launch_state {
        HatchLaunchState::Idle => (
            "小鸡正在打盹",
            "点击右侧 Hatch! 唤醒",
            pixel_chick_napping(nap_anim_id, icon_pack, 68.0, reduce_motion),
        ),
        HatchLaunchState::Launching { .. } => (
            "咔嚓咔嚓！",
            "小鸡正在努力破壳...",
            pixel_chick_running_mascot(icon_pack, 68.0).into_any_element(),
        ),
        HatchLaunchState::Running { .. } => (
            "破壳成功啦！",
            "祝你在方块世界玩得开心",
            pixel_chick_running_mascot(icon_pack, 68.0).into_any_element(),
        ),
        HatchLaunchState::Stopping { .. } => (
            "正在收尾归巢...",
            "等待游戏保存并退出",
            pixel_chick_running_mascot(icon_pack, 68.0).into_any_element(),
        ),
    };

    div()
        .w(px(224.))
        .h_full()
        .flex_shrink_0()
        .py(px(12.))
        .bg(colors.sidebar)
        .border_r_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .justify_between()
        .gap(px(12.))
        .child(page_enter(
            "sidebar-mode-global",
            px(8.),
            px(0.),
            reduce_motion,
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .px(px(12.))
                        .child(
                            div()
                                .id("sidebar-account-card")
                                .w_full()
                                .p(px(10.))
                                .rounded(px(12.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.))
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_account_modal(window, cx);
                                }))
                                .child(
                                    div()
                                        .w(px(36.))
                                        .h(px(36.))
                                        .rounded(px(9.))
                                        .overflow_hidden()
                                        .flex_shrink_0()
                                        .child(acc_avatar),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(colors.text)
                                                .truncate()
                                                .child(acc_name),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .child(
                                                    div().w(px(6.)).h(px(6.)).rounded(px(999.)).bg(acc_dot),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(colors.muted)
                                                        .truncate()
                                                        .child(acc_sub),
                                                ),
                                        ),
                                )
                                .child(
                                    Icon::new(IconName::ChevronDown)
                                        .xsmall()
                                        .text_color(colors.muted),
                                ),
                        ),
                )
                .child({
                    let nav_list = div()
                        .relative()
                        .px(px(12.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(nav_item(
                            "nav-home",
                            "主页",
                            IconName::LayoutDashboard,
                            AppRoute::Home,
                            active_route,
                            None,
                            false,
                            app,
                            cx,
                        ))
                        .child(nav_item(
                            "nav-multiplayer",
                            "联机",
                            IconName::Globe,
                            AppRoute::Multiplayer,
                            active_route,
                            None,
                            is_mp_connected,
                            app,
                            cx,
                        ))
                        .child(nav_item(
                            "nav-playtime",
                            "游戏时间",
                            IconName::Zap,
                            AppRoute::Playtime,
                            active_route,
                            None,
                            is_running,
                            app,
                            cx,
                        ))
                        .child(nav_item(
                            "nav-wardrobe",
                            "皮肤与披风",
                            IconName::Blocks,
                            AppRoute::Wardrobe,
                            active_route,
                            None,
                            false,
                            app,
                            cx,
                        ))
                        .child(nav_item(
                            "nav-instances",
                            "实例管理",
                            IconName::Folder,
                            AppRoute::Instances,
                            active_route,
                            Some((version_count, colors.accent_soft, colors.text)),
                            false,
                            app,
                            cx,
                        ))
                        .child(nav_item(
                            "nav-download",
                            "下载中心",
                            IconName::ArrowDown,
                            AppRoute::Download,
                            active_route,
                            None,
                            has_bg_download,
                            app,
                            cx,
                        ));
                    // 仅在 Debug 构建下显示「运行日志」导航菜单，Release 构建自动隐藏
                    #[cfg(debug_assertions)]
                    let nav_list = nav_list.child(nav_item(
                        "nav-logs",
                        "运行日志",
                        IconName::SquareTerminal,
                        AppRoute::Logs,
                        active_route,
                        is_running.then(|| ("LIVE".to_string(), colors.mint_soft, colors.mint)),
                        false,
                        app,
                        cx,
                    ));
                    nav_list
                        .child(nav_item(
                            "nav-settings",
                            "设置",
                            IconName::Settings,
                            AppRoute::Settings,
                            active_route,
                            None,
                            false,
                            app,
                            cx,
                        ))
                        .child(sidebar_active_indicator(indicator_top, colors.accent))
                }),
        ))
        // 底部小鸡状态卡片（序列帧 PNG 像素小鸡窝在半个蛋壳里探出卡片顶部，下方居中文字）
        .child(
            div()
                .px(px(12.))
                .child(
                    div()
                        .relative()
                        .w_full()
                        .pt(px(28.))
                        .child(
                            div()
                                .w_full()
                                .pt(px(44.))
                                .pb(px(12.))
                                .px(px(12.))
                                .rounded(px(14.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child(mascot_title),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .truncate()
                                        .child(mascot_sub),
                                ),
                        )
                        .child(
                            div()
                                .absolute()
                                .top(px(0.))
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(mascot_icon),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn nav_item(
    id: &'static str,
    label: &'static str,
    icon: IconName,
    route: AppRoute,
    active_route: AppRoute,
    badge: Option<(String, gpui_kit::Hsla, gpui_kit::Hsla)>,
    show_dot: bool,
    app: &HatchyApp,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let store = app.store.read(cx);
    let colors = store.state.colors();
    let reduce_motion = store.state.config.reduce_motion;
    let is_active = route == active_route;

    sidebar_pill_base(id, label, icon, is_active, &colors)
        .on_click(cx.listener(move |this, _, window, cx| {
            this.switch_route(route, window, cx);
        }))
        .when_some(badge, |this, (text, bg, fg)| {
            this.child(
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(6.))
                    .bg(bg)
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child(text),
            )
        })
        .when(show_dot, |this| {
            this.child(pulsing_status_dot(
                SharedString::from(format!("{id}-active-dot")),
                7.0,
                colors.beak,
                true,
                reduce_motion,
            ))
        })
}
