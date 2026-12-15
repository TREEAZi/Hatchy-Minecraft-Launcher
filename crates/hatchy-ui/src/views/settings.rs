//! 启动器设置独立页面视图 `SettingsPage`。
//!
//! 每次切换进入设置页均重新实例化：
//! - 未保存的代理输入框草稿自动回退至磁盘已持久化配置；
//! - 自有 `ScrollHandle` / `FocusHandle` 随页面重建，滚动位置自动归零；
//! - 通过 `cx.observe(&store)` 感知 2 秒后台内存刷新与 Java 下载 / 自动更新状态，非拖动期间平滑同步滑块上限。

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div,
    prelude::FluentBuilder as _, px, relative,
};
use hatchy_core::instance::SharedResourceKind;
use hatchy_core::java::{
    AdoptiumMirrorSource, format_adoptium_release_label, parse_adoptium_major_from_label,
};
use hatchy_storage::{DownloadMirror, IconPack, ThemeMode};

use crate::components::motion::{
    SegmentedItem, SegmentedStyle, animated_chevron, animated_ratio, animated_switch_pill,
    loading_spinner, sliding_segmented_bar,
};
use crate::components::pixel_art::pixel_chick_logo;
use crate::components::scroll_box::smooth_scroll_y;
use crate::managers::{AppStore, AppStoreSignal, NavAction, next_page_instance_id};
use crate::state::AppUpdateState;
use crate::theme::{HatchyColors, hex};

/// 启动器设置独立页面视图实体。
pub struct SettingsPage {
    page_id: u64,
    store: Entity<AppStore>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    proxy_url_input: Entity<InputState>,
    jre_version_select: Entity<SelectState<SearchableVec<SharedString>>>,
    selected_jre_major: u32,
    jre_mirror_select: Entity<SelectState<SearchableVec<SharedString>>>,
    selected_jre_mirror: AdoptiumMirrorSource,
    /// 已安装 Java 超过 5 个时抽屉展开状态（默认收起）
    java_list_expanded: bool,
    memory_slider: Entity<SliderState>,
    _memory_slider_sub: Subscription,
    wallpaper_blur_slider: Entity<SliderState>,
    wallpaper_overlay_slider: Entity<SliderState>,
    dragging_memory_slider: bool,
    last_slider_max_mb: u32,
    last_mem_epoch: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavAction> for SettingsPage {}

impl SettingsPage {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // 进入设置页时刷新自定义主题列表、实时物理内存与 Adoptium 全版本清单
        store.update(cx, |s, cx| {
            s.refresh_custom_themes_on_settings_enter(window, cx);
            s.refresh_system_memory_now(false, cx);
            s.ensure_adoptium_releases_loaded();
        });

        let (
            init_proxy,
            alloc_max_mb,
            init_mem_mb,
            init_mem_epoch,
            init_wp_blur,
            init_wp_overlay,
            init_jre_items,
        ) = {
            let s = store.read(cx);
            let max_mb = s.state.system_memory.allocatable_max_mb();
            let jre_items: Vec<SharedString> = s
                .state
                .adoptium_releases
                .display_labels()
                .into_iter()
                .map(SharedString::from)
                .collect();
            (
                s.state.config.proxy_url.clone().unwrap_or_default(),
                max_mb,
                s.state.config.max_memory_mb.clamp(1024, max_mb),
                s.memory_refresh_epoch,
                s.state.config.wallpaper.blur_intensity.clamp(0.0, 1.0),
                s.state.config.wallpaper.overlay_opacity.clamp(0.0, 0.85),
                jre_items,
            )
        };

        let selected_jre_major = 21u32;
        let init_selected_label = {
            let catalog = &store.read(cx).state.adoptium_releases;
            SharedString::from(format_adoptium_release_label(
                selected_jre_major,
                catalog.is_lts(selected_jre_major),
            ))
        };
        let jre_version_select = cx.new(|cx| {
            let mut state = SelectState::new(SearchableVec::new(init_jre_items), None, window, cx)
                .searchable(true);
            state.set_selected_value(&init_selected_label, window, cx);
            state
        });
        let sub_jre_select = cx.subscribe(
            &jre_version_select,
            |this, _, event: &SelectEvent<SearchableVec<SharedString>>, cx| {
                let SelectEvent::Confirm(opt_val) = event;
                if let Some(label) = opt_val.as_deref()
                    && let Some(major) = parse_adoptium_major_from_label(label)
                {
                    this.selected_jre_major = major;
                    cx.notify();
                }
            },
        );
        let sub_store_signals = cx.subscribe_in(
            &store,
            window,
            |this, store, sig: &AppStoreSignal, window, cx| {
                if matches!(sig, AppStoreSignal::AdoptiumReleasesUpdated) {
                    let (items, target_label) = {
                        let catalog = &store.read(cx).state.adoptium_releases;
                        let list: Vec<SharedString> = catalog
                            .display_labels()
                            .into_iter()
                            .map(SharedString::from)
                            .collect();
                        let label = SharedString::from(format_adoptium_release_label(
                            this.selected_jre_major,
                            catalog.is_lts(this.selected_jre_major),
                        ));
                        (list, label)
                    };
                    this.jre_version_select.update(cx, |sel, cx| {
                        sel.set_items(SearchableVec::new(items), window, cx);
                        sel.set_selected_value(&target_label, window, cx);
                    });
                    cx.notify();
                }
            },
        );

        let selected_jre_mirror = AdoptiumMirrorSource::Official;
        let init_mirror_items: Vec<SharedString> = AdoptiumMirrorSource::ALL
            .iter()
            .map(|src| SharedString::from(src.display_name()))
            .collect();
        let init_mirror_label = SharedString::from(selected_jre_mirror.display_name());
        let jre_mirror_select = cx.new(|cx| {
            let mut state =
                SelectState::new(SearchableVec::new(init_mirror_items), None, window, cx);
            state.set_selected_value(&init_mirror_label, window, cx);
            state
        });
        let sub_jre_mirror_select = cx.subscribe(
            &jre_mirror_select,
            |this, _, event: &SelectEvent<SearchableVec<SharedString>>, cx| {
                let SelectEvent::Confirm(opt_val) = event;
                if let Some(name) = opt_val.as_deref()
                    && let Some(src) = AdoptiumMirrorSource::from_display_name(name)
                {
                    this.selected_jre_mirror = src;
                    cx.notify();
                }
            },
        );

        let proxy_url_input = cx.new(|cx| {
            let mut input =
                InputState::new(window, cx).placeholder("例如 http://127.0.0.1:7890（留空则直连）");
            if !init_proxy.is_empty() {
                input.set_value(&init_proxy, window, cx);
            }
            input
        });

        let memory_slider = cx.new(|_| {
            SliderState::new()
                .min(1024.0)
                .max(alloc_max_mb as f32)
                .step(256.0)
                .default_value(init_mem_mb as f32)
        });
        let memory_slider_sub = Self::bind_memory_slider(&memory_slider, cx);

        let wallpaper_blur_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(init_wp_blur)
        });
        let sub_wp_blur = cx.subscribe(
            &wallpaper_blur_slider,
            |this, _, event: &SliderEvent, cx| match event {
                SliderEvent::Change(val) => {
                    let v = val.end().clamp(0.0, 1.0);
                    this.store
                        .update(cx, |s, cx| s.preview_wallpaper_blur(v, cx));
                }
                SliderEvent::Release(val) => {
                    let v = val.end().clamp(0.0, 1.0);
                    this.store.update(cx, |s, cx| {
                        s.preview_wallpaper_blur(v, cx);
                        s.commit_wallpaper_sliders_debounced(cx);
                    });
                }
            },
        );

        let wallpaper_overlay_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(0.85)
                .step(0.01)
                .default_value(init_wp_overlay)
        });
        let sub_wp_overlay = cx.subscribe(
            &wallpaper_overlay_slider,
            |this, _, event: &SliderEvent, cx| match event {
                SliderEvent::Change(val) => {
                    let v = val.end().clamp(0.0, 0.85);
                    this.store
                        .update(cx, |s, cx| s.preview_wallpaper_overlay(v, cx));
                }
                SliderEvent::Release(val) => {
                    let v = val.end().clamp(0.0, 0.85);
                    this.store.update(cx, |s, cx| {
                        s.preview_wallpaper_overlay(v, cx);
                        s.commit_wallpaper_sliders_debounced(cx);
                    });
                }
            },
        );

        let sub_store = cx.observe(&store, |this, store, cx| {
            let (epoch, new_max) = {
                let s = store.read(cx);
                (
                    s.memory_refresh_epoch,
                    s.state.system_memory.allocatable_max_mb(),
                )
            };
            if epoch != this.last_mem_epoch {
                this.last_mem_epoch = epoch;
                if !this.dragging_memory_slider && new_max != this.last_slider_max_mb {
                    this.rebuild_memory_slider(cx);
                }
            }
            cx.notify();
        });

        Self {
            page_id: next_page_instance_id(),
            store,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            proxy_url_input,
            jre_version_select,
            selected_jre_major,
            jre_mirror_select,
            selected_jre_mirror,
            java_list_expanded: false,
            memory_slider,
            _memory_slider_sub: memory_slider_sub,
            wallpaper_blur_slider,
            wallpaper_overlay_slider,
            dragging_memory_slider: false,
            last_slider_max_mb: alloc_max_mb,
            last_mem_epoch: init_mem_epoch,
            _subscriptions: vec![
                sub_store,
                sub_store_signals,
                sub_jre_select,
                sub_jre_mirror_select,
                sub_wp_blur,
                sub_wp_overlay,
            ],
        }
    }

    fn bind_memory_slider(slider: &Entity<SliderState>, cx: &mut Context<Self>) -> Subscription {
        cx.subscribe(slider, |this, _, event: &SliderEvent, cx| {
            let max_mb = this.store.read(cx).state.system_memory.allocatable_max_mb();
            match event {
                SliderEvent::Change(val) => {
                    this.dragging_memory_slider = true;
                    let mb = (val.end().round() as u32).clamp(1024, max_mb);
                    if this.store.read(cx).state.config.max_memory_mb != mb {
                        this.store.update(cx, |s, cx| {
                            s.set_memory_mb(mb, true, cx);
                        });
                    }
                }
                SliderEvent::Release(val) => {
                    this.dragging_memory_slider = false;
                    let mb = (val.end().round() as u32).clamp(1024, max_mb);
                    this.store.update(cx, |s, cx| {
                        s.set_memory_mb(mb, false, cx);
                    });
                    if max_mb != this.last_slider_max_mb {
                        this.rebuild_memory_slider(cx);
                    }
                }
            }
        })
    }

    fn rebuild_memory_slider(&mut self, cx: &mut Context<Self>) {
        let (max_mb, current_mb) = {
            let s = self.store.read(cx);
            let max = s.state.system_memory.allocatable_max_mb();
            (max, s.state.config.max_memory_mb.clamp(1024, max))
        };
        let slider = cx.new(|_| {
            SliderState::new()
                .min(1024.0)
                .max(max_mb as f32)
                .step(256.0)
                .default_value(current_mb as f32)
        });
        self._memory_slider_sub = Self::bind_memory_slider(&slider, cx);
        self.memory_slider = slider;
        self.last_slider_max_mb = max_mb;
    }

    fn set_memory_preset(&mut self, mb: u32, window: &mut Window, cx: &mut Context<Self>) {
        let clamped = self
            .store
            .update(cx, |s, cx| s.set_memory_mb(mb, false, cx));
        self.memory_slider.update(cx, |slider, cx| {
            slider.set_value(clamped as f32, window, cx);
        });
    }

    /// 快捷切换当前待下载的 Adoptium JRE 主版本，并同步更新下方全版本下拉选择器的选中项（不直接触发下载）。
    fn select_jre_major(&mut self, major: u32, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_jre_major = major;
        let target_label = {
            let catalog = &self.store.read(cx).state.adoptium_releases;
            SharedString::from(format_adoptium_release_label(major, catalog.is_lts(major)))
        };
        self.jre_version_select.update(cx, |sel, cx| {
            sel.set_selected_value(&target_label, window, cx);
        });
        cx.notify();
    }

    fn save_proxy_url(&mut self, cx: &mut Context<Self>) {
        let raw = self.proxy_url_input.read(cx).value().to_string();
        self.store.update(cx, |s, cx| s.save_proxy_url(raw, cx));
    }

    fn clear_proxy_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.proxy_url_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.store.update(cx, |s, cx| s.clear_proxy_url(cx));
    }

    fn test_proxy_connectivity(&mut self, cx: &mut Context<Self>) {
        let raw = self.proxy_url_input.read(cx).value().to_string();
        self.store
            .update(cx, |s, cx| s.test_proxy_connectivity(raw, cx));
    }
}

impl Render for SettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        render_settings_view(self, window, cx)
    }
}

/// 渲染启动器设置页。
fn render_settings_view(
    page: &SettingsPage,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) -> impl IntoElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let current_theme = store.state.config.theme;
    let active_custom_theme = store.state.active_custom_theme().map(|t| t.name.clone());
    let custom_themes = store.state.custom_themes.clone();
    let current_icon_pack = store.state.config.icon_pack;
    let current_mem = store.state.config.max_memory_mb;
    let reduce_motion = store.state.config.reduce_motion;
    let proxy_url_opt = store.state.config.proxy_url.clone();
    let testing_proxy = store.state.testing_proxy;

    let sys_mem = store.state.system_memory;
    let total_mem_mb = sys_mem.total_mb.max(1024);
    let used_mem_mb = sys_mem.used_mb.min(total_mem_mb);
    let alloc_max_mb = sys_mem.allocatable_max_mb();
    let display_alloc_mb = current_mem.min(alloc_max_mb);
    let free_after_mb = total_mem_mb.saturating_sub(used_mem_mb.saturating_add(display_alloc_mb));
    let used_ratio = (used_mem_mb as f32 / total_mem_mb as f32).clamp(0.0, 1.0);
    let alloc_ratio = (display_alloc_mb as f32 / total_mem_mb as f32).clamp(0.0, 1.0 - used_ratio);
    let smooth_used_ratio = animated_ratio("settings-mem-used-ratio", used_ratio, window, cx);
    let smooth_alloc_ratio = animated_ratio("settings-mem-alloc-ratio", alloc_ratio, window, cx);

    let on_toggle_motion = cx.listener(|this, _, _, cx| {
        this.store.update(cx, |s, cx| s.toggle_reduce_motion(cx));
    });
    let reduce_motion_switch = animated_switch_pill(
        "settings-toggle-reduce-motion",
        !reduce_motion,
        "已开启",
        "减弱动效",
        &colors,
        window,
        cx,
        on_toggle_motion,
    );

    // 独立子函数构建重型卡片（各自独立栈帧、用完即释放，彻底避免 Debug 下单函数巨栈）
    let wallpaper_card = render_wallpaper_settings_card(page, window, cx);
    let java_card = render_java_settings_card(page, window, cx);
    let download_card = render_download_settings_card(page, window, cx);
    let shared_resources_card = render_shared_resources_card(page, window, cx);
    let launcher_logs_card = render_launcher_logs_card(page, cx);
    let about_update_card = render_about_update_card(page, window, cx);

    let mem_presets: Vec<u32> = [2048u32, 4096, 6144, 8192, 12288, 16384]
        .into_iter()
        .filter(|&mb| mb <= alloc_max_mb)
        .collect();

    div()
        .id(("settings-page-root", page.page_id))
        .track_focus(&page.focus_handle)
        .size_full()
        .child(smooth_scroll_y(
            ("settings-scroll-container", page.page_id),
            &page.scroll_handle,
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_baseline()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(18.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("启动器设置"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child("配置自动保存至 .hatchy/config.toml"),
                        ),
                )
                // === 1. 外观与主题 ===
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
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("外观与主题"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(colors.muted)
                                        .child("配色风格"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .id("settings-theme-light")
                                                .px(px(12.))
                                                .py(px(6.))
                                                .rounded(px(9.))
                                                .bg(hex(0xFCFBF7))
                                                .text_color(hex(0x292524))
                                                .border_1()
                                                .border_color(
                                                    if active_custom_theme.is_none()
                                                        && current_theme == ThemeMode::Light
                                                    {
                                                        colors.accent
                                                    } else {
                                                        hex(0xE7E1D3)
                                                    },
                                                )
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.store.update(cx, |s, cx| {
                                                        s.set_theme(ThemeMode::Light, window, cx);
                                                    });
                                                }))
                                                .child("蛋壳奶白"),
                                        )
                                        .child(
                                            div()
                                                .id("settings-theme-dark")
                                                .px(px(12.))
                                                .py(px(6.))
                                                .rounded(px(9.))
                                                .bg(hex(0x181715))
                                                .text_color(hex(0xF5F2EB))
                                                .border_1()
                                                .border_color(
                                                    if active_custom_theme.is_none()
                                                        && current_theme == ThemeMode::Dark
                                                    {
                                                        colors.accent
                                                    } else {
                                                        hex(0x36322C)
                                                    },
                                                )
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.store.update(cx, |s, cx| {
                                                        s.set_theme(ThemeMode::Dark, window, cx);
                                                    });
                                                }))
                                                .child("暖巢炭黑"),
                                        ),
                                ),
                        )
                        .when(!custom_themes.is_empty(), |card| {
                            card.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(12.))
                                            .text_color(colors.muted)
                                            .child("自定义主题"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .flex_wrap()
                                            .justify_end()
                                            .gap(px(8.))
                                            .children(custom_themes.into_iter().enumerate().map(
                                                |(idx, spec)| {
                                                    let preview =
                                                        HatchyColors::from_custom_theme(&spec);
                                                    let is_selected =
                                                        active_custom_theme.as_deref()
                                                            == Some(spec.name.as_str());
                                                    let theme_name = spec.name.clone();
                                                    div()
                                                        .id(("settings-custom-theme", idx))
                                                        .px(px(12.))
                                                        .py(px(6.))
                                                        .rounded(px(9.))
                                                        .bg(preview.bg)
                                                        .text_color(preview.text)
                                                        .border_1()
                                                        .border_color(if is_selected {
                                                            colors.accent
                                                        } else {
                                                            preview.border
                                                        })
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap(px(6.))
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.store.update(cx, |s, cx| {
                                                                    s.set_custom_theme(
                                                                        theme_name.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                });
                                                            },
                                                        ))
                                                        .child(
                                                            div()
                                                                .w(px(8.))
                                                                .h(px(8.))
                                                                .rounded_full()
                                                                .bg(preview.accent),
                                                        )
                                                        .child(spec.name)
                                                },
                                            )),
                                    ),
                            )
                        })
                        .child(div().w_full().h(px(1.)).bg(colors.border))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(colors.text)
                                                .child("图标组"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(colors.muted)
                                                .child("切换标题栏、左下角小鸡、启动按钮与后台托盘的像素图标组，方便实时对比"),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .id("settings-icon-pack-new")
                                                .px(px(10.))
                                                .py(px(5.))
                                                .rounded(px(9.))
                                                .bg(if current_icon_pack == IconPack::New {
                                                    colors.accent_soft
                                                } else {
                                                    colors.sidebar
                                                })
                                                .text_color(colors.text)
                                                .border_1()
                                                .border_color(
                                                    if current_icon_pack == IconPack::New {
                                                        colors.accent
                                                    } else {
                                                        colors.border
                                                    },
                                                )
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.))
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.card_hover))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.store.update(cx, |s, cx| {
                                                        s.set_icon_pack(IconPack::New, cx);
                                                    });
                                                }))
                                                .child(pixel_chick_logo(IconPack::New, 18.0))
                                                .child("新版图标"),
                                        )
                                        .child(
                                            div()
                                                .id("settings-icon-pack-legacy")
                                                .px(px(10.))
                                                .py(px(5.))
                                                .rounded(px(9.))
                                                .bg(if current_icon_pack == IconPack::Legacy {
                                                    colors.accent_soft
                                                } else {
                                                    colors.sidebar
                                                })
                                                .text_color(colors.text)
                                                .border_1()
                                                .border_color(
                                                    if current_icon_pack == IconPack::Legacy {
                                                        colors.accent
                                                    } else {
                                                        colors.border
                                                    },
                                                )
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.))
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.card_hover))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.store.update(cx, |s, cx| {
                                                        s.set_icon_pack(IconPack::Legacy, cx);
                                                    });
                                                }))
                                                .child(pixel_chick_logo(IconPack::Legacy, 18.0))
                                                .child("旧版图标"),
                                        ),
                                ),
                        )
                        .child(div().w_full().h(px(1.)).bg(colors.border))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(colors.text)
                                                .child("界面过渡动画"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(colors.muted)
                                                .child("关闭后切换页面与展开面板将零帧直出，同时停止微呼吸装饰动画"),
                                        ),
                                )
                                .child(reduce_motion_switch),
                        ),
                )
                // === 1.5 自定义壁纸 ===
                .child(wallpaper_card)
                // === 2. 内存分配滑块（-Xmx） ===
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
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child("内存分配（-Xmx）"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(colors.text)
                                                .child(format!(
                                                    "{display_alloc_mb} MB ({:.1} GB)",
                                                    display_alloc_mb as f32 / 1024.0
                                                )),
                                        )
                                        .child(
                                            div()
                                                .id("settings-mem-refresh")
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
                                                    s.bg(colors.card_hover).text_color(colors.text)
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.store.update(cx, |s, cx| {
                                                        s.refresh_system_memory_now(true, cx);
                                                    });
                                                    this.rebuild_memory_slider(cx);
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
                                                            used_mem_mb as f32 / 1024.0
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
                                                            display_alloc_mb as f32 / 1024.0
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
                                                    total_mem_mb as f32 / 1024.0
                                                )),
                                        ),
                                ),
                        )
                        // 原生 gpui-component Slider 滑块（上限为 设备上限 - 设备已使用内存）
                        .child(div().w_full().py(px(4.)).child(Slider::new(&page.memory_slider)))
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
                                        .children(mem_presets.into_iter().map(|mb| {
                                            let active = display_alloc_mb == mb;
                                            div()
                                                .id(("mem-preset", mb as usize))
                                                .px(px(9.))
                                                .py(px(4.))
                                                .rounded(px(7.))
                                                .bg(if active {
                                                    colors.accent
                                                } else {
                                                    colors.sidebar
                                                })
                                                .text_color(if active {
                                                    colors.accent_fg
                                                } else {
                                                    colors.text
                                                })
                                                .border_1()
                                                .border_color(colors.border)
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.set_memory_preset(mb, window, cx);
                                                }))
                                                .child(format!("{}G", mb / 1024))
                                        })),
                                ),
                        ),
                )
                // === 3. Java 运行时选择与手动浏览 ===
                .child(java_card)
                // === 4. 下载镜像源与并发数调节 ===
                .child(download_card)
                // === 5. 跨版本资源共享（Junction 目录联接） ===
                .child(shared_resources_card)
                // === 6. 全局网络代理 ===
                .child(
                    div()
                        .p(px(15.))
                        .rounded(px(14.))
                        .bg(colors.card)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("全局网络代理"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.))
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
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(colors.text)
                                                .child("全局网络代理（HTTP / HTTPS）"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(if proxy_url_opt.is_some() {
                                                    colors.mint
                                                } else {
                                                    colors.muted
                                                })
                                                .child(match &proxy_url_opt {
                                                    Some(p) => format!("当前生效：{p}"),
                                                    None => "当前模式：直连网络".to_string(),
                                                }),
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
                                                .flex_1()
                                                .min_w(px(200.))
                                                .child(
                                                    Input::new(&page.proxy_url_input)
                                                        .h(px(32.))
                                                        .text_size(px(12.)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("settings-proxy-save")
                                                .flex_shrink_0()
                                                .px(px(12.))
                                                .py(px(6.))
                                                .rounded(px(8.))
                                                .bg(colors.accent)
                                                .text_color(colors.accent_fg)
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::BOLD)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(colors.accent_hover))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.save_proxy_url(cx);
                                                }))
                                                .child("保存代理"),
                                        )
                                        .child(
                                            div()
                                                .id("settings-proxy-test")
                                                .flex_shrink_0()
                                                .px(px(11.))
                                                .py(px(6.))
                                                .rounded(px(8.))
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
                                                    this.test_proxy_connectivity(cx);
                                                }))
                                                .when(testing_proxy, |el| {
                                                    el.child(loading_spinner(colors.text))
                                                })
                                                .child(if testing_proxy {
                                                    "测试中..."
                                                } else {
                                                    "测试连通性"
                                                }),
                                        )
                                        .when(proxy_url_opt.is_some(), |row| {
                                            row.child(
                                                div()
                                                    .id("settings-proxy-clear")
                                                    .flex_shrink_0()
                                                    .px(px(10.))
                                                    .py(px(6.))
                                                    .rounded(px(8.))
                                                    .bg(colors.sidebar)
                                                    .border_1()
                                                    .border_color(colors.border)
                                                    .text_size(px(12.))
                                                    .text_color(colors.muted)
                                                    .cursor_pointer()
                                                    .hover(|s| {
                                                        s.bg(colors.card_hover)
                                                            .text_color(colors.text)
                                                    })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.clear_proxy_url(window, cx);
                                                    }))
                                                    .child("直连"),
                                            )
                                        }),
                                ),
                        ),
                )
                // === 7. 启动器日志保存与定期清理 ===
                .child(launcher_logs_card)
                // === 8. 关于 Hatchy 与自动更新 ===
                .child(about_update_card),
        ))
}

/// 独立栈帧渲染「自定义壁纸」设置卡片。
#[inline(never)]
fn render_wallpaper_settings_card(
    page: &SettingsPage,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) -> AnyElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let wp = store.state.config.wallpaper.clone();
    let processing = store.state.wallpaper_processing;
    let has_cached = store.state.has_cached_wallpaper();
    let can_clear = !processing && (has_cached || wp.raw_path.is_some() || wp.enabled);
    let blur_pct = (wp.blur_intensity.clamp(0.0, 1.0) * 100.0).round() as u32;
    let overlay_pct = (wp.overlay_opacity.clamp(0.0, 0.85) * 100.0).round() as u32;

    let status_text = if processing {
        "正在后台降采样并生成离线模糊层...".to_string()
    } else if has_cached {
        let rel = wp
            .raw_path
            .as_deref()
            .unwrap_or("./hatchy/wallpaper_raw.png");
        if wp.enabled {
            format!("当前已启用 · 缓存文件：{rel}")
        } else {
            format!("已暂存壁纸（未开启）· {rel}")
        }
    } else {
        "尚未设置壁纸 · 支持 PNG / JPG / JPEG / WebP，自动限制 1080p 并缓存在 ./hatchy".to_string()
    };

    let on_toggle_wallpaper = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.toggle_wallpaper_enabled(cx));
    });
    let wallpaper_switch = animated_switch_pill(
        "settings-toggle-wallpaper",
        wp.enabled && has_cached,
        "已开启",
        "已关闭",
        &colors,
        window,
        cx,
        on_toggle_wallpaper,
    );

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
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("自定义壁纸"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child("等比居中铺满整个启动器窗口，自动生成清晰图与模糊图双缓存，不占用外部原图"),
                        ),
                )
                .child(wallpaper_switch),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .px(px(11.))
                .py(px(9.))
                .rounded(px(10.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .when(processing, |row| {
                            row.child(loading_spinner(colors.accent))
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(11.5))
                                .text_color(if processing {
                                    colors.text
                                } else {
                                    colors.muted
                                })
                                .truncate()
                                .child(status_text),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("settings-wallpaper-choose")
                                .px(px(11.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(colors.accent)
                                .text_color(colors.accent_fg)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .when(!processing, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.bg(colors.accent_hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.store.update(cx, |s, cx| {
                                                s.choose_wallpaper_image(cx);
                                            });
                                        }))
                                })
                                .when(processing, |btn| btn.opacity(0.6))
                                .child(Icon::new(IconName::FolderOpen).xsmall())
                                .child(if processing { "处理中..." } else { "选择图片" }),
                        )
                        .child(
                            div()
                                .id("settings-wallpaper-clear")
                                .px(px(11.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(if can_clear {
                                    colors.wattle_soft
                                } else {
                                    colors.card
                                })
                                .border_1()
                                .border_color(if can_clear {
                                    colors.wattle.opacity(0.45)
                                } else {
                                    colors.border
                                })
                                .text_color(if can_clear {
                                    colors.wattle
                                } else {
                                    colors.muted
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .when(can_clear, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.bg(colors.wattle.opacity(0.22)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.store.update(cx, |s, cx| s.clear_wallpaper(cx));
                                        }))
                                })
                                .when(!can_clear, |btn| btn.opacity(0.5))
                                .child(Icon::new(IconName::Trash).xsmall())
                                .child("清除壁纸"),
                        ),
                ),
        )
        .child(div().w_full().h(px(1.)).bg(colors.border))
        // 背景模糊度实时预览滑块（0.0 ~ 1.0）
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.))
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
                                .items_baseline()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.text)
                                        .child("背景模糊度"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .child("通过模糊混合层透明度实时调节，零重算开销"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child(format!("{blur_pct}%")),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .py(px(2.))
                        .child(Slider::new(&page.wallpaper_blur_slider)),
                ),
        )
        // 遮罩浓度实时预览滑块（0.0 ~ 0.85）
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.))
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
                                .items_baseline()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.text)
                                        .child("遮罩浓度"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .child("叠加全屏半透明保护层（0% ~ 85%），保障文字清晰可读"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child(format!("{overlay_pct}%")),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .py(px(2.))
                        .child(Slider::new(&page.wallpaper_overlay_slider)),
                ),
        )
        .into_any_element()
}

/// 独立栈帧渲染「Java 运行时」设置卡片。
#[inline(never)]
fn render_java_settings_card(
    page: &SettingsPage,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) -> AnyElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let manual_java = store.state.config.default_java_path.clone();
    let java_download = store.state.java_download.clone();
    let java_installations = store.state.java_installations.clone();
    let selected_major = page.selected_jre_major;
    let selected_label = format_adoptium_release_label(
        selected_major,
        store.state.adoptium_releases.is_lts(selected_major),
    );
    let selected_mirror = page.selected_jre_mirror;
    let java_list_expanded = page.java_list_expanded;
    let java_count = java_installations.len();
    let use_java_drawer = java_count > 5;
    let selected_java_summary = manual_java.as_ref().and_then(|p| {
        java_installations
            .iter()
            .find(|j| &j.path == p)
            .map(|j| format!("当前已指定 Java {} ({})", j.major_version, j.version_raw))
    });
    let smooth_java_dl_ratio = animated_ratio(
        "settings-java-dl-ratio",
        java_download
            .as_ref()
            .map_or(0.0, |p| (p.percent as f32 / 100.0).clamp(0.04, 1.0)),
        window,
        cx,
    );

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
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.text)
                        .child("Java 运行时"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("settings-java-rescan")
                                .px(px(9.))
                                .py(px(4.))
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
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| s.rescan_java(cx));
                                }))
                                .child(Icon::new(IconName::RefreshCw).xsmall())
                                .child("重新扫描"),
                        )
                        .child(
                            div()
                                .id("settings-java-browse")
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(8.))
                                .bg(colors.accent)
                                .text_color(colors.accent_fg)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::BOLD)
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store
                                        .update(cx, |s, cx| s.browse_java_executable(cx));
                                }))
                                .child(Icon::new(IconName::FolderOpen).xsmall())
                                .child("手动浏览"),
                        ),
                ),
        )
        // 自动下载缺失的 Adoptium Temurin 官方 JRE（常用 LTS 快捷 + 全版本一键获取）
        .child({
            let busy = java_download.is_some();
            let quick_majors: [u32; 4] = [25, 21, 17, 8];

            div()
                .w_full()
                .p(px(10.))
                .rounded(px(9.))
                .bg(colors.sidebar)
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
                                .child("一键获取 Adoptium 官方 JRE（支持全版本）"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.))
                                .children(quick_majors.into_iter().map(|major| {
                                    let active = major == selected_major;
                                    div()
                                        .id(("settings-dl-jre", major as usize))
                                        .px(px(9.))
                                        .py(px(4.))
                                        .rounded(px(7.))
                                        .bg(if active {
                                            colors.accent
                                        } else {
                                            colors.card
                                        })
                                        .border_1()
                                        .border_color(if active {
                                            colors.accent
                                        } else {
                                            colors.border
                                        })
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if active {
                                            colors.accent_fg
                                        } else {
                                            colors.text
                                        })
                                        .cursor_pointer()
                                        .hover(|s| {
                                            if active {
                                                s.bg(colors.accent_hover)
                                            } else {
                                                s.bg(colors.accent_soft)
                                            }
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.select_jre_major(major, window, cx);
                                        }))
                                        .child(format!("Java {major}"))
                                })),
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
                            div().flex_1().min_w(px(195.)).child(
                                Select::new(&page.jre_version_select)
                                    .small()
                                    .placeholder(selected_label)
                                    .search_placeholder("搜索 Java 版本（如 25、21、17、16、11、8）..."),
                            ),
                        )
                        .child(
                            div().w(px(190.)).flex_shrink_0().child(
                                Select::new(&page.jre_mirror_select)
                                    .small()
                                    .placeholder(selected_mirror.display_name()),
                            ),
                        )
                        .child(
                            div()
                                .id("settings-dl-jre-selected")
                                .flex_shrink_0()
                                .px(px(12.))
                                .py(px(5.))
                                .rounded(px(8.))
                                .bg(if busy { colors.card } else { colors.accent })
                                .text_color(if busy {
                                    colors.muted
                                } else {
                                    colors.accent_fg
                                })
                                .text_size(px(11.5))
                                .font_weight(FontWeight::BOLD)
                                .when(!busy, |el| {
                                    el.cursor_pointer()
                                        .hover(|s| s.bg(colors.accent_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let major = this.selected_jre_major;
                                            let mirror = this.selected_jre_mirror;
                                            this.store.update(cx, |s, cx| {
                                                s.download_auto_java(major, mirror, cx);
                                            });
                                        }))
                                })
                                .child(format!("下载 Java {selected_major}")),
                        ),
                )
                .when_some(java_download, |this, prog| {
                    this.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(5.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(loading_spinner(colors.accent))
                                            .child(
                                                div().truncate().child(prog.stage),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(format!("{}%", prog.percent))
                                            .child(
                                                div()
                                                    .id("settings-dl-jre-cancel")
                                                    .px(px(8.))
                                                    .py(px(2.))
                                                    .rounded(px(6.))
                                                    .bg(colors.card)
                                                    .border_1()
                                                    .border_color(colors.border)
                                                    .text_size(px(11.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(colors.wattle)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(colors.card_hover))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.store.update(cx, |s, cx| {
                                                            s.cancel_auto_java_download(cx);
                                                        });
                                                    }))
                                                    .child("取消下载"),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(6.))
                                    .rounded(px(999.))
                                    .bg(colors.card)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(smooth_java_dl_ratio))
                                            .rounded(px(999.))
                                            .bg(colors.accent),
                                    ),
                            ),
                    )
                })
        })
        // 自动匹配选项
        .child(
            div()
                .id("settings-java-auto")
                .w_full()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(9.))
                .bg(if manual_java.is_none() {
                    colors.accent_soft
                } else {
                    colors.sidebar
                })
                .border_1()
                .border_color(if manual_java.is_none() {
                    colors.accent
                } else {
                    colors.border
                })
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.store
                        .update(cx, |s, cx| s.set_default_java(None, cx));
                }))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child("自动按 Minecraft 版本匹配最佳 Java（推荐）"),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(colors.muted)
                        .child(if manual_java.is_none() {
                            "已选用"
                        } else {
                            "点击启用"
                        }),
                ),
        )
        // 扫描到的本机 Java 列表（超过 5 个时收纳入抽屉，避免设置页过长）
        .when(!use_java_drawer, |el| {
            el.children(java_installations.iter().enumerate().map(|(i, java)| {
                let is_selected = manual_java.as_deref() == Some(java.path.as_path());
                let path_for_click = java.path.clone();
                div()
                    .id(("settings-java-item", i))
                    .w_full()
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(9.))
                    .bg(if is_selected {
                        colors.accent_soft
                    } else {
                        colors.sidebar
                    })
                    .border_1()
                    .border_color(if is_selected {
                        colors.accent
                    } else {
                        colors.border
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.set_default_java(Some(path_for_click.clone()), cx);
                        });
                    }))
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
                            .gap(px(1.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.text)
                                    .child(format!(
                                        "Java {} · {}",
                                        java.major_version,
                                        java.display_label()
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(colors.muted)
                                    .truncate()
                                    .child(java.path.display().to_string()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(if is_selected {
                                colors.text
                            } else {
                                colors.muted
                            })
                            .child(if is_selected { "已指定" } else { "选用" }),
                    )
            }))
        })
        .when(use_java_drawer, |el| {
            let chevron = animated_chevron(
                ("settings-java-drawer-chevron", page.page_id),
                IconName::ChevronRight,
                java_list_expanded,
                0.25,
                colors.muted,
                window,
                cx,
            );
            el.child(
                div()
                    .w_full()
                    .rounded(px(10.))
                    .bg(colors.sidebar)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("settings-java-drawer-toggle")
                            .w_full()
                            .px(px(10.))
                            .py(px(8.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.card_hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.java_list_expanded = !this.java_list_expanded;
                                cx.notify();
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
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(colors.text)
                                            .child(format!("已安装的 Java 列表（共 {java_count} 个）")),
                                    )
                                    .when_some(selected_java_summary, |col, summary| {
                                        col.child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(colors.muted)
                                                .truncate()
                                                .child(summary),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .child(if java_list_expanded {
                                        "收起列表"
                                    } else {
                                        "展开列表"
                                    })
                                    .child(chevron),
                            ),
                    )
                    .when(java_list_expanded, |drawer| {
                        drawer.child(
                            div()
                                .w_full()
                                .px(px(8.))
                                .pb(px(8.))
                                .pt(px(4.))
                                .border_t_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .children(java_installations.into_iter().enumerate().map(
                                    |(i, java)| {
                                        let is_selected =
                                            manual_java.as_deref() == Some(java.path.as_path());
                                        let path_for_click = java.path.clone();
                                        div()
                                            .id(("settings-java-drawer-item", i))
                                            .w_full()
                                            .px(px(10.))
                                            .py(px(7.))
                                            .rounded(px(8.))
                                            .bg(if is_selected {
                                                colors.accent_soft
                                            } else {
                                                colors.card
                                            })
                                            .border_1()
                                            .border_color(if is_selected {
                                                colors.accent
                                            } else {
                                                colors.border
                                            })
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store.update(cx, |s, cx| {
                                                    s.set_default_java(
                                                        Some(path_for_click.clone()),
                                                        cx,
                                                    );
                                                });
                                            }))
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
                                                    .gap(px(1.))
                                                    .child(
                                                        div()
                                                            .text_size(px(12.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(colors.text)
                                                            .child(format!(
                                                                "Java {} · {}",
                                                                java.major_version,
                                                                java.display_label()
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(colors.muted)
                                                            .truncate()
                                                            .child(java.path.display().to_string()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(if is_selected {
                                                        colors.text
                                                    } else {
                                                        colors.muted
                                                    })
                                                    .child(if is_selected {
                                                        "已指定"
                                                    } else {
                                                        "选用"
                                                    }),
                                            )
                                    },
                                )),
                        )
                    }),
            )
        })
        .into_any_element()
}

/// 独立栈帧渲染「下载引擎配置」设置卡片。
#[inline(never)]
fn render_download_settings_card(
    page: &SettingsPage,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) -> AnyElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let current_mirror = store.state.config.download_mirror;
    let current_concurrency = store.state.config.download_concurrency;
    let concurrency_presets: &[usize] = &[8, 16, 32, 64, 128];
    let rename_enabled = store.state.config.rename_mod_with_zh_name;
    #[cfg(debug_assertions)]
    let (mcmod_syncing, mcmod_db_ready, mcmod_status) = {
        let syncing = store.state.mcmod_syncing;
        let ready = store.state.mcmod_db.is_some();
        let status = if syncing {
            "正在后台同步 MC 百科词库...".to_string()
        } else if let Some(db) = &store.state.mcmod_db {
            format!(
                "MC 百科词库已就绪 · {} 个模组 / {} 个整合包",
                db.mod_count(),
                db.modpack_count()
            )
        } else if let Some(err) = &store.state.mcmod_error {
            format!("词库暂未就绪（{err}）")
        } else {
            "MC 百科词库待同步".to_string()
        };
        (syncing, ready, status)
    };

    let on_toggle_mod_zh = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.toggle_rename_mod_with_zh_name(cx));
    });
    let mod_zh_rename_switch = animated_switch_pill(
        "settings-toggle-mod-zh-rename",
        rename_enabled,
        "已开启",
        "已关闭",
        &colors,
        window,
        cx,
        on_toggle_mod_zh,
    );

    let mirror_idx: usize = match current_mirror {
        DownloadMirror::Bmclapi => 0,
        DownloadMirror::Official => 1,
    };
    let mirror_items = [
        (
            "mirror-bmclapi",
            "BMCLAPI 镜像",
            104.0,
            DownloadMirror::Bmclapi,
        ),
        (
            "mirror-official",
            "Mojang 官方源",
            110.0,
            DownloadMirror::Official,
        ),
    ]
    .into_iter()
    .map(|(id, label, width_px, mirror)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |this, _, _, cx| {
            this.store
                .update(cx, |s, cx| s.set_download_mirror(mirror, cx));
        })),
    })
    .collect();
    let mirror_switcher = sliding_segmented_bar(
        ("settings-mirror-seg", page.page_id),
        mirror_idx,
        mirror_items,
        SegmentedStyle {
            pad_px: 3.0,
            gap_px: 3.0,
            item_height_px: 26.0,
            text_size_px: 12.0,
            outer_radius_px: 9.5,
            pill_radius_px: 7.0,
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

    div()
        .p(px(15.))
        .rounded(px(14.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::BOLD)
                .text_color(colors.text)
                .child("下载引擎配置"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .child("资源下载镜像源"),
                )
                .child(mirror_switcher),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .child("最大下载并发数"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.))
                        .children(concurrency_presets.iter().map(|&n| {
                            let active = current_concurrency == n;
                            div()
                                .id(("dl-concurrency", n))
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(7.))
                                .bg(if active {
                                    colors.accent
                                } else {
                                    colors.sidebar
                                })
                                .text_color(if active {
                                    colors.accent_fg
                                } else {
                                    colors.text
                                })
                                .border_1()
                                .border_color(colors.border)
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        s.set_download_concurrency(n, cx);
                                    });
                                }))
                                .child(n.to_string())
                        })),
                ),
        )
        .child(div().w_full().h(px(1.)).bg(colors.border))
        .child({
            let block = div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.text)
                                        .child("下载模组自动添加中文译名前缀"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .child("保存为 \"[中文名]原文件名\"（覆盖 Modrinth 模组/前置、CurseForge 与模组更新）"),
                                ),
                        )
                        .child(mod_zh_rename_switch),
                );

            #[cfg(debug_assertions)]
            let block = block.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(if mcmod_db_ready {
                                colors.mint
                            } else {
                                colors.muted
                            })
                            .child(mcmod_status),
                    )
                    .child(
                        div()
                            .id("settings-refresh-mcmod-db")
                            .flex_shrink_0()
                            .px(px(10.))
                            .py(px(4.))
                            .rounded(px(7.))
                            .bg(colors.sidebar)
                            .border_1()
                            .border_color(colors.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(11.5))
                            .text_color(if mcmod_syncing {
                                colors.muted
                            } else {
                                colors.text
                            })
                            .when(!mcmod_syncing, |el| {
                                el.cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            s.refresh_mcmod_database_manual(cx);
                                        });
                                    }))
                            })
                            .when(mcmod_syncing, |el| el.child(loading_spinner(colors.muted)))
                            .child(if mcmod_syncing {
                                "同步中..."
                            } else {
                                "更新中文词库"
                            }),
                    ),
            );

            block
        })
        .into_any_element()
}

/// 独立栈帧渲染「跨版本资源共享（Junction 目录联接）」设置卡片。
#[inline(never)]
fn render_shared_resources_card(
    page: &SettingsPage,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) -> AnyElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let auto_link_enabled = store.state.config.auto_link_shared_resources;
    let shared_dirs = store.state.config.shared_resource_dirs.clone();
    let base_game_dir = store
        .state
        .config
        .active_game_dir
        .clone()
        .or_else(|| store.state.config.game_dirs.first().cloned());
    let has_game_dir = base_game_dir.is_some();

    let on_toggle_auto_link = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.toggle_auto_link_shared_resources(cx));
    });
    let auto_link_switch = animated_switch_pill(
        "settings-toggle-auto-link-shared",
        auto_link_enabled,
        "新版本自动链接：已开启",
        "新版本自动链接：已关闭",
        &colors,
        window,
        cx,
        on_toggle_auto_link,
    );

    div()
        .p(px(15.))
        .rounded(px(14.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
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
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("跨版本资源共享（Junction 目录联接）"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child("配置共享源后，新安装核心/整合包与首次启动将自动为空目录建立联接；已有版本可在对应版本的「存档与资源」页一键同步全局设置"),
                        ),
                )
                .child(auto_link_switch),
        )
        .when_some(base_game_dir.clone(), |card, base_dir| {
            card.child(
                div()
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .bg(colors.sidebar)
                    .text_size(px(11.))
                    .text_color(colors.muted)
                    .child(format!(
                        "提示：「使用游戏根目录」会将共享源直接设为当前游戏根目录下的公共子文件夹（如 {}），所有链接到它的版本共用同一份资源，无需额外自建文件夹。",
                        base_dir.join("resourcepacks").display()
                    )),
            )
        })
        .children(
            SharedResourceKind::GLOBAL_SHARED
                .into_iter()
                .enumerate()
                .map(|(idx, kind)| {
                    let configured = shared_dirs.get(kind.dir_name()).cloned();
                    let configured_for_open = configured.clone();
                    let has_cfg = configured.is_some();
                    let default_common_hint = base_game_dir
                        .as_ref()
                        .map(|d| d.join(kind.dir_name()).display().to_string());

                    div()
                        .w_full()
                        .px(px(11.))
                        .py(px(9.))
                        .rounded(px(10.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(if has_cfg {
                            colors.mint.opacity(0.4)
                        } else {
                            colors.border
                        })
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
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.text)
                                        .child(kind.title_with_dir()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(if has_cfg {
                                            colors.mint
                                        } else {
                                            colors.muted
                                        })
                                        .truncate()
                                        .child(match &configured {
                                            Some(p) => p.display().to_string(),
                                            None => match &default_common_hint {
                                                Some(hint) => format!(
                                                    "未配置（点击「使用游戏根目录」将设为 {hint}）"
                                                ),
                                                None => {
                                                    "未配置共享源（各版本保持独立）".to_string()
                                                }
                                            },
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
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .id(("settings-shared-browse", idx))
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
                                        .text_size(px(11.5))
                                        .text_color(colors.text)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store.update(cx, |s, cx| {
                                                s.browse_shared_resource_dir(kind, cx);
                                            });
                                        }))
                                        .child(Icon::new(IconName::FolderOpen).xsmall())
                                        .child("选择目录"),
                                )
                                .when(has_game_dir, |row| {
                                    row.child(
                                        div()
                                            .id(("settings-shared-use-common", idx))
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded(px(8.))
                                            .bg(colors.card)
                                            .border_1()
                                            .border_color(colors.border)
                                            .text_size(px(11.5))
                                            .text_color(colors.text)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.card_hover))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store.update(cx, |s, cx| {
                                                    s.use_game_dir_as_shared_resource(kind, cx);
                                                });
                                            }))
                                            .child("使用游戏根目录"),
                                    )
                                })
                                .when_some(configured_for_open, |row, open_dir| {
                                    row.child(
                                        div()
                                            .id(("settings-shared-open", idx))
                                            .px(px(9.))
                                            .py(px(5.))
                                            .rounded(px(8.))
                                            .bg(colors.card)
                                            .border_1()
                                            .border_color(colors.border)
                                            .text_size(px(11.5))
                                            .text_color(colors.text)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.card_hover))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store.update(cx, |s, cx| {
                                                    s.open_path_in_explorer(&open_dir, cx);
                                                });
                                            }))
                                            .child("打开"),
                                    )
                                })
                                .when(has_cfg, |row| {
                                    row.child(
                                        div()
                                            .id(("settings-shared-clear", idx))
                                            .px(px(9.))
                                            .py(px(5.))
                                            .rounded(px(8.))
                                            .bg(colors.card)
                                            .border_1()
                                            .border_color(colors.border)
                                            .text_size(px(11.5))
                                            .text_color(colors.muted)
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.bg(colors.card_hover).text_color(colors.text)
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store.update(cx, |s, cx| {
                                                    s.clear_shared_resource_dir(kind, cx);
                                                });
                                            }))
                                            .child("清空"),
                                    )
                                }),
                        )
                }),
        )
        .into_any_element()
}

/// 渲染启动器日志持久化与自动清理卡片（独立栈帧）。
#[inline(never)]
fn render_launcher_logs_card(page: &SettingsPage, cx: &mut Context<SettingsPage>) -> AnyElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let logs_dir = store.state.launcher_logs_dir();

    div()
        .p(px(15.))
        .rounded(px(14.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.text)
                        .child("启动器运行日志"),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(colors.muted)
                        .child(format!(
                            "按自然日保存至 {}，自动保留最近 {} 天并定期删除过期日志",
                            logs_dir.display(),
                            hatchy_core::logging::DEFAULT_LOG_RETENTION_DAYS
                        )),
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
                        .id("settings-open-logs-dir")
                        .px(px(11.))
                        .py(px(5.))
                        .rounded(px(8.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
                        .text_size(px(11.5))
                        .text_color(colors.text)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| s.open_launcher_logs_dir(cx));
                        }))
                        .child("打开日志目录"),
                )
                .child(
                    div()
                        .id("settings-cleanup-logs-now")
                        .px(px(11.))
                        .py(px(5.))
                        .rounded(px(8.))
                        .bg(colors.sidebar)
                        .border_1()
                        .border_color(colors.border)
                        .text_size(px(11.5))
                        .text_color(colors.muted)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover).text_color(colors.text))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store
                                .update(cx, |s, cx| s.cleanup_launcher_logs_now(cx));
                        }))
                        .child("立即清理过期日志"),
                ),
        )
        .into_any_element()
}

/// 渲染「关于 Hatchy 与自动更新」设置卡片（独立栈帧）。
#[inline(never)]
fn render_about_update_card(
    page: &SettingsPage,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) -> AnyElement {
    let store = page.store.read(cx);
    let colors = store.state.colors();
    let checking = matches!(
        store.state.app_update_state,
        AppUpdateState::Checking { .. }
    );
    let has_modal_update = store.state.app_update_state.available_update().is_some();
    let is_ready = matches!(
        store.state.app_update_state,
        AppUpdateState::ReadyToInstall { .. }
    );
    let is_downloading = matches!(
        store.state.app_update_state,
        AppUpdateState::Downloading { .. }
    );
    let auto_check_update = store.state.config.auto_check_update;

    let (status_text, status_color) = match &store.state.app_update_state {
        AppUpdateState::Idle => (
            "支持双源静态清单自动检测与无感自举更新".to_string(),
            colors.muted,
        ),
        AppUpdateState::Checking { .. } => ("正在联网检查最新版本...".to_string(), colors.muted),
        AppUpdateState::UpToDate { .. } => (
            format!("当前版本 v{} 已是最新版本", env!("CARGO_PKG_VERSION")),
            colors.mint,
        ),
        AppUpdateState::Available(u) => (
            format!("发现新版本 v{}，点击右侧按钮查看更新日志并下载", u.version),
            colors.beak,
        ),
        AppUpdateState::Downloading {
            update,
            downloaded,
            total,
            ..
        } => {
            let pct = match total {
                Some(t) if *t > 0 => ((*downloaded).saturating_mul(100) / *t).min(100),
                _ => 0,
            };
            (
                format!("正在下载 v{} 更新包（{pct}%）...", update.version),
                colors.beak,
            )
        }
        AppUpdateState::ReadyToInstall { update, .. } => (
            format!("v{} 更新包已校验就绪，点击即可重启并更新", update.version),
            colors.mint,
        ),
        AppUpdateState::Error { message, .. } => (message.clone(), colors.wattle),
    };

    let on_toggle_auto_update = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.toggle_auto_check_update(cx));
    });
    let auto_check_switch = animated_switch_pill(
        "settings-toggle-auto-update",
        auto_check_update,
        "已开启",
        "已关闭",
        &colors,
        window,
        cx,
        on_toggle_auto_update,
    );

    div()
        .p(px(15.))
        .rounded(px(14.))
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap(px(11.))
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
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child(format!("Hatchy 晓基启动器 v{}", env!("CARGO_PKG_VERSION"))),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(status_color)
                                .child(status_text),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .when(has_modal_update, |row| {
                            let btn_label = if is_ready {
                                "立即重启并更新"
                            } else if is_downloading {
                                "查看下载进度"
                            } else {
                                "查看更新"
                            };
                            row.child(
                                div()
                                    .id("settings-open-update-modal")
                                    .px(px(12.))
                                    .py(px(5.))
                                    .rounded(px(8.))
                                    .bg(colors.accent)
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.accent_fg)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.accent_hover))
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(NavAction::OpenUpdateModal);
                                    }))
                                    .child(btn_label),
                            )
                        })
                        .child(
                            div()
                                .id("settings-check-update")
                                .px(px(11.))
                                .py(px(5.))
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
                                .when(!checking && !is_downloading, |el| {
                                    el.cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.store.update(cx, |s, cx| {
                                                s.check_for_app_update(true, cx);
                                            });
                                        }))
                                })
                                .when(checking, |el| el.child(loading_spinner(colors.text)))
                                .child(if checking {
                                    "检查中..."
                                } else {
                                    "检查更新"
                                }),
                        ),
                ),
        )
        .child(div().w_full().h(px(1.)).bg(colors.border))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child("启动时自动检查更新"),
                        )
                        .child(div().text_size(px(11.)).text_color(colors.muted).child(
                            "仅在程序启动时后台静默检查新版本，下载准备完毕后自动重启完成更新",
                        )),
                )
                .child(auto_check_switch),
        )
        .into_any_element()
}
