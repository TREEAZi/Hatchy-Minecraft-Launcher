//! 受掩码保护的密码 / 密钥输入框组件（自动内置显隐切换按钮）。
//!
//! 统一收口 `gpui-kit` 输入框的脱敏创建与渲染逻辑：
//! - 通过 [`SecretInput::new_state`] 创建默认开启掩码（`masked = true`）的 `Entity<InputState>`；
//! - 通过 [`SecretInput::new`] 渲染时强制附带 `.mask_toggle()` 显示/隐藏切换按钮，避免调用方遗漏；
//! - 实现 [`Styled`] 与 [`IntoElement`]，完整兼容 `Input` 的链式样式定制（如 `.h(...)`、`.text_size(...)`）。

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{AppContext, Entity, IntoElement, SharedString, StyleRefinement, Styled, Window};

/// 受掩码保护的输入框视图组件（强制内置显隐切换按钮）。
pub struct SecretInput {
    inner: Input,
}

impl SecretInput {
    /// 创建一个受掩码保护的输入组件，自动附带右侧明文/密文切换按钮。
    pub fn new(state: &Entity<InputState>) -> Self {
        Self {
            inner: Input::new(state).mask_toggle(),
        }
    }

    /// 创建一个默认启用掩码保护（`masked = true`）的 [`InputState`] 实体。
    pub fn new_state<C: AppContext>(
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut C,
    ) -> Entity<InputState> {
        let placeholder = placeholder.into();
        cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder(placeholder);
            state.set_masked(true, window, cx);
            state
        })
    }
}

impl Styled for SecretInput {
    fn style(&mut self) -> &mut StyleRefinement {
        self.inner.style()
    }
}

impl IntoElement for SecretInput {
    type Element = <Input as IntoElement>::Element;

    fn into_element(self) -> Self::Element {
        self.inner.into_element()
    }
}
