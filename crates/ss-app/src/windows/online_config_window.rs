//! "在线配置"窗口（对应 C# `Views/OnlineConfigView.xaml` + `ViewModels/OnlineConfigViewModel.cs`）。
//!
//! 左侧是订阅来源列表（地址、最近一次更新的结果、已用 / 剩余流量），右侧是
//! 更新 / 全部更新 / 复制链接 / 移除，底部是地址输入框与"添加"。
//! 来源与状态都在控制器里，窗口只读 `AppHandle::online_sources()`；
//! 控制器每次更新结束会经桥接层通知本窗口重新渲染。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::theme::Theme;
use gpui_kit::component::{
    ActiveTheme, Disableable, Sizable, TitleBar, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;

use ss_core::controller::{AppHandle, Command, OnlineSource, SourceStatus};

use crate::bridge::AppModel;
use crate::i18n::online_config_error_message;

/// 列表行与输入框的控件 id 前缀（无头测试用）。
pub const ROW_ID: &str = "source-row";
pub const INPUT_ID: &str = "online-url";

/// 字节数 → 人可读的近似值（1.2 GB）。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 到期时间（unix 秒）→ 本地日期。
pub fn format_expiry(secs: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs, 0)?
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string()
        .into()
}

/// 一个来源在列表里显示的三行：地址、最近一次更新的结果、流量信息。
pub fn source_lines(source: &OnlineSource, locale: &str) -> (String, String, Option<String>) {
    let status = match &source.status {
        SourceStatus::NeverUpdated => t!("online.never_updated", locale = locale).to_string(),
        SourceStatus::Ok { count } => {
            t!("online.updated", locale = locale, count = count).to_string()
        }
        SourceStatus::Failed { error } => format!(
            "{}: {}",
            t!("online.failed", locale = locale),
            online_config_error_message(error, locale)
        ),
    };
    let usage = source.usage;
    let traffic = match (usage.bytes_used, usage.bytes_remaining) {
        (None, None) => None,
        (used, remaining) => {
            let mut text = match (used, remaining) {
                (Some(used), Some(remaining)) => t!(
                    "online.usage",
                    locale = locale,
                    used = format_bytes(used),
                    remaining = format_bytes(remaining)
                )
                .to_string(),
                (Some(used), None) => {
                    t!("online.used", locale = locale, used = format_bytes(used)).to_string()
                }
                (None, Some(remaining)) => t!(
                    "online.remaining",
                    locale = locale,
                    remaining = format_bytes(remaining)
                )
                .to_string(),
                (None, None) => unreachable!("no traffic fields: handled above"),
            };
            if let Some(date) = usage.expiry.and_then(format_expiry) {
                text.push_str(" · ");
                text.push_str(&t!("online.expiry", locale = locale, date = date));
            }
            Some(text)
        }
    };
    (source.url.clone(), status, traffic)
}

pub struct OnlineConfigWindow {
    app: AppHandle,
    /// 选中的来源地址（按地址记，列表刷新后仍能对上）
    selected: Option<String>,
    address: Entity<InputState>,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl OnlineConfigWindow {
    pub fn new(
        app: AppHandle,
        _model: Entity<AppModel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let address = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("online.url_placeholder").to_string())
                .clean_on_escape()
        });
        let mut subs = Vec::new();
        // 回车即添加
        subs.push(cx.subscribe_in(&address, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.add_source(window, cx);
            }
        }));
        Self {
            app,
            selected: None,
            address,
            scroll: ScrollHandle::new(),
            _subs: subs,
        }
    }

    /// 仅供无头 UI 测试断言。
    #[cfg(test)]
    pub(crate) fn is_selected(&self, url: &str) -> bool {
        self.selected_url().as_deref() == Some(url)
    }

    fn sources(&self) -> Vec<OnlineSource> {
        self.app.online_sources()
    }

    /// 当前选中的来源；没选过或已被移除时退回第一台。
    fn selected_url(&self) -> Option<String> {
        let sources = self.sources();
        self.selected
            .clone()
            .filter(|url| sources.iter().any(|s| &s.url == url))
            .or_else(|| sources.first().map(|s| s.url.clone()))
    }

    fn select(&mut self, url: String, cx: &mut Context<Self>) {
        self.selected = Some(url);
        cx.notify();
    }

    fn update_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(url) = self.selected_url() {
            self.app
                .send(Command::UpdateOnlineConfig { url, quiet: false });
        }
        cx.notify();
    }

    fn update_all(&mut self, cx: &mut Context<Self>) {
        self.app.send(Command::UpdateAllOnlineConfig { quiet: false });
        cx.notify();
    }

    fn copy_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(url) = self.selected_url() {
            cx.write_to_clipboard(ClipboardItem::new_string(url));
            window.push_notification(Notification::info(t!("online.link_copied").to_string()), cx);
        }
        cx.notify();
    }

    /// 移除前先确认（对 C# 的改进：C# 直接移除）。
    fn remove_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = self.selected_url() else {
            return;
        };
        let weak = cx.entity().downgrade();
        let message: SharedString = t!("online.remove_confirm", url = url.clone()).to_string().into();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let url = url.clone();
            let weak = weak.clone();
            alert
                .confirm()
                .title(t!("online.title"))
                .description(message.clone())
                .ok_text(t!("dialog.ok"))
                .cancel_text(t!("dialog.cancel"))
                .on_ok(move |_, window, cx| {
                    weak.update(cx, |this, cx| this.remove(&url, window, cx)).is_ok()
                })
        });
    }

    fn remove(&mut self, url: &str, _window: &mut Window, cx: &mut Context<Self>) {
        self.app.send(Command::RemoveOnlineConfig(url.to_string()));
        if self.selected.as_deref() == Some(url) {
            self.selected = None;
        }
        cx.notify();
    }

    /// 添加来源：地址必须是 http(s)，然后整份列表交给控制器（新来源会立即更新）。
    fn add_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.address.read(cx).value().to_string();
        let Ok(url) = ss_core::net::validate_http_url(&text) else {
            window.push_notification(Notification::error(t!("online.url_invalid").to_string()), cx);
            return;
        };
        let mut sources = self.app.snapshot().onlineConfigSource;
        if !sources.contains(&url) {
            sources.push(url.clone());
            self.app.send(Command::SaveOnlineConfigSource(sources));
        }
        self.selected = Some(url);
        self.address.update(cx, |state, cx| state.set_value("", window, cx));
        cx.notify();
    }

    fn input_is_plain_http(&self, cx: &App) -> bool {
        self.address.read(cx).value().trim().starts_with("http://")
    }

    fn render_list(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let sources = self.sources();
        let selected = self.selected_url();
        let locale = rust_i18n::locale().to_string();
        v_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .p_2()
            .child(
                div()
                    .id("source-list")
                    .flex_1()
                    .min_h_0()
                    .track_scroll(&self.scroll)
                    .overflow_y_scrollbar()
                    .child(if sources.is_empty() {
                        div()
                            .id("no-sources")
                            .test_support()
                            .p_4()
                            .text_color(theme.muted_foreground)
                            .child(t!("online.no_sources"))
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_1()
                            .children(sources.iter().enumerate().map(|(index, source)| {
                                let (url, status, traffic) = source_lines(source, &locale);
                                let is_selected = selected.as_deref() == Some(url.as_str());
                                let url_for_click = url.clone();
                                let failed = matches!(source.status, SourceStatus::Failed { .. });
                                v_flex()
                                    .id((ROW_ID, index))
                                    .test_support()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .bg(if is_selected {
                                        theme.list_active
                                    } else {
                                        transparent_black()
                                    })
                                    .hover(|style| style.bg(theme.list_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select(url_for_click.clone(), cx)
                                    }))
                                    .child(
                                        div()
                                            .id(("source-url", index))
                                            .test_support()
                                            .text_sm()
                                            .truncate()
                                            .child(url),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if failed {
                                                theme.danger
                                            } else {
                                                theme.muted_foreground
                                            })
                                            .child(status),
                                    )
                                    .when_some(traffic, |this, traffic| {
                                        this.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(traffic),
                                        )
                                    })
                            }))
                            .into_any_element()
                    }),
            )
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_selection = self.selected_url().is_some();
        let has_sources = !self.sources().is_empty();
        v_flex()
            .gap_2()
            .p_2()
            .child(
                Button::new("update-source")
                    .label(t!("online.update").to_string())
                    .small()
                    .disabled(!has_selection)
                    .on_click(cx.listener(|this, _, _, cx| this.update_selected(cx))),
            )
            .child(
                Button::new("update-all-sources")
                    .label(t!("online.update_all").to_string())
                    .small()
                    .disabled(!has_sources)
                    .on_click(cx.listener(|this, _, _, cx| this.update_all(cx))),
            )
            .child(
                Button::new("copy-link")
                    .label(t!("online.copy_link").to_string())
                    .small()
                    .disabled(!has_selection)
                    .on_click(cx.listener(|this, _, window, cx| this.copy_link(window, cx))),
            )
            .child(
                Button::new("remove-source")
                    .label(t!("online.remove").to_string())
                    .small()
                    .disabled(!has_selection)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.remove_selected(window, cx)
                    })),
            )
    }

    fn render_bottom(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let warn_http = self.input_is_plain_http(cx);
        v_flex()
            .w_full()
            .gap_1()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .child(Label::new(t!("online.url_label").to_string()))
                    .child(Input::new(&self.address).id(INPUT_ID).w_full())
                    .child(
                        Button::new("add-source")
                            .label(t!("online.add").to_string())
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_source(window, cx)
                            })),
                    ),
            )
            .when(warn_http, |this| {
                this.child(
                    div()
                        .id("http-warning")
                        .test_support()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(t!("online.http_warning")),
                )
            })
    }
}

impl Render for OnlineConfigWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .size_full()
            .child(
                TitleBar::new().child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("online.title")),
                ),
            )
            .child(
                div().flex_1().min_h_0().child(
                    h_flex()
                        .size_full()
                        .items_start()
                        .child(self.render_list(&theme, cx))
                        .child(self.render_actions(cx)),
                ),
            )
            .child(self.render_bottom(&theme, cx))
    }
}
