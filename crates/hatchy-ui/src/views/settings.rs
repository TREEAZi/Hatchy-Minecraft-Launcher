//! 启动器设置视图（Phase 3 完整实现）。
//!
//! 功能（所有改动自动持久化至 `.hatchy/config.toml`）：
//! - 外观与主题热切换（蛋壳奶白 / 暖巢炭黑）
//! - 内存分配滑块（`Slider`：`1024 MB ~ 16384 MB`，步进 `512 MB`）+ 常用档位按钮
//! - Java 运行时选择（自动匹配 / 本机扫描列表点选 / 手动浏览系统文件选择 `java.exe`）
//! - 下载镜像源（BMCLAPI / Mojang 官方）与并发数调节（`8 / 16 / 32 / 64 / 128`）

use gpui_kit::assets::IconName;
use gpui_kit::component::input::Input;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder as _, px,
    relative,
};
use hatchy_core::instance::SharedResourceKind;
use hatchy_storage::{DownloadMirror, IconPack, ThemeMode};

use crate::app::HatchyApp;
use crate::components::motion::{
    SegmentedItem, SegmentedStyle, animated_ratio, animated_switch_pill, loading_spinner,
    sliding_segmented_bar,
};
use crate::components::pixel_art::pixel_chick_logo;
use crate::components::scroll_box::isolated_scroll_y;
use crate::state::AppUpdateState;
use crate::theme::{HatchyColors, hex};

/// 渲染启动器设置页。
pub fn render_settings_view(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> impl IntoElement {
    let colors = app.state.colors();
    let current_theme = app.state.config.theme;
    let active_custom_theme = app.state.active_custom_theme().map(|t| t.name.clone());
    let custom_themes = &app.state.custom_themes;
    let current_icon_pack = app.state.config.icon_pack;
    let current_mem = app.state.config.max_memory_mb;

    let sys_mem = app.state.system_memory;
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
        this.toggle_reduce_motion(cx);
    });
    let reduce_motion_switch = animated_switch_pill(
        "settings-toggle-reduce-motion",
        !app.state.config.reduce_motion,
        "已开启",
        "减弱动效",
        &colors,
        window,
        cx,
        on_toggle_motion,
    );

    // 独立子函数构建重型卡片（各自独立栈帧、用完即释放，彻底避免 Debug 下单函数巨栈）
    let java_card = render_java_settings_card(app, window, cx);
    let download_card = render_download_settings_card(app, window, cx);
    let shared_resources_card = render_shared_resources_card(app, window, cx);
    let launcher_logs_card = render_launcher_logs_card(app, cx);
    let about_update_card = render_about_update_card(app, window, cx);

    let mem_presets: Vec<u32> = [2048u32, 4096, 6144, 8192, 12288, 16384]
        .into_iter()
        .filter(|&mb| mb <= alloc_max_mb)
        .collect();

    isolated_scroll_y(
        "settings-scroll-container",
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
                                            this.set_theme(ThemeMode::Light, window, cx);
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
                                            this.set_theme(ThemeMode::Dark, window, cx);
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
                                    .children(custom_themes.iter().enumerate().map(
                                        |(idx, spec)| {
                                            let preview = HatchyColors::from_custom_theme(spec);
                                            let is_selected = active_custom_theme.as_deref()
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
                                                        this.set_custom_theme(
                                                            theme_name.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .child(
                                                    div()
                                                        .w(px(8.))
                                                        .h(px(8.))
                                                        .rounded_full()
                                                        .bg(preview.accent),
                                                )
                                                .child(spec.name.clone())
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
                                        .border_color(if current_icon_pack == IconPack::New {
                                            colors.accent
                                        } else {
                                            colors.border
                                        })
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_icon_pack(IconPack::New, cx);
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
                                        .border_color(if current_icon_pack == IconPack::Legacy {
                                            colors.accent
                                        } else {
                                            colors.border
                                        })
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_icon_pack(IconPack::Legacy, cx);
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
                                        .hover(|s| s.bg(colors.card_hover).text_color(colors.text))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.refresh_memory_sliders(cx);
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
                                .child(div().h_full().w(relative(smooth_used_ratio)).bg(hex(0x94A3B8)))
                                .child(div().h_full().w(relative(smooth_alloc_ratio)).bg(colors.accent)),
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
                .child(div().w_full().py(px(4.)).child(Slider::new(&app.memory_slider)))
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
                                            this.set_memory_mb(mb, Some(window), cx);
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
                // 全局 HTTP/HTTPS 网络代理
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
                                        .text_color(if app.state.config.proxy_url.is_some() {
                                            colors.mint
                                        } else {
                                            colors.muted
                                        })
                                        .child(match &app.state.config.proxy_url {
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
                                            Input::new(&app.proxy_url_input)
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
                                        .when(app.state.testing_proxy, |el| {
                                            el.child(loading_spinner(colors.text))
                                        })
                                        .child(if app.state.testing_proxy {
                                            "测试中..."
                                        } else {
                                            "测试连通性"
                                        }),
                                )
                                .when(app.state.config.proxy_url.is_some(), |row| {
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
                                                s.bg(colors.card_hover).text_color(colors.text)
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
        // === 5.5 启动器日志保存与定期清理 ===
        .child(launcher_logs_card)
        // === 6. 关于 Hatchy 与自动更新 ===
        .child(about_update_card),
    )
}

/// 独立栈帧渲染「Java 运行时」设置卡片。
#[inline(never)]
fn render_java_settings_card(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let colors = app.state.colors();
    let manual_java = app.state.config.default_java_path.clone();
    let smooth_java_dl_ratio = animated_ratio(
        "settings-java-dl-ratio",
        app.state
            .java_download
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
                                    this.rescan_java(cx);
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
                                    this.browse_java_executable(cx);
                                }))
                                .child(Icon::new(IconName::FolderOpen).xsmall())
                                .child("手动浏览"),
                        ),
                ),
        )
        // 自动下载缺失的 Adoptium Temurin 官方 JRE
        .child(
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
                                .child("一键自动下载缺失的 Adoptium 官方 JRE"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(6.))
                                .children([21u32, 17u32, 8u32].into_iter().map(|major| {
                                    let busy = app.state.java_download.is_some();
                                    div()
                                        .id(("settings-dl-jre", major as usize))
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(px(7.))
                                        .bg(if busy {
                                            colors.card
                                        } else {
                                            colors.accent_soft
                                        })
                                        .border_1()
                                        .border_color(colors.border)
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if busy { colors.muted } else { colors.text })
                                        .when(!busy, |el| {
                                            el.cursor_pointer()
                                                .hover(|s| {
                                                    s.bg(colors.accent).text_color(colors.accent_fg)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.download_auto_java(major, cx);
                                                }))
                                        })
                                        .child(format!("下载 Java {major}"))
                                })),
                        ),
                )
                .when_some(app.state.java_download.clone(), |this, prog| {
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
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(loading_spinner(colors.accent))
                                            .child(prog.stage),
                                    )
                                    .child(format!("{}%", prog.percent)),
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
                }),
        )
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
                    this.set_default_java(None, cx);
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
        // 扫描到的本机 Java 列表
        .children(
            app.state
                .java_installations
                .iter()
                .enumerate()
                .map(|(i, java)| {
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
                            this.set_default_java(Some(path_for_click.clone()), cx);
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
                }),
        )
        .into_any_element()
}

/// 独立栈帧渲染「下载引擎配置」设置卡片。
#[inline(never)]
fn render_download_settings_card(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let colors = app.state.colors();
    let current_mirror = app.state.config.download_mirror;
    let current_concurrency = app.state.config.download_concurrency;
    let concurrency_presets: &[usize] = &[8, 16, 32, 64, 128];

    let rename_enabled = app.state.config.rename_mod_with_zh_name;
    let on_toggle_mod_zh = cx.listener(|this, _, _, cx| {
        this.toggle_rename_mod_with_zh_name(cx);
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
            this.set_download_mirror(mirror, cx);
        })),
    })
    .collect();
    let mirror_switcher = sliding_segmented_bar(
        "settings-mirror-seg",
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
                                    this.set_download_concurrency(n, cx);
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
            let block = {
                let syncing = app.state.mcmod_syncing;
                let db_status = if syncing {
                    "正在后台同步 MC 百科词库...".to_string()
                } else if let Some(db) = &app.state.mcmod_db {
                    format!(
                        "MC 百科词库已就绪 · {} 个模组 / {} 个整合包",
                        db.mod_count(),
                        db.modpack_count()
                    )
                } else if let Some(err) = &app.state.mcmod_error {
                    format!("词库暂未就绪（{err}）")
                } else {
                    "MC 百科词库待同步".to_string()
                };

                block.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(if app.state.mcmod_db.is_some() {
                                    colors.mint
                                } else {
                                    colors.muted
                                })
                                .child(db_status),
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
                                .text_color(if syncing { colors.muted } else { colors.text })
                                .when(!syncing, |el| {
                                    el.cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.refresh_mcmod_database_manual(cx);
                                        }))
                                })
                                .when(syncing, |el| el.child(loading_spinner(colors.muted)))
                                .child(if syncing {
                                    "同步中..."
                                } else {
                                    "更新中文词库"
                                }),
                        ),
                )
            };

            block
        })
        .into_any_element()
}

/// 独立栈帧渲染「跨版本资源共享（Junction 目录联接）」设置卡片。
#[inline(never)]
fn render_shared_resources_card(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let colors = app.state.colors();
    let auto_link_enabled = app.state.config.auto_link_shared_resources;
    let on_toggle_auto_link = cx.listener(|this, _, _, cx| {
        this.toggle_auto_link_shared_resources(cx);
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

    let shared_dirs = app.state.config.shared_resource_dirs.clone();
    let base_game_dir = app
        .state
        .config
        .active_game_dir
        .clone()
        .or_else(|| app.state.config.game_dirs.first().cloned());
    let has_game_dir = base_game_dir.is_some();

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
                                            this.browse_shared_resource_dir(kind, cx);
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
                                                this.use_game_dir_as_shared_resource(kind, cx);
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
                                                this.open_path_in_explorer(&open_dir, cx);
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
                                                this.clear_shared_resource_dir(kind, cx);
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
fn render_launcher_logs_card(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> AnyElement {
    let colors = app.state.colors();
    let logs_dir = app.state.launcher_logs_dir();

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
                            this.open_launcher_logs_dir(cx);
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
                            this.cleanup_launcher_logs_now(cx);
                        }))
                        .child("立即清理过期日志"),
                ),
        )
        .into_any_element()
}

/// 渲染「关于 Hatchy 与自动更新」设置卡片（独立栈帧）。
#[inline(never)]
fn render_about_update_card(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let colors = app.state.colors();
    let checking = matches!(app.state.app_update_state, AppUpdateState::Checking { .. });
    let has_modal_update = app.state.app_update_state.available_update().is_some();
    let is_ready = matches!(
        app.state.app_update_state,
        AppUpdateState::ReadyToInstall { .. }
    );
    let is_downloading = matches!(
        app.state.app_update_state,
        AppUpdateState::Downloading { .. }
    );

    let (status_text, status_color) = match &app.state.app_update_state {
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
        this.toggle_auto_check_update(cx);
    });
    let auto_check_switch = animated_switch_pill(
        "settings-toggle-auto-update",
        app.state.config.auto_check_update,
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
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_update_modal(cx);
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
                                            this.check_for_app_update(true, cx);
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
