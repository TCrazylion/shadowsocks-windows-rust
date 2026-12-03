//! 关于窗口：展示版本、许可证、致谢信息及 GitHub 仓库入口。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::label::Label;
use gpui_kit::component::{ActiveTheme, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;

pub struct AboutWindow;

impl AboutWindow {
    pub fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self
    }
}

impl Render for AboutWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let version_line = t!("about.version", version = ss_core::APP_VERSION).to_string();

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(TitleBar::new().child(Label::new(t!("about.title").to_string())))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_5()
                    .gap_4()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .id("about-app-name")
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(ss_core::APP_NAME),
                            )
                            .child(
                                Label::new(version_line)
                                    .text_sm()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(
                                div()
                                    .pt_1()
                                    .text_sm()
                                    .whitespace_normal()
                                    .child(t!("about.description").to_string()),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .p_3()
                            .gap_2()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary)
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Label::new(t!("about.license_label").to_string())
                                            .text_xs()
                                            .text_color(theme.muted_foreground),
                                    )
                                    .child(Label::new("GPL-3.0").text_xs()),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Label::new(t!("about.repo_label").to_string())
                                            .text_xs()
                                            .text_color(theme.muted_foreground),
                                    )
                                    .child(Label::new(ss_core::REPO_URL).text_xs()),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(
                                Label::new(t!("about.credits_heading").to_string())
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM),
                            )
                            .child(
                                Label::new(t!("about.credit_ss_windows").to_string())
                                    .text_xs()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(
                                Label::new(t!("about.credit_ss_rust").to_string())
                                    .text_xs()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(
                                Label::new(t!("about.credit_gpui").to_string())
                                    .text_xs()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(
                                Label::new(t!("about.credit_tray").to_string())
                                    .text_xs()
                                    .text_color(theme.muted_foreground),
                            ),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("about-open-repo")
                                    .primary()
                                    .label(t!("about.open_repo").to_string())
                                    .on_click(|_, _, _| {
                                        crate::bridge::open_http_url(ss_core::REPO_URL);
                                    }),
                            )
                            .child(
                                Button::new("about-close")
                                    .label(t!("about.close").to_string())
                                    .on_click(|_, window, _| window.remove_window()),
                            ),
                    ),
            )
    }
}
