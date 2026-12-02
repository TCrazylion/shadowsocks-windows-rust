//! 更新提示窗口：纯文本展示 Release 说明，提供更新/跳过/暂不三项操作。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::label::Label;
use gpui_kit::component::{ActiveTheme, Disableable, TitleBar, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;

use ss_core::controller::{AppHandle, Command};
use ss_core::update::{self, Release};

pub struct UpdateWindow {
    app: AppHandle,
    release: Release,
    downloading: bool,
    notes_scroll: ScrollHandle,
}

impl UpdateWindow {
    pub fn new(
        app: AppHandle,
        release: Release,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self {
            app,
            release,
            downloading: false,
            notes_scroll: ScrollHandle::new(),
        }
    }

    #[allow(dead_code)]
    pub fn release(&self) -> &Release {
        &self.release
    }

    #[allow(dead_code)]
    pub fn is_downloading(&self) -> bool {
        self.downloading
    }

    pub fn set_downloading(&mut self, downloading: bool, cx: &mut Context<Self>) {
        self.downloading = downloading;
        cx.notify();
    }

    pub fn trigger_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.downloading {
            return;
        }
        if update::zip_asset(&self.release).is_none() {
            window.open_alert_dialog(cx, |alert, _, _| {
                alert
                    .title(t!("update.title").to_string())
                    .description(t!("update.no_zip_asset").to_string())
                    .ok_text(t!("dialog.ok"))
            });
            return;
        }
        self.downloading = true;
        cx.notify();
        self.app
            .send(Command::DownloadUpdate(Box::new(self.release.clone())));
    }

    pub fn trigger_skip(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        self.app
            .send(Command::SkipUpdateVersion(self.release.tag_name.clone()));
        window.remove_window();
    }
}

impl Render for UpdateWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let heading = t!(
            "update.new_version_heading",
            version = self.release.tag_name.as_str()
        )
        .to_string();
        let notes = if self.release.body.trim().is_empty() {
            t!("update.no_release_notes").to_string()
        } else {
            self.release.body.clone()
        };
        let asset_line = match update::zip_asset(&self.release) {
            Some(asset) => asset.name.clone(),
            None => t!("update.no_zip_asset").to_string(),
        };
        let update_label = if self.downloading {
            t!("update.downloading").to_string()
        } else {
            t!("update.action_update").to_string()
        };

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(TitleBar::new().child(Label::new(t!("update.title").to_string())))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .gap_3()
                    .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child(heading))
                    .child(
                        div()
                            .id("update-notes-scroll")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .p_3()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary)
                            .overflow_y_scroll()
                            .track_scroll(&self.notes_scroll)
                            .child(div().text_sm().whitespace_normal().child(notes)),
                    )
                    .child(
                        Label::new(asset_line)
                            .text_xs()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("update-later")
                                    .label(t!("update.action_later").to_string())
                                    .on_click(|_, window, _| window.remove_window()),
                            )
                            .child(
                                Button::new("update-skip")
                                    .label(t!("update.action_skip").to_string())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.trigger_skip(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("update-download")
                                    .primary()
                                    .label(update_label)
                                    .disabled(self.downloading)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.trigger_update(window, cx);
                                    })),
                            ),
                    ),
            )
    }
}
