//! "正向代理设置"窗口（对应 C# `Views/ForwardProxyView.xaml` + `ViewModels/ForwardProxyViewModel.cs`）。
//!
//! 单选：不使用代理 / SOCKS5 / HTTP（选"不使用代理"时其余字段变灰），地址、端口、用户名、密码。
//! 校验规则同 C# 的 ViewModel：地址非空、端口在 (0, 65535]、用户名与密码必须同时提供，
//! 不通过时"保存"不可用并显示原因。`proxyTimeout` 不在这里显示：引擎没有对应的旋钮，
//! 保存时沿用配置里原有的值（见 README 的已知限制）。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Disableable, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;

use ss_core::config::{ForwardProxyConfig, ForwardProxyError};
use ss_core::controller::{AppHandle, Command};

use crate::bridge::AppModel;
use crate::i18n::forward_proxy_error_message;

/// 三种模式，顺序即单选组的下标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyMode {
    NoProxy,
    Socks5,
    Http,
}

impl ProxyMode {
    fn from_config(proxy: &ForwardProxyConfig) -> Self {
        if !proxy.useProxy {
            ProxyMode::NoProxy
        } else if proxy.proxyType == ForwardProxyConfig::PROXY_HTTP {
            ProxyMode::Http
        } else {
            ProxyMode::Socks5
        }
    }
}

pub struct ForwardProxyWindow {
    app: AppHandle,
    mode: ProxyMode,
    /// 打开窗口时当前服务器带插件：正向代理对它不生效
    plugin_in_use: bool,
    /// 保存时沿用的超时值（不在界面上显示）
    timeout: u32,
    address: Entity<InputState>,
    port: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
}

impl ForwardProxyWindow {
    pub fn new(
        app: AppHandle,
        _model: Entity<AppModel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let cfg = app.snapshot();
        let proxy = cfg.proxy.clone();
        let mut text_input = |value: &str, cx: &mut Context<Self>| -> Entity<InputState> {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value.to_string())
                    .clean_on_escape()
            })
        };
        let address = text_input(&proxy.proxyServer, cx);
        let port = text_input(
            &if proxy.proxyPort == 0 {
                String::new()
            } else {
                proxy.proxyPort.to_string()
            },
            cx,
        );
        let username = text_input(&proxy.authUser, cx);
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(proxy.authPwd.clone())
                .masked(true)
                .clean_on_escape()
        });
        Self {
            app,
            mode: ProxyMode::from_config(&proxy),
            plugin_in_use: cfg
                .current_server()
                .is_some_and(|server| !server.plugin.trim().is_empty()),
            timeout: proxy.proxyTimeout,
            address,
            port,
            username,
            password,
        }
    }

    fn text(&self, input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().to_string()
    }

    /// 由表单组装配置（对应 C# `GetForwardProxyConfig`）；端口不是合法数字时按 0 处理，交给校验报错。
    fn config_from_form(&self, cx: &App) -> ForwardProxyConfig {
        let use_proxy = self.mode != ProxyMode::NoProxy;
        ForwardProxyConfig {
            useProxy: use_proxy,
            proxyType: match self.mode {
                ProxyMode::Http => ForwardProxyConfig::PROXY_HTTP,
                _ => ForwardProxyConfig::PROXY_SOCKS5,
            },
            proxyServer: self.text(&self.address, cx).trim().to_string(),
            proxyPort: self.text(&self.port, cx).trim().parse().unwrap_or(0),
            proxyTimeout: self.timeout,
            useAuth: !self.text(&self.username, cx).trim().is_empty()
                && !self.text(&self.password, cx).is_empty(),
            authUser: self.text(&self.username, cx).trim().to_string(),
            authPwd: self.text(&self.password, cx),
        }
    }

    fn validation(&self, cx: &App) -> Option<ForwardProxyError> {
        self.config_from_form(cx).validate().err()
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let proxy = self.config_from_form(cx);
        if proxy.validate().is_err() {
            return;
        }
        self.app.send(Command::SaveForwardProxy(proxy));
        window.remove_window();
    }
}

impl Render for ForwardProxyWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let details_enabled = self.mode != ProxyMode::NoProxy;
        let error = self.validation(cx);
        let mode = self.mode;

        v_flex()
            .size_full()
            .child(
                TitleBar::new().child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("forward.title")),
                ),
            )
            .child(
                // 表单可能比窗口高（有提示行时）：表单区可滚动，按钮固定在底部
                div()
                    .id("forward-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .size_full()
                            .p_4()
                            .gap_4()
                            .child(
                                RadioGroup::horizontal("proxy-mode")
                                    .selected_index(Some(mode as usize))
                                    .on_click(cx.listener(|this, index: &usize, _, cx| {
                                        this.mode = match index {
                                            0 => ProxyMode::NoProxy,
                                            1 => ProxyMode::Socks5,
                                            _ => ProxyMode::Http,
                                        };
                                        cx.notify();
                                    }))
                                    .child(Radio::new("mode-none").label(t!("forward.no_proxy").to_string()))
                                    .child(Radio::new("mode-socks5").label("SOCKS5"))
                                    .child(Radio::new("mode-http").label("HTTP")),
                            )
                            .child(
                                Form::vertical()
                                    .label_width(px(88.))
                                    .children(vec![
                                        Field::new()
                                            .label(t!("forward.address").to_string())
                                            .child(
                                                Input::new(&self.address)
                                                    .id("forward-address")
                                                    .disabled(!details_enabled)
                                                    .w_full(),
                                            ),
                                        Field::new()
                                            .label(t!("forward.port").to_string())
                                            .child(
                                                Input::new(&self.port)
                                                    .id("forward-port")
                                                    .disabled(!details_enabled)
                                                    .w(px(160.)),
                                            ),
                                        Field::new()
                                            .label(t!("forward.username").to_string())
                                            .child(
                                                Input::new(&self.username)
                                                    .id("forward-username")
                                                    .disabled(!details_enabled)
                                                    .w_full(),
                                            ),
                                        Field::new()
                                            .label(t!("forward.password").to_string())
                                            .child(
                                                Input::new(&self.password)
                                                    .id("forward-password")
                                                    .disabled(!details_enabled)
                                                    .w_full(),
                                            ),
                                    ]),
                            )
                            .when(mode == ProxyMode::Http, |this| {
                                this.child(
                                    div()
                                        .id("udp-hint")
                                        .test_support()
                                        .text_sm()
                                        .text_color(theme.warning)
                                        .child(t!("forward.udp_hint")),
                                )
                            })
                            .when(self.plugin_in_use, |this| {
                                this.child(
                                    div()
                                        .id("plugin-hint")
                                        .test_support()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child(t!("forward.plugin_hint")),
                                )
                            })
                            .when_some(error, |this, error| {
                                this.child(
                                    div()
                                        .id("forward-error")
                                        .test_support()
                                        .text_sm()
                                        .text_color(theme.danger)
                                        .child(forward_proxy_error_message(&error, &rust_i18n::locale())),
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
                        Button::new("cancel")
                            .label(t!("dialog.cancel").to_string())
                            .on_click(|_, window, _| window.remove_window()),
                    )
                    .child(
                        Button::new("save")
                            .label(t!("dialog.save").to_string())
                            .primary()
                            .disabled(error.is_some())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save(window, cx)
                            })),
                    ),
            )
    }
}
