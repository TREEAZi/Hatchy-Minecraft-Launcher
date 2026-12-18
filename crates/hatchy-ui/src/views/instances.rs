//! 实例管理与版本独立管理独立页面视图（`InstancesPage` + `VersionManagePage`）。
//!
//! 交互架构与状态分离：
//! 1. `InstancesPage`：每次切入实例管理页自动重建，持有独立 `ScrollHandle`、`FocusHandle` 与自动居中锚点。
//! 2. `VersionManagePage`：进入版本管理或切换版本管理子标签（版本概览 / 模组管理 / 存档与资源 / 版本设置）时
//!    按需重建，独立持有自身 `ScrollHandle`、删除确认展开态、资源链接选择器展开态、输入框与内存滑块；
//!    全局版本扫描结果、Mod 更新检测与完整性校验等业务状态及异步任务托管在 `AppStore`。

use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, FontWeight, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, Render, ScrollHandle, StatefulInteractiveElement as _,
    Styled, StyledImage as _, Subscription, Window, div, img, prelude::FluentBuilder as _, px,
    relative,
};
use hatchy_core::instance::{
    ModFileEntry, ResourceLinkStatus, ScannedVersion, SharedResourceKind, VersionJavaMode,
    VersionSettings, list_mods, paths_point_to_same_dir,
};
use hatchy_core::java::required_java_major;
use hatchy_core::loader::LoaderKind;
use hatchy_core::platform::{ModUpdateTarget, mcmod_search_url};

use crate::components::motion::{animated_ratio, loading_spinner, reveal_panel};
use crate::components::pixel_art::loader_icon_badge;
use crate::components::scroll_box::{
    SmoothFocusAnchor, smooth_scroll_y, smooth_scroll_y_in_card, smooth_scroll_y_with_focus_anchor,
};
use crate::managers::{AppStore, NavAction, next_page_instance_id};
use crate::state::{AppRoute, DownloadTab, VersionContentSnapshot, VersionManageTab};
use crate::theme::hex;

// ============================================================================
// 一、实例与游戏目录列表独立页面视图 `InstancesPage`
// ============================================================================

/// 实例与游戏目录管理独立页面视图（每次切入自动重建，滚动位置与焦点锚点重置）。
pub struct InstancesPage {
    page_id: u64,
    store: Entity<AppStore>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    list_focus_anchor: SmoothFocusAnchor,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavAction> for InstancesPage {}

impl InstancesPage {
    pub fn new(store: Entity<AppStore>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let list_focus_anchor = SmoothFocusAnchor::default();
        list_focus_anchor.request_focus_center();
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            page_id: next_page_instance_id(),
            store,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            list_focus_anchor,
            _subscriptions: vec![sub],
        }
    }
}

impl Render for InstancesPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        render_instances_overview_list(self, cx)
    }
}

fn render_instances_overview_list(
    page: &InstancesPage,
    cx: &mut Context<InstancesPage>,
) -> impl IntoElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let active_dir = store.state.config.active_game_dir.clone();
    let active_ver_dir = store.state.config.active_version_game_dir.clone();
    let active_ver_name = store.state.config.active_version_name.clone();
    let game_dirs = store.state.config.game_dirs.clone();
    let versions = store.state.active_dir_versions().to_vec();
    let dir_counts: Vec<usize> = game_dirs
        .iter()
        .map(|d| store.state.versions_by_dir.get(d).map_or(0, Vec::len))
        .collect();

    div()
        .id(("instances-page-root", page.page_id))
        .track_focus(&page.focus_handle)
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        // 顶部标题与操作栏（允许换行防止窄宽挤压）
        .child(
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
                                .child("实例与游戏目录管理"),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(colors.muted)
                                .child("实时扫描当前浏览目录的 versions/（切换浏览目录不影响当前选定启动版本）"),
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
                                .id("inst-rescan-btn")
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
                                    this.store
                                        .update(cx, |s, cx| s.rescan_active_game_dir(cx));
                                }))
                                .child(Icon::new(IconName::RefreshCw).xsmall())
                                .child("重新扫描"),
                        )
                        .child(
                            div()
                                .id("inst-add-dir-btn")
                                .px(px(12.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(colors.accent)
                                .text_color(colors.accent_fg)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.accent_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| s.browse_add_game_dir(cx));
                                }))
                                .child(Icon::new(IconName::FolderOpen).xsmall())
                                .child("添加游戏目录"),
                        ),
                ),
        )
        // 游戏目录切换条
        .child(
            div()
                .flex_shrink_0()
                .w_full()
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
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child(format!("已添加的游戏目录（{}）", game_dirs.len())),
                        )
                        .when_some(active_dir.clone(), |this, dir| {
                            let dir_open = dir.clone();
                            this.child(
                                div()
                                    .id("inst-open-active-dir")
                                    .min_w(px(0.))
                                    .text_size(px(11.5))
                                    .text_color(colors.muted)
                                    .truncate()
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(colors.text))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            s.open_path_in_explorer(&dir_open, cx);
                                        });
                                    }))
                                    .child(format!("打开当前目录：{}", dir.display())),
                            )
                        }),
                )
                .child(if game_dirs.is_empty() {
                    div()
                        .text_size(px(11.5))
                        .text_color(colors.muted)
                        .child("暂无游戏目录，请点击右上角「添加游戏目录」手动添加")
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(8.))
                        .children(game_dirs.into_iter().enumerate().map(|(idx, dir)| {
                            let is_active = active_dir.as_ref() == Some(&dir);
                            let dir_ver_count = dir_counts.get(idx).copied().unwrap_or(0);
                            let label = dir
                                .file_name()
                                .and_then(|n| n.to_str())
                                .map(|n| format!("{n} · {dir_ver_count} ({})", dir.display()))
                                .unwrap_or_else(|| format!("{} · {dir_ver_count}", dir.display()));
                            let dir_select = dir.clone();
                            let dir_remove = dir;

                            div()
                                .id(("game-dir-pill", idx))
                                .max_w(px(340.))
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(if is_active {
                                    colors.accent_soft
                                } else {
                                    colors.sidebar
                                })
                                .border_1()
                                .border_color(if is_active {
                                    colors.accent
                                } else {
                                    colors.border
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id(("game-dir-select", idx))
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(11.5))
                                        .font_weight(if is_active {
                                            FontWeight::BOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(colors.text)
                                        .truncate()
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store.update(cx, |s, cx| {
                                                s.switch_active_game_dir(dir_select.clone(), cx);
                                            });
                                        }))
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .id(("game-dir-remove", idx))
                                        .w(px(18.))
                                        .h(px(18.))
                                        .rounded(px(5.))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store.update(cx, |s, cx| {
                                                s.remove_game_dir(&dir_remove, cx);
                                            });
                                        }))
                                        .child(
                                            Icon::new(IconName::X)
                                                .xsmall()
                                                .text_color(colors.muted),
                                        ),
                                )
                        }))
                        .into_any_element()
                }),
        )
        // 实时扫描版本列表（带原生滚动条 + 防滚动穿透 + 自动居中聚焦当前活动版本）
        .child(smooth_scroll_y_with_focus_anchor(
            ("instances-list-scroll", page.page_id),
            &page.scroll_handle,
            page.list_focus_anchor.clone(),
            if let Some(dir) = active_dir {
                if versions.is_empty() {
                    render_empty_versions_guide(&colors, dir, cx).into_any_element()
                } else {
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(9.))
                        .children(versions.into_iter().enumerate().map(|(idx, ver)| {
                            let is_active = active_ver_dir.as_ref() == Some(&dir)
                                && active_ver_name.as_deref() == Some(ver.name.as_str());
                            let dir_select = dir.clone();
                            let dir_manage = dir.clone();
                            let name_select = ver.name.clone();
                            let name_manage = ver.name.clone();
                            let is_modded = ver.loader_kind != LoaderKind::Vanilla;

                            let card = div()
                                .id(("scanned-ver-card", idx))
                                .w_full()
                                .p(px(14.))
                                .rounded(px(13.))
                                .bg(if is_active {
                                    colors.accent_soft
                                } else {
                                    colors.card
                                })
                                .border_1()
                                .border_color(if is_active {
                                    colors.accent
                                } else {
                                    colors.border
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .id(("scanned-ver-select", idx))
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(12.))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store.update(cx, |s, cx| {
                                                s.select_version(
                                                    dir_select.clone(),
                                                    &name_select,
                                                    cx,
                                                );
                                            });
                                        }))
                                        .child(loader_icon_badge(ver.loader_kind, 44.0, 0.0))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex()
                                                .flex_col()
                                                .gap(px(5.))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .gap(px(7.))
                                                        .child(
                                                            div()
                                                                .text_size(px(14.5))
                                                                .font_weight(FontWeight::BOLD)
                                                                .text_color(colors.text)
                                                                .truncate()
                                                                .child(ver.name.clone()),
                                                        )
                                                        .when(is_active, |el| {
                                                            el.child(
                                                                div()
                                                                    .px(px(7.))
                                                                    .py(px(1.))
                                                                    .rounded(px(6.))
                                                                    .bg(colors.accent)
                                                                    .text_size(px(10.5))
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .text_color(colors.accent_fg)
                                                                    .child("当前活动"),
                                                            )
                                                        })
                                                        .child(
                                                            div()
                                                                .px(px(7.))
                                                                .py(px(1.))
                                                                .rounded(px(6.))
                                                                .bg(if is_modded {
                                                                    colors.mint_soft
                                                                } else {
                                                                    colors.sidebar
                                                                })
                                                                .text_size(px(10.5))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(if is_modded {
                                                                    colors.mint
                                                                } else {
                                                                    colors.muted
                                                                })
                                                                .child(ver.loader_display()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.5))
                                                        .text_color(colors.muted)
                                                        .truncate()
                                                        .child(if ver.supports_mods() {
                                                            format!(
                                                                "MC {} · 已启用 {} 个 Mod · {} 个存档",
                                                                ver.mc_version,
                                                                ver.stats.enabled_mods,
                                                                ver.stats.saves_count
                                                            )
                                                        } else {
                                                            format!(
                                                                "MC {} · {} 个存档",
                                                                ver.mc_version, ver.stats.saves_count
                                                            )
                                                        }),
                                                ),
                                        ),
                                )
                                // 精简为单一「管理」按钮，点击进入版本独立管理页并切换左侧菜单
                                .child(
                                    div()
                                        .id(("scanned-ver-manage-btn", idx))
                                        .flex_shrink_0()
                                        .px(px(14.))
                                        .py(px(7.))
                                        .rounded(px(9.))
                                        .bg(colors.sidebar)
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
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(NavAction::EnterVersionManage {
                                                game_dir: dir_manage.clone(),
                                                ver_name: name_manage.clone(),
                                                tab: VersionManageTab::Overview,
                                                return_route: AppRoute::Instances,
                                            });
                                        }))
                                        .child(Icon::new(IconName::Settings).xsmall())
                                        .child("管理"),
                                );

                            if is_active {
                                page.list_focus_anchor.track(card).into_any_element()
                            } else {
                                card.into_any_element()
                            }
                        }))
                        .into_any_element()
                }
            } else {
                render_empty_game_dir_guide(&colors, cx).into_any_element()
            },
        ))
}

fn render_empty_game_dir_guide(
    colors: &crate::theme::HatchyColors,
    cx: &mut Context<InstancesPage>,
) -> impl IntoElement {
    div()
        .w_full()
        .p(px(28.))
        .rounded(px(16.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(12.))
        .child(
            div()
                .text_size(px(16.))
                .font_weight(FontWeight::BOLD)
                .text_color(colors.text)
                .child("未找到默认 Minecraft 游戏目录"),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(colors.muted)
                .child("请点击下方按钮添加已有的 Minecraft 游戏目录（如 .minecraft）"),
        )
        .child(
            div()
                .id("guide-add-dir")
                .px(px(14.))
                .py(px(8.))
                .rounded(px(10.))
                .bg(colors.accent)
                .text_color(colors.accent_fg)
                .text_size(px(12.5))
                .font_weight(FontWeight::BOLD)
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.store.update(cx, |s, cx| s.browse_add_game_dir(cx));
                }))
                .child("+ 添加游戏目录"),
        )
}

fn render_empty_versions_guide(
    colors: &crate::theme::HatchyColors,
    dir: PathBuf,
    cx: &mut Context<InstancesPage>,
) -> impl IntoElement {
    div()
        .w_full()
        .p(px(28.))
        .rounded(px(16.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(12.))
        .child(
            div()
                .text_size(px(15.5))
                .font_weight(FontWeight::BOLD)
                .text_color(colors.text)
                .child("当前游戏目录下暂未发现已安装版本"),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(colors.muted)
                .child(format!("已扫描：{}\\versions", dir.display())),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(10.))
                .child(
                    div()
                        .id("empty-ver-go-download")
                        .px(px(14.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(colors.accent)
                        .text_color(colors.accent_fg)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::BOLD)
                        .cursor_pointer()
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(NavAction::SwitchRoute(AppRoute::Download));
                        }))
                        .child("去下载中心安装游戏版本"),
                )
                .child(
                    div()
                        .id("empty-ver-open-dir")
                        .px(px(14.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
                        .text_size(px(12.5))
                        .text_color(colors.text)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store
                                .update(cx, |s, cx| s.open_path_in_explorer(&dir, cx));
                        }))
                        .child("打开游戏目录"),
                ),
        )
}

// ============================================================================
// 二、版本独立管理页面视图 `VersionManagePage`（子菜单切换即按需重建）
// ============================================================================

/// 单版本独立管理页面视图实体。
pub struct VersionManagePage {
    page_id: u64,
    store: Entity<AppStore>,
    game_dir: PathBuf,
    ver_name: String,
    active_tab: VersionManageTab,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    delete_focus_anchor: SmoothFocusAnchor,
    confirming_delete: bool,
    active_resource_link_picker: Option<SharedResourceKind>,
    settings: VersionSettings,
    current_mod_files: Vec<ModFileEntry>,
    content_snapshot: Option<VersionContentSnapshot>,
    ver_jvm_args_input: Entity<InputState>,
    ver_width_input: Entity<InputState>,
    ver_height_input: Entity<InputState>,
    ver_rename_input: Entity<InputState>,
    ver_memory_slider: Entity<SliderState>,
    _ver_memory_slider_sub: Subscription,
    dragging_ver_memory_slider: bool,
    last_slider_max_mb: u32,
    last_versions_rev: u64,
    last_mem_epoch: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavAction> for VersionManagePage {}

impl VersionManagePage {
    pub fn new(
        store: Entity<AppStore>,
        game_dir: PathBuf,
        ver_name: String,
        active_tab: VersionManageTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if active_tab == VersionManageTab::Settings {
            store.update(cx, |s, cx| s.refresh_system_memory_now(false, cx));
        }

        let (ver_opt, alloc_max_mb, global_mem_mb, versions_rev, mem_epoch, content_snapshot) = {
            let s = store.read(cx);
            let ver = s.state.find_version(&game_dir, &ver_name).cloned();
            let snap = if active_tab == VersionManageTab::Content {
                ver.as_ref()
                    .map(|v| s.state.build_version_content_snapshot(v))
            } else {
                None
            };
            (
                ver,
                s.state.system_memory.allocatable_max_mb(),
                s.state.config.max_memory_mb,
                s.versions_revision,
                s.memory_refresh_epoch,
                snap,
            )
        };

        let settings = ver_opt
            .as_ref()
            .map(|v| VersionSettings::load_or_default(&v.version_dir))
            .unwrap_or_default();
        let current_mod_files = if active_tab == VersionManageTab::Mods {
            ver_opt
                .as_ref()
                .map(|v| list_mods(&v.version_dir))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if active_tab == VersionManageTab::Mods && !current_mod_files.is_empty() {
            store.update(cx, |s, _| {
                s.request_local_mod_metadata(&current_mod_files);
            });
        }

        let init_mem_mb = settings
            .max_memory_mb
            .unwrap_or(global_mem_mb)
            .clamp(1024, alloc_max_mb);

        let ver_jvm_args_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder("例如：-XX:+UseG1GC -Dfml.ignoreInvalidMinecraftCertificates=true");
            if !settings.extra_jvm_args.is_empty() {
                input.set_value(&settings.extra_jvm_args, window, cx);
            }
            input
        });
        let ver_width_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("宽（如 1280）");
            if let Some(w) = settings.window_width {
                input.set_value(w.to_string(), window, cx);
            }
            input
        });
        let ver_height_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("高（如 720）");
            if let Some(h) = settings.window_height {
                input.set_value(h.to_string(), window, cx);
            }
            input
        });
        let ver_rename_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("输入新的版本目录名称");
            input.set_value(&ver_name, window, cx);
            input
        });

        let ver_memory_slider = cx.new(|_| {
            SliderState::new()
                .min(1024.0)
                .max(alloc_max_mb as f32)
                .step(256.0)
                .default_value(init_mem_mb as f32)
        });
        let ver_memory_slider_sub = Self::bind_version_memory_slider(&ver_memory_slider, cx);

        let sub_store = cx.observe(&store, |this, store, cx| {
            let (rev, mem_ep, new_max) = {
                let s = store.read(cx);
                (
                    s.versions_revision,
                    s.memory_refresh_epoch,
                    s.state.system_memory.allocatable_max_mb(),
                )
            };
            if rev != this.last_versions_rev {
                this.last_versions_rev = rev;
                this.reload_local_disk_views(cx);
            }
            if mem_ep != this.last_mem_epoch {
                this.last_mem_epoch = mem_ep;
                if !this.dragging_ver_memory_slider && new_max != this.last_slider_max_mb {
                    this.rebuild_version_memory_slider(cx);
                }
            }
            cx.notify();
        });

        let download_entity = store.read(cx).download.clone();
        let sub_download = cx.observe(&download_entity, |_, _, cx| cx.notify());

        Self {
            page_id: next_page_instance_id(),
            store,
            game_dir,
            ver_name,
            active_tab,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            delete_focus_anchor: SmoothFocusAnchor::default(),
            confirming_delete: false,
            active_resource_link_picker: None,
            settings,
            current_mod_files,
            content_snapshot,
            ver_jvm_args_input,
            ver_width_input,
            ver_height_input,
            ver_rename_input,
            ver_memory_slider,
            _ver_memory_slider_sub: ver_memory_slider_sub,
            dragging_ver_memory_slider: false,
            last_slider_max_mb: alloc_max_mb,
            last_versions_rev: versions_rev,
            last_mem_epoch: mem_epoch,
            _subscriptions: vec![sub_store, sub_download],
        }
    }

    fn current_version(&self, cx: &gpui_kit::App) -> Option<ScannedVersion> {
        self.store
            .read(cx)
            .state
            .find_version(&self.game_dir, &self.ver_name)
            .cloned()
    }

    fn reload_local_disk_views(&mut self, cx: &mut Context<Self>) {
        let Some(ver) = self.current_version(cx) else {
            return;
        };
        match self.active_tab {
            VersionManageTab::Mods => {
                self.current_mod_files = list_mods(&ver.version_dir);
                if !self.current_mod_files.is_empty() {
                    let mods_ref = self.current_mod_files.clone();
                    self.store.update(cx, |s, _| {
                        s.request_local_mod_metadata(&mods_ref);
                    });
                }
            }
            VersionManageTab::Content => {
                self.content_snapshot = Some(
                    self.store
                        .read(cx)
                        .state
                        .build_version_content_snapshot(&ver),
                );
            }
            VersionManageTab::Settings => {
                self.settings = VersionSettings::load_or_default(&ver.version_dir);
            }
            VersionManageTab::Overview => {}
        }
    }

    fn persist_settings(&self, cx: &gpui_kit::App) -> anyhow::Result<()> {
        let Some(ver) = self.current_version(cx) else {
            anyhow::bail!("未找到当前管理的目标版本");
        };
        self.settings
            .save(&ver.version_dir)
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn bind_version_memory_slider(
        slider: &Entity<SliderState>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(slider, |this, _, event: &SliderEvent, cx| {
            let max_mb = this.store.read(cx).state.system_memory.allocatable_max_mb();
            match event {
                SliderEvent::Change(val) => {
                    this.dragging_ver_memory_slider = true;
                    let mb = (val.end().round() as u32).clamp(1024, max_mb);
                    if this.settings.max_memory_mb != Some(mb) {
                        this.settings.max_memory_mb = Some(mb);
                        cx.notify();
                    }
                }
                SliderEvent::Release(val) => {
                    this.dragging_ver_memory_slider = false;
                    let mb = (val.end().round() as u32).clamp(1024, max_mb);
                    this.settings.max_memory_mb = Some(mb);
                    match this.persist_settings(cx) {
                        Ok(()) => {
                            this.store.update(cx, |s, cx| {
                                s.show_toast(format!("当前版本独立最大内存已保存：{mb} MB"), cx);
                            });
                        }
                        Err(err) => {
                            this.store.update(cx, |s, cx| {
                                s.show_error_toast("保存版本内存设置失败", err, cx);
                            });
                        }
                    }
                    if max_mb != this.last_slider_max_mb {
                        this.rebuild_version_memory_slider(cx);
                    }
                }
            }
        })
    }

    fn rebuild_version_memory_slider(&mut self, cx: &mut Context<Self>) {
        let (max_mb, global_mem) = {
            let s = self.store.read(cx);
            (
                s.state.system_memory.allocatable_max_mb(),
                s.state.config.max_memory_mb,
            )
        };
        let current_mb = self
            .settings
            .max_memory_mb
            .unwrap_or(global_mem)
            .clamp(1024, max_mb);
        let slider = cx.new(|_| {
            SliderState::new()
                .min(1024.0)
                .max(max_mb as f32)
                .step(256.0)
                .default_value(current_mb as f32)
        });
        self._ver_memory_slider_sub = Self::bind_version_memory_slider(&slider, cx);
        self.ver_memory_slider = slider;
        self.last_slider_max_mb = max_mb;
    }

    /// 供根组件在收到 `AppStoreSignal::VersionJavaProbed` 时写回当前版本独立 Java 路径。
    pub fn apply_probed_java(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.settings.java_mode = VersionJavaMode::Custom;
        self.settings.java_path = Some(path);
        if let Err(err) = self.persist_settings(cx) {
            self.store.update(cx, |s, cx| {
                s.show_error_toast("保存独立 Java 配置失败", err, cx);
            });
        }
        cx.notify();
    }

    fn set_version_memory_override(
        &mut self,
        mb_opt: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (max_mb, global_mem) = {
            let s = self.store.read(cx);
            (
                s.state.system_memory.allocatable_max_mb(),
                s.state.config.max_memory_mb,
            )
        };
        let clamped_opt = mb_opt.map(|m| m.clamp(1024, max_mb));
        self.settings.max_memory_mb = clamped_opt;
        let display_val = clamped_opt.unwrap_or(global_mem).clamp(1024, max_mb);
        self.ver_memory_slider.update(cx, |slider, cx| {
            slider.set_value(display_val as f32, window, cx);
        });
        match self.persist_settings(cx) {
            Ok(()) => {
                let msg = match clamped_opt {
                    Some(v) => format!("当前版本独立最大内存已设为：{v} MB"),
                    None => "当前版本内存已恢复为继承全局设置".to_string(),
                };
                self.store.update(cx, |s, cx| s.show_toast(msg, cx));
            }
            Err(err) => {
                self.store.update(cx, |s, cx| {
                    s.show_error_toast("保存版本内存设置失败", err, cx)
                });
            }
        }
        cx.notify();
    }

    fn set_version_java_mode(
        &mut self,
        mode: VersionJavaMode,
        path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.settings.java_mode = mode;
        self.settings.java_path = match mode {
            VersionJavaMode::Custom => path,
            VersionJavaMode::InheritGlobal | VersionJavaMode::Auto => None,
        };
        match self.persist_settings(cx) {
            Ok(()) => {
                let msg = match mode {
                    VersionJavaMode::InheritGlobal => "已恢复继承全局 Java 设置",
                    VersionJavaMode::Auto => "已设为独立自动匹配最佳 Java",
                    VersionJavaMode::Custom => "已为当前版本独立指定 Java 运行时",
                };
                self.store.update(cx, |s, cx| s.show_toast(msg, cx));
            }
            Err(err) => {
                self.store.update(cx, |s, cx| {
                    s.show_error_toast("保存独立 Java 配置失败", err, cx)
                });
            }
        }
        cx.notify();
    }

    fn toggle_version_fullscreen(&mut self, cx: &mut Context<Self>) {
        self.settings.fullscreen = !self.settings.fullscreen;
        let on = self.settings.fullscreen;
        match self.persist_settings(cx) {
            Ok(()) => {
                self.store.update(cx, |s, cx| {
                    s.show_toast(
                        if on {
                            "已开启此版本全屏启动"
                        } else {
                            "已关闭此版本全屏启动"
                        },
                        cx,
                    );
                });
            }
            Err(err) => {
                self.store
                    .update(cx, |s, cx| s.show_error_toast("保存全屏设置失败", err, cx));
            }
        }
        cx.notify();
    }

    fn set_version_resolution_preset(
        &mut self,
        preset: Option<(u32, u32)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.fullscreen = false;
        self.settings.window_width = preset.map(|(w, _)| w);
        self.settings.window_height = preset.map(|(_, h)| h);
        let w_str = self
            .settings
            .window_width
            .map(|v| v.to_string())
            .unwrap_or_default();
        let h_str = self
            .settings
            .window_height
            .map(|v| v.to_string())
            .unwrap_or_default();
        self.ver_width_input.update(cx, |i, cx| {
            i.set_value(&w_str, window, cx);
        });
        self.ver_height_input.update(cx, |i, cx| {
            i.set_value(&h_str, window, cx);
        });
        match self.persist_settings(cx) {
            Ok(()) => {
                let msg = match preset {
                    Some((w, h)) => format!("启动窗口分辨率已设为 {w} × {h}"),
                    None => "启动窗口分辨率已恢复默认".to_string(),
                };
                self.store.update(cx, |s, cx| s.show_toast(msg, cx));
            }
            Err(err) => {
                self.store.update(cx, |s, cx| {
                    s.show_error_toast("保存分辨率设置失败", err, cx)
                });
            }
        }
        cx.notify();
    }

    fn save_version_text_settings(&mut self, cx: &mut Context<Self>) {
        let w_raw = self.ver_width_input.read(cx).value().trim().to_string();
        let h_raw = self.ver_height_input.read(cx).value().trim().to_string();
        let jvm_raw = self.ver_jvm_args_input.read(cx).value().trim().to_string();

        let parsed_res = if w_raw.is_empty() && h_raw.is_empty() {
            (None, None)
        } else {
            let (Ok(w), Ok(h)) = (w_raw.parse::<u32>(), h_raw.parse::<u32>()) else {
                self.store.update(cx, |s, cx| {
                    s.show_toast("窗口宽高必须同时填写有效整数，或同时留空恢复默认", cx);
                });
                return;
            };
            if w < 320 || h < 240 {
                self.store.update(cx, |s, cx| {
                    s.show_toast("窗口分辨率过小（需不小于 320 × 240）", cx);
                });
                return;
            }
            (Some(w), Some(h))
        };

        self.settings.window_width = parsed_res.0;
        self.settings.window_height = parsed_res.1;
        self.settings.extra_jvm_args = jvm_raw;
        match self.persist_settings(cx) {
            Ok(()) => {
                self.store.update(cx, |s, cx| {
                    s.show_toast("版本独立 JVM 参数与分辨率已保存", cx);
                });
            }
            Err(err) => {
                self.store
                    .update(cx, |s, cx| s.show_error_toast("保存版本设置失败", err, cx));
            }
        }
        cx.notify();
    }

    fn reset_version_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings = VersionSettings::default();
        self.ver_jvm_args_input.update(cx, |i, cx| {
            i.set_value("", window, cx);
        });
        self.ver_width_input.update(cx, |i, cx| {
            i.set_value("", window, cx);
        });
        self.ver_height_input.update(cx, |i, cx| {
            i.set_value("", window, cx);
        });
        self.rebuild_version_memory_slider(cx);
        match self.persist_settings(cx) {
            Ok(()) => {
                self.store.update(cx, |s, cx| {
                    s.show_toast("已将此版本全部覆写项恢复为继承全局设置", cx);
                });
            }
            Err(err) => {
                self.store
                    .update(cx, |s, cx| s.show_error_toast("重置版本设置失败", err, cx));
            }
        }
        cx.notify();
    }

    fn rename_managing_version(&mut self, cx: &mut Context<Self>) {
        let new_raw = self.ver_rename_input.read(cx).value().trim().to_string();
        if new_raw.is_empty() || new_raw == self.ver_name {
            return;
        }
        let game_dir = self.game_dir.clone();
        let old_name = self.ver_name.clone();
        if let Some(new_name) = self.store.update(cx, |s, cx| {
            s.rename_version(&game_dir, &old_name, &new_raw, cx)
        }) {
            self.ver_name = new_name.clone();
            cx.emit(NavAction::RenameManagingVersion(new_name));
            cx.notify();
        }
    }

    fn verify_managing_version_integrity(&mut self, cx: &mut Context<Self>) {
        let game_dir = self.game_dir.clone();
        let ver_name = self.ver_name.clone();
        self.store.update(cx, |s, cx| {
            s.verify_version_integrity(game_dir, ver_name, cx);
        });
    }

    fn delete_managing_version(&mut self, cx: &mut Context<Self>) {
        let game_dir = self.game_dir.clone();
        let ver_name = self.ver_name.clone();
        let ok = self
            .store
            .update(cx, |s, cx| s.delete_version(&game_dir, &ver_name, cx));
        if ok {
            cx.emit(NavAction::ExitVersionManage);
        }
    }

    fn check_managing_mods_updates(&mut self, cx: &mut Context<Self>) {
        let Some(ver) = self.current_version(cx) else {
            return;
        };
        let mods = self.current_mod_files.clone();
        self.store.update(cx, |s, cx| {
            s.check_local_mods_updates(ver.version_dir, mods, ver.mc_version, ver.loader_kind, cx);
        });
    }

    fn update_single_local_mod(
        &mut self,
        mod_path: PathBuf,
        latest: ModUpdateTarget,
        cx: &mut Context<Self>,
    ) {
        let Some(ver) = self.current_version(cx) else {
            return;
        };
        let game_dir = self.game_dir.clone();
        let toast = format!(
            "正在从 {} 更新 Mod 至 {}...",
            latest.source().display_name(),
            latest.version_label()
        );
        self.store.update(cx, |s, cx| {
            s.update_local_mods(
                game_dir,
                ver.version_dir,
                vec![(mod_path, latest)],
                toast,
                cx,
            );
        });
    }

    fn update_all_local_mods(&mut self, cx: &mut Context<Self>) {
        let Some(ver) = self.current_version(cx) else {
            return;
        };
        let items: Vec<(PathBuf, ModUpdateTarget)> = self
            .store
            .read(cx)
            .state
            .local_mod_updates
            .iter()
            .filter_map(|(path, info)| info.latest_version.clone().map(|lv| (path.clone(), lv)))
            .collect();
        let count = items.len();
        let game_dir = self.game_dir.clone();
        self.store.update(cx, |s, cx| {
            s.update_local_mods(
                game_dir,
                ver.version_dir,
                items,
                format!("开始批量更新 {count} 个本地 Mod..."),
                cx,
            );
        });
    }

    fn toggle_local_mod(&mut self, mod_path: &Path, cx: &mut Context<Self>) {
        let game_dir = self.game_dir.clone();
        let ok = self
            .store
            .update(cx, |s, cx| s.toggle_local_mod(&game_dir, mod_path, cx));
        if ok {
            self.reload_local_disk_views(cx);
            cx.notify();
        }
    }

    fn delete_local_mod(&mut self, mod_path: &Path, cx: &mut Context<Self>) {
        let game_dir = self.game_dir.clone();
        let ok = self
            .store
            .update(cx, |s, cx| s.delete_local_mod(&game_dir, mod_path, cx));
        if ok {
            self.reload_local_disk_views(cx);
            cx.notify();
        }
    }

    fn toggle_resource_link_picker(&mut self, kind: SharedResourceKind, cx: &mut Context<Self>) {
        if self.active_resource_link_picker == Some(kind) {
            self.active_resource_link_picker = None;
        } else {
            self.active_resource_link_picker = Some(kind);
        }
        cx.notify();
    }

    fn link_current_version_resource_to(
        &mut self,
        kind: SharedResourceKind,
        target_dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(ver) = self.current_version(cx) else {
            return;
        };
        let game_dir = self.game_dir.clone();
        let ok = self.store.update(cx, |s, cx| {
            s.link_version_resource_to(&game_dir, &ver.version_dir, kind, target_dir, cx)
        });
        if ok {
            self.active_resource_link_picker = None;
            self.reload_local_disk_views(cx);
            cx.notify();
        }
    }

    fn browse_and_link_current_version_resource(
        &mut self,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) {
        let Some(ver) = self.current_version(cx) else {
            return;
        };
        self.active_resource_link_picker = None;
        let game_dir = self.game_dir.clone();
        self.store.update(cx, |s, cx| {
            s.browse_and_link_version_resource(game_dir, ver.version_dir, kind, cx);
        });
    }

    fn sync_current_version_resource_to_global(
        &mut self,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) {
        let target_opt = self
            .store
            .read(cx)
            .state
            .config
            .shared_resource_dirs
            .get(kind.dir_name())
            .cloned();
        if let Some(target_dir) = target_opt {
            self.link_current_version_resource_to(kind, target_dir, cx);
        } else {
            self.store.update(cx, |s, cx| {
                s.show_toast("请先在「设置 → 跨版本资源共享」配置对应共享源目录", cx);
            });
        }
    }

    fn unlink_current_version_resource(
        &mut self,
        kind: SharedResourceKind,
        cx: &mut Context<Self>,
    ) {
        let Some(ver) = self.current_version(cx) else {
            return;
        };
        let game_dir = self.game_dir.clone();
        let ok = self.store.update(cx, |s, cx| {
            s.unlink_version_resource(&game_dir, &ver.version_dir, kind, cx)
        });
        if ok {
            self.active_resource_link_picker = None;
            self.reload_local_disk_views(cx);
            cx.notify();
        }
    }
}

impl Render for VersionManagePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(ver) = self.current_version(cx) else {
            let colors = self.store.read(cx).state.colors();
            return div()
                .id(("ver-manage-missing", self.page_id))
                .track_focus(&self.focus_handle)
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(colors.muted)
                .child("目标版本不存在或已被移除")
                .into_any_element();
        };

        let body = match self.active_tab {
            VersionManageTab::Overview => render_ver_overview_tab(self, ver, cx).into_any_element(),
            VersionManageTab::Mods if ver.has_mods_dir() => {
                render_ver_mods_tab(self, ver, cx).into_any_element()
            }
            VersionManageTab::Mods => render_ver_overview_tab(self, ver, cx).into_any_element(),
            VersionManageTab::Content => {
                render_ver_content_tab(self, ver, window, cx).into_any_element()
            }
            VersionManageTab::Settings => {
                render_ver_settings_tab(self, ver, window, cx).into_any_element()
            }
        };

        div()
            .id(("ver-manage-page-root", self.page_id))
            .track_focus(&self.focus_handle)
            .size_full()
            .child(body)
            .into_any_element()
    }
}

/// 2.1 版本概览与快捷目录入口页（严格依据版本文件夹下实际存在的子目录动态展示）
fn render_ver_overview_tab(
    page: &VersionManagePage,
    ver: ScannedVersion,
    cx: &mut Context<VersionManagePage>,
) -> impl IntoElement {
    let colors = page.store.read(cx).state.colors();
    let has_mods = ver.has_mods_dir();
    let has_config = ver.has_config_dir();
    let has_saves = ver.has_saves_dir();
    let has_rp = ver.has_resourcepacks_dir();
    let has_sp = ver.has_shaderpacks_dir();
    let has_screenshots = ver.has_screenshots_dir();
    let has_logs = ver.has_logs_dir();
    let root_dir = ver.version_dir.clone();
    let mods_dir = root_dir.join("mods");
    let saves_dir = root_dir.join("saves");
    let rp_dir = root_dir.join("resourcepacks");
    let sp_dir = root_dir.join("shaderpacks");
    let config_dir = root_dir.join("config");
    let screenshots_dir = root_dir.join("screenshots");
    let logs_dir = root_dir.join("logs");

    let stat_card = |label: &'static str, value: String, sub: &'static str| {
        div()
            .flex_1()
            .min_w(px(120.))
            .p(px(13.))
            .rounded(px(12.))
            .bg(colors.card)
            .border_1()
            .border_color(colors.border)
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(colors.muted)
                    .child(label),
            )
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(colors.text)
                    .child(value),
            )
            .child(div().text_size(px(11.)).text_color(colors.muted).child(sub))
    };

    let dir_btn = |id: &'static str, label: &'static str, target: PathBuf| {
        div()
            .id(id)
            .px(px(12.))
            .py(px(7.))
            .rounded(px(9.))
            .bg(colors.sidebar)
            .border_1()
            .border_color(colors.border)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .text_size(px(12.))
            .text_color(colors.text)
            .cursor_pointer()
            .hover(|s| s.bg(colors.card_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.store
                    .update(cx, |s, cx| s.open_path_in_explorer(&target, cx));
            }))
            .child(Icon::new(IconName::FolderOpen).xsmall())
            .child(label)
    };

    smooth_scroll_y(
        ("ver-overview-scroll", page.page_id),
        &page.scroll_handle,
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .p(px(16.))
                    .rounded(px(14.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(14.))
                    .child(loader_icon_badge(ver.loader_kind, 50.0, 0.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.text)
                                    .truncate()
                                    .child(ver.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(colors.muted)
                                    .child(format!(
                                        "Minecraft {} · {} · 独立隔离目录",
                                        ver.mc_version,
                                        ver.loader_display()
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .truncate()
                                    .child(format!("目录：{}", root_dir.display())),
                            ),
                    ),
            )
            // 统计卡片：严格依据版本文件夹下实际存在的子目录动态展示
            .when(has_mods || has_saves || has_rp || has_sp, |this| {
                this.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(10.))
                        .when(has_mods, |row| {
                            row.child(stat_card(
                                "模组（Mods）",
                                format!(
                                    "{} / {}",
                                    ver.stats.enabled_mods,
                                    ver.stats.enabled_mods + ver.stats.disabled_mods
                                ),
                                "已启用 / 总计",
                            ))
                        })
                        .when(has_saves, |row| {
                            row.child(stat_card(
                                "存档世界",
                                ver.stats.saves_count.to_string(),
                                "saves/ 独立存档",
                            ))
                        })
                        .when(has_rp, |row| {
                            row.child(stat_card(
                                "资源包",
                                ver.stats.resourcepacks_count.to_string(),
                                "resourcepacks/",
                            ))
                        })
                        .when(has_sp, |row| {
                            row.child(stat_card(
                                "光影包",
                                ver.stats.shaderpacks_count.to_string(),
                                "shaderpacks/",
                            ))
                        }),
                )
            })
            // 快捷打开目录：仅显示版本文件夹下真实存在的对应文件夹按钮
            .child(
                div()
                    .p(px(15.))
                    .rounded(px(14.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(colors.text)
                            .child("快捷打开版本目录"),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(8.))
                            .child(dir_btn("ver-open-root", "版本根目录", root_dir))
                            .when(has_mods, |this| {
                                this.child(dir_btn("ver-open-mods", "mods 模组目录", mods_dir))
                            })
                            .when(has_config, |this| {
                                this.child(dir_btn(
                                    "ver-open-config",
                                    "config 配置目录",
                                    config_dir,
                                ))
                            })
                            .when(has_saves, |this| {
                                this.child(dir_btn("ver-open-saves", "saves 存档目录", saves_dir))
                            })
                            .when(has_rp, |this| {
                                this.child(dir_btn("ver-open-rp", "resourcepacks", rp_dir))
                            })
                            .when(has_sp, |this| {
                                this.child(dir_btn("ver-open-sp", "shaderpacks", sp_dir))
                            })
                            .when(has_screenshots, |this| {
                                this.child(dir_btn(
                                    "ver-open-screenshots",
                                    "screenshots 截图",
                                    screenshots_dir,
                                ))
                            })
                            .when(has_logs, |this| {
                                this.child(dir_btn("ver-open-logs", "logs 日志目录", logs_dir))
                            }),
                    ),
            ),
    )
}

/// 2.2 版本独立模组管理页（全面防窄宽挤压：标题与工具栏分两行可换行，列表行左右严格分配宽度）
fn render_ver_mods_tab(
    page: &VersionManagePage,
    ver: ScannedVersion,
    cx: &mut Context<VersionManagePage>,
) -> impl IntoElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let mods = page.current_mod_files.clone();
    let mods_dir = ver.version_dir.join("mods");
    let enabled_count = mods.iter().filter(|m| m.enabled).count();
    let disabled_count = mods.len().saturating_sub(enabled_count);
    let checking_updates = store.state.checking_mod_updates;
    let check_progress = store.state.mod_update_check_progress;
    let is_same_updates_ver =
        store.local_mod_updates_version_dir.as_deref() == Some(&ver.version_dir);
    let checking_this_ver = checking_updates && is_same_updates_ver;
    let updating_mods = store.state.updating_local_mods;
    let mod_updates = if is_same_updates_ver {
        store.state.local_mod_updates.clone()
    } else {
        std::collections::HashMap::new()
    };
    let local_mod_meta = store.local_mod_meta_cache.clone();
    let mcmod_db = store.state.mcmod_db.clone();
    let remote_icon_cache = store.download.read(cx).mod_icon_cache.clone();
    let updatable_count = mod_updates.values().filter(|u| u.has_update()).count();

    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        // 顶部标题与操作按钮（分两行且支持 flex_wrap，绝不把右侧按钮挤出窗口！）
        .child(
            div()
                .flex_shrink_0()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(17.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .truncate()
                                .child("模组管理（Mods）"),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(colors.muted)
                                .truncate()
                                .child(format!(
                                    "共 {} 个 Mod（已启用 {} / 已禁用 {}）· 通过 .jar ↔ .jar.disabled 无损启停",
                                    mods.len(),
                                    enabled_count,
                                    disabled_count
                                )),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("mods-mgr-open-folder")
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
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let _ = std::fs::create_dir_all(&mods_dir);
                                    this.store.update(cx, |s, cx| {
                                        s.open_path_in_explorer(&mods_dir, cx);
                                    });
                                }))
                                .child(Icon::new(IconName::FolderOpen).xsmall())
                                .child("打开 mods 目录"),
                        )
                        .child(
                            div()
                                .id("mods-mgr-refresh")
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
                                    this.reload_local_disk_views(cx);
                                    cx.notify();
                                }))
                                .child(Icon::new(IconName::RefreshCw).xsmall())
                                .child("刷新列表"),
                        )
                        .child(
                            div()
                                .id("mods-mgr-check-updates")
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
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.check_managing_mods_updates(cx);
                                }))
                                .child(if checking_updates {
                                    loading_spinner(colors.text).into_any_element()
                                } else {
                                    Icon::new(IconName::ArrowDown).xsmall().into_any_element()
                                })
                                .child(if checking_updates {
                                    match check_progress {
                                        Some((done, total)) if total > 0 && checking_this_ver => {
                                            format!("检查中 ({done}/{total})...")
                                        }
                                        _ => "正在检查更新...".to_string(),
                                    }
                                } else {
                                    "检查 Mod 更新".to_string()
                                }),
                        )
                        .when(updatable_count > 0, |this| {
                            this.child(
                                div()
                                    .id("mods-mgr-update-all")
                                    .px(px(12.))
                                    .py(px(6.))
                                    .rounded(px(9.))
                                    .bg(colors.mint)
                                    .text_color(colors.mint_fg)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .cursor_pointer()
                                    .hover(|s| s.opacity(0.9))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.update_all_local_mods(cx);
                                    }))
                                    .when(updating_mods, |el| {
                                        el.child(loading_spinner(colors.mint_fg))
                                    })
                                    .child(if updating_mods {
                                        "正在更新中...".to_string()
                                    } else {
                                        format!("一键更新全部 ({updatable_count})")
                                    }),
                            )
                        })
                        .child(
                            div()
                                .id("mods-mgr-go-modrinth")
                                .px(px(12.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(colors.accent)
                                .text_color(colors.accent_fg)
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.accent_hover))
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(NavAction::SwitchToDownloadTab(
                                        DownloadTab::ModrinthMod,
                                    ));
                                }))
                                .child("去 Modrinth 找模组"),
                        ),
                ),
        )
        // 本地 Mod 列表区（带原生滚动条 + 防穿透）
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
                .child(smooth_scroll_y_in_card(
                    ("mods-mgr-list-scroll", page.page_id),
                    &page.scroll_handle,
                    10.0,
                    if mods.is_empty() {
                        div()
                            .w_full()
                            .py(px(48.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(12.5))
                            .text_color(colors.muted)
                            .child("mods/ 目录为空；可将 .jar 文件放入目录或前往 Modrinth 下载")
                            .into_any_element()
                    } else {
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(7.))
                            .children(mods.into_iter().enumerate().map(|(idx, entry)| {
                                let path_toggle = entry.path.clone();
                                let path_delete = entry.path.clone();
                                let path_update = entry.path.clone();
                                let size_str = format_file_size(entry.size_bytes);
                                let update_info = mod_updates.get(&entry.path).cloned();
                                let jar_meta = local_mod_meta.get(&entry.path);

                                // 优先显示 Modrinth 反查项目名 → JAR 元数据声明名 → 本地文件名
                                let title_display = update_info
                                    .as_ref()
                                    .map(|u| u.project_title.clone())
                                    .or_else(|| jar_meta.and_then(|m| m.display_name.clone()))
                                    .unwrap_or_else(|| entry.display_name.clone());

                                // 图标优先级：本地 JAR 内嵌图标 → Modrinth 远程缓存图标（自动反查或更新检查） → 默认方块占位图标
                                let remote_icon_url = update_info
                                    .as_ref()
                                    .and_then(|u| u.icon_url.as_deref())
                                    .or_else(|| {
                                        jar_meta.and_then(|m| m.remote_icon_url.as_deref())
                                    })
                                    .map(str::trim)
                                    .filter(|u| !u.is_empty());
                                let icon_path: Option<PathBuf> = jar_meta
                                    .and_then(|m| m.icon_path.as_ref())
                                    .filter(|p| p.is_file())
                                    .cloned()
                                    .or_else(|| {
                                        remote_icon_url
                                            .and_then(|u| remote_icon_cache.get(u))
                                            .filter(|p| p.is_file())
                                            .cloned()
                                    });

                                // 多级匹配 MC 百科词条（JAR modid → Modrinth slug/title → JAR 名称 → 文件名兜底）
                                let modrinth_slug = update_info
                                    .as_ref()
                                    .map(|u| u.project_slug.as_str())
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        jar_meta
                                            .and_then(|m| m.modrinth_slug.as_deref())
                                            .filter(|s| !s.is_empty())
                                    });
                                let mcmod_entry = mcmod_db.as_deref().and_then(|db| {
                                    db.lookup_local_mod(
                                        jar_meta.and_then(|m| m.mod_id.as_deref()),
                                        modrinth_slug,
                                        update_info
                                            .as_ref()
                                            .map(|u| u.project_title.as_str())
                                            .or_else(|| {
                                                jar_meta.and_then(|m| m.display_name.as_deref())
                                            }),
                                        &entry.display_name,
                                    )
                                });
                                let mcmod_zh_badge = mcmod_entry
                                    .and_then(|e| e.localized_zh_name())
                                    .filter(|zh| !title_display.contains(zh))
                                    .map(str::to_string);
                                let (mcmod_url, mcmod_exact, mcmod_tooltip) =
                                    if let Some(mc_entry) = mcmod_entry {
                                        let label = mc_entry
                                            .localized_zh_name()
                                            .unwrap_or(&mc_entry.en_name);
                                        let tip = if label.is_empty() {
                                            "前往 MC 百科查看模组词条".to_string()
                                        } else {
                                            format!("前往 MC 百科查看「{label}」")
                                        };
                                        (mc_entry.page_url(), true, tip)
                                    } else {
                                        let keyword = jar_meta
                                            .and_then(|m| m.display_name.as_deref())
                                            .or_else(|| {
                                                update_info
                                                    .as_ref()
                                                    .map(|u| u.project_title.as_str())
                                            })
                                            .or_else(|| jar_meta.and_then(|m| m.mod_id.as_deref()))
                                            .unwrap_or(&entry.display_name);
                                        (
                                            mcmod_search_url(keyword),
                                            false,
                                            format!("未精确匹配词条，点击在 MC 百科搜索「{keyword}」"),
                                        )
                                    };

                                let latest_ver_opt =
                                    update_info.as_ref().and_then(|u| u.latest_version.clone());
                                let source_badge = update_info
                                    .as_ref()
                                    .map(|u| u.source.display_name());
                                let cur_ver_label = update_info
                                    .as_ref()
                                    .map(|u| {
                                        let v = u.current_version_number.trim();
                                        if v.starts_with('v')
                                            || v.starts_with('V')
                                            || v.chars().any(|c| c.is_ascii_alphabetic())
                                        {
                                            v.to_string()
                                        } else {
                                            format!("v{v}")
                                        }
                                    })
                                    .or_else(|| {
                                        jar_meta
                                            .and_then(|m| m.version.as_deref())
                                            .map(|v| {
                                                if v.starts_with('v') || v.starts_with('V') {
                                                    v.to_string()
                                                } else {
                                                    format!("v{v}")
                                                }
                                            })
                                    });
                                let is_latest = update_info
                                    .as_ref()
                                    .is_some_and(|u| u.latest_version.is_none());
                                let is_queued_check = checking_this_ver && update_info.is_none();

                                div()
                                    .id(("mod-entry-row", idx))
                                    .w_full()
                                    .px(px(12.))
                                    .py(px(9.))
                                    .rounded(px(10.))
                                    .bg(colors.sidebar)
                                    .border_1()
                                    .border_color(if latest_ver_opt.is_some() {
                                        colors.accent
                                    } else {
                                        colors.border
                                    })
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(10.))
                                    // 左侧 Mod 图标（JAR 内置优先 → Modrinth 远程缓存 → 默认占位）
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .w(px(34.))
                                            .h(px(34.))
                                            .rounded(px(8.))
                                            .bg(colors.card)
                                            .border_1()
                                            .border_color(colors.border)
                                            .overflow_hidden()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(!entry.enabled, |el| el.opacity(0.55))
                                            .child(if let Some(path) = icon_path {
                                                img(path)
                                                    .w(px(34.))
                                                    .h(px(34.))
                                                    .rounded(px(8.))
                                                    .object_fit(ObjectFit::Cover)
                                                    .into_any_element()
                                            } else {
                                                Icon::new(IconName::Blocks)
                                                    .small()
                                                    .text_color(colors.muted)
                                                    .into_any_element()
                                            }),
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
                                                    .w_full()
                                                    .min_w(px(0.))
                                                    .flex()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap(px(6.))
                                                    .child(
                                                        div()
                                                            .min_w(px(0.))
                                                            .text_size(px(13.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(if entry.enabled {
                                                                colors.text
                                                            } else {
                                                                colors.muted
                                                            })
                                                            .truncate()
                                                            .child(title_display),
                                                    )
                                                    .when_some(mcmod_zh_badge, |el, zh| {
                                                        el.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .px(px(6.))
                                                                .py(px(1.))
                                                                .rounded(px(5.))
                                                                .bg(colors.card)
                                                                .text_size(px(10.5))
                                                                .text_color(colors.muted)
                                                                .child(zh),
                                                        )
                                                    })
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(6.))
                                                            .py(px(1.))
                                                            .rounded(px(5.))
                                                            .bg(if entry.enabled {
                                                                colors.mint_soft
                                                            } else {
                                                                colors.card
                                                            })
                                                            .text_size(px(10.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(if entry.enabled {
                                                                colors.mint
                                                            } else {
                                                                colors.muted
                                                            })
                                                            .child(if entry.enabled {
                                                                "已启用"
                                                            } else {
                                                                "已禁用"
                                                            }),
                                                    )
                                                    .when(is_queued_check, |el| {
                                                        el.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .px(px(6.))
                                                                .py(px(1.))
                                                                .rounded(px(5.))
                                                                .bg(colors.card)
                                                                .text_size(px(10.))
                                                                .text_color(colors.muted)
                                                                .child("检查中…"),
                                                        )
                                                    })
                                                    .when_some(source_badge, |el, src| {
                                                        el.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .px(px(6.))
                                                                .py(px(1.))
                                                                .rounded(px(5.))
                                                                .bg(colors.card)
                                                                .text_size(px(10.))
                                                                .text_color(colors.muted)
                                                                .child(src),
                                                        )
                                                    })
                                                    .when_some(cur_ver_label, |el, v| {
                                                        el.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .px(px(6.))
                                                                .py(px(1.))
                                                                .rounded(px(5.))
                                                                .bg(colors.card)
                                                                .text_size(px(10.))
                                                                .text_color(colors.muted)
                                                                .child(v),
                                                        )
                                                    })
                                                    .when(is_latest, |el| {
                                                        el.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .px(px(6.))
                                                                .py(px(1.))
                                                                .rounded(px(5.))
                                                                .bg(colors.mint_soft)
                                                                .text_size(px(10.))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(colors.mint)
                                                                .child("已是最新"),
                                                        )
                                                    })
                                                    .when_some(latest_ver_opt.as_ref(), |el, lv| {
                                                        el.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .px(px(6.))
                                                                .py(px(1.))
                                                                .rounded(px(5.))
                                                                .bg(colors.accent_soft)
                                                                .text_size(px(10.))
                                                                .font_weight(FontWeight::BOLD)
                                                                .text_color(colors.beak)
                                                                .child(format!(
                                                                    "可更新 → {}",
                                                                    lv.version_label()
                                                                )),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(colors.muted)
                                                    .truncate()
                                                    .child(format!(
                                                        "{} · {size_str}",
                                                        entry.file_name
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.))
                                            .flex_shrink_0()
                                            .when_some(latest_ver_opt, |row, new_ver| {
                                                row.child(
                                                    div()
                                                        .id(("mod-update-single-btn", idx))
                                                        .px(px(10.))
                                                        .py(px(5.))
                                                        .rounded(px(8.))
                                                        .bg(colors.mint)
                                                        .text_size(px(11.5))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(colors.mint_fg)
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.update_single_local_mod(
                                                                    path_update.clone(),
                                                                    new_ver.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child("更新"),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id(("mod-mcmod-btn", idx))
                                                    .px(px(9.))
                                                    .py(px(5.))
                                                    .rounded(px(8.))
                                                    .bg(colors.card)
                                                    .border_1()
                                                    .border_color(colors.border)
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(4.))
                                                    .text_size(px(11.5))
                                                    .font_weight(if mcmod_exact {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(if mcmod_exact {
                                                        colors.text
                                                    } else {
                                                        colors.muted
                                                    })
                                                    .cursor_pointer()
                                                    .hover(|s| {
                                                        s.bg(colors.accent_soft)
                                                            .border_color(colors.accent)
                                                    })
                                                    .tooltip(move |window, cx| {
                                                        Tooltip::new(mcmod_tooltip.clone())
                                                            .build(window, cx)
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.store.update(cx, |s, cx| {
                                                                s.open_external_url(&mcmod_url, cx);
                                                            });
                                                        },
                                                    ))
                                                    .child(
                                                        Icon::new(IconName::Globe)
                                                            .xsmall()
                                                            .text_color(colors.muted),
                                                    )
                                                    .child("MC 百科 ↗"),
                                            )
                                            .child(
                                                div()
                                                    .id(("mod-toggle-btn", idx))
                                                    .px(px(10.))
                                                    .py(px(5.))
                                                    .rounded(px(8.))
                                                    .bg(if entry.enabled {
                                                        colors.card
                                                    } else {
                                                        colors.accent
                                                    })
                                                    .border_1()
                                                    .border_color(colors.border)
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if entry.enabled {
                                                        colors.text
                                                    } else {
                                                        colors.accent_fg
                                                    })
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.toggle_local_mod(&path_toggle, cx);
                                                        },
                                                    ))
                                                    .child(if entry.enabled {
                                                        "禁用"
                                                    } else {
                                                        "启用"
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .id(("mod-delete-btn", idx))
                                                    .w(px(28.))
                                                    .h(px(28.))
                                                    .rounded(px(8.))
                                                    .bg(colors.card)
                                                    .border_1()
                                                    .border_color(colors.border)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.delete_local_mod(&path_delete, cx);
                                                        },
                                                    ))
                                                    .child(
                                                        Icon::new(IconName::Trash)
                                                            .xsmall()
                                                            .text_color(colors.wattle),
                                                    ),
                                            ),
                                    )
                            }))
                            .into_any_element()
                    },
                )),
        )
}

/// 2.3 存档、资源包、光影包与 Mod 组合管理页（支持 Windows NTFS Junction 跨版本共享与 Mod 组合热切）
fn render_ver_content_tab(
    page: &VersionManagePage,
    ver: ScannedVersion,
    window: &mut Window,
    cx: &mut Context<VersionManagePage>,
) -> impl IntoElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let active_picker = page.active_resource_link_picker;
    let shared_dirs = store.state.config.shared_resource_dirs.clone();
    let snapshot = page
        .content_snapshot
        .as_ref()
        .filter(|s| s.version_dir == ver.version_dir);

    let other_versions: Vec<ScannedVersion> = store
        .state
        .all_versions()
        .into_iter()
        .map(|(_, v)| v.clone())
        .filter(|other| other.version_dir != ver.version_dir)
        .collect();

    let saves_list = snapshot.map(|s| s.saves_list.clone()).unwrap_or_default();

    let mut resource_cards = Vec::with_capacity(SharedResourceKind::ALL.len());
    for (kind_idx, kind) in SharedResourceKind::ALL.into_iter().enumerate() {
        let dir = ver.version_dir.join(kind.dir_name());
        let dir_snap = snapshot.and_then(|s| s.dirs.get(&kind));
        let status = dir_snap
            .map(|s| s.status.clone())
            .unwrap_or(ResourceLinkStatus::Missing);
        let linked_entry_count = dir_snap.and_then(|s| s.linked_entry_count);
        let is_mods = kind == SharedResourceKind::Mods;
        let supports_global = kind.supports_global_sharing();
        let global_shared_target = if supports_global {
            shared_dirs.get(kind.dir_name()).cloned()
        } else {
            None
        };

        let (
            badge_text,
            badge_bg,
            badge_fg,
            count_opt,
            path_desc,
            can_open,
            is_linked,
            non_empty_local_count,
            already_matches_global,
        ) = match &status {
            ResourceLinkStatus::Linked {
                target,
                target_exists: true,
            } => {
                let entry_count = linked_entry_count.unwrap_or(0);
                let matches_global = global_shared_target
                    .as_ref()
                    .is_some_and(|g| paths_point_to_same_dir(target, g));
                (
                    "Junction 已链接",
                    colors.mint.opacity(0.16),
                    colors.mint,
                    Some(entry_count),
                    format!("→ {}", target.display()),
                    true,
                    true,
                    0usize,
                    matches_global,
                )
            }
            ResourceLinkStatus::Linked {
                target,
                target_exists: false,
            } => (
                "目标目录缺失",
                colors.wattle.opacity(0.16),
                colors.wattle,
                None,
                format!("→ {}（目标不存在或已被移动）", target.display()),
                false,
                true,
                0usize,
                false,
            ),
            ResourceLinkStatus::LocalDir { entry_count } => (
                "独立目录",
                colors.sidebar,
                colors.muted,
                Some(*entry_count),
                dir.display().to_string(),
                true,
                false,
                *entry_count,
                false,
            ),
            ResourceLinkStatus::Missing => (
                "尚未创建",
                colors.sidebar,
                colors.muted,
                None,
                dir.display().to_string(),
                false,
                false,
                0usize,
                false,
            ),
        };

        let is_non_empty_local = non_empty_local_count > 0;
        let can_link = !is_non_empty_local;
        let is_picker_open = can_link && active_picker == Some(kind);

        let title_text = match count_opt {
            Some(n) => format!("{}（{} · {} 项）", kind.display_zh(), kind.dir_name(), n),
            None => kind.title_with_dir().to_string(),
        };
        let dir_for_open = dir.clone();
        let link_btn_label = if is_picker_open {
            "收起选择"
        } else if is_linked {
            if is_mods {
                "切换组合"
            } else {
                "更换目标"
            }
        } else if is_mods {
            "链接组合"
        } else {
            "链接目录"
        };

        let global_for_panel = global_shared_target.clone();
        let picker_reveal = reveal_panel(
            (
                "ver-res-picker-reveal",
                page.page_id.wrapping_mul(17).wrapping_add(kind_idx as u64),
            ),
            is_picker_open,
            window,
            cx,
            |cx| {
                div().w_full().pt(px(10.)).child(
                    div()
                        .w_full()
                        .p(px(11.))
                        .rounded(px(10.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .when(is_mods, |panel| {
                            panel.child(
                                div()
                                    .id(("ver-mods-pick-browse-primary", kind_idx))
                                    .w_full()
                                    .px(px(10.))
                                    .py(px(9.))
                                    .rounded(px(8.))
                                    .bg(colors.accent)
                                    .text_color(colors.accent_fg)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(6.))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.accent_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.browse_and_link_current_version_resource(kind, cx);
                                    }))
                                    .child(Icon::new(IconName::FolderOpen).xsmall())
                                    .child("浏览选择电脑中的 Mod 组合文件夹..."),
                            )
                        })
                        .when(supports_global, |panel| {
                            panel.child(match global_for_panel {
                                Some(shared_path) => {
                                    let target_display = shared_path.display().to_string();
                                    div()
                                        .id(("ver-res-pick-global", kind_idx))
                                        .w_full()
                                        .px(px(10.))
                                        .py(px(8.))
                                        .rounded(px(8.))
                                        .bg(colors.card)
                                        .border_1()
                                        .border_color(colors.mint.opacity(0.45))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.link_current_version_resource_to(
                                                kind,
                                                shared_path.clone(),
                                                cx,
                                            );
                                        }))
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
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(colors.text)
                                                        .child("同步到全局共享源目录（推荐）"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(colors.muted)
                                                        .truncate()
                                                        .child(target_display),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(8.))
                                                .py(px(3.))
                                                .rounded(px(6.))
                                                .bg(colors.mint.opacity(0.16))
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(colors.mint)
                                                .child("立即同步"),
                                        )
                                        .into_any_element()
                                }
                                None => div()
                                    .w_full()
                                    .px(px(10.))
                                    .py(px(7.))
                                    .rounded(px(8.))
                                    .bg(colors.card.opacity(0.6))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(11.))
                                            .text_color(colors.muted)
                                            .child("提示：在「设置 → 跨版本资源共享」配置全局源后，可在此一键同步且新版本自动生效"),
                                    )
                                    .child(
                                        div()
                                            .id(("ver-res-go-settings", kind_idx))
                                            .flex_shrink_0()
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
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(NavAction::SwitchRoute(AppRoute::Settings));
                                            }))
                                            .child("前往设置"),
                                    )
                                    .into_any_element(),
                            })
                        })
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.muted)
                                .child(if is_mods {
                                    "或直接链接到本机其他版本的 mods/ 文件夹：".to_string()
                                } else {
                                    format!("链接到其他版本的 {}/ 文件夹：", kind.dir_name())
                                }),
                        )
                        .child(if other_versions.is_empty() {
                            div()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(8.))
                                .bg(colors.card)
                                .text_size(px(11.5))
                                .text_color(colors.muted)
                                .child("暂无其他已安装版本可供跨版本链接")
                                .into_any_element()
                        } else {
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap(px(5.))
                                .children(other_versions.iter().enumerate().map(|(v_idx, other)| {
                                    let other_sub = other.version_dir.join(kind.dir_name());
                                    let other_status_label = snapshot
                                        .and_then(|s| {
                                            s.other_version_labels
                                                .get(&(other.version_dir.clone(), kind))
                                                .cloned()
                                        })
                                        .unwrap_or_else(|| "未创建（自动新建）".to_string());

                                    div()
                                        .id(("ver-res-pick-ver", kind_idx * 10000 + v_idx))
                                        .w_full()
                                        .px(px(10.))
                                        .py(px(7.))
                                        .rounded(px(8.))
                                        .bg(colors.card)
                                        .border_1()
                                        .border_color(colors.border)
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.link_current_version_resource_to(
                                                kind,
                                                other_sub.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(8.))
                                                .child(loader_icon_badge(
                                                    other.loader_kind,
                                                    22.0,
                                                    0.0,
                                                ))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w(px(0.))
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(colors.text)
                                                        .truncate()
                                                        .child(other.name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_size(px(10.5))
                                                        .text_color(colors.muted)
                                                        .child(format!("MC {}", other.mc_version)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(px(11.))
                                                .text_color(colors.muted)
                                                .child(other_status_label),
                                        )
                                }))
                                .into_any_element()
                        })
                        .when(!is_mods, |panel| {
                            panel.child(
                                div()
                                    .id(("ver-res-pick-browse", kind_idx))
                                    .w_full()
                                    .px(px(10.))
                                    .py(px(7.))
                                    .rounded(px(8.))
                                    .bg(colors.card)
                                    .border_1()
                                    .border_color(colors.border)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(6.))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.text)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.browse_and_link_current_version_resource(kind, cx);
                                    }))
                                    .child(Icon::new(IconName::FolderOpen).xsmall())
                                    .child("浏览选择电脑任意文件夹..."),
                            )
                        }),
                )
            },
        );

        let card = div()
            .w_full()
            .flex_shrink_0()
            .p(px(14.))
            .rounded(px(13.))
            .bg(colors.card)
            .border_1()
            .border_color(if is_linked {
                colors.mint.opacity(0.45)
            } else {
                colors.border
            })
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(200.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.text)
                                            .child(title_text),
                                    )
                                    .child(
                                        div()
                                            .px(px(7.))
                                            .py(px(2.))
                                            .rounded(px(6.))
                                            .bg(badge_bg)
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(badge_fg)
                                            .child(badge_text),
                                    )
                                    .when(already_matches_global, |row| {
                                        row.child(
                                            div()
                                                .px(px(7.))
                                                .py(px(2.))
                                                .rounded(px(6.))
                                                .bg(colors.accent_soft)
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(colors.beak)
                                                .child("与全局设置一致"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(if is_linked {
                                        colors.text.opacity(0.8)
                                    } else {
                                        colors.muted
                                    })
                                    .truncate()
                                    .child(path_desc),
                            )
                            .when(is_mods, |col| {
                                col.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(colors.muted)
                                        .child("用途：方便为当前版本热切不同的 Mod 组合文件夹（不参与全局跨版本共享）"),
                                )
                            })
                            .when(kind == SharedResourceKind::Saves, |col| {
                                col.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(colors.muted)
                                        .child("提示：跨 Minecraft 大版本共享存档可能引发区块格式不兼容，建议优先共享资源包与光影包"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .flex_shrink_0()
                            .when(can_open, |row| {
                                row.child(
                                    div()
                                        .id(("ver-res-open", kind_idx))
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(8.))
                                        .bg(colors.sidebar)
                                        .border_1()
                                        .border_color(colors.border)
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.))
                                        .text_size(px(11.5))
                                        .text_color(colors.text)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store.update(cx, |s, cx| {
                                                s.open_path_in_explorer(&dir_for_open, cx);
                                            });
                                        }))
                                        .child(Icon::new(IconName::FolderOpen).xsmall())
                                        .child("打开目录"),
                                )
                            })
                            .when(
                                supports_global
                                    && global_shared_target.is_some()
                                    && can_link
                                    && !already_matches_global,
                                |row| {
                                    row.child(
                                        div()
                                            .id(("ver-res-sync-global", kind_idx))
                                            .px(px(10.))
                                            .py(px(6.))
                                            .rounded(px(8.))
                                            .bg(colors.mint.opacity(0.16))
                                            .border_1()
                                            .border_color(colors.mint.opacity(0.45))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(colors.mint)
                                            .cursor_pointer()
                                            .hover(|s| s.opacity(0.88))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.sync_current_version_resource_to_global(
                                                    kind, cx,
                                                );
                                            }))
                                            .child("同步全局设置"),
                                    )
                                },
                            )
                            .when(can_link, |row| {
                                row.child(
                                    div()
                                        .id(("ver-res-link-toggle", kind_idx))
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(8.))
                                        .bg(if is_picker_open {
                                            colors.accent
                                        } else {
                                            colors.accent_soft
                                        })
                                        .border_1()
                                        .border_color(colors.accent.opacity(0.5))
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if is_picker_open {
                                            colors.accent_fg
                                        } else {
                                            colors.beak
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_resource_link_picker(kind, cx);
                                        }))
                                        .child(link_btn_label),
                                )
                            })
                            .when(is_non_empty_local, |row| {
                                let tip = format!(
                                    "当前目录已有 {non_empty_local_count} 个本地文件，为避免覆盖暂无法创建链接；请先打开目录清空或移走文件后再试"
                                );
                                row.child(
                                    div()
                                        .id(("ver-res-non-empty-disabled", kind_idx))
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(8.))
                                        .bg(colors.sidebar)
                                        .border_1()
                                        .border_color(colors.border)
                                        .text_size(px(11.5))
                                        .text_color(colors.muted)
                                        .cursor_default()
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(tip.clone()).build(window, cx)
                                        })
                                        .child("目录非空，无法链接"),
                                )
                            })
                            .when(is_linked, |row| {
                                row.child(
                                    div()
                                        .id(("ver-res-unlink", kind_idx))
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(8.))
                                        .bg(colors.sidebar)
                                        .border_1()
                                        .border_color(colors.border)
                                        .text_size(px(11.5))
                                        .text_color(colors.wattle)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.unlink_current_version_resource(kind, cx);
                                        }))
                                        .child("解除链接"),
                                )
                            }),
                    ),
            )
            .when_some(picker_reveal, |card, panel| card.child(panel));

        resource_cards.push(card);
    }

    smooth_scroll_y(
        ("ver-content-scroll", page.page_id),
        &page.scroll_handle,
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(200.))
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.text)
                                    .child("存档与资源管理"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(colors.muted)
                                    .child(
                                        "支持使用目录联接（Junction）跨版本共享资源包/光影包，或为 mods 切换不同 Mod 组合；已有文件的独立目录不可直接创建链接以防误改",
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("ver-content-refresh-btn")
                            .flex_shrink_0()
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .bg(colors.card)
                            .border_1()
                            .border_color(colors.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(11.5))
                            .text_color(colors.text)
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.card_hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reload_local_disk_views(cx);
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::RefreshCw).xsmall())
                            .child("刷新状态"),
                    ),
            )
            .children(resource_cards)
            .when(!saves_list.is_empty(), |this| {
                this.child(
                    div()
                        .p(px(12.))
                        .rounded(px(12.))
                        .bg(colors.card)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.muted)
                                .child(format!("当前可见的世界存档（{}）：", saves_list.len())),
                        )
                        .children(saves_list.into_iter().map(|name| {
                            div()
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(8.))
                                .bg(colors.sidebar)
                                .text_size(px(12.5))
                                .text_color(colors.text)
                                .truncate()
                                .child(name)
                        })),
                )
            }),
    )
}

/// 2.4 版本独立设置与实例运维页（独立内存/Java/JVM参数/分辨率覆写 + 重命名/校验/安全删除）
fn render_ver_settings_tab(
    page: &VersionManagePage,
    ver: ScannedVersion,
    window: &mut Window,
    cx: &mut Context<VersionManagePage>,
) -> impl IntoElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let req_java = required_java_major(&ver.mc_version, None);
    let root_dir = ver.version_dir.clone();
    let cfg = page.settings.clone();
    let global_mem = store.state.config.max_memory_mb;
    let global_java = store.state.config.default_java_path.clone();
    let verifying = store.state.verifying_integrity;
    let confirming_delete = page.confirming_delete;
    let javas = store.state.java_installations.clone();
    let sys_mem = store.state.system_memory;

    let info_row = |k: &'static str, v: String| {
        div()
            .w_full()
            .py(px(7.))
            .border_b_1()
            .border_color(colors.border)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.))
                    .text_color(colors.muted)
                    .child(k),
            )
            .child(
                div()
                    .min_w(px(0.))
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.text)
                    .truncate()
                    .child(v),
            )
    };

    let total_mb = sys_mem.total_mb.max(1024);
    let used_mb = sys_mem.used_mb.min(total_mb);
    let alloc_max_mb = sys_mem.allocatable_max_mb();
    let effective_alloc_mb = cfg.max_memory_mb.unwrap_or(global_mem).min(alloc_max_mb);
    let free_after_mb = total_mb.saturating_sub(used_mb.saturating_add(effective_alloc_mb));
    let used_ratio = (used_mb as f32 / total_mb as f32).clamp(0.0, 1.0);
    let alloc_ratio = (effective_alloc_mb as f32 / total_mb as f32).clamp(0.0, 1.0 - used_ratio);
    let smooth_used_ratio = animated_ratio("ver-mem-used-ratio", used_ratio, window, cx);
    let smooth_alloc_ratio = animated_ratio("ver-mem-alloc-ratio", alloc_ratio, window, cx);
    let ver_name_for_delete = ver.name.clone();
    let delete_anchor_for_track = page.delete_focus_anchor.clone();
    let delete_confirm_panel = reveal_panel(
        ("ver-delete-confirm-reveal", page.page_id),
        confirming_delete,
        window,
        cx,
        |cx| {
            div().w_full().pt(px(12.)).child(
                div()
                    .w_full()
                    .p(px(11.))
                    .rounded(px(10.))
                    .bg(colors.sidebar)
                    .border_1()
                    .border_color(colors.wattle)
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(180.))
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.wattle)
                            .child(format!(
                                "危险操作：将永久删除版本「{ver_name_for_delete}」及其隔离目录下的全部存档与 Mod，无法恢复！"
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .id("ver-delete-cancel-btn")
                                    .px(px(10.))
                                    .py(px(5.))
                                    .rounded(px(8.))
                                    .bg(colors.card)
                                    .border_1()
                                    .border_color(colors.border)
                                    .text_size(px(11.5))
                                    .text_color(colors.text)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirming_delete = false;
                                        this.delete_focus_anchor.cancel_focus();
                                        cx.notify();
                                    }))
                                    .child("取消"),
                            )
                            .child(
                                delete_anchor_for_track.track(
                                    div()
                                        .id("ver-delete-confirm-btn")
                                        .px(px(11.))
                                        .py(px(5.))
                                        .rounded(px(8.))
                                        .bg(colors.wattle)
                                        .shadow_sm()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(gpui_kit::white())
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.92))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.delete_managing_version(cx);
                                        }))
                                        .child("确认永久删除"),
                                ),
                            ),
                    ),
            )
        },
    );
    let quick_mem_presets: Vec<u32> = [2048u32, 4096, 6144, 8192, 12288, 16384]
        .into_iter()
        .filter(|&mb| mb <= alloc_max_mb)
        .collect();

    let res_presets: &[(Option<(u32, u32)>, &'static str)] = &[
        (None, "默认分辨率"),
        (Some((854, 480)), "854 × 480"),
        (Some((1280, 720)), "1280 × 720"),
        (Some((1600, 900)), "1600 × 900"),
        (Some((1920, 1080)), "1920 × 1080"),
    ];
    let cur_res = match (cfg.window_width, cfg.window_height) {
        (Some(w), Some(h)) => Some((w, h)),
        _ => None,
    };

    smooth_scroll_y_with_focus_anchor(
        ("ver-settings-scroll", page.page_id),
        &page.scroll_handle,
        page.delete_focus_anchor.clone(),
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            // 顶部标题行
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
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.text)
                                    .child("版本独立设置与维护"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(colors.muted)
                                    .child("所有覆写保存在版本目录 hatchy-version.toml，留空项自动继承全局设置"),
                            ),
                    )
                    .when(!cfg.is_default(), |this| {
                        this.child(
                            div()
                                .id("ver-cfg-reset-all")
                                .px(px(11.))
                                .py(px(6.))
                                .rounded(px(8.))
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .text_size(px(11.5))
                                .text_color(colors.muted)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover).text_color(colors.text))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_version_settings(window, cx);
                                }))
                                .child("全部恢复继承全局"),
                        )
                    }),
            )
            // 一、版本基础信息摘要卡
            .child(
                div()
                    .p(px(14.))
                    .rounded(px(14.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .child(info_row("版本目录名", ver.name.clone()))
                    .child(info_row(
                        "核心与加载器",
                        format!("MC {} · {}", ver.mc_version, ver.loader_display()),
                    ))
                    .child(info_row(
                        "推荐 Java 运行时",
                        format!("Java {req_java} (64-bit)"),
                    ))
                    .child(info_row("版本隔离目录", root_dir.display().to_string())),
            )
            // 二、独立内存与 Java 覆写卡
            .child(
                div()
                    .p(px(14.))
                    .rounded(px(14.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    // 独立最大堆内存
                    .child(
                        div()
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
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(colors.text)
                                                    .child("独立最大堆内存（-Xmx）"),
                                            )
                                            .child(
                                                div()
                                                    .px(px(6.))
                                                    .py(px(1.))
                                                    .rounded(px(5.))
                                                    .bg(if cfg.max_memory_mb.is_some() {
                                                        colors.accent_soft
                                                    } else {
                                                        colors.sidebar
                                                    })
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if cfg.max_memory_mb.is_some() {
                                                        colors.beak
                                                    } else {
                                                        colors.muted
                                                    })
                                                    .child(if cfg.max_memory_mb.is_some() {
                                                        "独立覆写"
                                                    } else {
                                                        "继承全局"
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(colors.text)
                                                    .child(format!(
                                                        "{effective_alloc_mb} MB ({:.1} GB)",
                                                        effective_alloc_mb as f32 / 1024.0
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .id("ver-mem-refresh-btn")
                                                    .px(px(7.))
                                                    .py(px(3.))
                                                    .rounded(px(6.))
                                                    .bg(colors.sidebar)
                                                    .border_1()
                                                    .border_color(colors.border)
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(4.))
                                                    .text_size(px(10.5))
                                                    .text_color(colors.muted)
                                                    .cursor_pointer()
                                                    .hover(|s| {
                                                        s.bg(colors.card_hover)
                                                            .text_color(colors.text)
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.store.update(cx, |s, cx| {
                                                            s.refresh_system_memory_now(true, cx);
                                                        });
                                                        this.rebuild_version_memory_slider(cx);
                                                    }))
                                                    .child(Icon::new(IconName::RefreshCw).xsmall())
                                                    .child("刷新内存"),
                                            ),
                                    ),
                            )
                            // 设备已使用 + 将分配内存双段可视化指示条
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(10.))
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
                                                    .gap(px(12.))
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap(px(5.))
                                                            .text_size(px(11.))
                                                            .text_color(colors.muted)
                                                            .child(
                                                                div()
                                                                    .w(px(8.))
                                                                    .h(px(8.))
                                                                    .rounded(px(999.))
                                                                    .bg(hex(0x94A3B8)),
                                                            )
                                                            .child(format!(
                                                                "设备已使用 {:.1} GB",
                                                                used_mb as f32 / 1024.0
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap(px(5.))
                                                            .text_size(px(11.))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(colors.text)
                                                            .child(
                                                                div()
                                                                    .w(px(8.))
                                                                    .h(px(8.))
                                                                    .rounded(px(999.))
                                                                    .bg(colors.accent),
                                                            )
                                                            .child(format!(
                                                                "将分配 {:.1} GB",
                                                                effective_alloc_mb as f32 / 1024.0
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(colors.muted)
                                                    .child(format!(
                                                        "分配后剩余 {:.1} GB / 总计 {:.1} GB",
                                                        free_after_mb as f32 / 1024.0,
                                                        total_mb as f32 / 1024.0
                                                    )),
                                            ),
                                    ),
                            )
                            // 原生可拖拽内存滑条
                            .child(
                                div()
                                    .w_full()
                                    .py(px(3.))
                                    .child(Slider::new(&page.ver_memory_slider)),
                            )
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
                                            .text_size(px(11.))
                                            .text_color(colors.muted)
                                            .child(format!(
                                                "可分配上限：{:.1} GB",
                                                alloc_max_mb as f32 / 1024.0
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .flex_wrap()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .id("ver-mem-inherit-btn")
                                                    .px(px(9.))
                                                    .py(px(4.))
                                                    .rounded(px(7.))
                                                    .bg(if cfg.max_memory_mb.is_none() {
                                                        colors.accent
                                                    } else {
                                                        colors.sidebar
                                                    })
                                                    .border_1()
                                                    .border_color(if cfg.max_memory_mb.is_none() {
                                                        colors.accent
                                                    } else {
                                                        colors.border
                                                    })
                                                    .text_size(px(11.5))
                                                    .font_weight(if cfg.max_memory_mb.is_none() {
                                                        FontWeight::BOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(if cfg.max_memory_mb.is_none() {
                                                        colors.accent_fg
                                                    } else {
                                                        colors.text
                                                    })
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.set_version_memory_override(
                                                            None, window, cx,
                                                        );
                                                    }))
                                                    .child("继承全局"),
                                            )
                                            .children(quick_mem_presets.into_iter().map(|mb| {
                                                let selected = cfg.max_memory_mb == Some(mb);
                                                div()
                                                    .id(("ver-mem-preset", mb as usize))
                                                    .px(px(9.))
                                                    .py(px(4.))
                                                    .rounded(px(7.))
                                                    .bg(if selected {
                                                        colors.accent
                                                    } else {
                                                        colors.sidebar
                                                    })
                                                    .border_1()
                                                    .border_color(if selected {
                                                        colors.accent
                                                    } else {
                                                        colors.border
                                                    })
                                                    .text_size(px(11.5))
                                                    .font_weight(if selected {
                                                        FontWeight::BOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(if selected {
                                                        colors.accent_fg
                                                    } else {
                                                        colors.text
                                                    })
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.set_version_memory_override(
                                                                Some(mb),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(format!("{}G", mb / 1024))
                                            })),
                                    ),
                            ),
                    )
                    // 独立 Java 运行时
                    .child(
                        div()
                            .pt(px(10.))
                            .border_t_1()
                            .border_color(colors.border)
                            .flex()
                            .flex_col()
                            .gap(px(7.))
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
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.text)
                                            .child("独立 Java 运行时"),
                                    )
                                    .child(
                                        div()
                                            .id("ver-java-browse-btn")
                                            .px(px(10.))
                                            .py(px(4.))
                                            .rounded(px(8.))
                                            .bg(colors.sidebar)
                                            .border_1()
                                            .border_color(colors.border)
                                            .text_size(px(11.5))
                                            .text_color(colors.text)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.card_hover))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.store.update(cx, |s, cx| {
                                                    s.browse_version_java_executable(cx);
                                                });
                                            }))
                                            .child("手动浏览 java.exe..."),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .truncate()
                                    .child(match cfg.java_mode {
                                        VersionJavaMode::InheritGlobal => match &global_java {
                                            Some(global_p) => {
                                                format!("当前继承全局设置：{}", global_p.display())
                                            }
                                            None => format!(
                                                "当前继承全局设置（全局为自动匹配，推荐 Java {req_java}）"
                                            ),
                                        },
                                        VersionJavaMode::Auto => format!(
                                            "当前独立设为自动匹配（忽略全局指定，自动适配 Java {req_java}）"
                                        ),
                                        VersionJavaMode::Custom => match &cfg.java_path {
                                            Some(p) => format!("当前已独立指定：{}", p.display()),
                                            None => format!(
                                                "当前继承全局设置（推荐 Java {req_java}）"
                                            ),
                                        },
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .id("ver-java-inherit-btn")
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded(px(8.))
                                            .bg(if cfg.java_mode == VersionJavaMode::InheritGlobal {
                                                colors.accent
                                            } else {
                                                colors.sidebar
                                            })
                                            .border_1()
                                            .border_color(
                                                if cfg.java_mode == VersionJavaMode::InheritGlobal {
                                                    colors.accent
                                                } else {
                                                    colors.border
                                                },
                                            )
                                            .text_size(px(11.5))
                                            .font_weight(
                                                if cfg.java_mode == VersionJavaMode::InheritGlobal {
                                                    FontWeight::BOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                },
                                            )
                                            .text_color(
                                                if cfg.java_mode == VersionJavaMode::InheritGlobal {
                                                    colors.accent_fg
                                                } else {
                                                    colors.text
                                                },
                                            )
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_version_java_mode(
                                                    VersionJavaMode::InheritGlobal,
                                                    None,
                                                    cx,
                                                );
                                            }))
                                            .child("继承全局"),
                                    )
                                    .child(
                                        div()
                                            .id("ver-java-auto-btn")
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded(px(8.))
                                            .bg(if cfg.java_mode == VersionJavaMode::Auto {
                                                colors.accent
                                            } else {
                                                colors.sidebar
                                            })
                                            .border_1()
                                            .border_color(
                                                if cfg.java_mode == VersionJavaMode::Auto {
                                                    colors.accent
                                                } else {
                                                    colors.border
                                                },
                                            )
                                            .text_size(px(11.5))
                                            .font_weight(
                                                if cfg.java_mode == VersionJavaMode::Auto {
                                                    FontWeight::BOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                },
                                            )
                                            .text_color(if cfg.java_mode == VersionJavaMode::Auto {
                                                colors.accent_fg
                                            } else {
                                                colors.text
                                            })
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_version_java_mode(
                                                    VersionJavaMode::Auto,
                                                    None,
                                                    cx,
                                                );
                                            }))
                                            .child("自动匹配"),
                                    )
                                    .children(javas.into_iter().enumerate().map(|(idx, java)| {
                                        let selected = cfg.java_mode == VersionJavaMode::Custom
                                            && cfg.java_path.as_ref() == Some(&java.path);
                                        let path_click = java.path.clone();
                                        div()
                                            .id(("ver-java-item", idx))
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded(px(8.))
                                            .bg(if selected {
                                                colors.accent
                                            } else {
                                                colors.sidebar
                                            })
                                            .border_1()
                                            .border_color(if selected {
                                                colors.accent
                                            } else {
                                                colors.border
                                            })
                                            .text_size(px(11.5))
                                            .font_weight(if selected {
                                                FontWeight::BOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if selected {
                                                colors.accent_fg
                                            } else {
                                                colors.text
                                            })
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_version_java_mode(
                                                    VersionJavaMode::Custom,
                                                    Some(path_click.clone()),
                                                    cx,
                                                );
                                            }))
                                            .child(java.display_label())
                                    })),
                            ),
                    ),
            )
            // 三、分辨率、全屏与自定义 JVM 参数卡
            .child(
                div()
                    .p(px(14.))
                    .rounded(px(14.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .gap(px(10.))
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
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.text)
                                    .child("启动窗口分辨率与全屏模式"),
                            )
                            .child(
                                div()
                                    .id("ver-fullscreen-toggle")
                                    .px(px(10.))
                                    .py(px(5.))
                                    .rounded(px(8.))
                                    .bg(if cfg.fullscreen {
                                        colors.mint_soft
                                    } else {
                                        colors.sidebar
                                    })
                                    .border_1()
                                    .border_color(if cfg.fullscreen {
                                        colors.mint
                                    } else {
                                        colors.border
                                    })
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if cfg.fullscreen {
                                        colors.mint
                                    } else {
                                        colors.text
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_version_fullscreen(cx);
                                    }))
                                    .child(if cfg.fullscreen {
                                        "全屏启动：已开启"
                                    } else {
                                        "全屏启动：已关闭"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(6.))
                            .children(res_presets.iter().enumerate().map(
                                |(idx, (preset, label))| {
                                    let selected = !cfg.fullscreen && cur_res == *preset;
                                    let preset_val = *preset;
                                    div()
                                        .id(("ver-res-preset", idx))
                                        .px(px(10.))
                                        .py(px(5.))
                                        .rounded(px(8.))
                                        .bg(if selected {
                                            colors.accent
                                        } else {
                                            colors.sidebar
                                        })
                                        .border_1()
                                        .border_color(if selected {
                                            colors.accent
                                        } else {
                                            colors.border
                                        })
                                        .text_size(px(11.5))
                                        .font_weight(if selected {
                                            FontWeight::BOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if selected {
                                            colors.accent_fg
                                        } else {
                                            colors.text
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.set_version_resolution_preset(
                                                preset_val, window, cx,
                                            );
                                        }))
                                        .child(*label)
                                },
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .w(px(120.))
                                    .child(
                                        Input::new(&page.ver_width_input)
                                            .h(px(32.))
                                            .text_size(px(12.)),
                                    ),
                            )
                            .child(div().text_size(px(12.)).text_color(colors.muted).child("×"))
                            .child(
                                div()
                                    .w(px(120.))
                                    .child(
                                        Input::new(&page.ver_height_input)
                                            .h(px(32.))
                                            .text_size(px(12.)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .pt(px(8.))
                            .border_t_1()
                            .border_color(colors.border)
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.text)
                                    .child("自定义额外 JVM 参数"),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(200.))
                                            .child(
                                                Input::new(&page.ver_jvm_args_input)
                                                    .h(px(32.))
                                                    .text_size(px(12.)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("ver-save-text-cfg-btn")
                                            .flex_shrink_0()
                                            .px(px(13.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(colors.accent)
                                            .text_color(colors.accent_fg)
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.accent_hover))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_version_text_settings(cx);
                                            }))
                                            .child("保存参数与分辨率"),
                                    ),
                            ),
                    ),
            )
            // 四、实例维护操作卡（重命名 / 完整性校验 / 安全删除）
            .child(
                div()
                    .p(px(14.))
                    .rounded(px(14.))
                    .bg(colors.card)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(colors.text)
                            .child("实例维护与危险操作"),
                    )
                    // 重命名版本
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(180.))
                                    .child(
                                        Input::new(&page.ver_rename_input)
                                            .h(px(32.))
                                            .text_size(px(12.)),
                                    ),
                            )
                            .child(
                                div()
                                    .id("ver-rename-submit-btn")
                                    .flex_shrink_0()
                                    .px(px(12.))
                                    .py(px(7.))
                                    .rounded(px(9.))
                                    .bg(colors.sidebar)
                                    .border_1()
                                    .border_color(colors.border)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.text)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.rename_managing_version(cx);
                                    }))
                                    .child("重命名版本"),
                            ),
                    )
                    // 工具动作行 + 删除二次确认警告条
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .id("ver-verify-integrity-btn")
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(colors.sidebar)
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
                                                this.verify_managing_version_integrity(cx);
                                            }))
                                            .child(if verifying {
                                                loading_spinner(colors.text).into_any_element()
                                            } else {
                                                Icon::new(IconName::RefreshCw)
                                                    .xsmall()
                                                    .into_any_element()
                                            })
                                            .child(if verifying {
                                                "正在校验文件完整性..."
                                            } else {
                                                "校验并补全缺失文件"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("ver-settings-open-dir")
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(colors.sidebar)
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
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store.update(cx, |s, cx| {
                                                    s.open_path_in_explorer(&root_dir, cx);
                                                });
                                            }))
                                            .child(Icon::new(IconName::FolderOpen).xsmall())
                                            .child("打开版本目录"),
                                    )
                                    .child(
                                        div()
                                            .id("ver-settings-go-global")
                                            .px(px(12.))
                                            .py(px(7.))
                                            .rounded(px(9.))
                                            .bg(colors.sidebar)
                                            .border_1()
                                            .border_color(colors.border)
                                            .text_size(px(12.))
                                            .text_color(colors.text)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.card_hover))
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(NavAction::SwitchRoute(AppRoute::Settings));
                                            }))
                                            .child("调整全局默认设置"),
                                    )
                                    .when(!confirming_delete, |this| {
                                        this.child(
                                            div()
                                                .id("ver-delete-request-btn")
                                                .px(px(12.))
                                                .py(px(7.))
                                                .rounded(px(9.))
                                                .bg(colors.sidebar)
                                                .border_1()
                                                .border_color(colors.wattle)
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(colors.wattle)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.card_hover))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.confirming_delete = true;
                                                    this.delete_focus_anchor.request_focus();
                                                    cx.notify();
                                                }))
                                                .child(Icon::new(IconName::Trash).xsmall())
                                                .child("删除此版本"),
                                        )
                                    }),
                            )
                            .when_some(delete_confirm_panel, |this, panel| this.child(panel)),
                    ),
            ),
    )
}

fn format_file_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
