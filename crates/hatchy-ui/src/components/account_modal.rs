//! 多账号管理弹窗组件（Phase 5 优化：移除手动续期按钮，由系统全自动静默续期）。

use gpui_kit::assets::IconName;
use gpui_kit::component::input::Input;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, AppContext as _, Context, FontWeight, Hsla, InteractiveElement, IntoElement,
    ObjectFit, ParentElement, Render, StatefulInteractiveElement as _, Styled, StyledImage as _,
    Window, div, img, prelude::FluentBuilder as _, px,
};
use hatchy_storage::StoredAccountKind;

use crate::app::HatchyApp;
use crate::components::motion::{
    SegmentedItem, SegmentedStyle, loading_spinner, modal_presence, page_enter,
    sliding_segmented_bar,
};
use crate::components::pixel_art::pixel_player_avatar;
use crate::components::scroll_box::isolated_scroll_y_box;
use crate::state::{AccountModalTab, MicrosoftLoginState, YggdrasilLoginState};

/// 账号列表拖拽重排时的轻量载荷。
#[derive(Clone)]
struct DraggedAccount {
    id: String,
    index: usize,
    username: String,
    subtitle: String,
    card_bg: Hsla,
    border_color: Hsla,
    text_color: Hsla,
    muted_color: Hsla,
}

/// 拖拽过程中跟随鼠标指针移动的精致半透明浮动预览卡片。
struct DraggedAccountPreview(DraggedAccount);

impl Render for DraggedAccountPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let d = &self.0;
        div()
            .w(px(260.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(10.))
            .bg(d.card_bg.opacity(0.94))
            .border_1()
            .border_color(d.border_color)
            .shadow_md()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(d.text_color)
                    .truncate()
                    .child(d.username.clone()),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(d.muted_color)
                    .truncate()
                    .child(d.subtitle.clone()),
            )
    }
}

/// 6 点像素风格拖拽手柄（提示用户可按住拖动调整顺序）。
fn render_drag_handle(color: Hsla) -> impl IntoElement {
    let dot = move || div().w(px(3.)).h(px(3.)).rounded(px(999.)).bg(color);
    let pair = move || {
        div()
            .flex()
            .flex_row()
            .gap(px(2.5))
            .child(dot())
            .child(dot())
    };
    div()
        .flex_shrink_0()
        .px(px(2.))
        .py(px(4.))
        .flex()
        .flex_col()
        .gap(px(2.5))
        .cursor_grab()
        .child(pair())
        .child(pair())
        .child(pair())
}

/// 渲染账号管理浮层弹窗（支持 `Presence` 双向平滑进出场与内部页签过渡）。
pub fn render_account_modal(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> Option<AnyElement> {
    let store = app.store.read(cx);
    let colors = store.state.colors();
    let reduce_motion = store.state.config.reduce_motion;
    let open = store.state.account_modal_open;
    let current_tab = store.state.account_modal_tab;
    let tab_anim_key: usize = match current_tab {
        AccountModalTab::List => 1,
        AccountModalTab::AddMicrosoft => 2,
        AccountModalTab::AddYggdrasil => 3,
        AccountModalTab::AddOffline => 4,
    };

    let tab_idx: usize = match current_tab {
        AccountModalTab::List => 0,
        AccountModalTab::AddMicrosoft => 1,
        AccountModalTab::AddYggdrasil => 2,
        AccountModalTab::AddOffline => 3,
    };
    let tab_items = [
        ("acc-tab-list", "已保存账号", 88.0, AccountModalTab::List),
        (
            "acc-tab-ms",
            "微软正版",
            74.0,
            AccountModalTab::AddMicrosoft,
        ),
        (
            "acc-tab-ygg",
            "外置皮肤站",
            88.0,
            AccountModalTab::AddYggdrasil,
        ),
        (
            "acc-tab-offline",
            "离线账号",
            74.0,
            AccountModalTab::AddOffline,
        ),
    ]
    .into_iter()
    .map(|(id, label, width_px, tab)| SegmentedItem {
        id,
        label,
        width_px,
        on_click: Box::new(cx.listener(move |this, _, _, cx| {
            this.store.update(cx, |s, cx| s.set_account_modal_tab(tab, cx));
        })),
    })
    .collect();
    let tabs_bar = sliding_segmented_bar(
        "acc-modal-tabs-seg",
        tab_idx,
        tab_items,
        SegmentedStyle {
            pad_px: 4.0,
            gap_px: 4.0,
            item_height_px: 28.0,
            text_size_px: 12.0,
            outer_radius_px: 10.0,
            pill_radius_px: 8.0,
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

    let tab_content = match current_tab {
        AccountModalTab::List => render_account_list_tab(app, cx).into_any_element(),
        AccountModalTab::AddMicrosoft => render_microsoft_login_tab(app, cx).into_any_element(),
        AccountModalTab::AddYggdrasil => render_yggdrasil_login_tab(app, cx).into_any_element(),
        AccountModalTab::AddOffline => render_offline_add_tab(app, cx).into_any_element(),
    };
    let on_backdrop_close = cx.listener(|this, _, _, cx| {
        this.store.update(cx, |s, cx| s.close_account_modal(cx));
    });
    let on_close_btn = cx.listener(|this, _, _, cx| {
        this.store.update(cx, |s, cx| s.close_account_modal(cx));
    });

    modal_presence(
        "account-modal-presence",
        open,
        window,
        cx,
        on_backdrop_close,
        move || {
            div()
                .w(px(480.))
                .p(px(20.))
                .rounded(px(16.))
                .bg(colors.modal_surface())
                .border_1()
                .border_color(colors.border)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(colors.text)
                                        .child("账号管理"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .child("微软凭据安全存于系统钥匙串"),
                                ),
                        )
                        .child(
                            div()
                                .id("account-modal-close")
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
                .child(tabs_bar)
                .child(page_enter(
                    ("acc-modal-tab-body", tab_anim_key),
                    px(0.),
                    px(5.),
                    reduce_motion,
                    div().w_full().child(tab_content),
                ))
        },
    )
}

fn render_account_list_tab(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> impl IntoElement {
    let store = app.store.read(cx);
    let colors = store.state.colors();
    let active_id = store.state.account_store.active_account_id.clone();
    let total_accounts = store.state.account_store.accounts.len();

    let rows: Vec<_> = store
        .state
        .account_store
        .accounts
        .iter()
        .enumerate()
        .map(|(idx, acc)| {
            let is_active = active_id.as_deref() == Some(acc.id.as_str());
            let is_ms_acc = acc.kind == StoredAccountKind::Microsoft;
            let id_select = acc.id.clone();
            let id_wardrobe = acc.id.clone();
            let id_delete = acc.id.clone();
            let subtitle_text = match acc.kind {
                StoredAccountKind::Microsoft => "微软正版账号".to_string(),
                StoredAccountKind::AuthlibInjector => format!(
                    "外置皮肤站 · {}",
                    acc.auth_server_name
                        .as_deref()
                        .unwrap_or("Authlib-Injector")
                ),
                StoredAccountKind::Offline => "离线本地账号".to_string(),
            };
            let drag_payload = DraggedAccount {
                id: acc.id.clone(),
                index: idx,
                username: acc.username.clone(),
                subtitle: subtitle_text.clone(),
                card_bg: colors.card,
                border_color: colors.accent,
                text_color: colors.text,
                muted_color: colors.muted,
            };

            let avatar_el = if let Some(path) = &acc.avatar_path
                && path.is_file()
            {
                div()
                    .w(px(36.))
                    .h(px(36.))
                    .rounded(px(8.))
                    .overflow_hidden()
                    .flex_shrink_0()
                    .child(
                        img(path.clone())
                            .w(px(36.))
                            .h(px(36.))
                            .rounded(px(8.))
                            .object_fit(ObjectFit::Contain)
                            .with_fallback(|| pixel_player_avatar(36.0).into_any_element()),
                    )
                    .into_any_element()
            } else {
                pixel_player_avatar(36.0).into_any_element()
            };

            div()
                .id(("acc-row", idx))
                .w_full()
                .p(px(10.))
                .rounded(px(11.))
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
                .justify_between()
                .gap(px(8.))
                // 原生拖拽排序：任意账号行均可拖动并放置到目标位置
                .on_drag(drag_payload, |drag, _offset, _window, cx| {
                    cx.new(|_| DraggedAccountPreview(drag.clone()))
                })
                .drag_over::<DraggedAccount>(move |style, dragged, _, _| {
                    if dragged.index == idx {
                        style
                    } else if dragged.index > idx {
                        style
                            .bg(colors.card_hover)
                            .border_t_2()
                            .border_color(colors.accent)
                    } else {
                        style
                            .bg(colors.card_hover)
                            .border_b_2()
                            .border_color(colors.accent)
                    }
                })
                .on_drop(cx.listener(move |this, dragged: &DraggedAccount, _, cx| {
                    this.store
                        .update(cx, |s, cx| s.reorder_account(&dragged.id, idx, cx));
                }))
                .when(total_accounts > 1, |row| {
                    row.child(render_drag_handle(colors.muted.opacity(0.65)))
                })
                .child(
                    div()
                        .id(("acc-select", idx))
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| s.select_account(&id_select, cx));
                        }))
                        .child(
                            div()
                                .w(px(36.))
                                .h(px(36.))
                                .rounded(px(8.))
                                .overflow_hidden()
                                .flex_shrink_0()
                                .child(avatar_el),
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
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(colors.text)
                                                .truncate()
                                                .child(acc.username.clone()),
                                        )
                                        .when(is_active, |this| {
                                            this.child(
                                                div()
                                                    .px(px(6.))
                                                    .py(px(1.))
                                                    .rounded(px(5.))
                                                    .bg(colors.accent)
                                                    .text_size(px(10.))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(colors.accent_fg)
                                                    .child("使用中"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(match acc.kind {
                                            StoredAccountKind::Microsoft => colors.mint,
                                            StoredAccountKind::AuthlibInjector => colors.beak,
                                            StoredAccountKind::Offline => colors.muted,
                                        })
                                        .truncate()
                                        .child(subtitle_text),
                                ),
                        ),
                )
                .when(is_ms_acc, |row| {
                    row.child(
                        div()
                            .id(("acc-wardrobe", idx))
                            .px(px(8.))
                            .h(px(26.))
                            .rounded(px(7.))
                            .bg(colors.card)
                            .border_1()
                            .border_color(colors.border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text)
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.card_hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_wardrobe_for_account(&id_wardrobe, window, cx);
                            }))
                            .child("皮肤"),
                    )
                })
                .child(
                    div()
                        .id(("acc-delete", idx))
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
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| s.remove_account(&id_delete, cx));
                        }))
                        .child(
                            Icon::new(IconName::Trash)
                                .xsmall()
                                .text_color(colors.wattle),
                        ),
                )
        })
        .collect();

    let list_h = ((rows.len() as f32) * 64.0).clamp(68.0, 280.0);
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.))
        .when(total_accounts > 1, |col| {
            col.child(
                div()
                    .text_size(px(11.))
                    .text_color(colors.muted)
                    .child("按住账号卡片拖动可调整顺序，单击切换当前使用账号"),
            )
        })
        .child(isolated_scroll_y_box(
            "account-list-scroll",
            move |b| b.w_full().h(px(list_h)),
            div().w_full().flex().flex_col().gap(px(8.)).children(rows),
        ))
}

fn render_microsoft_login_tab(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> impl IntoElement {
    let store = app.store.read(cx);
    let colors = store.state.colors();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .p(px(12.))
                .rounded(px(11.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child("微软正版安全授权"),
                )
                .child(div().text_size(px(11.5)).text_color(colors.muted).child(
                    "点击下方按钮将在系统默认浏览器中打开微软登录页，授权完成后自动返回启动器。",
                )),
        )
        .child(match &store.state.ms_login_state {
            MicrosoftLoginState::Idle => div()
                .id("ms-start-browser-login")
                .w_full()
                .py(px(10.))
                .rounded(px(11.))
                .bg(colors.accent)
                .text_color(colors.accent_fg)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .font_weight(FontWeight::BOLD)
                .cursor_pointer()
                .hover(|s| s.bg(colors.accent_hover))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.store.update(cx, |s, cx| s.start_microsoft_login(cx));
                }))
                .child("使用浏览器登录微软账号")
                .into_any_element(),
            MicrosoftLoginState::Starting => div()
                .w_full()
                .p(px(14.))
                .rounded(px(11.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .text_size(px(12.5))
                        .text_color(colors.muted)
                        .child(loading_spinner(colors.beak))
                        .child("正在启动本地回调服务并准备微软登录..."),
                )
                .child(
                    div()
                        .id("ms-cancel-starting")
                        .px(px(12.))
                        .py(px(6.))
                        .rounded(px(9.))
                        .bg(colors.card)
                        .border_1()
                        .border_color(colors.border)
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.card_hover).text_color(colors.text))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| s.cancel_microsoft_login(cx));
                        }))
                        .child("取消登录"),
                )
                .into_any_element(),
            MicrosoftLoginState::WaitingBrowser(info) => {
                let url_open = info.authorize_url.clone();

                div()
                    .w_full()
                    .p(px(16.))
                    .rounded(px(12.))
                    .bg(colors.sidebar)
                    .border_1()
                    .border_color(colors.accent)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap(px(8.))
                            .child(loading_spinner(colors.accent))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.text)
                                    .child("正在等待浏览器完成授权"),
                            ),
                    )
                    .child(div().text_size(px(11.5)).text_color(colors.muted).child(
                        "请在弹出的浏览器页面完成微软账号登录，授权成功后将自动返回启动器。",
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.))
                            .child(
                                div()
                                    .id("ms-open-browser")
                                    .px(px(14.))
                                    .py(px(7.))
                                    .rounded(px(9.))
                                    .bg(colors.accent)
                                    .text_color(colors.accent_fg)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.accent_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store
                                            .update(cx, |s, cx| s.open_external_url(&url_open, cx));
                                    }))
                                    .child("重新打开浏览器"),
                            )
                            .child(
                                div()
                                    .id("ms-cancel-login")
                                    .px(px(14.))
                                    .py(px(7.))
                                    .rounded(px(9.))
                                    .bg(colors.card)
                                    .border_1()
                                    .border_color(colors.border)
                                    .text_size(px(12.))
                                    .text_color(colors.text)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store
                                            .update(cx, |s, cx| s.cancel_microsoft_login(cx));
                                    }))
                                    .child("取消登录"),
                            ),
                    )
                    .into_any_element()
            }
            MicrosoftLoginState::Exchanging => div()
                .w_full()
                .p(px(14.))
                .rounded(px(11.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .text_size(px(12.5))
                .text_color(colors.muted)
                .child(loading_spinner(colors.mint))
                .child("已收到授权回调，正在验证微软与 Minecraft 档案...")
                .into_any_element(),
            MicrosoftLoginState::Error(err) => div()
                .w_full()
                .p(px(12.))
                .rounded(px(11.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.wattle)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(colors.wattle)
                        .child(err.clone()),
                )
                .child(
                    div()
                        .id("ms-retry-login")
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
                            this.store
                                .update(cx, |s, cx| s.start_microsoft_login(cx));
                        }))
                        .child("重试微软登录"),
                )
                .into_any_element(),
        })
}

fn render_yggdrasil_login_tab(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> impl IntoElement {
    let store = app.store.read(cx);
    let colors = store.state.colors();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .p(px(10.))
                .rounded(px(10.))
                .bg(colors.sidebar)
                .border_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .gap(px(4.))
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
                                .child("Authlib-Injector 外置登录（Yggdrasil）"),
                        )
                        .child(
                            div()
                                .id("ygg-preset-littleskin")
                                .px(px(8.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .bg(colors.accent_soft)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.fill_yggdrasil_preset_url(
                                        "https://littleskin.cn/api/yggdrasil",
                                        window,
                                        cx,
                                    );
                                }))
                                .child("填入 LittleSkin"),
                        ),
                )
                .child(div().text_size(px(11.)).text_color(colors.muted).child(
                    "支持自动 ALI 探测与 authlib-injector.jar 注入，令牌安全存入系统钥匙串",
                )),
        )
        .child(match &store.state.yggdrasil_login_state {
            YggdrasilLoginState::ChooseProfile(session) => {
                let sess_for_list = session.clone();
                let server_name = session.server_name.clone();
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.text)
                            .child(format!("登录 {server_name} 成功！请选择要添加的游戏角色：")),
                    )
                    .children(
                        session
                            .available_profiles
                            .iter()
                            .enumerate()
                            .map(|(idx, prof)| {
                                let s_click = sess_for_list.clone();
                                let p_click = prof.clone();
                                div()
                                    .id(("ygg-pick-prof", idx))
                                    .w_full()
                                    .px(px(12.))
                                    .py(px(9.))
                                    .rounded(px(10.))
                                    .bg(colors.sidebar)
                                    .border_1()
                                    .border_color(colors.border)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.card_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_yggdrasil_profile(
                                            s_click.clone(),
                                            p_click.clone(),
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.text)
                                            .child(prof.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(colors.muted)
                                            .child("选择此角色 ›"),
                                    )
                            }),
                    )
                    .into_any_element()
            }
            state => {
                let is_busy = matches!(state, YggdrasilLoginState::Authenticating);
                let err_opt = match state {
                    YggdrasilLoginState::Error(e) => Some(e.clone()),
                    _ => None,
                };
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        Input::new(&app.yggdrasil_server_input)
                            .h(px(32.))
                            .text_size(px(12.)),
                    )
                    .child(
                        Input::new(&app.yggdrasil_username_input)
                            .h(px(32.))
                            .text_size(px(12.)),
                    )
                    .child(
                        Input::new(&app.yggdrasil_password_input)
                            .h(px(32.))
                            .text_size(px(12.))
                            .mask_toggle(),
                    )
                    .when_some(err_opt, |this, err| {
                        this.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(colors.wattle)
                                .child(err),
                        )
                    })
                    .child(
                        div()
                            .id("ygg-login-submit")
                            .w_full()
                            .py(px(9.))
                            .rounded(px(10.))
                            .bg(colors.accent)
                            .text_color(colors.accent_fg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(13.))
                            .font_weight(FontWeight::BOLD)
                            .cursor_pointer()
                            .hover(|s| s.bg(colors.accent_hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if !is_busy {
                                    this.start_yggdrasil_login(window, cx);
                                }
                            }))
                            .child(if is_busy {
                                "正在探测皮肤站并验证登录..."
                            } else {
                                "登录外置皮肤站账号"
                            }),
                    )
                    .into_any_element()
            }
        })
}

fn render_offline_add_tab(app: &HatchyApp, cx: &mut Context<HatchyApp>) -> impl IntoElement {
    let colors = app.store.read(cx).state.colors();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .child("离线玩家名称"),
                )
                .child(
                    Input::new(&app.offline_username_input)
                        .h(px(34.))
                        .text_size(px(12.5)),
                ),
        )
        .child(
            div()
                .id("offline-add-confirm")
                .w_full()
                .py(px(9.))
                .rounded(px(10.))
                .bg(colors.accent)
                .text_color(colors.accent_fg)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .font_weight(FontWeight::BOLD)
                .cursor_pointer()
                .hover(|s| s.bg(colors.accent_hover))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.add_offline_account(window, cx);
                }))
                .child("添加并切换为当前账号"),
        )
}
