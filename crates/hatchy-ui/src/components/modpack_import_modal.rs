//! 本地整合包（`.mrpack` / `.zip`）导入前预览确认弹窗组件。
//!
//! 功能：
//! - 展示自动探测出的整合包格式标签（Modrinth / CurseForge / MCBBS / MultiMC / 通用压缩包）
//! - 展示并允许修改实例名称、查看版本/作者/简介与待下载/覆盖文件数
//! - 自动展示或允许手动选择目标 Minecraft 版本、Mod 加载器类型与加载器版本号（兼容通用裸包 `.zip`）

use gpui_kit::assets::IconName;
use gpui_kit::component::input::Input;
use gpui_kit::component::select::Select;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement as _, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder as _, px,
};
use hatchy_core::loader::LoaderKind;
use hatchy_core::platform::{ModpackFormat, builtin_curseforge_api_key};

use crate::app::HatchyApp;
use crate::components::motion::{loading_spinner, modal_presence};
use crate::components::scroll_box::isolated_scroll_y;

/// 渲染本地整合包导入前预览确认弹窗（支持 `Presence` 双向平滑进出场）。
pub fn render_modpack_import_modal(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> Option<AnyElement> {
    let store = app.store.read(cx);
    let colors = store.state.colors();
    let open = store.state.modpack_import_modal.is_some();

    let active_modal = store
        .state
        .modpack_import_modal
        .as_ref()
        .or(store.state.last_modpack_import_modal.as_ref())
        .cloned();

    let Some(modal) = active_modal else {
        let on_empty_close = cx.listener(|this, _, _, cx| {
            this.store
                .update(cx, |s, cx| s.dismiss_modpack_import_modal(cx));
        });
        return modal_presence(
            "modpack-import-modal-presence",
            false,
            window,
            cx,
            on_empty_close,
            move || div().w(px(560.)),
        );
    };

    let preview = &modal.preview;
    let format_label = preview.format.display_label();
    let (fmt_bg, fmt_fg) = match preview.format {
        ModpackFormat::Modrinth => (colors.mint_soft, colors.mint),
        ModpackFormat::CurseForge => (colors.accent_soft, colors.beak),
        ModpackFormat::Mcbbs => (colors.accent_soft, colors.text),
        ModpackFormat::MultiMc => (colors.sidebar, colors.text),
        ModpackFormat::GenericZip => (colors.sidebar, colors.muted),
    };

    let file_name_display = preview
        .pack_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("整合包文件")
        .to_string();

    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(ver) = &preview.version {
        meta_parts.push(format!("版本 {ver}"));
    }
    if let Some(author) = &preview.author {
        meta_parts.push(format!("作者 {author}"));
    }
    meta_parts.push(file_name_display);
    let meta_line = meta_parts.join(" · ");

    let mc_ver_ready = modal
        .selected_mc_version
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let loader_ver_ready = modal.selected_loader_kind == LoaderKind::Vanilla
        || modal
            .selected_loader_version
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
    let missing_cf_key =
        preview.curseforge_files_count > 0 && builtin_curseforge_api_key().is_none();
    let can_confirm = mc_ver_ready && loader_ver_ready && !missing_cf_key;

    let runtime_summary = {
        let mc_text = modal.selected_mc_version.as_deref().unwrap_or("未自动识别");
        let loader_text = match (
            modal.selected_loader_kind,
            modal.selected_loader_version.as_deref(),
        ) {
            (LoaderKind::Vanilla, _) => "原版 (Vanilla)".to_string(),
            (kind, Some(lv)) => format!("{} {lv}", kind.display_name()),
            (kind, None) => format!("{}（待选版本）", kind.display_name()),
        };
        format!("Minecraft {mc_text} · {loader_text}")
    };

    let show_manual_controls = modal.manual_runtime_open || !mc_ver_ready || !loader_ver_ready;

    let mut stat_badges: Vec<String> = Vec::new();
    if preview.remote_files_count > 0 {
        if preview.curseforge_files_count > 0 {
            stat_badges.push(format!(
                "需下载 {} 个 CurseForge 模组/资源",
                preview.curseforge_files_count
            ));
        } else {
            stat_badges.push(format!("需联网下载 {} 个文件", preview.remote_files_count));
        }
    }
    if preview.override_files_count > 0 {
        stat_badges.push(format!("内置 {} 个覆盖文件", preview.override_files_count));
    }
    if let Some(mem) = preview
        .launch_hints
        .max_memory_mb
        .or(preview.launch_hints.min_memory_mb)
    {
        stat_badges.push(format!("推荐内存 {mem} MB"));
    }
    if !preview.launch_hints.jvm_args.is_empty() {
        stat_badges.push(format!(
            "携带 {} 条 JVM 参数",
            preview.launch_hints.jvm_args.len()
        ));
    }
    if let Some(top) = &preview.stripped_top_dir {
        stat_badges.push(format!("已自动剥离外框目录「{top}/」"));
    }

    let description = preview.description.clone();
    let extra_addons = preview.extra_addons.clone();
    let warnings = preview.warnings.clone();
    let selected_loader_kind = modal.selected_loader_kind;
    let selected_mc_placeholder = modal
        .selected_mc_version
        .clone()
        .unwrap_or_else(|| "选择 Minecraft 版本".to_string());
    let selected_loader_placeholder = modal.selected_loader_version.clone();
    let loading_loaders = modal.loading_loaders;
    let loader_error = modal.loader_error.clone();
    let available_loader_count = modal.available_loaders.len();

    let name_input = app.modpack_name_input.clone();
    let mc_ver_select = app.modpack_mc_ver_select.clone();
    let loader_ver_select = app.modpack_loader_ver_select.clone();

    let on_backdrop_close = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.dismiss_modpack_import_modal(cx));
    });
    let on_close_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.dismiss_modpack_import_modal(cx));
    });
    let on_cancel_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.dismiss_modpack_import_modal(cx));
    });
    let on_toggle_manual = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.toggle_modpack_manual_runtime(cx));
    });
    let on_confirm_btn = cx.listener(|this, _, window, cx| {
        this.confirm_modpack_import_modal(window, cx);
    });

    let loader_options = [
        (LoaderKind::Vanilla, "原版"),
        (LoaderKind::Fabric, "Fabric"),
        (LoaderKind::Quilt, "Quilt"),
        (LoaderKind::NeoForge, "NeoForge"),
        (LoaderKind::Forge, "Forge"),
    ];
    let loader_buttons: Vec<AnyElement> = loader_options
        .into_iter()
        .map(|(kind, label)| {
            let active = selected_loader_kind == kind;
            div()
                .id(("modpack-loader-opt", kind as usize))
                .px(px(10.))
                .py(px(5.))
                .rounded(px(8.))
                .bg(if active { colors.accent } else { colors.card })
                .border_1()
                .border_color(if active { colors.accent } else { colors.border })
                .text_size(px(11.5))
                .font_weight(if active {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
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
                        s.bg(colors.card_hover)
                    }
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.store
                        .update(cx, |s, cx| s.select_modpack_modal_loader_kind(kind, cx));
                }))
                .child(label)
                .into_any_element()
        })
        .collect();

    modal_presence(
        "modpack-import-modal-presence",
        open,
        window,
        cx,
        on_backdrop_close,
        move || {
            div()
                .w(px(560.))
                .max_h(px(540.))
                .p(px(20.))
                .rounded(px(16.))
                .bg(colors.modal_surface())
                .border_1()
                .border_color(colors.border)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(12.))
                // 1. 顶部标题与识别格式徽章
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    Icon::new(IconName::FolderOpen)
                                        .small()
                                        .text_color(colors.beak),
                                )
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child("导入整合包预览"),
                                )
                                .child(
                                    div()
                                        .px(px(8.))
                                        .py(px(2.))
                                        .rounded(px(999.))
                                        .bg(fmt_bg)
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(fmt_fg)
                                        .child(format_label),
                                ),
                        )
                        .child(
                            div()
                                .id("modpack-import-modal-close")
                                .w(px(28.))
                                .h(px(28.))
                                .rounded(px(8.))
                                .bg(colors.sidebar)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(on_close_btn)
                                .child(Icon::new(IconName::X).xsmall().text_color(colors.muted)),
                        ),
                )
                // 2. 中部可滚动内容区
                .child(
                    div().flex_1().min_h(px(0.)).overflow_hidden().child(
                        isolated_scroll_y(
                            "modpack-import-modal-scroll",
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(12.))
                                .pr(px(4.))
                                // 2a. 实例名称与元信息
                                .child(
                                    div()
                                        .p(px(12.))
                                        .rounded(px(12.))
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
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(colors.text)
                                                        .child("目标实例名称"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(colors.muted)
                                                        .child("将创建为独立隔离实例"),
                                                ),
                                        )
                                        .child(
                                            Input::new(&name_input).h(px(32.)).text_size(px(12.5)),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(colors.muted)
                                                .truncate()
                                                .child(meta_line),
                                        )
                                        .when_some(description, |el, desc| {
                                            el.child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(colors.muted)
                                                    .child(desc),
                                            )
                                        })
                                        .when(!stat_badges.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .gap(px(6.))
                                                    .children(stat_badges.into_iter().map(|txt| {
                                                        div()
                                                            .px(px(7.))
                                                            .py(px(2.))
                                                            .rounded(px(6.))
                                                            .bg(colors.card)
                                                            .border_1()
                                                            .border_color(colors.border)
                                                            .text_size(px(10.5))
                                                            .text_color(colors.muted)
                                                            .child(txt)
                                                    })),
                                            )
                                        }),
                                )
                                // 2b. 游戏版本与 Mod 加载器配置区
                                .child(
                                    div()
                                        .p(px(12.))
                                        .rounded(px(12.))
                                        .bg(colors.sidebar)
                                        .border_1()
                                        .border_color(if !mc_ver_ready || !loader_ver_ready {
                                            colors.accent
                                        } else {
                                            colors.border
                                        })
                                        .flex()
                                        .flex_col()
                                        .gap(px(10.))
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
                                                        .flex_col()
                                                        .gap(px(2.))
                                                        .child(
                                                            div()
                                                                .text_size(px(12.))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(colors.text)
                                                                .child("游戏核心与 Mod 加载器"),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(11.5))
                                                                .text_color(
                                                                    if mc_ver_ready
                                                                        && loader_ver_ready
                                                                    {
                                                                        colors.mint
                                                                    } else {
                                                                        colors.beak
                                                                    },
                                                                )
                                                                .child(runtime_summary),
                                                        ),
                                                )
                                                .when(mc_ver_ready && loader_ver_ready, |el| {
                                                    el.child(
                                                        div()
                                                            .id("modpack-toggle-manual-runtime")
                                                            .px(px(9.))
                                                            .py(px(4.))
                                                            .rounded(px(7.))
                                                            .bg(colors.card)
                                                            .border_1()
                                                            .border_color(colors.border)
                                                            .text_size(px(11.))
                                                            .text_color(colors.muted)
                                                            .cursor_pointer()
                                                            .hover(|s| {
                                                                s.bg(colors.card_hover)
                                                                    .text_color(colors.text)
                                                            })
                                                            .on_click(on_toggle_manual)
                                                            .child(if show_manual_controls {
                                                                "收起修改"
                                                            } else {
                                                                "手动修改"
                                                            }),
                                                    )
                                                }),
                                        )
                                        .when(!extra_addons.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(colors.muted)
                                                    .child(format!(
                                                        "检测到附加组件：{}",
                                                        extra_addons.join("、")
                                                    )),
                                            )
                                        })
                                        .when(show_manual_controls, |el| {
                                            el.child(
                                                div()
                                                    .pt(px(8.))
                                                    .border_t_1()
                                                    .border_color(colors.border)
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(8.))
                                                    // MC 版本下拉选择
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .justify_between()
                                                            .gap(px(10.))
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.5))
                                                                    .text_color(colors.text)
                                                                    .child("Minecraft 版本"),
                                                            )
                                                            .child(
                                                                div().w(px(230.)).child(
                                                                    Select::new(&mc_ver_select)
                                                                        .placeholder(
                                                                            selected_mc_placeholder,
                                                                        )
                                                                        .small(),
                                                                ),
                                                            ),
                                                    )
                                                    // 加载器类型切换
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_col()
                                                            .gap(px(5.))
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.5))
                                                                    .text_color(colors.text)
                                                                    .child("Mod 加载器类型"),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex()
                                                                    .flex_row()
                                                                    .flex_wrap()
                                                                    .gap(px(6.))
                                                                    .children(loader_buttons),
                                                            ),
                                                    )
                                                    // 加载器版本号选择（非原版时展示）
                                                    .when(
                                                        selected_loader_kind != LoaderKind::Vanilla,
                                                        |el2| {
                                                            el2.child(
                                                                div()
                                                                    .flex()
                                                                    .flex_row()
                                                                    .items_center()
                                                                    .justify_between()
                                                                    .gap(px(10.))
                                                                    .child(
                                                                        div()
                                                                            .flex()
                                                                            .flex_row()
                                                                            .items_center()
                                                                            .gap(px(6.))
                                                                            .text_size(px(11.5))
                                                                            .text_color(colors.text)
                                                                            .child(format!(
                                                                                "{} 版本",
                                                                                selected_loader_kind
                                                                                    .display_name()
                                                                            ))
                                                                            .when(
                                                                                loading_loaders,
                                                                                |s| {
                                                                                    s.child(
                                                                                        loading_spinner(
                                                                                            colors
                                                                                                .beak,
                                                                                        ),
                                                                                    )
                                                                                },
                                                                            ),
                                                                    )
                                                                    .child(
                                                                        div().w(px(230.)).child(
                                                                            Select::new(
                                                                                &loader_ver_select,
                                                                            )
                                                                            .placeholder(
                                                                                if let Some(lv) =
                                                                                    selected_loader_placeholder
                                                                                {
                                                                                    lv
                                                                                } else if loading_loaders {
                                                                                    "正在拉取版本列表...".to_string()
                                                                                } else if !mc_ver_ready {
                                                                                    "请先选择 MC 版本".to_string()
                                                                                } else if available_loader_count == 0 {
                                                                                    "暂无可用加载器版本".to_string()
                                                                                } else {
                                                                                    "选择加载器版本".to_string()
                                                                                },
                                                                            )
                                                                            .small(),
                                                                        ),
                                                                    ),
                                                            )
                                                            .when_some(loader_error, |el3, err| {
                                                                el3.child(
                                                                    div()
                                                                        .text_size(px(11.))
                                                                        .text_color(colors.wattle)
                                                                        .child(err),
                                                                )
                                                            })
                                                        },
                                                    ),
                                            )
                                        }),
                                )
                                // 2c. 警告与关键提示区
                                .when(missing_cf_key, |el| {
                                    el.child(
                                        div()
                                            .p(px(10.))
                                            .rounded(px(10.))
                                            .bg(colors.sidebar)
                                            .border_1()
                                            .border_color(colors.wattle)
                                            .text_size(px(11.5))
                                            .text_color(colors.wattle)
                                            .child("当前构建未内置 CurseForge API Key，无法自动解析该 CurseForge 整合包中的远程 Mod。"),
                                    )
                                })
                                .when(!warnings.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .p(px(10.))
                                            .rounded(px(10.))
                                            .bg(colors.sidebar)
                                            .border_1()
                                            .border_color(colors.border)
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.))
                                            .children(warnings.into_iter().map(|w| {
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(colors.muted)
                                                    .child(format!("• {w}"))
                                            })),
                                    )
                                }),
                        ),
                    ),
                )
                // 3. 底部操作栏
                .child(
                    div()
                        .flex_shrink_0()
                        .pt(px(8.))
                        .border_t_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child(if !mc_ver_ready {
                                    "请先选择目标 Minecraft 版本"
                                } else if !loader_ver_ready {
                                    "请先选择 Mod 加载器版本号"
                                } else if missing_cf_key {
                                    "缺少内置 CurseForge API Key"
                                } else {
                                    "确认后将自动安装核心、下载 Mod 并解压配置"
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id("modpack-import-cancel")
                                        .px(px(13.))
                                        .py(px(7.))
                                        .rounded(px(9.))
                                        .bg(colors.sidebar)
                                        .border_1()
                                        .border_color(colors.border)
                                        .text_size(px(12.))
                                        .text_color(colors.muted)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover).text_color(colors.text))
                                        .on_click(on_cancel_btn)
                                        .child("取消"),
                                )
                                .child(
                                    div()
                                        .id("modpack-import-confirm")
                                        .px(px(15.))
                                        .py(px(7.))
                                        .rounded(px(9.))
                                        .bg(if can_confirm {
                                            colors.accent
                                        } else {
                                            colors.sidebar
                                        })
                                        .border_1()
                                        .border_color(if can_confirm {
                                            colors.accent
                                        } else {
                                            colors.border
                                        })
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(if can_confirm {
                                            colors.accent_fg
                                        } else {
                                            colors.muted
                                        })
                                        .when(can_confirm, |el| {
                                            el.cursor_pointer()
                                                .hover(|s| s.bg(colors.accent_hover))
                                                .on_click(on_confirm_btn)
                                        })
                                        .child("开始导入"),
                                ),
                        ),
                )
        },
    )
}
