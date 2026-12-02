//! "编辑快捷键"窗口（对应 C# `View/HotkeySettingsForm.cs`）。
//!
//! 6 个全局热键槽位支持直接按键录制与清空，支持「全部注册」试用与「保存」落盘；
//! 若点过「全部注册」或保存失败后取消/关闭窗口，自动按已保存配置回滚注册状态。

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;

use ss_core::config::HotkeyConfig;
use ss_core::controller::{AppHandle, Command};
use ss_core::hotkey::{
    HotkeyAction, HotkeyModifiers, format_hotkey, key_name_from_gpui_key,
};

use crate::hotkey::{ApplyReport, HotkeyApplyFn, SlotApplyResult, report_all_ok};

pub struct HotkeyWindow {
    app: AppHandle,
    pub(crate) draft: HotkeyConfig,
    apply_fn: HotkeyApplyFn,
    focus_handles: [FocusHandle; 6],
    pub(crate) slot_results: [SlotApplyResult; 6],
    /// 打开窗口后是否调用过注册器（点过「全部注册」或「保存」）
    dirty_registered: bool,
    saved: bool,
    rolled_back: bool,
}

impl HotkeyWindow {
    pub fn new(app: AppHandle, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let apply_fn: HotkeyApplyFn = Arc::new(|cfg| crate::hotkey::apply_hotkeys(cfg, false));
        Self::new_with_registrar(app, apply_fn, cx)
    }

    pub(crate) fn new_with_registrar(
        app: AppHandle,
        apply_fn: HotkeyApplyFn,
        cx: &mut Context<Self>,
    ) -> Self {
        let draft = app.snapshot().hotkey.clone();
        let focus_handles = std::array::from_fn(|_| cx.focus_handle());
        Self {
            app,
            draft,
            apply_fn,
            focus_handles,
            slot_results: [SlotApplyResult::Empty; 6],
            dirty_registered: false,
            saved: false,
            rolled_back: false,
        }
    }

    fn apply_draft(&mut self) -> ApplyReport {
        self.dirty_registered = true;
        let report = (self.apply_fn)(&self.draft);
        for (idx, (_, status)) in report.iter().enumerate() {
            self.slot_results[idx] = *status;
        }
        report
    }

    fn rollback_if_needed(&mut self) {
        if self.dirty_registered && !self.saved && !self.rolled_back {
            self.rolled_back = true;
            let saved_cfg = self.app.snapshot().hotkey.clone();
            let _ = (self.apply_fn)(&saved_cfg);
        }
    }

    fn handle_slot_key_down(
        &mut self,
        idx: usize,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let action = HotkeyAction::ALL[idx];
        let ks = &event.keystroke;
        let m = &ks.modifiers;

        if !m.control
            && !m.alt
            && !m.shift
            && !m.platform
            && (ks.key == "backspace" || ks.key == "delete")
        {
            action.set(&mut self.draft, String::new());
            self.slot_results[idx] = SlotApplyResult::Empty;
            cx.stop_propagation();
            cx.notify();
            return;
        }

        // 仅接受 Ctrl / Alt / Shift（忽略 Win/platform），且至少包含一个修饰键
        if m.platform || !(m.control || m.alt || m.shift) {
            return;
        }

        if let Some(key_name) = key_name_from_gpui_key(&ks.key) {
            let mods = HotkeyModifiers::from_parts(m.control, m.alt, m.shift, false);
            action.set(&mut self.draft, format_hotkey(mods, key_name));
            self.slot_results[idx] = SlotApplyResult::Empty;
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn clear_slot(&mut self, idx: usize, cx: &mut Context<Self>) {
        HotkeyAction::ALL[idx].set(&mut self.draft, String::new());
        self.slot_results[idx] = SlotApplyResult::Empty;
        cx.notify();
    }

    fn reg_all(&mut self, cx: &mut Context<Self>) {
        let _ = self.apply_draft();
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let report = self.apply_draft();
        if report_all_ok(&report) {
            self.saved = true;
            self.app
                .send(Command::SaveHotkeyConfig(self.draft.clone()));
            window.remove_window();
        } else {
            cx.notify();
        }
    }

    fn cancel(&mut self, window: &mut Window) {
        self.rollback_if_needed();
        window.remove_window();
    }
}

impl Drop for HotkeyWindow {
    fn drop(&mut self) {
        self.rollback_if_needed();
    }
}

fn action_label(action: HotkeyAction) -> String {
    match action {
        HotkeyAction::SwitchSystemProxy => t!("hotkey.switch_system_proxy").to_string(),
        HotkeyAction::SwitchSystemProxyMode => t!("hotkey.switch_system_proxy_mode").to_string(),
        HotkeyAction::SwitchAllowLan => t!("hotkey.switch_allow_lan").to_string(),
        HotkeyAction::ShowLogs => t!("hotkey.show_logs").to_string(),
        HotkeyAction::ServerMoveUp => t!("hotkey.server_move_up").to_string(),
        HotkeyAction::ServerMoveDown => t!("hotkey.server_move_down").to_string(),
    }
}

fn status_display(status: SlotApplyResult) -> (bool, String) {
    match status {
        SlotApplyResult::Empty | SlotApplyResult::Registered => (true, "✔".to_string()),
        SlotApplyResult::ParseError => (false, format!("❌ {}", t!("hotkey.status_invalid"))),
        SlotApplyResult::Duplicate => (false, format!("❌ {}", t!("hotkey.status_duplicate"))),
        SlotApplyResult::RegisterFailed => (false, format!("❌ {}", t!("hotkey.status_failed"))),
    }
}

impl Render for HotkeyWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let has_error = self
            .slot_results
            .iter()
            .any(|s| !matches!(s, SlotApplyResult::Empty | SlotApplyResult::Registered));

        let rows: Vec<_> = HotkeyAction::ALL
            .iter()
            .enumerate()
            .map(|(idx, &action)| {
                let value = action.get(&self.draft).to_string();
                let is_empty = value.trim().is_empty();
                let display_text = if is_empty {
                    t!("hotkey.placeholder").to_string()
                } else {
                    value
                };
                let focus_handle = self.focus_handles[idx].clone();
                let is_focused = focus_handle.is_focused(window);
                let (is_ok, status_text) = status_display(self.slot_results[idx]);

                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(180.))
                            .text_sm()
                            .child(action_label(action)),
                    )
                    .child(
                        div()
                            .id(("hotkey-slot", idx))
                            .test_support()
                            .track_focus(&focus_handle)
                            .flex_1()
                            .h(px(32.))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if is_focused {
                                theme.ring
                            } else {
                                theme.input
                            })
                            .bg(theme.background)
                            .text_sm()
                            .text_color(if is_empty {
                                theme.muted_foreground
                            } else {
                                theme.foreground
                            })
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, {
                                let focus_handle = focus_handle.clone();
                                move |_, window, cx| {
                                    window.focus(&focus_handle, cx);
                                }
                            })
                            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                                this.handle_slot_key_down(idx, event, cx);
                            }))
                            .child(display_text),
                    )
                    .child(
                        Button::new(("hotkey-clear", idx))
                            .label(t!("hotkey.clear").to_string())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.clear_slot(idx, cx);
                            })),
                    )
                    .child(
                        div()
                            .id(("hotkey-status", idx))
                            .test_support()
                            .w(px(120.))
                            .text_sm()
                            .text_color(if is_ok {
                                theme.muted_foreground
                            } else {
                                theme.danger
                            })
                            .child(status_text),
                    )
            })
            .collect();

        v_flex()
            .size_full()
            .child(
                TitleBar::new().child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("hotkey.title")),
                ),
            )
            .child(
                div()
                    .id("hotkey-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .size_full()
                            .p_4()
                            .gap_3()
                            .children(rows)
                            .child(
                                div().pt_2().child(
                                    Checkbox::new("hotkey-reg-at-startup")
                                        .label(t!("hotkey.reg_at_startup").to_string())
                                        .checked(self.draft.RegHotkeysAtStartup)
                                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                            this.draft.RegHotkeysAtStartup = *checked;
                                            cx.notify();
                                        })),
                                ),
                            )
                            .when(has_error, |this| {
                                this.child(
                                    div()
                                        .id("hotkey-error-banner")
                                        .test_support()
                                        .text_sm()
                                        .text_color(theme.danger)
                                        .child(t!("hotkey.save_blocked")),
                                )
                            }),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_end()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("hotkey-reg-all")
                            .label(t!("hotkey.reg_all").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.reg_all(cx))),
                    )
                    .child(
                        Button::new("hotkey-cancel")
                            .label(t!("dialog.cancel").to_string())
                            .on_click(cx.listener(|this, _, window, _| this.cancel(window))),
                    )
                    .child(
                        Button::new("hotkey-save")
                            .label(t!("dialog.save").to_string())
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
    }
}
