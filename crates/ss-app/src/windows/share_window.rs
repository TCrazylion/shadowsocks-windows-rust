//! "服务器分享"窗口（对应 C# `Views/ServerSharingView.xaml`）。
//!
//! 左侧展示当前选中服务器的二维码，右侧列出全部服务器并支持点击切换，
//! 底部展示对应 `ss://` 链接并提供一键复制。

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::label::Label;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Disableable, TitleBar, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;

use ss_core::config::Server;
use ss_core::controller::AppHandle;

use crate::bridge::AppModel;
use crate::i18n::server_label;

const QR_DISPLAY_SIZE: f32 = 260.;

pub struct ShareWindow {
    app: AppHandle,
    pub(crate) selected_index: usize,
    selected_server: Option<Server>,
    pub(crate) cached_url: String,
    pub(crate) cached_qr: Option<Arc<RenderImage>>,
    list_scroll: ScrollHandle,
    _model_subscription: Subscription,
}

impl ShareWindow {
    pub fn new(
        app: AppHandle,
        model: Entity<AppModel>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let cfg = app.snapshot();
        let selected_index = usize::try_from(cfg.index)
            .ok()
            .filter(|&i| i < cfg.configs.len())
            .unwrap_or(0);
        let selected_server = cfg.configs.get(selected_index).cloned();

        let subscription = cx.observe(&model, |this, _, cx| {
            this.sync_qr();
            cx.notify();
        });

        let mut window = Self {
            app,
            selected_index,
            selected_server,
            cached_url: String::new(),
            cached_qr: None,
            list_scroll: ScrollHandle::new(),
            _model_subscription: subscription,
        };
        window.sync_qr();
        window
    }

    fn sync_qr(&mut self) {
        let cfg = self.app.snapshot();
        let url = if cfg.configs.is_empty() {
            self.selected_index = 0;
            self.selected_server = None;
            String::new()
        } else {
            self.selected_index = locate_selected_server(
                self.selected_server.as_ref(),
                &cfg.configs,
                self.selected_index,
            );
            let server = &cfg.configs[self.selected_index];
            self.selected_server = Some(server.clone());
            if server.is_unconfigured() {
                String::new()
            } else {
                server.get_url(cfg.generateLegacyUrl)
            }
        };

        if url == self.cached_url {
            return;
        }
        self.cached_url = url;
        self.cached_qr = if self.cached_url.is_empty() {
            None
        } else {
            encode_render_image(&self.cached_url)
        };
    }

    fn select_server(&mut self, index: usize, cx: &mut Context<Self>) {
        let cfg = self.app.snapshot();
        self.selected_index = index;
        self.selected_server = cfg.configs.get(index).cloned();
        self.sync_qr();
        cx.notify();
    }

    fn copy_url(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cached_url.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(self.cached_url.clone()));
        window.push_notification(Notification::info(t!("share.copied").to_string()), cx);
    }
}

/// 在最新服务器列表中重新定位先前选中的服务器（调用方保证 `!configs.is_empty()`）。
///
/// 依次按完全相等、`(server, server_port, group)` 身份匹配，均未命中时回退到
/// 仍在范围内的 `fallback_index` 或 `0`。
fn locate_selected_server(
    target: Option<&Server>,
    configs: &[Server],
    fallback_index: usize,
) -> usize {
    if let Some(prev) = target {
        if let Some(idx) = configs.iter().position(|s| s == prev) {
            return idx;
        }
        if let Some(idx) = configs.iter().position(|s| {
            s.server == prev.server && s.server_port == prev.server_port && s.group == prev.group
        }) {
            return idx;
        }
    }
    if fallback_index < configs.len() {
        fallback_index
    } else {
        0
    }
}

fn encode_render_image(url: &str) -> Option<Arc<RenderImage>> {
    let bmp = match ss_core::qrcode::encode_qr_bitmap(url, QR_DISPLAY_SIZE as u32) {
        Ok(bmp) => bmp,
        Err(e) => {
            tracing::warn!("failed to encode QR bitmap: {e}");
            return None;
        }
    };
    let rgba = image::RgbaImage::from_raw(bmp.width, bmp.height, bmp.pixels)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])))
}

impl Render for ShareWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let cfg = self.app.snapshot();
        let qr = self.cached_qr.clone();
        let cached_url = self.cached_url.clone();
        let url_empty = cached_url.is_empty();

        let qr_panel = div()
            .id("share-qr-panel")
            .test_support()
            .flex_1()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .p_3()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(white())
            .child(match qr {
                Some(image) => img(image).size(px(QR_DISPLAY_SIZE)).into_any_element(),
                None => div()
                    .text_sm()
                    .text_color(rgb(0x555555))
                    .child(t!("share.no_server"))
                    .into_any_element(),
            });

        let server_list = div()
            .id("share-server-list")
            .flex_1()
            .h_full()
            .min_h_0()
            .p_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .track_scroll(&self.list_scroll)
            .overflow_y_scrollbar()
            .child(v_flex().gap_1().children(
                cfg.configs.iter().enumerate().map(|(idx, server)| {
                    let selected = idx == self.selected_index;
                    div()
                        .id(("share-server", idx))
                        .test_support()
                        .px_2()
                        .py_1()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .bg(if selected {
                            theme.list_active
                        } else {
                            transparent_black()
                        })
                        .hover(|style| style.bg(theme.list_hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_server(idx, cx);
                        }))
                        .child(
                            Label::new(server_label(server))
                                .id(("share-server-label", idx))
                                .text_color(if selected {
                                    theme.list_highlight_foreground
                                } else {
                                    theme.foreground
                                }),
                        )
                }),
            ));

        v_flex()
            .size_full()
            .child(
                TitleBar::new().child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("share.title")),
                ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .p_4()
                    .gap_4()
                    .child(qr_panel)
                    .child(server_list),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .id("share-url-text")
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.input)
                            .bg(theme.background)
                            .text_sm()
                            .text_color(theme.foreground)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(cached_url),
                    )
                    .child(
                        Button::new("share-copy-btn")
                            .label(t!("share.copy").to_string())
                            .primary()
                            .disabled(url_empty)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.copy_url(window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::locate_selected_server;
    use ss_core::config::Server;

    fn make_server(host: &str, port: u16, group: &str, remarks: &str) -> Server {
        Server {
            server: host.into(),
            server_port: port,
            group: group.into(),
            remarks: remarks.into(),
            password: "pass".into(),
            ..Default::default()
        }
    }

    #[test]
    fn locate_selected_server_matches_exact_identity_and_fallback() {
        let s1 = make_server("127.0.0.1", 8388, "g1", "n1");
        let s2 = make_server("127.0.0.2", 8389, "g1", "n2");
        let s2_edited = make_server("127.0.0.2", 8389, "g1", "n2-renamed");
        let s2_other_group = make_server("127.0.0.2", 8389, "g2", "n2-g2");

        // 1. 完全相等匹配
        assert_eq!(locate_selected_server(Some(&s2), &[s2.clone(), s1.clone()], 1), 0);
        // 2. 备注变更但 (server, server_port, group) 相同 → 身份回退匹配
        assert_eq!(
            locate_selected_server(Some(&s2), &[s1.clone(), s2_other_group, s2_edited], 0),
            2
        );
        // 3. 目标已删除：fallback 越界回退 0
        assert_eq!(locate_selected_server(Some(&s2), std::slice::from_ref(&s1), 1), 0);
        // 4. 目标为 None：按有效 fallback 返回
        assert_eq!(locate_selected_server(None, &[s1, s2], 1), 1);
    }
}
