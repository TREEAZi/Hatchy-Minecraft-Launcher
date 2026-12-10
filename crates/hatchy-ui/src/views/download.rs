//! 下载中心视图（Phase 6 全功能版）。
//!
//! 功能模块：
//! 1. 「游戏核心」三步向导流：
//!    - Step 1：浏览筛选并选择目标 Minecraft 版本（带原生滚动条与防穿透）
//!    - Step 2：实例命名与加载器选择（Fabric / Quilt / NeoForge / Forge，不选即为原版），进入后自动隐藏顶栏
//!    - Step 3：独立下载安装详情页（分阶段进度、文件数、速率、暂停/继续与取消）
//! 2. 「模组」多源统一视图（Modrinth / CurseForge 仅作为数据源切换）：
//!    - 共用同一套模组搜索列表视图与项目详情页视图，各来源仅负责适配数据到统一视图模型
//!    - 详情页自动隐藏下载中心顶栏，展示当前加载器对应的前置模组（支持逐个勾选是否随主模组递归下载）
//!    - 按 Loader 与 Minecraft 版本分组展示发布文件并支持自选目录下载，双源均支持递归前置解析与下载
//! 3. 「整合包 / 资源包 / 光影包」复用同一套项目列表与项目详情组件，整合包额外支持本地 `.mrpack` 导入

use gpui_kit::assets::IconName;
use gpui_kit::component::input::Input;
use gpui_kit::component::select::Select;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, App, Context, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ObjectFit, ParentElement, SharedString, StatefulInteractiveElement as _, Styled,
    StyledImage as _, Window, div, img, linear_color_stop, linear_gradient,
    prelude::FluentBuilder as _, px, relative, uniform_list,
};
use hatchy_core::loader::LoaderKind;
use hatchy_core::meta::VersionType;
use hatchy_core::platform::{
    CurseForgeFile, ModrinthProjectType, ModrinthVersion, builtin_curseforge_api_key,
};
use hatchy_storage::DownloadMirror;

use crate::app::HatchyApp;
use crate::components::motion::{
    ClickHandler, SegmentedItem, SegmentedStyle, animated_chevron, animated_ratio, loading_spinner,
    page_enter, reveal_panel, skeleton_bar, sliding_segmented_bar,
};
use crate::components::pixel_art::loader_icon_badge;
use crate::components::scroll_box::{
    isolated_scroll_y, isolated_scroll_y_box, isolated_scroll_y_with_reach_bottom_and_reset,
    smooth_uniform_list_wrap_with_reset,
};
use crate::runtime::format_speed;
use crate::state::{
    AppRoute, DownloadCoreStep, DownloadTab, ModDownloadSource, UNKNOWN_MC_VERSION_GROUP,
    VersionFilter, compare_mc_version_desc,
};
use crate::theme::{HatchyColors, hex};

/// 渲染下载中心主视图。
pub fn render_download_view(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let colors = app.state.colors();
    let reduce_motion = app.state.config.reduce_motion;
    let current_tab = app.state.download_tab;
    let mirror_label = match app.state.config.download_mirror {
        DownloadMirror::Bmclapi => "BMCLAPI 社区镜像",
        DownloadMirror::Official => "Mojang 官方源",
    };

    // 进入核心配置/安装页，或进入任意 Modrinth 项目独立详情页时，隐藏顶部标题与标签栏以释放垂直空间
    let in_core_substep = current_tab == DownloadTab::Core
        && !matches!(
            app.state.download_core_step,
            DownloadCoreStep::SelectVersion
        );
    let in_project_detail = current_tab != DownloadTab::Core
        && (app.state.modrinth_project_detail.is_some()
            || (current_tab == DownloadTab::ModrinthMod
                && app.state.curseforge_mod_detail.is_some()));
    let show_header = !in_core_substep && !in_project_detail;

    // 仅按顶层页签、核心向导步骤与详情页打开态触发整页过渡；
    // 模组页内 Modrinth / CurseForge 仅为数据来源切换，不重播整页入场，保持顶部筛选栏与滑块稳固不动
    let tab_key: usize = match current_tab {
        DownloadTab::Core => 1,
        DownloadTab::ModrinthMod => 2,
        DownloadTab::Modpack => 3,
        DownloadTab::ResourcePack => 4,
        DownloadTab::Shader => 5,
    };
    let core_step_key: usize = match app.state.download_core_step {
        DownloadCoreStep::SelectVersion => 1,
        DownloadCoreStep::Configure { .. } => 2,
        DownloadCoreStep::Installing { .. } => 3,
    };
    let detail_key: usize = if in_project_detail { 1 } else { 0 };
    let dl_anim_key = tab_key * 100 + core_step_key * 10 + detail_key;

    let body_content = match current_tab {
        DownloadTab::Core => render_core_wizard_tab(app, window, cx).into_any_element(),
        DownloadTab::ModrinthMod => render_mods_tab(app, window, cx).into_any_element(),
        DownloadTab::Modpack => render_modpacks_tab(app, window, cx).into_any_element(),
        DownloadTab::ResourcePack => {
            render_modrinth_assets_tab(app, ModrinthProjectType::ResourcePack, window, cx)
                .into_any_element()
        }
        DownloadTab::Shader => {
            render_modrinth_assets_tab(app, ModrinthProjectType::Shader, window, cx)
                .into_any_element()
        }
    };

    let active_tab_idx: usize = match current_tab {
        DownloadTab::Core => 0,
        DownloadTab::ModrinthMod => 1,
        DownloadTab::Modpack => 2,
        DownloadTab::ResourcePack => 3,
        DownloadTab::Shader => 4,
    };
    let header_tabs = if show_header {
        let items = [
            ("dl-tab-core", "游戏核心", 76.0, DownloadTab::Core),
            ("dl-tab-mods", "模组", 56.0, DownloadTab::ModrinthMod),
            ("dl-tab-packs", "整合包", 66.0, DownloadTab::Modpack),
            ("dl-tab-rps", "资源包", 66.0, DownloadTab::ResourcePack),
            ("dl-tab-shaders", "光影包", 66.0, DownloadTab::Shader),
        ]
        .into_iter()
        .map(|(id, label, width_px, tab)| SegmentedItem {
            id,
            label,
            width_px,
            on_click: Box::new(cx.listener(move |this, _, _, cx| {
                this.switch_download_tab(tab, cx);
            })),
        })
        .collect();
        Some(sliding_segmented_bar(
            "dl-main-tabs-seg",
            active_tab_idx,
            items,
            SegmentedStyle {
                pad_px: 4.0,
                gap_px: 4.0,
                item_height_px: 28.0,
                text_size_px: 12.5,
                outer_radius_px: 11.0,
                pill_radius_px: 8.5,
                track_bg: colors.card,
                border_color: colors.border,
                pill_bg: colors.accent,
                active_text: colors.accent_fg,
                inactive_text: colors.muted,
                hover_text: colors.text,
            },
            window,
            cx,
        ))
    } else {
        None
    };

    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .overflow_hidden()
        .when_some(header_tabs, |this, tabs_el| {
            this.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.text)
                                    .child("下载中心"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(colors.muted)
                                    .truncate()
                                    .child(format!(
                                        "当前源：{mirror_label} · {} 并发 · SHA1 校验开启",
                                        app.state.config.download_concurrency
                                    )),
                            ),
                    )
                    .child(tabs_el),
            )
        })
        .child(page_enter(
            ("dl-content-transition", dl_anim_key),
            px(0.),
            px(8.),
            reduce_motion,
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(body_content),
        ))
}

// ============================================================================
// 一、游戏核心三步向导
// ============================================================================

fn render_core_wizard_tab(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    match &app.state.download_core_step {
        DownloadCoreStep::SelectVersion => {
            render_step_select_version(app, window, cx).into_any_element()
        }
        DownloadCoreStep::Configure { .. } => render_step_configure(app, cx).into_any_element(),
        DownloadCoreStep::Installing { .. } => {
            render_step_installing(app, window, cx).into_any_element()
        }
    }
}

/// Step 1：浏览筛选并选择 Minecraft 版本（带原生垂直滚动条与滚轮冒泡阻断）。
fn render_step_select_version(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let colors = app.state.colors();
    let filter = app.state.version_filter;
    let filtered = app.state.filtered_manifest_versions();
    let total_count = filtered.len();
    let manifest_loading = app.state.manifest_loading;
    let manifest_error = app.state.manifest_error.clone();

    let active_filter_idx: usize = match filter {
        VersionFilter::Release => 0,
        VersionFilter::Snapshot => 1,
        VersionFilter::All => 2,
    };
    let filter_items = [
        ("ver-filter-release", "正式版", 64.0, VersionFilter::Release),
        (
            "ver-filter-snapshot",
            "快照版",
            64.0,
            VersionFilter::Snapshot,
        ),
        ("ver-filter-all", "全部", 52.0, VersionFilter::All),
    ]
    .into_iter()
    .map(|(id, label, width_px, target)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |this, _, _, cx| {
            this.state.version_filter = target;
            this.reset_core_version_list_scroll();
            cx.notify();
        })),
    })
    .collect();
    let filter_bar = sliding_segmented_bar(
        "dl-core-filter-seg",
        active_filter_idx,
        filter_items,
        SegmentedStyle {
            pad_px: 3.0,
            gap_px: 3.0,
            item_height_px: 26.0,
            text_size_px: 12.0,
            outer_radius_px: 10.0,
            pill_radius_px: 7.5,
            track_bg: colors.card,
            border_color: colors.border,
            pill_bg: colors.accent,
            active_text: colors.accent_fg,
            inactive_text: colors.muted,
            hover_text: colors.text,
        },
        window,
        cx,
    );

    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .px(px(4.))
                .py(px(2.))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(filter_bar)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div().w(px(200.)).child(
                                Input::new(&app.version_search_input)
                                    .h(px(32.))
                                    .text_size(px(12.5)),
                            ),
                        )
                        .child(
                            div()
                                .id("dl-refresh-manifest")
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(px(8.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(12.))
                                .text_color(colors.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_version_manifest(cx);
                                }))
                                .child(Icon::new(IconName::RefreshCw).xsmall())
                                .child("刷新"),
                        ),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .p(px(10.))
                .rounded(px(14.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(if manifest_loading {
                    div()
                        .w_full()
                        .h_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .text_size(px(13.))
                        .text_color(colors.muted)
                        .child(loading_spinner(colors.accent))
                        .child("正在拉取 Minecraft 版本清单...")
                        .into_any_element()
                } else if let Some(err) = manifest_error {
                    div()
                        .w_full()
                        .h_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(colors.wattle)
                                .child(format!("拉取版本清单失败：{err}")),
                        )
                        .child(
                            div()
                                .id("dl-retry-manifest")
                                .px(px(14.))
                                .py(px(7.))
                                .rounded(px(9.))
                                .bg(colors.accent)
                                .text_color(colors.accent_fg)
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_version_manifest(cx);
                                }))
                                .child("重试拉取"),
                        )
                        .into_any_element()
                } else if total_count == 0 {
                    div()
                        .w_full()
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.))
                        .text_color(colors.muted)
                        .child("没有匹配的版本，请调整搜索关键词或切换筛选类型")
                        .into_any_element()
                } else {
                    let entity = cx.entity().clone();
                    let scroll_handle = app.core_versions_scroll_handle.clone();
                    smooth_uniform_list_wrap_with_reset(
                        "core-ver-list-wrap",
                        &scroll_handle,
                        app.state.core_version_scroll_epoch,
                        uniform_list(
                            "core-version-virtual-list",
                            total_count,
                            move |range, _, _| {
                                range
                                    .map(|idx| {
                                        let v = &filtered[idx];
                                        let ver_id = v.id.clone();
                                        let ver_id_click = ver_id.clone();
                                        let (tag_text, tag_bg, tag_fg) = match v.version_type {
                                            VersionType::Release => {
                                                ("正式版", colors.mint_soft, colors.mint)
                                            }
                                            VersionType::Snapshot => {
                                                ("快照版", colors.accent_soft, colors.beak)
                                            }
                                            _ => ("远古版", colors.sidebar, colors.muted),
                                        };
                                        let date_str =
                                            v.release_time.get(..10).unwrap_or("").to_string();
                                        let entity_click = entity.clone();

                                        div()
                                            .id(("core-ver-row", idx))
                                            .w_full()
                                            .h(px(50.))
                                            .pr(px(10.))
                                            .pb(px(6.))
                                            .child(
                                                div()
                                                    .id(("core-ver-card", idx))
                                                    .w_full()
                                                    .h_full()
                                                    .px(px(12.))
                                                    .rounded(px(10.))
                                                    .bg(colors.sidebar)
                                                    .border_1()
                                                    .border_color(colors.border)
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap(px(10.))
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(colors.card_hover))
                                                    .on_click(move |_, window, cx| {
                                                        let vid = ver_id_click.clone();
                                                        entity_click.update(cx, |this, cx| {
                                                            this.select_core_version_for_configure(
                                                                vid, window, cx,
                                                            );
                                                        });
                                                    })
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap(px(10.))
                                                            .child(
                                                                div()
                                                                    .text_size(px(13.5))
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .text_color(colors.text)
                                                                    .child(format!(
                                                                        "Minecraft {ver_id}"
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
                                                                    .px(px(7.))
                                                                    .py(px(2.))
                                                                    .rounded(px(6.))
                                                                    .bg(tag_bg)
                                                                    .text_size(px(10.5))
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(tag_fg)
                                                                    .child(tag_text),
                                                            )
                                                            .when(!date_str.is_empty(), |el| {
                                                                el.child(
                                                                    div()
                                                                        .text_size(px(11.))
                                                                        .text_color(colors.muted)
                                                                        .child(date_str),
                                                                )
                                                            }),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(11.))
                                                            .py(px(4.))
                                                            .rounded(px(8.))
                                                            .bg(colors.accent_soft)
                                                            .text_size(px(12.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(colors.text)
                                                            .child("选择 ›"),
                                                    ),
                                            )
                                    })
                                    .collect()
                            },
                        )
                        .track_scroll(&scroll_handle)
                        .size_full(),
                    )
                    .into_any_element()
                }),
        )
}

/// Step 2：配置实例名称与模组加载器（无原版选项，不选 Loader 即原版；列表带原生垂直滚动条且防穿透）。
fn render_step_configure(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> impl IntoElement {
    let colors = app.state.colors();
    let DownloadCoreStep::Configure {
        mc_version,
        loader_kind,
        loader_version,
        available_loaders,
        loading_loaders,
        loader_error,
        ..
    } = &app.state.download_core_step
    else {
        return div().into_any_element();
    };

    let mc_ver = mc_version.clone();
    let current_loader = *loader_kind;
    let selected_lv = loader_version.clone();
    let loaders_list = available_loaders.clone();
    let is_loading = *loading_loaders;
    let load_err = loader_error.clone();

    let target_dir_hint = match &app.state.config.active_game_dir {
        Some(dir) => format!("将安装至游戏目录：{}", dir.display()),
        None => "当前未配置游戏目录".to_string(),
    };

    let can_start = current_loader == LoaderKind::Vanilla
        || (!is_loading && selected_lv.as_deref().is_some_and(|s| !s.is_empty()));

    let loader_options = [
        (LoaderKind::Fabric, "Fabric", "轻量高帧率现代生态"),
        (LoaderKind::Quilt, "Quilt", "兼容 Fabric 的社区分支"),
        (LoaderKind::NeoForge, "NeoForge", "1.20.1+ 主流大型模组"),
        (LoaderKind::Forge, "Forge", "经典老牌大型模组"),
    ];

    let loader_status_hint = if current_loader == LoaderKind::Vanilla {
        "未选择加载器（将按纯净原版安装）".to_string()
    } else {
        format!(
            "已选：{}（再次点击可取消选择）",
            current_loader.display_name()
        )
    };

    div()
        .w_full()
        .h_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .id("dl-step2-back")
                        .px(px(11.))
                        .py(px(6.))
                        .rounded(px(9.))
                        .bg(colors.card)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(12.))
                        .text_color(colors.text)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.download_core_step = DownloadCoreStep::SelectVersion;
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::ChevronLeft).xsmall())
                        .child("返回选择版本"),
                )
                .child(
                    div()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded(px(999.))
                        .bg(colors.accent_soft)
                        .text_size(px(12.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.text)
                        .child(format!("Step 2 / 3 · 目标版本 MC {mc_ver}")),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .p(px(13.))
                .rounded(px(14.))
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
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("实例版本名称"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child("默认规则：原版 <MC版本> | 模组 <MC版本>-<Loader>_<版本>"),
                        ),
                )
                .child(
                    Input::new(&app.install_name_input)
                        .h(px(34.))
                        .text_size(px(12.5)),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .p(px(13.))
                .rounded(px(14.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .gap(px(10.))
                .overflow_hidden()
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("模组加载器（可选）"),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(if current_loader == LoaderKind::Vanilla {
                                    colors.muted
                                } else {
                                    colors.mint
                                })
                                .child(loader_status_hint),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .w_full()
                        .flex()
                        .flex_row()
                        .gap(px(8.))
                        .children(loader_options.into_iter().enumerate().map(
                            |(idx, (kind, name, desc))| {
                                let active = kind == current_loader;
                                div()
                                    .id(("loader-kind-card", idx))
                                    .flex_1()
                                    .min_w(px(0.))
                                    .p(px(10.))
                                    .rounded(px(11.))
                                    .bg(if active {
                                        colors.accent_soft
                                    } else {
                                        colors.sidebar
                                    })
                                    .border_1()
                                    .border_color(if active {
                                        colors.accent
                                    } else {
                                        colors.border
                                    })
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(10.))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.toggle_wizard_loader_kind(kind, window, cx);
                                    }))
                                    .child(loader_icon_badge(kind, 38.0, 0.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .flex()
                                            .flex_col()
                                            .gap(px(3.))
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(colors.text)
                                                    .truncate()
                                                    .child(name),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .text_color(colors.muted)
                                                    .truncate()
                                                    .child(desc),
                                            ),
                                    )
                            },
                        )),
                )
                .child(if current_loader == LoaderKind::Vanilla {
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .w_full()
                        .rounded(px(10.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .child("未选择模组加载器，将直接安装纯净原版 Minecraft；如需安装模组请点击上方加载器")
                        .into_any_element()
                } else {
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .w_full()
                        .pt(px(8.))
                        .border_t_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.text)
                                        .child(format!(
                                            "选择 {} 版本",
                                            current_loader.display_name()
                                        )),
                                )
                                .when_some(selected_lv.clone(), |el, lv| {
                                    el.child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.mint)
                                            .child(format!("已选：{lv}")),
                                    )
                                }),
                        )
                        .child(if is_loading {
                            div()
                                .flex_1()
                                .min_h(px(0.))
                                .p(px(14.))
                                .rounded(px(10.))
                                .bg(colors.sidebar)
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap(px(8.))
                                .text_size(px(12.))
                                .text_color(colors.muted)
                                .child(loading_spinner(colors.accent))
                                .child(format!(
                                    "正在查询适配 MC {mc_ver} 的 {} 版本列表...",
                                    current_loader.display_name()
                                ))
                                .into_any_element()
                        } else if let Some(err) = load_err {
                            div()
                                .p(px(12.))
                                .rounded(px(10.))
                                .bg(colors.sidebar)
                                .border_1()
                                .border_color(colors.wattle)
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(px(12.))
                                        .text_color(colors.wattle)
                                        .child(format!("查询加载器版本失败：{err}")),
                                )
                                .child(
                                    div()
                                        .id("dl-retry-loader-vers")
                                        .px(px(10.))
                                        .py(px(5.))
                                        .rounded(px(8.))
                                        .bg(colors.accent)
                                        .text_color(colors.accent_fg)
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::BOLD)
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.reload_wizard_loader_versions(
                                                current_loader,
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child("重试"),
                                )
                                .into_any_element()
                        } else if loaders_list.is_empty() {
                            div()
                                .flex_1()
                                .min_h(px(0.))
                                .p(px(12.))
                                .rounded(px(10.))
                                .bg(colors.sidebar)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.))
                                .text_color(colors.muted)
                                .child(format!(
                                    "MC {mc_ver} 暂无可用的 {} 版本，可取消选择安装原版或更换其他加载器",
                                    current_loader.display_name()
                                ))
                                .into_any_element()
                        } else {
                            isolated_scroll_y(
                                "loader-versions-scroll",
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.))
                                    .children(loaders_list.into_iter().take(60).enumerate().map(
                                        |(idx, opt)| {
                                            let is_sel = selected_lv.as_deref()
                                                == Some(opt.version.as_str());
                                            let ver_click = opt.version.clone();
                                            div()
                                                .id(("loader-ver-opt", idx))
                                                .w_full()
                                                .px(px(10.))
                                                .py(px(7.))
                                                .rounded(px(8.))
                                                .bg(if is_sel {
                                                    colors.accent_soft
                                                } else {
                                                    colors.sidebar
                                                })
                                                .border_1()
                                                .border_color(if is_sel {
                                                    colors.accent
                                                } else {
                                                    colors.border
                                                })
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.card_hover))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.select_wizard_loader_version(
                                                            ver_click.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap(px(8.))
                                                        .child(
                                                            div()
                                                                .text_size(px(12.5))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(colors.text)
                                                                .child(opt.version),
                                                        )
                                                        .when(opt.stable, |el| {
                                                            el.child(
                                                                div()
                                                                    .px(px(6.))
                                                                    .py(px(1.))
                                                                    .rounded(px(5.))
                                                                    .bg(colors.mint_soft)
                                                                    .text_size(px(10.))
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(colors.mint)
                                                                    .child("稳定"),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(if is_sel {
                                                            colors.text
                                                        } else {
                                                            colors.muted
                                                        })
                                                        .child(if is_sel {
                                                            "已选中"
                                                        } else {
                                                            "选择"
                                                        }),
                                                )
                                        },
                                    )),
                            )
                            .into_any_element()
                        })
                        .into_any_element()
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .p(px(13.))
                .rounded(px(14.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(11.5))
                        .text_color(colors.muted)
                        .truncate()
                        .child(target_dir_hint),
                )
                .child(
                    div()
                        .id("dl-step2-start-install")
                        .flex_shrink_0()
                        .px(px(18.))
                        .py(px(9.))
                        .rounded(px(11.))
                        .bg(if can_start {
                            colors.accent
                        } else {
                            colors.sidebar
                        })
                        .text_color(if can_start {
                            colors.accent_fg
                        } else {
                            colors.muted
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(13.))
                        .font_weight(FontWeight::BOLD)
                        .when(can_start, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.bg(colors.accent_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.start_wizard_install(cx);
                                }))
                        })
                        .child(Icon::new(IconName::ArrowDown).xsmall())
                        .child("开始下载安装"),
                ),
        )
        .into_any_element()
}

/// Step 3：独立下载安装详情页（展示分阶段进度、文件数、实时速率，提供暂停/继续与取消按钮）。
fn render_step_installing(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let colors = app.state.colors();
    let DownloadCoreStep::Installing {
        instance_name,
        mc_version,
        loader_label,
        stage,
        percent,
        speed_bps,
        done_files,
        total_files,
        paused,
        finished,
        cancelled,
        error,
        instance_dir,
        restricted_mods,
        import_warnings,
    } = &app.state.download_core_step
    else {
        return div().into_any_element();
    };

    let pct_f = (*percent as f32 / 100.0).clamp(0.03, 1.0);
    let smooth_pct =
        animated_ratio("download-install-progress", pct_f, window, cx).clamp(0.03, 1.0);
    let is_active = !*finished && !*cancelled && error.is_none();

    let (status_badge, status_bg, status_fg) = if *finished {
        ("安装完成", colors.mint_soft, colors.mint)
    } else if *cancelled {
        ("已取消", colors.sidebar, colors.muted)
    } else if error.is_some() {
        ("安装失败", colors.sidebar, colors.wattle)
    } else if *paused {
        ("已暂停", colors.accent_soft, colors.beak)
    } else {
        ("正在下载安装", colors.accent_soft, colors.text)
    };

    let files_text = if *total_files > 0 {
        format!("{done_files} / {total_files} 个文件")
    } else {
        "正在解析依赖文件...".to_string()
    };

    let speed_text = if *paused {
        "下载已暂停，点击继续可恢复".to_string()
    } else if *speed_bps > 0 {
        format_speed(*speed_bps)
    } else if *finished {
        "全部文件已通过哈希校验".to_string()
    } else {
        "准备中...".to_string()
    };

    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            div()
                .w_full()
                .p(px(20.))
                .rounded(px(16.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .gap(px(16.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(px(18.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .truncate()
                                        .child(instance_name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(colors.muted)
                                        .child(format!("Minecraft {mc_version} · {loader_label}")),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(999.))
                                .bg(status_bg)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(status_fg)
                                .when(is_active && !*paused, |el| {
                                    el.child(loading_spinner(status_fg))
                                })
                                .child(status_badge),
                        ),
                )
                .child(
                    div()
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
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.text)
                                        .child(stage.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(15.))
                                        .font_weight(FontWeight::EXTRA_BOLD)
                                        .text_color(colors.text)
                                        .child(format!("{percent}%")),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(12.))
                                .rounded(px(999.))
                                .bg(colors.sidebar)
                                .overflow_hidden()
                                .child(
                                    div().h_full().w(relative(smooth_pct)).rounded(px(999.)).bg(
                                        if *finished {
                                            linear_gradient(
                                                90.,
                                                linear_color_stop(colors.mint, 0.),
                                                linear_color_stop(colors.mint, 1.),
                                            )
                                        } else {
                                            linear_gradient(
                                                90.,
                                                linear_color_stop(hex(0xFACC15), 0.),
                                                linear_color_stop(hex(0xFB923C), 1.),
                                            )
                                        },
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .text_size(px(12.))
                                .text_color(colors.muted)
                                .child(files_text)
                                .child(speed_text),
                        ),
                )
                .when_some(error.clone(), |this, err| {
                    this.child(
                        div()
                            .p(px(12.))
                            .rounded(px(10.))
                            .bg(colors.sidebar)
                            .border_1()
                            .border_color(colors.wattle)
                            .text_size(px(12.))
                            .text_color(colors.wattle)
                            .child(format!("错误详情：{err}")),
                    )
                })
                .when(*finished && !restricted_mods.is_empty(), |this| {
                    let restricted_list = restricted_mods.clone();
                    let count = restricted_list.len();
                    let inst_dir_for_btn = instance_dir.clone();
                    this.child(
                        div()
                            .p(px(12.))
                            .rounded(px(12.))
                            .bg(colors.sidebar)
                            .border_1()
                            .border_color(colors.accent)
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                Icon::new(IconName::CircleAlert)
                                                    .xsmall()
                                                    .text_color(colors.beak),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(colors.text)
                                                    .child(format!(
                                                        "有 {count} 个受限 Mod 需手动下载补齐"
                                                    )),
                                            ),
                                    )
                                    .when_some(inst_dir_for_btn, |el, dir| {
                                        el.child(
                                            div()
                                                .id("dl-open-instance-dir-btn")
                                                .px(px(9.))
                                                .py(px(4.))
                                                .rounded(px(7.))
                                                .bg(colors.card)
                                                .border_1()
                                                .border_color(colors.border)
                                                .text_size(px(11.))
                                                .text_color(colors.text)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.card_hover))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_path_in_explorer(&dir, cx);
                                                }))
                                                .child("打开实例目录"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(colors.muted)
                                    .child("其余 Mod 与配置已全部导入完成。以下项目因作者限制第三方自动分发，请点击打开下载页后放入对应文件夹："),
                            )
                            .child(
                                div().max_h(px(210.)).overflow_hidden().child(
                                    isolated_scroll_y(
                                        "restricted-mods-scroll",
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(6.))
                                            .pr(px(4.))
                                            .children(restricted_list.into_iter().enumerate().map(
                                                |(idx, item)| {
                                                    let url = item.download_page_url.clone();
                                                    let target_dir = item.target_dir.clone();
                                                    let subdir_badge = format!("{}/", item.subdir);
                                                    div()
                                                        .p(px(9.))
                                                        .rounded(px(9.))
                                                        .bg(colors.card)
                                                        .border_1()
                                                        .border_color(colors.border)
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap(px(8.))
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w(px(0.))
                                                                .flex()
                                                                .flex_col()
                                                                .gap(px(2.))
                                                                .child(
                                                                    div()
                                                                        .flex()
                                                                        .flex_row()
                                                                        .items_center()
                                                                        .gap(px(6.))
                                                                        .child(
                                                                            div()
                                                                                .text_size(px(12.))
                                                                                .font_weight(
                                                                                    FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(
                                                                                    colors.text,
                                                                                )
                                                                                .truncate()
                                                                                .child(
                                                                                    item.mod_name,
                                                                                ),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .flex_shrink_0()
                                                                                .px(px(5.))
                                                                                .py(px(1.))
                                                                                .rounded(px(5.))
                                                                                .bg(colors.sidebar)
                                                                                .text_size(px(10.))
                                                                                .text_color(
                                                                                    colors.muted,
                                                                                )
                                                                                .child(
                                                                                    subdir_badge,
                                                                                ),
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(px(11.))
                                                                        .text_color(colors.muted)
                                                                        .truncate()
                                                                        .child(format!(
                                                                            "{} · {}",
                                                                            item.file_name,
                                                                            item.reason
                                                                        )),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .flex()
                                                                .flex_row()
                                                                .items_center()
                                                                .gap(px(6.))
                                                                .child(
                                                                    div()
                                                                        .id((
                                                                            "restricted-mod-open-url",
                                                                            idx,
                                                                        ))
                                                                        .px(px(9.))
                                                                        .py(px(4.))
                                                                        .rounded(px(7.))
                                                                        .bg(colors.accent)
                                                                        .text_size(px(11.))
                                                                        .font_weight(
                                                                            FontWeight::BOLD,
                                                                        )
                                                                        .text_color(
                                                                            colors.accent_fg,
                                                                        )
                                                                        .cursor_pointer()
                                                                        .hover(|s| {
                                                                            s.bg(
                                                                                colors.accent_hover,
                                                                            )
                                                                        })
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                this.open_external_url(
                                                                                    &url, cx,
                                                                                );
                                                                            },
                                                                        ))
                                                                        .child("打开下载页"),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .id((
                                                                            "restricted-mod-open-dir",
                                                                            idx,
                                                                        ))
                                                                        .px(px(9.))
                                                                        .py(px(4.))
                                                                        .rounded(px(7.))
                                                                        .bg(colors.sidebar)
                                                                        .border_1()
                                                                        .border_color(colors.border)
                                                                        .text_size(px(11.))
                                                                        .text_color(colors.text)
                                                                        .cursor_pointer()
                                                                        .hover(|s| {
                                                                            s.bg(colors.card_hover)
                                                                        })
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                let _ = std::fs::create_dir_all(&target_dir);
                                                                                this.open_path_in_explorer(
                                                                                    &target_dir,
                                                                                    cx,
                                                                                );
                                                                            },
                                                                        ))
                                                                        .child("打开目标文件夹"),
                                                                ),
                                                        )
                                                },
                                            )),
                                    ),
                                ),
                            ),
                    )
                })
                .when(*finished && !import_warnings.is_empty() && restricted_mods.is_empty(), |this| {
                    let warns = import_warnings.clone();
                    this.child(
                        div()
                            .p(px(10.))
                            .rounded(px(10.))
                            .bg(colors.sidebar)
                            .border_1()
                            .border_color(colors.border)
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .children(warns.into_iter().map(|w| {
                                div()
                                    .text_size(px(11.5))
                                    .text_color(colors.muted)
                                    .child(format!("• {w}"))
                            })),
                    )
                })
                .child(
                    div()
                        .pt(px(8.))
                        .border_t_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(10.))
                        .when(is_active, |this| {
                            let is_paused = *paused;
                            this.child(
                                div()
                                    .id("dl-toggle-pause")
                                    .px(px(15.))
                                    .py(px(8.))
                                    .rounded(px(10.))
                                    .bg(if is_paused {
                                        colors.accent
                                    } else {
                                        colors.sidebar
                                    })
                                    .border_1()
                                    .border_color(if is_paused {
                                        colors.accent
                                    } else {
                                        colors.border
                                    })
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(if is_paused {
                                        colors.accent_fg
                                    } else {
                                        colors.text
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_pause_download(cx);
                                    }))
                                    .child(if is_paused {
                                        "继续下载"
                                    } else {
                                        "暂停下载"
                                    }),
                            )
                            .child(
                                div()
                                    .id("dl-cancel-btn")
                                    .px(px(15.))
                                    .py(px(8.))
                                    .rounded(px(10.))
                                    .bg(colors.sidebar)
                                    .border_1()
                                    .border_color(colors.wattle)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.wattle)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_download(cx);
                                    }))
                                    .child("取消下载"),
                            )
                        })
                        .when(*finished, |this| {
                            this.child(
                                div()
                                    .id("dl-done-back-list")
                                    .px(px(14.))
                                    .py(px(8.))
                                    .rounded(px(10.))
                                    .bg(colors.sidebar)
                                    .border_1()
                                    .border_color(colors.border)
                                    .text_size(px(12.5))
                                    .text_color(colors.text)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.download_core_step =
                                            DownloadCoreStep::SelectVersion;
                                        cx.notify();
                                    }))
                                    .child("继续下载其他版本"),
                            )
                            .child(
                                div()
                                    .id("dl-done-go-home")
                                    .px(px(16.))
                                    .py(px(8.))
                                    .rounded(px(10.))
                                    .bg(colors.accent)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.accent_fg)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.accent_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.download_core_step =
                                            DownloadCoreStep::SelectVersion;
                                        this.switch_route(AppRoute::Home, cx);
                                    }))
                                    .child("前往主页启动"),
                            )
                        })
                        .when(*cancelled || error.is_some(), |this| {
                            this.child(
                                div()
                                    .id("dl-err-back-list")
                                    .px(px(15.))
                                    .py(px(8.))
                                    .rounded(px(10.))
                                    .bg(colors.accent)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.accent_fg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.download_core_step =
                                            DownloadCoreStep::SelectVersion;
                                        cx.notify();
                                    }))
                                    .child("返回版本列表"),
                            )
                        }),
                ),
        )
        .into_any_element()
}

// ============================================================================
// 二、模组下载（统一视图：Modrinth / CurseForge 仅作为数据源切换）
// ============================================================================

/// 触底加载更多回调类型别名（避免结构体字段触发 `clippy::type_complexity`）。
type ReachBottomHandler = Box<dyn Fn(&mut App) + 'static>;

/// 统一资源列表卡片视图模型（供 Modrinth 模组/整合包/资源包/光影包与 CurseForge 模组共用）。
struct UnifiedHitCard {
    card_id: SharedString,
    icon_url: Option<String>,
    title: String,
    meta_line: String,
    summary: String,
    action_label: &'static str,
    on_open: ClickHandler,
}

/// 统一资源列表面板视图模型。
struct UnifiedHitsPanelModel {
    scroll_id: &'static str,
    scroll_reset_epoch: u64,
    skeleton_prefix: &'static str,
    footer_btn_id: &'static str,
    /// 可选阻塞提示（例如 CurseForge 尚未配置内置 API Key）。
    notice: Option<(&'static str, &'static str)>,
    loading: bool,
    error: Option<String>,
    empty_hint: &'static str,
    items: Vec<UnifiedHitCard>,
    total_hits: usize,
    loading_more: bool,
    exhausted: bool,
    on_reach_bottom: ReachBottomHandler,
    on_load_more: ClickHandler,
}

/// 统一项目详情页 Loader 分组标签模型。
struct UnifiedLoaderTab {
    id: SharedString,
    label: String,
    active: bool,
    on_click: ClickHandler,
}

/// 统一项目详情页单条发布文件行模型。
struct UnifiedReleaseRow {
    row_id: SharedString,
    action_btn_id: SharedString,
    title: String,
    channel_label: SharedString,
    channel_bg: Hsla,
    channel_fg: Hsla,
    loader_badges: String,
    /// 可选前置数量轻量提示（例如 `"2 个必需前置"`）
    dep_hint: Option<String>,
    date_short: String,
    file_info: String,
    action_label: &'static str,
    on_action: ClickHandler,
}

/// 统一项目详情页单个可选前置模组卡片视图模型（Modrinth / CurseForge 共用）。
struct UnifiedDependencyChip {
    id: SharedString,
    icon_url: Option<String>,
    name: String,
    zh_name: Option<String>,
    required: bool,
    selected: bool,
    on_toggle: ClickHandler,
}

/// 统一项目详情页前置模组选择栏视图模型。
struct UnifiedDependenciesSection {
    loading_meta: bool,
    selected_count: usize,
    has_required: bool,
    items: Vec<UnifiedDependencyChip>,
    on_select_required: ClickHandler,
    on_clear_all: ClickHandler,
}

/// 统一项目详情页按 Minecraft 版本折叠的分组模型。
struct UnifiedMcGroup {
    group_key: SharedString,
    title: String,
    is_expanded: bool,
    is_pref: bool,
    count_label: String,
    latest_date: String,
    on_toggle: ClickHandler,
    items: Vec<UnifiedReleaseRow>,
}

/// 统一项目独立详情页视图模型（Modrinth 全品类与 CurseForge 模组共用同一套渲染界面）。
struct UnifiedProjectDetailModel {
    scroll_id: &'static str,
    back_btn_id: &'static str,
    back_label: String,
    on_back: ClickHandler,
    icon_url: Option<String>,
    title: String,
    mcmod_zh_name: Option<String>,
    meta_line: String,
    mcmod_link: Option<(&'static str, String)>,
    desc_scroll_id: SharedString,
    description: String,
    loader_tabs: Vec<UnifiedLoaderTab>,
    summary_count_text: Option<String>,
    reload_action: Option<(&'static str, ClickHandler)>,
    /// 模组前置依赖可选展示栏（当前加载器存在前置时展示；非模组品类为 `None`）
    dependencies: Option<UnifiedDependenciesSection>,
    loading: bool,
    loading_text: &'static str,
    error: Option<(String, &'static str, ClickHandler)>,
    loading_more: bool,
    loading_more_empty_text: String,
    loading_more_banner_text: String,
    empty_text: &'static str,
    mc_groups: Vec<UnifiedMcGroup>,
}

fn render_mods_tab(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let mod_source = app.state.mod_download_source;
    let active_detail = match mod_source {
        ModDownloadSource::CurseForge if app.state.curseforge_mod_detail.is_some() => {
            build_curseforge_detail_model(app, cx)
        }
        _ if app.state.modrinth_project_detail.is_some() => build_modrinth_detail_model(app, cx),
        _ => None,
    };
    if let Some(detail_vm) = active_detail {
        return render_project_detail(app, detail_vm, window, cx);
    }

    let colors = app.state.colors();
    let reduce_motion = app.state.config.reduce_motion;
    let active_loader = app.state.modrinth_filter_loader;
    let source_idx: usize = match mod_source {
        ModDownloadSource::Modrinth => 0,
        ModDownloadSource::CurseForge => 1,
    };
    let source_items = [
        (
            "mod-src-modrinth",
            "Modrinth",
            76.0,
            ModDownloadSource::Modrinth,
        ),
        (
            "mod-src-curseforge",
            "CurseForge",
            84.0,
            ModDownloadSource::CurseForge,
        ),
    ]
    .into_iter()
    .map(|(id, label, width_px, target)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |this, _, _, cx| {
            this.switch_mod_download_source(target, cx);
        })),
    })
    .collect();
    let source_switcher = sliding_segmented_bar(
        "mod-source-seg",
        source_idx,
        source_items,
        SegmentedStyle {
            pad_px: 2.0,
            gap_px: 2.0,
            item_height_px: 24.0,
            text_size_px: 11.5,
            outer_radius_px: 8.5,
            pill_radius_px: 6.5,
            track_bg: colors.sidebar,
            border_color: colors.border,
            pill_bg: colors.accent,
            active_text: colors.accent_fg,
            inactive_text: colors.muted,
            hover_text: colors.text,
        },
        window,
        cx,
    );

    let loader_options: [(&'static str, Option<LoaderKind>, &'static str, f32); 5] = [
        ("mod-loader-all", None, "全部", 44.0),
        (
            "mod-loader-fabric",
            Some(LoaderKind::Fabric),
            "Fabric",
            56.0,
        ),
        ("mod-loader-quilt", Some(LoaderKind::Quilt), "Quilt", 50.0),
        (
            "mod-loader-neoforge",
            Some(LoaderKind::NeoForge),
            "NeoForge",
            74.0,
        ),
        ("mod-loader-forge", Some(LoaderKind::Forge), "Forge", 52.0),
    ];
    let active_loader_idx = loader_options
        .iter()
        .position(|(_, kind, _, _)| *kind == active_loader)
        .unwrap_or(0);
    let loader_items = loader_options
        .into_iter()
        .map(|(id, kind, label, width_px)| SegmentedItem {
            id,
            label,
            width_px,
            on_click: Box::new(cx.listener(move |this, _, _, cx| {
                this.state.modrinth_filter_loader = kind;
                match this.state.mod_download_source {
                    ModDownloadSource::Modrinth => {
                        this.search_modrinth_current(ModrinthProjectType::Mod, cx);
                    }
                    ModDownloadSource::CurseForge => {
                        this.search_curseforge_current(cx);
                    }
                }
            })),
        })
        .collect();
    let loader_switcher = sliding_segmented_bar(
        "dl-mod-loader-seg",
        active_loader_idx,
        loader_items,
        SegmentedStyle {
            pad_px: 2.0,
            gap_px: 2.0,
            item_height_px: 24.0,
            text_size_px: 11.5,
            outer_radius_px: 8.5,
            pill_radius_px: 6.5,
            track_bg: colors.sidebar,
            border_color: colors.border,
            pill_bg: colors.accent,
            active_text: colors.accent_fg,
            inactive_text: colors.muted,
            hover_text: colors.text,
        },
        window,
        cx,
    );

    // 同一模组列表页面按来源适配数据，避免把 Modrinth / CurseForge 拆成两套重复页面
    let hits_model = match mod_source {
        ModDownloadSource::Modrinth => {
            build_modrinth_hits_panel_model(app, ModrinthProjectType::Mod, cx)
        }
        ModDownloadSource::CurseForge => build_curseforge_hits_panel_model(app, cx),
    };

    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .px(px(12.))
                .py(px(8.))
                .rounded(px(11.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        // Modrinth / CurseForge 双源弹性滑动切换器（同一页面原地切换数据源）
                        .child(source_switcher)
                        // 加载器筛选弹性滑动条
                        .child(loader_switcher),
                )
                .child(render_mc_version_select(app)),
        )
        .child(
            div()
                .flex_shrink_0()
                .px(px(4.))
                .py(px(2.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div().flex_1().child(
                        Input::new(match mod_source {
                            ModDownloadSource::Modrinth => &app.modrinth_search_input,
                            ModDownloadSource::CurseForge => &app.curseforge_search_input,
                        })
                        .h(px(32.))
                        .text_size(px(12.5)),
                    ),
                )
                .child(
                    div()
                        .id("mod-search-submit-btn")
                        .flex_shrink_0()
                        .px(px(14.))
                        .py(px(6.))
                        .rounded(px(9.))
                        .bg(colors.accent)
                        .text_color(colors.accent_fg)
                        .text_size(px(12.))
                        .font_weight(FontWeight::BOLD)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.accent_hover))
                        .on_click(cx.listener(move |this, _, _, cx| match mod_source {
                            ModDownloadSource::Modrinth => {
                                this.search_modrinth_current(ModrinthProjectType::Mod, cx);
                            }
                            ModDownloadSource::CurseForge => {
                                this.search_curseforge_current(cx);
                            }
                        }))
                        .child(match mod_source {
                            ModDownloadSource::Modrinth => "搜索 Modrinth",
                            ModDownloadSource::CurseForge => "搜索 CurseForge",
                        }),
                ),
        )
        // 仅对下方模组结果列表区应用轻量淡入过渡，顶部工具栏与滑块始终稳固不动
        .child(page_enter(
            ("mod-source-list-transition", source_idx),
            px(0.),
            px(5.),
            reduce_motion,
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(render_project_hits_panel(app, hits_model)),
        ))
        .into_any_element()
}

/// 将 Modrinth 检索状态映射为统一列表视图模型。
fn build_modrinth_hits_panel_model(
    app: &HatchyApp,
    project_type: ModrinthProjectType,
    cx: &mut Context<HatchyApp>,
) -> UnifiedHitsPanelModel {
    let hits = match project_type {
        ModrinthProjectType::Mod => &app.state.modrinth_mod_hits,
        ModrinthProjectType::Modpack => &app.state.modrinth_pack_hits,
        ModrinthProjectType::ResourcePack => &app.state.modrinth_rp_hits,
        ModrinthProjectType::Shader => &app.state.modrinth_shader_hits,
    };
    let scroll_id = match project_type {
        ModrinthProjectType::Mod => "modrinth-mods-scroll",
        ModrinthProjectType::Modpack => "modrinth-packs-scroll",
        ModrinthProjectType::ResourcePack => "modrinth-rps-scroll",
        ModrinthProjectType::Shader => "modrinth-shaders-scroll",
    };
    let footer_btn_id = match project_type {
        ModrinthProjectType::Mod => "modrinth-mod-load-more",
        ModrinthProjectType::Modpack => "modrinth-pack-load-more",
        ModrinthProjectType::ResourcePack => "modrinth-rp-load-more",
        ModrinthProjectType::Shader => "modrinth-shader-load-more",
    };
    let action_label = match project_type {
        ModrinthProjectType::Mod => "查看模组 ›",
        ModrinthProjectType::Modpack => "查看整合包 ›",
        ModrinthProjectType::ResourcePack => "查看资源包 ›",
        ModrinthProjectType::Shader => "查看光影 ›",
    };
    let page = app.state.modrinth_page(project_type).clone();
    let entity = cx.entity().clone();

    let items = hits
        .iter()
        .enumerate()
        .map(|(idx, hit)| {
            let hit_open = hit.clone();
            let author = if hit.author.is_empty() {
                "Modrinth".to_string()
            } else {
                hit.author.clone()
            };
            UnifiedHitCard {
                card_id: SharedString::from(format!("mr-hit-{project_type:?}-{idx}")),
                icon_url: hit.icon_url.clone(),
                title: hit.title.clone(),
                meta_line: format!("by {author} · {} 下载", format_downloads(hit.downloads)),
                summary: collapse_single_line(&hit.description),
                action_label,
                on_open: Box::new(cx.listener(move |this, _, _, cx| {
                    this.open_modrinth_project_detail(hit_open.clone(), project_type, cx);
                })),
            }
        })
        .collect();

    UnifiedHitsPanelModel {
        scroll_id,
        scroll_reset_epoch: page.scroll_reset_epoch,
        skeleton_prefix: "mr-skel",
        footer_btn_id,
        notice: None,
        loading: app.state.modrinth_loading,
        error: app
            .state
            .modrinth_error
            .as_ref()
            .map(|err| format!("Modrinth 检索失败：{err}")),
        empty_hint: "输入关键词并点击搜索，或点击搜索浏览 Modrinth 热门资源",
        items,
        total_hits: page.total_hits,
        loading_more: page.loading_more,
        exhausted: page.exhausted,
        on_reach_bottom: Box::new(move |cx| {
            entity.update(cx, |this, cx| {
                this.load_more_modrinth(project_type, cx);
            });
        }),
        on_load_more: Box::new(cx.listener(move |this, _, _, cx| {
            this.load_more_modrinth(project_type, cx);
        })),
    }
}

/// 将 CurseForge 模组检索状态映射为统一列表视图模型。
fn build_curseforge_hits_panel_model(
    app: &HatchyApp,
    cx: &mut Context<HatchyApp>,
) -> UnifiedHitsPanelModel {
    let has_key = builtin_curseforge_api_key().is_some();
    let page = app.state.curseforge_mod_page.clone();
    let entity = cx.entity().clone();

    let items = if has_key {
        app.state
            .curseforge_mod_hits
            .iter()
            .enumerate()
            .map(|(idx, hit)| {
                let hit_open = hit.clone();
                UnifiedHitCard {
                    card_id: SharedString::from(format!("cf-hit-{idx}")),
                    icon_url: hit.icon_url.clone(),
                    title: hit.name.clone(),
                    meta_line: format!(
                        "by {} · {} 下载",
                        hit.author,
                        format_downloads(hit.download_count)
                    ),
                    summary: collapse_single_line(&hit.summary),
                    action_label: "查看模组 ›",
                    on_open: Box::new(cx.listener(move |this, _, _, cx| {
                        this.open_curseforge_mod_detail(hit_open.clone(), cx);
                    })),
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    UnifiedHitsPanelModel {
        scroll_id: "curseforge-mods-scroll",
        scroll_reset_epoch: page.scroll_reset_epoch,
        skeleton_prefix: "cf-skel",
        footer_btn_id: "cf-load-more-btn",
        notice: (!has_key).then_some((
            "当前构建未内置 CurseForge API Key",
            "请在本地 .cargo/config.toml 或构建环境中配置 HATCHY_CURSEFORGE_API_KEY 后重新编译",
        )),
        loading: app.state.curseforge_loading,
        error: app
            .state
            .curseforge_error
            .as_ref()
            .map(|err| format!("CurseForge 检索失败：{err}")),
        empty_hint: "点击「搜索 CurseForge」浏览热门模组或输入关键词搜索",
        items,
        total_hits: page.total_hits,
        loading_more: page.loading_more,
        exhausted: page.exhausted,
        on_reach_bottom: Box::new(move |cx| {
            entity.update(cx, |this, cx| {
                this.load_more_curseforge(cx);
            });
        }),
        on_load_more: Box::new(cx.listener(|this, _, _, cx| {
            this.load_more_curseforge(cx);
        })),
    }
}

/// 渲染通用资源检索结果列表面板（Modrinth 全品类与 CurseForge 模组共享同一套列表 UI）。
fn render_project_hits_panel(app: &HatchyApp, model: UnifiedHitsPanelModel) -> AnyElement {
    let colors = app.state.colors();
    let reduce_motion = app.state.config.reduce_motion;

    div()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .p(px(10.))
        .rounded(px(14.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(if let Some((title, subtitle)) = model.notice {
            div()
                .w_full()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.text)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .child(subtitle),
                )
                .into_any_element()
        } else {
            let loaded_len = model.items.len();
            let on_reach_bottom = model.on_reach_bottom;
            isolated_scroll_y_with_reach_bottom_and_reset(
                model.scroll_id,
                model.scroll_reset_epoch,
                move |cx| on_reach_bottom(cx),
                if model.loading {
                    render_search_skeleton_list(model.skeleton_prefix, &colors, reduce_motion)
                } else if let Some(err) = model.error {
                    div()
                        .w_full()
                        .py(px(40.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.5))
                        .text_color(colors.wattle)
                        .child(err)
                        .into_any_element()
                } else if model.items.is_empty() {
                    div()
                        .w_full()
                        .py(px(40.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.))
                        .text_color(colors.muted)
                        .child(model.empty_hint)
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .children(model.items.into_iter().map(|item| {
                            div()
                                .id(item.card_id)
                                .w_full()
                                .p(px(12.))
                                .rounded(px(11.))
                                .bg(colors.sidebar)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(item.on_open)
                                .child(render_remote_mod_icon(
                                    app,
                                    item.icon_url.as_deref(),
                                    42.0,
                                    10.0,
                                ))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_baseline()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .text_size(px(13.5))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(colors.text)
                                                        .truncate()
                                                        .child(item.title),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_size(px(11.))
                                                        .text_color(colors.muted)
                                                        .child(item.meta_line),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .min_w(px(0.))
                                                .text_size(px(11.5))
                                                .text_color(colors.muted)
                                                .truncate()
                                                .child(item.summary),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(12.))
                                        .py(px(6.))
                                        .rounded(px(9.))
                                        .bg(colors.accent_soft)
                                        .text_color(colors.text)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::BOLD)
                                        .hover(|s| {
                                            s.bg(colors.accent_hover).text_color(colors.accent_fg)
                                        })
                                        .child(item.action_label),
                                )
                        }))
                        .child(render_search_pagination_footer(
                            model.footer_btn_id,
                            loaded_len,
                            model.total_hits,
                            model.loading_more,
                            model.exhausted,
                            colors,
                            model.on_load_more,
                        ))
                        .into_any_element()
                },
            )
            .into_any_element()
        })
        .into_any_element()
}

/// 将 CurseForge 模组详情状态映射为统一项目详情视图模型。
fn build_curseforge_detail_model(
    app: &HatchyApp,
    cx: &mut Context<HatchyApp>,
) -> Option<UnifiedProjectDetailModel> {
    let detail = app.state.curseforge_mod_detail.clone()?;
    let colors = app.state.colors();
    let title_for_dl = detail.hit.name.clone();
    let loader_groups = collect_curseforge_loader_groups(&detail.files, &detail.hit.loaders);
    let selected_group = detail.selected_loader_group.clone();
    let preferred_mc = detail.preferred_mc_version.clone();
    let expanded_groups = detail.expanded_mc_groups.clone();

    let loader_files: Vec<CurseForgeFile> = detail
        .files
        .iter()
        .filter(|f| {
            if selected_group == "all" {
                true
            } else {
                f.loaders()
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(&selected_group))
            }
        })
        .cloned()
        .collect();
    let total_file_count = loader_files.len();
    let grouped = group_items_by_mc(&loader_files, preferred_mc.as_deref(), |f| f.mc_versions());
    let mc_group_count = grouped.len();
    let is_loading_all_files = detail.loading_all_files;
    let fetched_all_count = detail.files.len();
    let expected_all_count = detail.total_files_count.max(fetched_all_count);

    let mcmod_entry = app
        .state
        .mcmod_db
        .as_deref()
        .and_then(|db| db.lookup_curseforge_mod(&detail.hit.slug, &detail.hit.name));
    let mcmod_link = mcmod_entry.map(|e| ("cf-detail-mcmod-btn", e.page_url()));
    let mcmod_zh_name = mcmod_entry
        .and_then(|e| e.localized_zh_name())
        .map(str::to_string);

    let loader_tabs = loader_groups
        .into_iter()
        .enumerate()
        .map(|(idx, (slug, label, count))| {
            let active = selected_group.eq_ignore_ascii_case(&slug);
            let badge_text = if count > 0 || !is_loading_all_files || slug == "all" {
                format!("{label} ({count})")
            } else {
                label
            };
            UnifiedLoaderTab {
                id: SharedString::from(format!("cf-detail-loader-tab-{idx}")),
                label: badge_text,
                active,
                on_click: Box::new(cx.listener(move |this, _, _, cx| {
                    this.select_curseforge_loader_group(slug.clone(), cx);
                })),
            }
        })
        .collect();

    let cf_mod_id = detail.hit.id;
    let target_loader_for_download = if selected_group == "all" {
        None
    } else {
        let kind = LoaderKind::from_slug(&selected_group);
        (kind != LoaderKind::Vanilla).then_some(kind)
    };

    // 汇总当前加载器分组下的全部前置依赖（必需优先，可选按需勾选）
    let mut dep_required_map: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();
    for f in &loader_files {
        for dep in &f.dependencies {
            if dep.mod_id == 0 || dep.mod_id == cf_mod_id {
                continue;
            }
            if !dep.is_required() && !dep.is_optional() {
                continue;
            }
            let entry = dep_required_map
                .entry(dep.mod_id.to_string())
                .or_insert(false);
            if dep.is_required() {
                *entry = true;
            }
        }
    }
    let dependencies = build_dependencies_section(
        app,
        ModDownloadSource::CurseForge,
        dep_required_map,
        &detail.dep_meta,
        &detail.selected_dep_ids,
        detail.dep_meta_loading,
        cx,
    );

    let mc_groups = grouped
        .into_iter()
        .map(|(mc_ver, group_files)| {
            let is_expanded = expanded_groups.contains(&mc_ver);
            let is_pref = preferred_mc
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(&mc_ver));
            let group_title = if mc_ver == UNKNOWN_MC_VERSION_GROUP {
                mc_ver.clone()
            } else {
                format!("Minecraft {mc_ver}")
            };
            let latest_date = group_files
                .first()
                .and_then(|f| f.file_date.get(..10))
                .unwrap_or("")
                .to_string();
            let count_label = format!("{} 个文件", group_files.len());
            // 使用「模组 ID + MC 版本」作为稳定语义键，避免后续批次重排插队时动效与展开状态串台
            let group_key = format!("cf-{cf_mod_id}-{mc_ver}");
            let mc_ver_toggle = mc_ver.clone();

            let items = group_files
                .into_iter()
                .map(|file| {
                    let row_id = SharedString::from(format!("{group_key}-row-{}", file.id));
                    let action_btn_id = SharedString::from(format!("{group_key}-dl-{}", file.id));
                    let (channel_bg, channel_fg) = match file.release_type {
                        1 => (colors.mint_soft, colors.mint),
                        2 => (colors.accent_soft, colors.beak),
                        _ => (colors.sidebar, colors.wattle),
                    };
                    let loader_badges = file
                        .loaders()
                        .iter()
                        .map(|l| display_loader_slug(l))
                        .collect::<Vec<_>>()
                        .join(" / ");
                    let req_dep_count = file
                        .dependencies
                        .iter()
                        .filter(|d| d.mod_id != cf_mod_id && d.is_required())
                        .count();
                    let opt_dep_count = file
                        .dependencies
                        .iter()
                        .filter(|d| d.mod_id != cf_mod_id && d.is_optional())
                        .count();
                    let dep_hint = format_release_dep_hint(req_dep_count, opt_dep_count);
                    let date_short = file.file_date.get(..10).unwrap_or("").to_string();
                    let file_info = format!(
                        "{} ({})",
                        file.file_name,
                        format_size_bytes(file.file_length)
                    );
                    let channel_label = SharedString::from(file.release_type_label());
                    let title = file.display_name.clone();
                    let title_dl = title_for_dl.clone();
                    let group_mc_dl = mc_ver.clone();
                    UnifiedReleaseRow {
                        row_id,
                        action_btn_id,
                        title,
                        channel_label,
                        channel_bg,
                        channel_fg,
                        loader_badges,
                        dep_hint,
                        date_short,
                        file_info,
                        action_label: "下载",
                        on_action: Box::new(cx.listener(move |this, _, _, cx| {
                            this.browse_download_curseforge_file(
                                file.clone(),
                                title_dl.clone(),
                                target_loader_for_download,
                                Some(group_mc_dl.clone()),
                                cx,
                            );
                        })),
                    }
                })
                .collect();

            UnifiedMcGroup {
                group_key: SharedString::from(group_key),
                title: group_title,
                is_expanded,
                is_pref,
                count_label,
                latest_date,
                on_toggle: Box::new(cx.listener(move |this, _, _, cx| {
                    this.toggle_curseforge_mc_group(mc_ver_toggle.clone(), cx);
                })),
                items,
            }
        })
        .collect();

    Some(UnifiedProjectDetailModel {
        scroll_id: "cf-detail-files-scroll",
        back_btn_id: "cf-detail-back",
        back_label: "返回模组列表".to_string(),
        on_back: Box::new(cx.listener(|this, _, _, cx| {
            this.close_curseforge_mod_detail(cx);
        })),
        icon_url: detail.hit.icon_url.clone(),
        title: detail.hit.name,
        mcmod_zh_name,
        meta_line: format!(
            "by {} · {} 下载 · CurseForge",
            detail.hit.author,
            format_downloads(detail.hit.download_count)
        ),
        mcmod_link,
        desc_scroll_id: SharedString::from(format!("cf-detail-desc-{}", detail.hit.id)),
        description: detail.hit.summary,
        loader_tabs,
        summary_count_text: (!detail.loading && total_file_count > 0)
            .then(|| format!("{mc_group_count} 个版本 · {total_file_count} 个文件")),
        reload_action: Some((
            "cf-detail-reload",
            Box::new(cx.listener(|this, _, _, cx| {
                this.reload_curseforge_mod_detail(cx);
            })),
        )),
        dependencies,
        loading: detail.loading,
        loading_text: "正在拉取 CurseForge 发布文件列表...",
        error: detail.error.map(|err| {
            (
                format!("拉取文件列表失败：{err}"),
                "cf-detail-retry",
                Box::new(cx.listener(|this, _, _, cx| {
                    this.reload_curseforge_mod_detail(cx);
                })) as ClickHandler,
            )
        }),
        loading_more: is_loading_all_files,
        loading_more_empty_text: format!(
            "正在拉取该模组的全部历史版本（已加载 {fetched_all_count} / {expected_all_count}）..."
        ),
        loading_more_banner_text: format!(
            "正在后台继续拉取全部历史版本（已加载 {fetched_all_count} / {expected_all_count} 个文件）..."
        ),
        empty_text: "当前加载器分组下暂无可下载文件",
        mc_groups,
    })
}

/// 将 Modrinth 项目详情状态映射为统一项目详情视图模型（支持模组、整合包、资源包、光影包）。
fn build_modrinth_detail_model(
    app: &HatchyApp,
    cx: &mut Context<HatchyApp>,
) -> Option<UnifiedProjectDetailModel> {
    let detail = app.state.modrinth_project_detail.clone()?;
    let colors = app.state.colors();
    let project_type = detail.project_type;
    let kind_zh = project_type.display_zh();
    let is_mod = project_type == ModrinthProjectType::Mod;
    let show_loader_groups = matches!(
        project_type,
        ModrinthProjectType::Mod | ModrinthProjectType::Modpack
    );

    let loader_groups = if show_loader_groups {
        collect_loader_groups(&detail.versions)
    } else {
        vec![(
            "all".to_string(),
            "全部版本".to_string(),
            detail.versions.len(),
        )]
    };
    let selected_group = if show_loader_groups {
        detail.selected_loader_group.clone()
    } else {
        "all".to_string()
    };
    let preferred_mc = detail.preferred_mc_version.clone();
    let expanded_groups = detail.expanded_mc_groups.clone();

    let loader_releases: Vec<ModrinthVersion> = detail
        .versions
        .iter()
        .filter(|v| {
            if selected_group == "all" {
                true
            } else {
                v.loaders
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(&selected_group))
            }
        })
        .cloned()
        .collect();
    let total_release_count = loader_releases.len();
    let grouped = group_items_by_mc(&loader_releases, preferred_mc.as_deref(), |v| {
        v.game_versions.clone()
    });
    let mc_group_count = grouped.len();
    let is_loading_more = detail.loading_more_versions;
    let loaded_batches = detail.loaded_batches;
    let total_batches = detail.total_batches.max(loaded_batches);

    let target_loader_for_download = if selected_group == "all" {
        None
    } else {
        let kind = LoaderKind::from_slug(&selected_group);
        (kind != LoaderKind::Vanilla).then_some(kind)
    };

    let project_id_retry = detail.hit.project_id.clone();
    let project_title_for_dl = detail.hit.title.clone();
    let author = if detail.hit.author.is_empty() {
        "Modrinth".to_string()
    } else {
        detail.hit.author.clone()
    };

    let mcmod_entry = app
        .state
        .mcmod_db
        .as_deref()
        .and_then(|db| match project_type {
            ModrinthProjectType::Mod => db.lookup_modrinth_mod(&detail.hit.slug, &detail.hit.title),
            ModrinthProjectType::Modpack => {
                db.lookup_modrinth_modpack(&detail.hit.slug, &detail.hit.title)
            }
            ModrinthProjectType::ResourcePack | ModrinthProjectType::Shader => None,
        });
    let mcmod_link = mcmod_entry.map(|e| ("mr-detail-mcmod-btn", e.page_url()));
    let mcmod_zh_name = mcmod_entry
        .and_then(|e| e.localized_zh_name())
        .map(str::to_string);

    let loader_tabs = loader_groups
        .into_iter()
        .enumerate()
        .map(|(idx, (slug, label, count))| {
            let active = selected_group.eq_ignore_ascii_case(&slug);
            UnifiedLoaderTab {
                id: SharedString::from(format!("mod-detail-loader-tab-{idx}")),
                label: format!("{label} ({count})"),
                active,
                on_click: Box::new(cx.listener(move |this, _, _, cx| {
                    this.select_modrinth_loader_group(slug.clone(), cx);
                })),
            }
        })
        .collect();

    let mr_project_id = detail.hit.project_id.clone();
    let action_label = match project_type {
        ModrinthProjectType::Modpack => "导入此版本",
        _ => "下载",
    };

    // 仅模组品类汇总当前加载器分组下声明的前置依赖（必需优先，可选按需勾选）
    let dependencies = if is_mod {
        let mut dep_required_map: std::collections::HashMap<String, bool> =
            std::collections::HashMap::new();
        for v in &loader_releases {
            for dep in &v.dependencies {
                let is_req = dep.dependency_type.eq_ignore_ascii_case("required");
                let is_opt = dep.dependency_type.eq_ignore_ascii_case("optional");
                if !is_req && !is_opt {
                    continue;
                }
                let Some(pid) = dep
                    .project_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != mr_project_id)
                else {
                    continue;
                };
                let entry = dep_required_map.entry(pid.to_string()).or_insert(false);
                if is_req {
                    *entry = true;
                }
            }
        }
        build_dependencies_section(
            app,
            ModDownloadSource::Modrinth,
            dep_required_map,
            &detail.dep_meta,
            &detail.selected_dep_ids,
            detail.dep_meta_loading,
            cx,
        )
    } else {
        None
    };

    let mc_groups = grouped
        .into_iter()
        .map(|(mc_ver, group_vers)| {
            let is_expanded = expanded_groups.contains(&mc_ver);
            let is_pref = preferred_mc
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(&mc_ver));
            let group_title = if mc_ver == UNKNOWN_MC_VERSION_GROUP {
                mc_ver.clone()
            } else {
                format!("Minecraft {mc_ver}")
            };
            let latest_date = group_vers
                .first()
                .and_then(|v| v.date_published.get(..10))
                .unwrap_or("")
                .to_string();
            let count_label = format!("{} 个版本", group_vers.len());
            // 使用「项目 ID + MC 版本」作为稳定语义键，避免重排时动效与展开状态串台
            let group_key = format!("mr-{mr_project_id}-{mc_ver}");
            let mc_ver_toggle = mc_ver.clone();

            let items = group_vers
                .into_iter()
                .map(|ver| {
                    let row_id = SharedString::from(format!("{group_key}-row-{}", ver.id));
                    let action_btn_id = SharedString::from(format!("{group_key}-dl-{}", ver.id));
                    let (channel_label, channel_bg, channel_fg) =
                        match ver.version_type.to_ascii_lowercase().as_str() {
                            "release" => ("Release", colors.mint_soft, colors.mint),
                            "beta" => ("Beta", colors.accent_soft, colors.beak),
                            "alpha" => ("Alpha", colors.sidebar, colors.wattle),
                            _ => ("Build", colors.sidebar, colors.muted),
                        };
                    let loader_badges = ver
                        .loaders
                        .iter()
                        .map(|l| display_loader_slug(l))
                        .collect::<Vec<_>>()
                        .join(" / ");
                    let dep_hint = if is_mod {
                        let req_cnt = ver
                            .dependencies
                            .iter()
                            .filter(|d| {
                                d.dependency_type.eq_ignore_ascii_case("required")
                                    && d.project_id.as_deref() != Some(mr_project_id.as_str())
                            })
                            .count();
                        let opt_cnt = ver
                            .dependencies
                            .iter()
                            .filter(|d| {
                                d.dependency_type.eq_ignore_ascii_case("optional")
                                    && d.project_id.as_deref() != Some(mr_project_id.as_str())
                            })
                            .count();
                        format_release_dep_hint(req_cnt, opt_cnt)
                    } else {
                        None
                    };
                    let file_info = ver
                        .primary_file()
                        .map(|f| format!("{} ({})", f.filename, format_size_bytes(f.size)))
                        .unwrap_or_else(|| "无主文件".to_string());
                    let date_short = ver.date_published.get(..10).unwrap_or("").to_string();
                    let title = ver.version_number.clone();
                    let title_for_dl = project_title_for_dl.clone();
                    let group_mc_dl = mc_ver.clone();

                    UnifiedReleaseRow {
                        row_id,
                        action_btn_id,
                        title,
                        channel_label: SharedString::from(channel_label),
                        channel_bg,
                        channel_fg,
                        loader_badges,
                        dep_hint,
                        date_short,
                        file_info,
                        action_label,
                        on_action: Box::new(cx.listener(
                            move |this, _, _, cx| match project_type {
                                ModrinthProjectType::Mod => {
                                    this.browse_download_modrinth_version(
                                        ver.clone(),
                                        title_for_dl.clone(),
                                        target_loader_for_download,
                                        Some(group_mc_dl.clone()),
                                        cx,
                                    );
                                }
                                ModrinthProjectType::Modpack => {
                                    this.install_modrinth_modpack_version(
                                        ver.clone(),
                                        title_for_dl.clone(),
                                        cx,
                                    );
                                }
                                ModrinthProjectType::ResourcePack | ModrinthProjectType::Shader => {
                                    this.browse_download_modrinth_asset_version(
                                        ver.clone(),
                                        title_for_dl.clone(),
                                        project_type,
                                        cx,
                                    );
                                }
                            },
                        )),
                    }
                })
                .collect();

            UnifiedMcGroup {
                group_key: SharedString::from(group_key),
                title: group_title,
                is_expanded,
                is_pref,
                count_label,
                latest_date,
                on_toggle: Box::new(cx.listener(move |this, _, _, cx| {
                    this.toggle_modrinth_mc_group(mc_ver_toggle.clone(), cx);
                })),
                items,
            }
        })
        .collect();

    let meta_line = if is_mod {
        format!(
            "by {author} · {} 下载 · Modrinth",
            format_downloads(detail.hit.downloads)
        )
    } else {
        format!(
            "by {author} · {} 下载",
            format_downloads(detail.hit.downloads)
        )
    };

    Some(UnifiedProjectDetailModel {
        scroll_id: "modrinth-detail-releases",
        back_btn_id: "mod-detail-back",
        back_label: format!("返回{kind_zh}列表"),
        on_back: Box::new(cx.listener(|this, _, _, cx| {
            this.close_modrinth_project_detail(cx);
        })),
        icon_url: detail.hit.icon_url.clone(),
        title: detail.hit.title,
        mcmod_zh_name,
        meta_line,
        mcmod_link,
        desc_scroll_id: SharedString::from(format!("mr-detail-desc-{}", detail.hit.project_id)),
        description: detail.hit.description,
        loader_tabs,
        summary_count_text: (!detail.loading && total_release_count > 0).then(|| {
            format!("按游戏版本分组 · {mc_group_count} 个版本 · {total_release_count} 个发布")
        }),
        reload_action: None,
        dependencies,
        loading: detail.loading,
        loading_text: "正在拉取该模组的全部 Release 发布版本...",
        error: detail.error.map(|err| {
            (
                format!("加载模组版本列表失败：{err}"),
                "mod-detail-retry",
                Box::new(cx.listener(move |this, _, _, cx| {
                    this.retry_modrinth_project_detail(project_id_retry.clone(), cx);
                })) as ClickHandler,
            )
        }),
        loading_more: is_loading_more,
        loading_more_empty_text: format!(
            "正在动态拉取其余游戏版本（{loaded_batches} / {total_batches} 批）..."
        ),
        loading_more_banner_text: "已显示最新拉取的版本，正在后台动态补齐其余历史版本..."
            .to_string(),
        empty_text: "当前 Loader 分组下暂无匹配发布版本",
        mc_groups,
    })
}

/// 格式化单条发布文件行上的前置数量小提示。
fn format_release_dep_hint(req_count: usize, opt_count: usize) -> Option<String> {
    match (req_count, opt_count) {
        (0, 0) => None,
        (r, 0) => Some(format!("{r} 个必需前置")),
        (0, o) => Some(format!("{o} 个可选前置")),
        (r, o) => Some(format!("{r} 必需 / {o} 可选前置")),
    }
}

/// 构造跨源统一的前置模组可选展示栏模型（Modrinth / CurseForge 共享）。
fn build_dependencies_section(
    app: &HatchyApp,
    source: ModDownloadSource,
    dep_required: std::collections::HashMap<String, bool>,
    dep_meta: &std::collections::HashMap<String, crate::state::DetailDependencyMeta>,
    selected_dep_ids: &std::collections::HashSet<String>,
    loading_meta: bool,
    cx: &mut Context<HatchyApp>,
) -> Option<UnifiedDependenciesSection> {
    if dep_required.is_empty() {
        return None;
    }

    struct DepEntry {
        dep_id: String,
        required: bool,
        name: String,
        zh_name: Option<String>,
        icon_url: Option<String>,
    }

    let mut entries: Vec<DepEntry> = dep_required
        .into_iter()
        .map(|(dep_id, required)| {
            let meta = dep_meta.get(&dep_id);
            let name = meta
                .map(|m| m.name.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| match source {
                    ModDownloadSource::Modrinth => format!("Modrinth #{dep_id}"),
                    ModDownloadSource::CurseForge => format!("CurseForge #{dep_id}"),
                });
            let icon_url = meta.and_then(|m| m.icon_url.clone());
            let zh_name = meta.and_then(|m| {
                let db = app.state.mcmod_db.as_deref()?;
                let entry = match source {
                    ModDownloadSource::Modrinth => db.lookup_modrinth_mod(&m.slug, &m.name),
                    ModDownloadSource::CurseForge => db.lookup_curseforge_mod(&m.slug, &m.name),
                };
                entry
                    .and_then(|e| e.localized_zh_name())
                    .map(str::to_string)
            });
            DepEntry {
                dep_id,
                required,
                name,
                zh_name,
                icon_url,
            }
        })
        .collect();

    // 必需前置排在前、可选前置排在后，同类按名称字母序稳定排序
    entries.sort_by(|a, b| {
        b.required
            .cmp(&a.required)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.dep_id.cmp(&b.dep_id))
    });

    let scope_ids: Vec<String> = entries.iter().map(|e| e.dep_id.clone()).collect();
    let required_ids: Vec<String> = entries
        .iter()
        .filter(|e| e.required)
        .map(|e| e.dep_id.clone())
        .collect();
    let has_required = !required_ids.is_empty();
    let selected_count = entries
        .iter()
        .filter(|e| selected_dep_ids.contains(&e.dep_id))
        .count();

    let src_tag = match source {
        ModDownloadSource::Modrinth => "mr",
        ModDownloadSource::CurseForge => "cf",
    };

    let items = entries
        .into_iter()
        .map(|entry| {
            let selected = selected_dep_ids.contains(&entry.dep_id);
            let toggle_id = entry.dep_id.clone();
            UnifiedDependencyChip {
                id: SharedString::from(format!("detail-dep-{src_tag}-{}", entry.dep_id)),
                icon_url: entry.icon_url,
                name: entry.name,
                zh_name: entry.zh_name,
                required: entry.required,
                selected,
                on_toggle: Box::new(cx.listener(move |this, _, _, cx| {
                    this.toggle_mod_detail_dep(source, toggle_id.clone(), cx);
                })),
            }
        })
        .collect();

    let scope_for_req = scope_ids.clone();
    let req_for_btn = required_ids;
    let scope_for_clear = scope_ids;

    Some(UnifiedDependenciesSection {
        loading_meta,
        selected_count,
        has_required,
        items,
        on_select_required: Box::new(cx.listener(move |this, _, _, cx| {
            this.set_mod_detail_deps_for_scope(
                source,
                scope_for_req.clone(),
                req_for_btn.clone(),
                cx,
            );
        })),
        on_clear_all: Box::new(cx.listener(move |this, _, _, cx| {
            this.set_mod_detail_deps_for_scope(source, scope_for_clear.clone(), Vec::new(), cx);
        })),
    })
}

/// 渲染模组详情页的统一「前置模组」可选展示栏（点击各前置卡片勾选是否随主模组递归下载）。
fn render_dependencies_section(app: &HatchyApp, section: UnifiedDependenciesSection) -> AnyElement {
    let colors = app.state.colors();
    let total_count = section.items.len();
    let summary_hint = if section.selected_count > 0 {
        format!(
            "已勾选 {} / {} 个，下载时将自动递归保存到同一目录",
            section.selected_count, total_count
        )
    } else {
        format!("共 {total_count} 个前置（当前未勾选，仅下载主模组）")
    };

    div()
        .flex_shrink_0()
        .p(px(10.))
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
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("前置模组"),
                        )
                        .when(section.loading_meta, |row| {
                            row.child(loading_spinner(colors.accent))
                        })
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child(summary_hint),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .when(section.has_required, |row| {
                            row.child(
                                div()
                                    .id("detail-deps-select-required")
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(7.))
                                    .bg(colors.sidebar)
                                    .border_1()
                                    .border_color(colors.border)
                                    .text_size(px(11.))
                                    .text_color(colors.text)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(section.on_select_required)
                                    .child("仅选必需"),
                            )
                        })
                        .when(section.selected_count > 0, |row| {
                            row.child(
                                div()
                                    .id("detail-deps-clear-all")
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(7.))
                                    .bg(colors.sidebar)
                                    .border_1()
                                    .border_color(colors.border)
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover).text_color(colors.text))
                                    .on_click(section.on_clear_all)
                                    .child("全不选"),
                            )
                        }),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .children(section.items.into_iter().map(|chip| {
                    let selected = chip.selected;
                    let (tag_label, tag_bg, tag_fg) = if chip.required {
                        ("必需", colors.accent_soft, colors.beak)
                    } else {
                        ("可选", colors.card, colors.muted)
                    };
                    div()
                        .id(chip.id)
                        .px(px(9.))
                        .py(px(5.))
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
                            colors.border
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover))
                        .on_click(chip.on_toggle)
                        .child(
                            div()
                                .w(px(14.))
                                .h(px(14.))
                                .flex_shrink_0()
                                .rounded(px(4.))
                                .bg(if selected { colors.accent } else { colors.card })
                                .border_1()
                                .border_color(if selected {
                                    colors.accent
                                } else {
                                    colors.border
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(9.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.accent_fg)
                                .child(if selected { "✓" } else { "" }),
                        )
                        .child(render_remote_mod_icon(
                            app,
                            chip.icon_url.as_deref(),
                            18.0,
                            4.0,
                        ))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child(chip.name),
                        )
                        .when_some(chip.zh_name, |row, zh| {
                            row.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .child(format!("({zh})")),
                            )
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(5.))
                                .bg(tag_bg)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tag_fg)
                                .child(tag_label),
                        )
                })),
        )
        .into_any_element()
}

/// 通用项目独立详情页：Modrinth 全品类与 CurseForge 模组共享同一套详情 UI、分组手风琴与动效。
fn render_project_detail(
    app: &HatchyApp,
    vm: UnifiedProjectDetailModel,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let colors = app.state.colors();

    let mcmod_btn = vm
        .mcmod_link
        .map(|(btn_id, url)| render_mcmod_link_button(btn_id, url, &colors, cx).into_any_element());

    let list_body = if vm.loading {
        div()
            .w_full()
            .h_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .text_size(px(13.))
            .text_color(colors.muted)
            .child(loading_spinner(colors.accent))
            .child(vm.loading_text)
            .into_any_element()
    } else if let Some((err_msg, retry_btn_id, on_retry)) = vm.error {
        div()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(colors.wattle)
                    .child(err_msg),
            )
            .child(
                div()
                    .id(retry_btn_id)
                    .px(px(13.))
                    .py(px(6.))
                    .rounded(px(9.))
                    .bg(colors.accent)
                    .text_color(colors.accent_fg)
                    .text_size(px(12.))
                    .font_weight(FontWeight::BOLD)
                    .cursor_pointer()
                    .on_click(on_retry)
                    .child("重试"),
            )
            .into_any_element()
    } else if vm.mc_groups.is_empty() && vm.loading_more {
        div()
            .w_full()
            .h_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .text_size(px(13.))
            .text_color(colors.muted)
            .child(loading_spinner(colors.accent))
            .child(vm.loading_more_empty_text)
            .into_any_element()
    } else if vm.mc_groups.is_empty() {
        div()
            .w_full()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.5))
            .text_color(colors.muted)
            .child(vm.empty_text)
            .into_any_element()
    } else {
        let mut group_cards = Vec::with_capacity(vm.mc_groups.len());
        for group in vm.mc_groups {
            let group_key = group.group_key;
            let is_expanded = group.is_expanded;
            let is_pref = group.is_pref;
            let latest_date = group.latest_date;

            let chevron_el = animated_chevron(
                SharedString::from(format!("{group_key}-chevron")),
                IconName::ChevronRight,
                is_expanded,
                0.25,
                colors.muted,
                window,
                cx,
            );
            let group_items = group.items;
            let items_panel = reveal_panel(
                SharedString::from(format!("{group_key}-reveal")),
                is_expanded,
                window,
                cx,
                |_cx| {
                    div()
                        .w_full()
                        .p(px(8.))
                        .border_t_1()
                        .border_color(colors.border)
                        .bg(colors.card)
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .children(group_items.into_iter().map(|row| {
                            div()
                                .id(row.row_id)
                                .w_full()
                                .p(px(10.))
                                .rounded(px(9.))
                                .bg(colors.sidebar)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(6.))
                                                .child(
                                                    div()
                                                        .text_size(px(12.5))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(colors.text)
                                                        .truncate()
                                                        .child(row.title),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px(px(6.))
                                                        .py(px(1.))
                                                        .rounded(px(5.))
                                                        .bg(row.channel_bg)
                                                        .text_size(px(10.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(row.channel_fg)
                                                        .child(row.channel_label),
                                                )
                                                .when(!row.loader_badges.is_empty(), |el| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(6.))
                                                            .py(px(1.))
                                                            .rounded(px(5.))
                                                            .bg(colors.card)
                                                            .text_size(px(10.))
                                                            .text_color(colors.muted)
                                                            .child(row.loader_badges),
                                                    )
                                                })
                                                .when_some(row.dep_hint, |el, hint| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(6.))
                                                            .py(px(1.))
                                                            .rounded(px(5.))
                                                            .bg(colors.accent_soft)
                                                            .text_size(px(10.))
                                                            .text_color(colors.beak)
                                                            .child(hint),
                                                    )
                                                })
                                                .when(!row.date_short.is_empty(), |el| {
                                                    el.child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(colors.muted)
                                                            .child(row.date_short),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(colors.muted)
                                                .truncate()
                                                .child(row.file_info),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(row.action_btn_id)
                                        .flex_shrink_0()
                                        .px(px(13.))
                                        .py(px(6.))
                                        .rounded(px(9.))
                                        .bg(colors.accent)
                                        .text_color(colors.accent_fg)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::BOLD)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.accent_hover))
                                        .on_click(row.on_action)
                                        .child(row.action_label),
                                )
                        }))
                },
            );

            group_cards.push(
                div()
                    .id(SharedString::from(format!("{group_key}-card")))
                    .w_full()
                    .rounded(px(11.))
                    .bg(colors.sidebar)
                    .border_1()
                    .border_color(if is_pref {
                        colors.accent
                    } else {
                        colors.border
                    })
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    // 分组标题栏（点击展开/收起，左侧箭头 0° ↔ 90° 平滑旋转）
                    .child(
                        div()
                            .id(SharedString::from(format!("{group_key}-hdr")))
                            .w_full()
                            .px(px(12.))
                            .py(px(9.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.card_hover))
                            .on_click(group.on_toggle)
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.))
                                    .child(chevron_el)
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.text)
                                            .child(group.title),
                                    )
                                    .when(is_pref, |el| {
                                        el.child(
                                            div()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded(px(5.))
                                                .bg(colors.accent_soft)
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(colors.text)
                                                .child("已选版本"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(px(5.))
                                            .bg(colors.card)
                                            .text_size(px(10.5))
                                            .text_color(colors.muted)
                                            .child(group.count_label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .when(!latest_date.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(colors.muted)
                                                .child(format!("最新 {latest_date}")),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(colors.muted)
                                            .child(if is_expanded { "收起" } else { "展开" }),
                                    ),
                            ),
                    )
                    // 展开后的该游戏版本发布列表（`MotionReveal` 真实高度平滑伸缩）
                    .when_some(items_panel, |card, panel| card.child(panel)),
            );
        }

        isolated_scroll_y(
            vm.scroll_id,
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(8.))
                .when(vm.loading_more, |col| {
                    col.child(
                        div()
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .bg(colors.accent_soft)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(11.5))
                            .text_color(colors.text)
                            .child(loading_spinner(colors.beak))
                            .child(vm.loading_more_banner_text),
                    )
                })
                .children(group_cards),
        )
        .into_any_element()
    };

    div()
        .w_full()
        .h_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(10.))
        // 顶部返回栏
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id(vm.back_btn_id)
                        .px(px(11.))
                        .py(px(6.))
                        .rounded(px(9.))
                        .bg(colors.card)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(12.))
                        .text_color(colors.text)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover))
                        .on_click(vm.on_back)
                        .child(Icon::new(IconName::ChevronLeft).xsmall())
                        .child(vm.back_label),
                ),
        )
        // 项目简介头卡
        .child(
            div()
                .flex_shrink_0()
                .p(px(14.))
                .rounded(px(14.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_row()
                .items_start()
                .gap(px(14.))
                .child(render_remote_mod_icon(
                    app,
                    vm.icon_url.as_deref(),
                    52.0,
                    12.0,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_baseline()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .text_size(px(17.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(colors.text)
                                                .child(vm.title),
                                        )
                                        .when_some(vm.mcmod_zh_name, |row, zh| {
                                            row.child(
                                                div()
                                                    .px(px(7.))
                                                    .py(px(1.5))
                                                    .rounded(px(6.))
                                                    .bg(colors.accent_soft)
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(colors.text)
                                                    .child(zh),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(colors.muted)
                                                .child(vm.meta_line),
                                        ),
                                )
                                .when_some(mcmod_btn, |row, btn| row.child(btn)),
                        )
                        .child(render_detail_description_box(
                            vm.desc_scroll_id,
                            &vm.description,
                            &colors,
                        )),
                ),
        )
        // Loader 分组切换栏 + 版本统计 / 刷新操作
        .child(
            div()
                .flex_shrink_0()
                .p(px(10.))
                .rounded(px(12.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .children(vm.loader_tabs.into_iter().map(|tab| {
                            div()
                                .id(tab.id)
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(8.))
                                .bg(if tab.active {
                                    colors.accent
                                } else {
                                    colors.sidebar
                                })
                                .border_1()
                                .border_color(if tab.active {
                                    colors.accent
                                } else {
                                    colors.border
                                })
                                .text_size(px(11.5))
                                .font_weight(if tab.active {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if tab.active {
                                    colors.accent_fg
                                } else {
                                    colors.text
                                })
                                .cursor_pointer()
                                .on_click(tab.on_click)
                                .child(tab.label)
                        })),
                )
                .when(
                    vm.summary_count_text.is_some() || vm.reload_action.is_some(),
                    |row| {
                        row.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .when_some(vm.summary_count_text, |el, text| {
                                    el.child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(colors.muted)
                                            .child(text),
                                    )
                                })
                                .when_some(vm.reload_action, |el, (btn_id, on_reload)| {
                                    el.child(
                                        div()
                                            .id(btn_id)
                                            .px(px(9.))
                                            .py(px(5.))
                                            .rounded(px(8.))
                                            .bg(colors.sidebar)
                                            .border_1()
                                            .border_color(colors.border)
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.))
                                            .text_size(px(11.5))
                                            .text_color(colors.text)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.card_hover))
                                            .on_click(on_reload)
                                            .child(Icon::new(IconName::RefreshCw).xsmall())
                                            .child("刷新"),
                                    )
                                }),
                        )
                    },
                ),
        )
        // 可选前置模组展示与勾选栏（仅当前加载器存在前置依赖时展示）
        .when_some(vm.dependencies, |col, deps| {
            col.child(render_dependencies_section(app, deps))
        })
        // 按游戏版本折叠分组后的发布文件列表
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .p(px(10.))
                .rounded(px(14.))
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(list_body),
        )
        .into_any_element()
}

// ============================================================================
// 三、整合包（Modrinth 在线导入 + 本地 .mrpack 导入）
// ============================================================================

fn render_modpacks_tab(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    if let Some(detail_vm) = build_modrinth_detail_model(app, cx) {
        return render_project_detail(app, detail_vm, window, cx);
    }

    let colors = app.state.colors();
    let hits_model = build_modrinth_hits_panel_model(app, ModrinthProjectType::Modpack, cx);

    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .px(px(4.))
                .py(px(2.))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    div().flex_1().min_w(px(180.)).child(
                        Input::new(&app.modpack_search_input)
                            .h(px(32.))
                            .text_size(px(12.5)),
                    ),
                )
                .child(render_mc_version_select(app))
                .child(
                    div()
                        .id("modrinth-pack-search-btn")
                        .flex_shrink_0()
                        .px(px(13.))
                        .py(px(6.))
                        .rounded(px(9.))
                        .bg(colors.accent)
                        .text_color(colors.accent_fg)
                        .text_size(px(12.))
                        .font_weight(FontWeight::BOLD)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.accent_hover))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.search_modrinth_current(ModrinthProjectType::Modpack, cx);
                        }))
                        .child("搜索整合包"),
                )
                .child(
                    div()
                        .id("import-local-mrpack-btn")
                        .flex_shrink_0()
                        .px(px(13.))
                        .py(px(6.))
                        .rounded(px(9.))
                        .bg(colors.card)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.browse_import_local_mrpack(cx);
                        }))
                        .child(Icon::new(IconName::FolderOpen).xsmall())
                        .child("导入本地整合包"),
                ),
        )
        .child(render_project_hits_panel(app, hits_model))
        .into_any_element()
}

// ============================================================================
// 四、资源包与光影包（Modrinth 在线检索 → 详情页选版本下载）
// ============================================================================

fn render_modrinth_assets_tab(
    app: &HatchyApp,
    project_type: ModrinthProjectType,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    if let Some(detail_vm) = build_modrinth_detail_model(app, cx) {
        return render_project_detail(app, detail_vm, window, cx);
    }

    let colors = app.state.colors();
    let kind_zh = project_type.display_zh();
    let search_btn_id = match project_type {
        ModrinthProjectType::ResourcePack => "modrinth-rp-search-btn",
        ModrinthProjectType::Shader => "modrinth-shader-search-btn",
        _ => "modrinth-asset-search-btn",
    };
    let hits_model = build_modrinth_hits_panel_model(app, project_type, cx);

    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .px(px(4.))
                .py(px(2.))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    div().flex_1().min_w(px(180.)).child(
                        Input::new(match project_type {
                            ModrinthProjectType::ResourcePack => &app.resourcepack_search_input,
                            ModrinthProjectType::Shader => &app.shader_search_input,
                            ModrinthProjectType::Modpack => &app.modpack_search_input,
                            ModrinthProjectType::Mod => &app.modrinth_search_input,
                        })
                        .h(px(32.))
                        .text_size(px(12.5)),
                    ),
                )
                .child(render_mc_version_select(app))
                .child(
                    div()
                        .id(search_btn_id)
                        .flex_shrink_0()
                        .px(px(14.))
                        .py(px(6.))
                        .rounded(px(9.))
                        .bg(colors.accent)
                        .text_color(colors.accent_fg)
                        .text_size(px(12.))
                        .font_weight(FontWeight::BOLD)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.accent_hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.search_modrinth_current(project_type, cx);
                        }))
                        .child(format!("搜索{kind_zh}")),
                ),
        )
        .child(render_project_hits_panel(app, hits_model))
        .into_any_element()
}

/// 渲染模组/资源列表底部无限滚动分页状态栏（自动触底加载的同时也支持手动点击加载下一页）。
fn render_search_pagination_footer(
    btn_id: &'static str,
    loaded: usize,
    _total: usize,
    loading_more: bool,
    exhausted: bool,
    colors: crate::theme::HatchyColors,
    on_load_more: ClickHandler,
) -> AnyElement {
    let summary = format!("已加载 {loaded} 项");
    div()
        .w_full()
        .py(px(10.))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(8.))
        .child(if loading_more {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.))
                .text_color(colors.muted)
                .child(loading_spinner(colors.accent))
                .child(format!("正在加载更多...（{summary}）"))
                .into_any_element()
        } else if exhausted {
            div()
                .text_size(px(11.5))
                .text_color(colors.muted)
                .child(format!("已加载全部结果 · {summary}"))
                .into_any_element()
        } else {
            div()
                .id(btn_id)
                .px(px(14.))
                .py(px(5.))
                .rounded(px(8.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border)
                .text_size(px(11.5))
                .text_color(colors.text)
                .cursor_pointer()
                .hover(|s| s.bg(colors.card_hover))
                .on_click(on_load_more)
                .child(format!("加载更多 · {summary}"))
                .into_any_element()
        })
        .into_any_element()
}

/// 渲染模组/整合包/资源包首屏检索骨架占位列表（10 张柔和呼吸占位卡，避免首屏空白闪烁）。
fn render_search_skeleton_list(
    prefix: &'static str,
    colors: &HatchyColors,
    reduce_motion: bool,
) -> AnyElement {
    let bar_bg = colors.border;
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.))
        .children((0usize..10).map(|idx| {
            div()
                .w_full()
                .p(px(12.))
                .rounded(px(11.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(skeleton_bar(
                    (prefix, idx * 10 + 1),
                    px(42.),
                    42.0,
                    bar_bg,
                    reduce_motion,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(7.))
                        .child(skeleton_bar(
                            (prefix, idx * 10 + 2),
                            px(160. + (idx as f32) * 18.0),
                            14.0,
                            bar_bg,
                            reduce_motion,
                        ))
                        .child(skeleton_bar(
                            (prefix, idx * 10 + 3),
                            relative(0.78),
                            11.0,
                            bar_bg,
                            reduce_motion,
                        )),
                )
                .child(skeleton_bar(
                    (prefix, idx * 10 + 4),
                    px(84.),
                    28.0,
                    bar_bg,
                    reduce_motion,
                ))
        }))
        .into_any_element()
}

/// 渲染外部模组/资源列表的游戏版本筛选下拉框（支持搜索与一键清空回「全部版本」，下拉菜单与触发框严格等宽）。
fn render_mc_version_select(app: &HatchyApp) -> AnyElement {
    div()
        .w(px(148.))
        .flex_shrink_0()
        .child(
            Select::new(&app.modrinth_mc_ver_select)
                .small()
                .cleanable(true)
                .placeholder("全部版本")
                .search_placeholder("筛选游戏版本..."),
        )
        .into_any_element()
}

/// 将任意来源的发布条目按兼容的 Minecraft 游戏版本分组，并按版本语义倒序排列。
fn group_items_by_mc<T, F>(
    items: &[T],
    preferred_mc: Option<&str>,
    extract_mc_versions: F,
) -> Vec<(String, Vec<T>)>
where
    T: Clone,
    F: Fn(&T) -> Vec<String>,
{
    let mut map: std::collections::HashMap<String, Vec<T>> = std::collections::HashMap::new();
    for item in items {
        let mc_vers = extract_mc_versions(item);
        if mc_vers.is_empty() {
            map.entry(UNKNOWN_MC_VERSION_GROUP.to_string())
                .or_default()
                .push(item.clone());
        } else {
            let mut seen = std::collections::HashSet::new();
            for gv in mc_vers {
                let key = gv.trim();
                if !key.is_empty() && seen.insert(key.to_string()) {
                    map.entry(key.to_string()).or_default().push(item.clone());
                }
            }
        }
    }
    let mut groups: Vec<(String, Vec<T>)> = map.into_iter().collect();
    groups.sort_by(|a, b| compare_mc_version_desc(&a.0, &b.0, preferred_mc));
    groups
}

/// 渲染模组/资源远程图标（命中本地缓存立即展示图像，尚未加载或无图标时展示柔和占位块）。
fn render_remote_mod_icon(
    app: &HatchyApp,
    icon_url: Option<&str>,
    size_px: f32,
    radius_px: f32,
) -> AnyElement {
    let colors = app.state.colors();
    let cached_path = icon_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .and_then(|u| app.state.mod_icon_cache.get(u))
        .filter(|p| p.is_file());

    div()
        .flex_shrink_0()
        .w(px(size_px))
        .h(px(size_px))
        .rounded(px(radius_px))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center()
        .child(if let Some(path) = cached_path {
            img(path.clone())
                .w(px(size_px))
                .h(px(size_px))
                .rounded(px(radius_px))
                .object_fit(ObjectFit::Cover)
                .into_any_element()
        } else {
            Icon::new(IconName::Blocks)
                .small()
                .text_color(colors.muted)
                .into_any_element()
        })
        .into_any_element()
}

/// 将加载器计数表按常见优先级排序整理（无任何加载器时回退为「全部」分组）。
fn sort_loader_group_counts(
    mut counts: std::collections::HashMap<String, usize>,
    total_fallback: usize,
) -> Vec<(String, String, usize)> {
    let preferred_order = ["fabric", "neoforge", "forge", "quilt"];
    let mut groups: Vec<(String, String, usize)> = Vec::new();
    for &slug in &preferred_order {
        if let Some(c) = counts.remove(slug) {
            groups.push((slug.to_string(), display_loader_slug(slug), c));
        }
    }
    let mut rest: Vec<(String, usize)> = counts.into_iter().collect();
    rest.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for (slug, c) in rest {
        let label = display_loader_slug(&slug);
        groups.push((slug, label, c));
    }
    if groups.is_empty() {
        groups.push(("all".to_string(), "全部".to_string(), total_fallback));
    }
    groups
}

/// 汇总 CurseForge 模组拉取到的文件与元信息加载器分组（常见加载器优先排前）。
fn collect_curseforge_loader_groups(
    files: &[CurseForgeFile],
    hit_loaders: &[String],
) -> Vec<(String, String, usize)> {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for f in files {
        for l in f.loaders() {
            *counts.entry(l.to_ascii_lowercase()).or_insert(0) += 1;
        }
    }
    // 纳入模组元信息中标注支持、但当前分页尚未出现的加载器（点击该分组时会自动增量补拉）
    for l in hit_loaders {
        counts.entry(l.to_ascii_lowercase()).or_insert(0);
    }
    sort_loader_group_counts(counts, files.len())
}

/// 汇总 Modrinth 项目所有发布版本按 Loader 分组的统计列表（常见加载器优先排前）。
fn collect_loader_groups(versions: &[ModrinthVersion]) -> Vec<(String, String, usize)> {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for v in versions {
        for l in &v.loaders {
            *counts.entry(l.to_ascii_lowercase()).or_insert(0) += 1;
        }
    }
    sort_loader_group_counts(counts, versions.len())
}

fn display_loader_slug(slug: &str) -> String {
    match slug.to_ascii_lowercase().as_str() {
        "fabric" => "Fabric".to_string(),
        "quilt" => "Quilt".to_string(),
        "neoforge" => "NeoForge".to_string(),
        "forge" => "Forge".to_string(),
        other => other.to_string(),
    }
}

fn format_downloads(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}K", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

fn format_size_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// 将包含硬换行符（`\n` / `\r\n`）或多余空白的简介折叠为单行文本，
/// 避免 GPUI 文本排版器因内置换行符撑高列表卡片高度、导致 `.truncate()` 无法单行省略。
fn collapse_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for part in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

/// 规范化详情页多行简介（统一换行符并裁掉首尾空行与空白）。
fn normalize_detail_description(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_string()
}

/// 按视觉字符宽度估算多行简介在详情头卡中的折行行数（全角字符按 2 列宽计）。
fn estimate_description_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    const MAX_COLS_PER_LINE: usize = 88;
    let mut total_lines = 0usize;
    for line in text.split('\n') {
        let cols: usize = line.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
        total_lines += if cols == 0 {
            1
        } else {
            cols.div_ceil(MAX_COLS_PER_LINE)
        };
    }
    total_lines
}

/// 渲染详情页标题栏最右侧的「MC 百科」直达按钮（仅在 MC 百科词库命中时显示）。
fn render_mcmod_link_button(
    id: &'static str,
    url: String,
    colors: &HatchyColors,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(10.))
        .py(px(4.5))
        .rounded(px(8.))
        .bg(colors.sidebar)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(colors.text)
        .cursor_pointer()
        .hover(|s| s.bg(colors.accent_soft).border_color(colors.accent))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.open_external_url(&url, cx);
        }))
        .child(Icon::new(IconName::Globe).xsmall().text_color(colors.muted))
        .child("MC 百科 ↗")
}

/// 渲染详情页头卡简介：短简介保持紧凑自然高度，多行或超长简介自动启用定高 120fps 平滑滑动框。
fn render_detail_description_box(
    scroll_id: impl Into<ElementId>,
    raw_text: &str,
    colors: &HatchyColors,
) -> AnyElement {
    let normalized = normalize_detail_description(raw_text);
    if normalized.is_empty() {
        return div()
            .text_size(px(12.))
            .text_color(colors.muted)
            .child("暂无简介")
            .into_any_element();
    }

    let estimated_lines = estimate_description_lines(&normalized);
    if estimated_lines <= 2 {
        return div()
            .w_full()
            .text_size(px(12.))
            .text_color(colors.muted)
            .child(normalized)
            .into_any_element();
    }

    // 多行/长简介限制视口高度，采用带原生滚动条与防穿透的平滑滑动框，防止挤压下方版本列表
    let box_h = (estimated_lines as f32 * 18.0 + 6.0).clamp(58.0, 84.0);
    let line_elements: Vec<AnyElement> = normalized
        .split('\n')
        .map(|line| {
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                div().h(px(8.)).into_any_element()
            } else {
                div()
                    .w_full()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(colors.muted)
                    .child(trimmed.to_string())
                    .into_any_element()
            }
        })
        .collect();

    div()
        .w_full()
        .mt(px(3.))
        .rounded(px(8.))
        .bg(colors.sidebar)
        .border_1()
        .border_color(colors.border)
        .px(px(10.))
        .py(px(6.))
        .child(isolated_scroll_y_box(
            scroll_id,
            move |b| b.w_full().h(px(box_h)),
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(line_elements),
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{collapse_single_line, estimate_description_lines, normalize_detail_description};

    #[test]
    fn collapse_single_line_strips_newlines_and_extra_whitespace() {
        let haste_desc = "Designed Optimization for PojavLauncher\n\nNotice Board\r\nSupport Minecraft 1.21.1\n  Support Minecraft 1.21  ";
        assert_eq!(
            collapse_single_line(haste_desc),
            "Designed Optimization for PojavLauncher Notice Board Support Minecraft 1.21.1 Support Minecraft 1.21"
        );
    }

    #[test]
    fn estimate_description_lines_counts_multiline_and_wrapping() {
        let short = normalize_detail_description("Server-side modpack for skyblock");
        assert_eq!(estimate_description_lines(&short), 1);

        let multiline = normalize_detail_description("Line 1\r\n\r\nLine 3\nLine 4");
        assert_eq!(estimate_description_lines(&multiline), 4);
    }
}
