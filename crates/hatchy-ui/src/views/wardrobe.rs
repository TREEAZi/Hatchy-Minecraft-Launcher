//! 「皮肤与披风」独立管理页（实时交互式 3D 预览舞台 + Mojang 官方皮肤/披风云端管理 + 本地文件夹皮肤库与 9 款官方默认皮肤）。

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window,
    div, img, prelude::FluentBuilder as _, px,
};
use hatchy_storage::{SkinModelVariant, StoredAccountKind};

use crate::app::HatchyApp;
use crate::components::motion::{
    SegmentedItem, SegmentedStyle, loading_spinner, sliding_segmented_bar,
};
use crate::components::scroll_box::isolated_scroll_y_box;
use crate::components::skin_viewer_3d::render_skin_viewer_3d_card;
use crate::theme::HatchyColors;

/// 渲染「皮肤与披风」独立主页面。
pub fn render_wardrobe_view(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let colors = app.state.colors();
    let active_acc = app.state.active_account().cloned();
    let acc_kind = active_acc
        .as_ref()
        .map(|a| a.kind)
        .unwrap_or(StoredAccountKind::Offline);
    let is_ms = acc_kind == StoredAccountKind::Microsoft;
    let wardrobe = &app.state.wardrobe;

    let (acc_badge, acc_badge_bg, acc_badge_fg) = match acc_kind {
        StoredAccountKind::Microsoft => ("微软正版".to_string(), colors.mint_soft, colors.mint),
        StoredAccountKind::AuthlibInjector => {
            let server = active_acc
                .as_ref()
                .and_then(|a| a.auth_server_name.as_deref())
                .filter(|s| !s.is_empty())
                .unwrap_or("外置皮肤站");
            (
                format!("外置 · {server}"),
                colors.beak.opacity(0.18),
                colors.beak,
            )
        }
        StoredAccountKind::Offline => ("离线账号".to_string(), colors.sidebar, colors.muted),
    };
    let acc_name = active_acc
        .as_ref()
        .map(|a| a.username.clone())
        .unwrap_or_else(|| "Player".to_string());

    // 顶部右侧主快捷动作按钮
    let header_action: AnyElement = match acc_kind {
        StoredAccountKind::Microsoft => div()
            .id("wardrobe-refresh-btn")
            .px(px(12.))
            .h(px(34.))
            .rounded(px(9.))
            .bg(colors.card)
            .border_1()
            .border_color(colors.border)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(colors.text)
            .cursor_pointer()
            .hover(|s| s.bg(colors.card_hover))
            .on_click(cx.listener(|this, _, _, cx| {
                this.refresh_wardrobe_profile(cx);
            }))
            .child(if wardrobe.loading || wardrobe.busy {
                loading_spinner(colors.beak)
            } else {
                Icon::new(IconName::RefreshCw)
                    .xsmall()
                    .text_color(colors.muted)
                    .into_any_element()
            })
            .child(if wardrobe.loading {
                "正在同步档案..."
            } else if wardrobe.busy {
                "正在同步云端..."
            } else {
                "刷新云端档案"
            })
            .into_any_element(),
        StoredAccountKind::AuthlibInjector => {
            let web_url = active_acc
                .as_ref()
                .and_then(|a| a.auth_server_url.as_deref())
                .map(derive_yggdrasil_homepage)
                .unwrap_or_else(|| "https://littleskin.cn".to_string());
            div()
                .id("wardrobe-open-ygg-site")
                .px(px(12.))
                .h(px(34.))
                .rounded(px(9.))
                .bg(colors.accent)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .text_color(colors.accent_fg)
                .cursor_pointer()
                .hover(|s| s.bg(colors.accent_hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_external_url(&web_url, cx);
                }))
                .child(Icon::new(IconName::Globe).xsmall())
                .child("前往皮肤站修改 ↗")
                .into_any_element()
        }
        StoredAccountKind::Offline => div()
            .id("wardrobe-login-ms-btn")
            .px(px(12.))
            .h(px(34.))
            .rounded(px(9.))
            .bg(colors.accent)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .text_size(px(12.))
            .font_weight(FontWeight::BOLD)
            .text_color(colors.accent_fg)
            .cursor_pointer()
            .hover(|s| s.bg(colors.accent_hover))
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_account_modal(window, cx);
                this.state.account_modal_tab = crate::state::AccountModalTab::AddMicrosoft;
                cx.notify();
            }))
            .child("登录微软正版账号")
            .into_any_element(),
    };

    let viewer_3d = render_skin_viewer_3d_card(app, window, cx);
    let skin_manage_card = render_skin_manage_card(app, is_ms, acc_kind, &colors, window, cx);
    let cape_manage_card = render_cape_manage_card(app, is_ms, &colors, cx);
    let library_card = render_saved_skins_card(app, &colors, cx);

    let right_scroll_body = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(14.))
        .pb(px(16.))
        .when_some(wardrobe.error.clone(), |el, err| {
            el.child(
                div()
                    .w_full()
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(11.))
                    .bg(colors.wattle.opacity(0.14))
                    .border_1()
                    .border_color(colors.wattle.opacity(0.45))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(12.))
                            .text_color(colors.wattle)
                            .child(err),
                    )
                    .child(
                        div()
                            .id("wardrobe-err-close")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.wardrobe.error = None;
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::X).xsmall().text_color(colors.wattle)),
                    ),
            )
        })
        .child(skin_manage_card)
        .child(cape_manage_card)
        .child(library_card);

    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(14.))
        .overflow_hidden()
        // 顶部标题栏
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(px(20.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child("皮肤与披风"),
                                )
                                .child(
                                    div()
                                        .px(px(8.))
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .bg(acc_badge_bg)
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(acc_badge_fg)
                                        .child(format!("{acc_name} · {acc_badge}")),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(colors.muted)
                                .child("支持 3D 无限旋转缩放展示、本地文件夹皮肤管理、正版皮肤/臂型同步与披风装备"),
                        ),
                )
                .child(header_action),
        )
        // 主体左右分栏：左 3D 交互舞台，右独立滚动管理区
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .flex()
                .flex_row()
                .gap(px(14.))
                .overflow_hidden()
                .child(div().w(px(328.)).h_full().flex_shrink_0().child(viewer_3d))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .child(isolated_scroll_y_box(
                            "wardrobe-right-scroll",
                            |b| b.size_full().pr(px(6.)),
                            right_scroll_body,
                        )),
                ),
        )
        .into_any_element()
}

/// 右栏卡片 1：皮肤模型、同步到云端与上传/导入操作。
fn render_skin_manage_card(
    app: &HatchyApp,
    is_ms: bool,
    acc_kind: StoredAccountKind,
    colors: &HatchyColors,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let wardrobe = &app.state.wardrobe;
    let busy = wardrobe.busy || wardrobe.loading;

    let variant_idx = match wardrobe.selected_variant {
        SkinModelVariant::Classic => 0,
        SkinModelVariant::Slim => 1,
    };
    let variant_items = [
        (
            "wardrobe-var-classic",
            "经典 (Steve · 4px)",
            128.0,
            SkinModelVariant::Classic,
        ),
        (
            "wardrobe-var-slim",
            "纤细 (Alex · 3px)",
            124.0,
            SkinModelVariant::Slim,
        ),
    ]
    .into_iter()
    .map(|(id, label, width_px, var)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |this, _, _, cx| {
            this.state.wardrobe.selected_variant = var;
            cx.notify();
        })),
    })
    .collect();

    let variant_bar = sliding_segmented_bar(
        "wardrobe-variant-seg",
        variant_idx,
        variant_items,
        SegmentedStyle {
            pad_px: 3.0,
            gap_px: 3.0,
            item_height_px: 28.0,
            text_size_px: 11.5,
            outer_radius_px: 9.0,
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

    let previewing_local_entry = wardrobe
        .previewing_local_skin_id
        .as_deref()
        .and_then(|id| app.state.saved_skins.iter().find(|s| s.id == id).cloned());

    let sync_summary = format!(
        "当前皮肤：{} · {}",
        wardrobe.current_skin_label,
        wardrobe.selected_variant.display_zh()
    );

    div()
        .w_full()
        .p(px(16.))
        .rounded(px(16.))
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
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.text)
                        .child("皮肤设置"),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(colors.muted)
                        .child("支持 64×64（推荐）或 64×32 PNG"),
                ),
        )
        // 手臂模型选择
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.muted)
                        .child("角色手臂模型"),
                )
                .child(variant_bar),
        )
        // 按钮操作行（两步清晰流：导入/选好皮肤并 3D 预览 → 同步当前皮肤到云端）
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .when(is_ms, |el| {
                    el.child(
                        div()
                            .id("wardrobe-sync-cloud-btn")
                            .px(px(14.))
                            .h(px(36.))
                            .rounded(px(10.))
                            .bg(colors.accent)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(colors.accent_fg)
                            .when(!busy, |b| {
                                b.cursor_pointer()
                                    .hover(|s| s.bg(colors.accent_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sync_current_wardrobe_to_cloud(cx);
                                    }))
                            })
                            .when(busy, |b| b.opacity(0.6))
                            .child(Icon::new(IconName::Check).xsmall())
                            .child("同步当前皮肤到云端"),
                    )
                })
                .child(
                    div()
                        .id("wardrobe-import-local-btn")
                        .px(px(12.))
                        .h(px(36.))
                        .rounded(px(10.))
                        .bg(colors.sidebar)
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
                            this.import_skin_to_library(cx);
                        }))
                        .child(Icon::new(IconName::Blocks).xsmall().text_color(colors.muted))
                        .child("导入至本地库"),
                ),
        )
        // 当前待同步预览状态提示条
        .child(
            div()
                .w_full()
                .px(px(11.))
                .py(px(7.))
                .rounded(px(9.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border.opacity(0.7))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(colors.muted)
                        .truncate()
                        .child(sync_summary),
                )
                .when(is_ms && previewing_local_entry.is_some(), |el| {
                    el.child(
                        div()
                            .id("wardrobe-restore-cloud-preview")
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .bg(colors.card)
                            .border_1()
                            .border_color(colors.border)
                            .text_size(px(11.))
                            .text_color(colors.text)
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.card_hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_wardrobe_profile(cx);
                            }))
                            .child("恢复云端皮肤"),
                    )
                }),
        )
        // 非正版账号友好说明
        .when(!is_ms, |el| {
            let tip = match acc_kind {
                StoredAccountKind::AuthlibInjector => {
                    "当前使用外置皮肤站账号：请点击右上角「前往皮肤站修改 ↗」在皮肤站网页更换云端皮肤与披风；你仍可在下方本地皮肤库自由切换并 3D 查看。"
                }
                _ => {
                    "当前使用离线本地账号，无法直接同步云端皮肤与披风。你仍可在下方本地皮肤库（含 9 款官方默认皮肤）或导入本地 PNG 进行本地应用与 3D 查看。"
                }
            };
            el.child(
                div()
                    .w_full()
                    .px(px(11.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(colors.sidebar)
                    .border_1()
                    .border_color(colors.border.opacity(0.75))
                    .text_size(px(11.5))
                    .text_color(colors.muted)
                    .child(tip),
            )
        })
        .into_any_element()
}

/// 右栏卡片 2：正版披风管理网格。
fn render_cape_manage_card(
    app: &HatchyApp,
    is_ms: bool,
    colors: &HatchyColors,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let wardrobe = &app.state.wardrobe;
    let busy = wardrobe.busy || wardrobe.loading;

    let body: AnyElement = if !is_ms {
        div()
            .w_full()
            .py(px(12.))
            .text_size(px(12.))
            .text_color(colors.muted)
            .child("仅微软正版账号支持直接在线装备/隐藏官方披风。")
            .into_any_element()
    } else if wardrobe.loading && wardrobe.profile.is_none() {
        div()
            .w_full()
            .py(px(16.))
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .child(loading_spinner(colors.beak))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(colors.muted)
                    .child("正在从 Mojang 拉取已拥有的披风列表..."),
            )
            .into_any_element()
    } else if let Some(profile) = &wardrobe.profile {
        let active_cape_id = profile.active_cape().map(|c| c.id.as_str());
        let no_cape_active = active_cape_id.is_none();

        let mut cards: Vec<AnyElement> = Vec::with_capacity(profile.capes.len() + 1);

        // 第一张卡片：不佩戴披风
        cards.push(
            div()
                .id("wardrobe-cape-none")
                .w(px(112.))
                .p(px(10.))
                .rounded(px(12.))
                .bg(if no_cape_active {
                    colors.accent_soft
                } else {
                    colors.sidebar
                })
                .border_1()
                .border_color(if no_cape_active {
                    colors.accent
                } else {
                    colors.border
                })
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.))
                .when(!busy, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.select_minecraft_cape(None, cx);
                        }))
                })
                .when(busy, |el| el.opacity(0.65))
                .child(
                    div()
                        .w(px(56.))
                        .h(px(88.))
                        .rounded(px(8.))
                        .bg(colors.card)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(IconName::X).small().text_color(colors.muted)),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child("不佩戴披风"),
                )
                .into_any_element(),
        );

        for (idx, cape) in profile.capes.iter().enumerate() {
            let is_active = active_cape_id == Some(cape.id.as_str());
            let cape_id = cape.id.clone();
            let preview_path = wardrobe.cape_previews.get(&cape.id).cloned();

            cards.push(
                div()
                    .id(("wardrobe-cape-item", idx))
                    .w(px(112.))
                    .p(px(10.))
                    .rounded(px(12.))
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
                    .flex_col()
                    .items_center()
                    .gap(px(8.))
                    .when(!busy, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(colors.card_hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_minecraft_cape(Some(cape_id.clone()), cx);
                            }))
                    })
                    .when(busy, |el| el.opacity(0.65))
                    .child(
                        div()
                            .w(px(56.))
                            .h(px(88.))
                            .rounded(px(8.))
                            .bg(colors.card)
                            .border_1()
                            .border_color(colors.border)
                            .overflow_hidden()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                if let Some(path) = preview_path
                                    && path.is_file()
                                {
                                    img(path)
                                        .w(px(56.))
                                        .h(px(88.))
                                        .object_fit(ObjectFit::Contain)
                                        .into_any_element()
                                } else {
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(colors.muted)
                                        .child("披风")
                                        .into_any_element()
                                },
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.text)
                            .truncate()
                            .child(cape.alias.clone()),
                    )
                    .when(is_active, |el| {
                        el.child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(5.))
                                .bg(colors.mint_soft)
                                .text_size(px(10.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.mint)
                                .child("佩戴中"),
                        )
                    })
                    .into_any_element(),
            );
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(10.))
                    .children(cards),
            )
            .when(profile.capes.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(colors.muted)
                        .child("该正版账号当前尚未拥有任何 Mojang 官方披风。"),
                )
            })
            .into_any_element()
    } else {
        div()
            .w_full()
            .py(px(12.))
            .text_size(px(12.))
            .text_color(colors.muted)
            .child("点击右上角「刷新云端档案」以加载当前微软账号的皮肤与披风。")
            .into_any_element()
    };

    let cape_count = wardrobe
        .profile
        .as_ref()
        .map(|p| p.capes.len())
        .unwrap_or(0);

    div()
        .w_full()
        .p(px(16.))
        .rounded(px(16.))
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
                        .text_size(px(14.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.text)
                        .child("披风衣橱"),
                )
                .when(is_ms, |el| {
                    el.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(colors.muted)
                            .child(format!(
                                "已拥有 {cape_count} 款 · 点击切换并自动转至背面预览"
                            )),
                    )
                }),
        )
        .child(body)
        .into_any_element()
}

/// 右栏卡片 3：基于 `.hatchy/skins/` 文件夹的本地皮肤库（含全部 9 款官方默认皮肤及角色标签）。
fn render_saved_skins_card(
    app: &HatchyApp,
    colors: &HatchyColors,
    cx: &mut Context<HatchyApp>,
) -> AnyElement {
    let skins = &app.state.saved_skins;
    let previewing_id = app.state.wardrobe.previewing_local_skin_id.as_deref();

    let body = if skins.is_empty() {
        div()
            .w_full()
            .py(px(16.))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.))
            .text_color(colors.muted)
            .child("本地皮肤文件夹暂无皮肤，点击「导入至本地库」或直接将 PNG 放入文件夹。")
            .into_any_element()
    } else {
        let mut rows = Vec::with_capacity(skins.len());
        for (idx, item) in skins.iter().enumerate() {
            let is_previewing = previewing_id == Some(item.id.as_str());
            let id_preview = item.id.clone();
            let id_delete = item.id.clone();
            let is_default = item.is_default;
            let default_tag = item.tag.clone();

            rows.push(
                div()
                    .id(("wardrobe-lib-row", idx))
                    .w_full()
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(11.))
                    .bg(if is_previewing {
                        colors.accent_soft
                    } else {
                        colors.sidebar
                    })
                    .border_1()
                    .border_color(if is_previewing {
                        colors.accent
                    } else {
                        colors.border.opacity(0.8)
                    })
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .id(("wardrobe-lib-pick", idx))
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(9.))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.preview_saved_skin(&id_preview, cx);
                            }))
                            .child(
                                div()
                                    .w(px(32.))
                                    .h(px(32.))
                                    .rounded(px(7.))
                                    .bg(colors.card)
                                    .border_1()
                                    .border_color(colors.border)
                                    .overflow_hidden()
                                    .flex_shrink_0()
                                    .child(
                                        img(item.file_path.clone())
                                            .w(px(32.))
                                            .h(px(32.))
                                            .object_fit(ObjectFit::Contain),
                                    ),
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
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(colors.text)
                                                    .truncate()
                                                    .child(item.name.clone()),
                                            )
                                            .when(is_default, |el| {
                                                el.child(
                                                    div()
                                                        .px(px(6.))
                                                        .py(px(1.))
                                                        .rounded(px(5.))
                                                        .bg(colors.mint_soft)
                                                        .text_size(px(10.))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(colors.mint)
                                                        .child("官方默认"),
                                                )
                                            })
                                            .when_some(default_tag, |el, tag| {
                                                el.child(
                                                    div()
                                                        .px(px(6.))
                                                        .py(px(1.))
                                                        .rounded(px(5.))
                                                        .bg(colors.accent_soft)
                                                        .text_size(px(10.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(colors.text)
                                                        .child(tag),
                                                )
                                            }),
                                    )
                                    .child(
                                        div().text_size(px(10.5)).text_color(colors.muted).child(
                                            format!("{} · 点击应用", item.variant.display_zh()),
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .when(is_previewing, |el| {
                                el.child(
                                    div()
                                        .px(px(7.))
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .bg(colors.mint_soft)
                                        .border_1()
                                        .border_color(colors.mint.opacity(0.45))
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.mint)
                                        .child("已应用"),
                                )
                            })
                            .when(!is_default, |el| {
                                el.child(
                                    div()
                                        .id(("wardrobe-lib-del", idx))
                                        .w(px(26.))
                                        .h(px(26.))
                                        .rounded(px(7.))
                                        .bg(colors.card)
                                        .border_1()
                                        .border_color(colors.border)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.card_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.delete_saved_skin(&id_delete, cx);
                                        }))
                                        .child(
                                            Icon::new(IconName::Trash)
                                                .xsmall()
                                                .text_color(colors.muted),
                                        ),
                                )
                            }),
                    ),
            );
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(7.))
            .children(rows)
            .into_any_element()
    };

    let custom_count = skins.iter().filter(|s| !s.is_default).count();
    let default_count = skins.iter().filter(|s| s.is_default).count();

    div()
        .w_full()
        .p(px(16.))
        .rounded(px(16.))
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
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(14.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.text)
                                .child("本地皮肤库"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(colors.muted)
                                .child(format!(
                                    "{custom_count} 款自定义 + {default_count} 款官方默认皮肤"
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("wardrobe-open-skins-dir")
                                .px(px(9.))
                                .h(px(28.))
                                .rounded(px(8.))
                                .bg(colors.sidebar)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_skins_folder(cx);
                                }))
                                .child(Icon::new(IconName::FolderOpen).xsmall())
                                .child("打开文件夹"),
                        )
                        .child(
                            div()
                                .id("wardrobe-reload-skins-dir")
                                .w(px(28.))
                                .h(px(28.))
                                .rounded(px(8.))
                                .bg(colors.sidebar)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.card_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reload_local_skin_library(cx);
                                }))
                                .child(
                                    Icon::new(IconName::RefreshCw)
                                        .xsmall()
                                        .text_color(colors.muted),
                                ),
                        ),
                ),
        )
        .child(body)
        .into_any_element()
}

/// 从外置登录 API 根地址推导皮肤站网页主页（去掉 `/api/yggdrasil` 等后缀）。
fn derive_yggdrasil_homepage(api_root: &str) -> String {
    let trimmed = api_root.trim().trim_end_matches('/');
    if let Some(pos) = trimmed.find("/api/yggdrasil") {
        trimmed[..pos].to_string()
    } else {
        trimmed.to_string()
    }
}
