//! 游戏目录为空时的交互式确认弹窗组件。
//!
//! 仅在用户点击需要游戏目录的按钮（下载安装、导入整合包、重新扫描、打开目录等）
//! 且检测到当前游戏目录为空时弹出，询问用户是「自动创建系统默认目录」还是「手动添加已有目录」。

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, px,
};
use hatchy_core::instance::default_minecraft_dir;

use crate::app::HatchyApp;
use crate::components::motion::modal_presence;
use crate::state::PendingGameDirAction;

/// 渲染「未配置游戏目录」确认弹窗（支持 `Presence` 双向平滑进出场）。
pub fn render_empty_game_dir_modal(
    app: &HatchyApp,
    window: &mut Window,
    cx: &mut Context<HatchyApp>,
) -> Option<AnyElement> {
    let store = app.store.read(cx);
    let colors = store.state.colors();
    let open = store.state.empty_game_dir_prompt.is_some();
    let default_path_str = default_minecraft_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| ".minecraft".to_string());

    let active_action = store
        .state
        .empty_game_dir_prompt
        .as_ref()
        .or(store.state.last_empty_dir_action.as_ref());

    let action_hint = match active_action {
        Some(PendingGameDirAction::StartWizardInstall { instance_name, .. }) => {
            format!("创建或添加目录后，将自动开始下载安装「{instance_name}」。")
        }
        Some(PendingGameDirAction::InstallModrinthModpack { title, .. }) => {
            format!("创建或添加目录后，将自动开始导入整合包「{title}」。")
        }
        Some(PendingGameDirAction::InstallModrinthModpackVersion { title, .. }) => {
            format!("创建或添加目录后，将自动开始导入整合包「{title}」。")
        }
        Some(PendingGameDirAction::ImportLocalMrpack { .. }) => {
            "创建或添加目录后，将自动解析所选的本地整合包（.mrpack / .zip）并打开导入预览。"
                .to_string()
        }
        _ => "您可以自动创建系统默认目录，或手动选择磁盘上已有的 Minecraft 游戏目录。".to_string(),
    };

    let on_backdrop_close = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.dismiss_empty_game_dir_prompt(cx));
    });
    let on_close_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.dismiss_empty_game_dir_prompt(cx));
    });
    let on_cancel_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.dismiss_empty_game_dir_prompt(cx));
    });
    let on_browse_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.confirm_prompt_browse_game_dir(cx));
    });
    let on_create_btn = cx.listener(|this, _, _, cx| {
        this.store
            .update(cx, |s, cx| s.confirm_prompt_create_default_game_dir(cx));
    });

    modal_presence(
        "empty-dir-modal-presence",
        open,
        window,
        cx,
        on_backdrop_close,
        move || {
            div()
                .w(px(450.))
                .p(px(20.))
                .rounded(px(16.))
                .bg(colors.modal_surface())
                .border_1()
                .border_color(colors.border)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(14.))
                // 标题行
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
                                        .child("当前游戏目录为空"),
                                ),
                        )
                        .child(
                            div()
                                .id("empty-dir-modal-close")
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
                // 说明文案与默认目录路径展示
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(colors.text)
                                .child("检测到尚未配置任何 Minecraft 游戏目录，是否现在创建默认目录或手动添加已有目录？"),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(colors.muted)
                                .child(action_hint),
                        )
                        .child(
                            div()
                                .p(px(10.))
                                .rounded(px(10.))
                                .bg(colors.sidebar)
                                .border_1()
                                .border_color(colors.border)
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .child("系统默认游戏目录路径："),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(colors.text)
                                        .truncate()
                                        .child(default_path_str),
                                ),
                        ),
                )
                // 操作按钮组
                .child(
                    div()
                        .pt(px(6.))
                        .border_t_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("empty-dir-cancel")
                                .px(px(12.))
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
                                .id("empty-dir-browse-add")
                                .px(px(13.))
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
                                .on_click(on_browse_btn)
                                .child("手动添加目录"),
                        )
                        .child(
                            div()
                                .id("empty-dir-create-default")
                                .px(px(14.))
                                .py(px(7.))
                                .rounded(px(9.))
                                .bg(colors.accent)
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.accent_fg)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.accent_hover))
                                .on_click(on_create_btn)
                                .child("创建默认目录"),
                        ),
                )
        },
    )
}
