//! 配置窗口（对应 C# `View/ConfigForm.cs`）：服务器列表编辑器。
//!
//! 左侧服务器列表（添加/删除/复制/上移/下移），右侧为选中服务器的字段表单；
//! 底部是代理端口、便携模式、"允许其他设备连入"与 确定 / 取消 / 应用。
//!
//! 表单修改在切换选中项、增删复制、确定/应用时才写回工作副本（与 C# 一致，
//! 不是逐键写回）；取消关闭即丢弃。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::select::{Select, SelectDelegate, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::separator::Separator;
use gpui_kit::component::theme::Theme;
use gpui_kit::component::{
    ActiveTheme, Disableable, IndexPath, Sizable, TitleBar, WindowExt, h_flex, h_resizable,
    resizable_panel, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;

use crate::bridge::AppModel;
use crate::i18n::server_label;
use ss_core::config::{
    self, ConfigError, GuiConfig, Server, MAX_SERVER_TIMEOUT_SEC, SERVER_DEFAULT_METHOD,
};
use ss_core::controller::{AppHandle, Command};
use ss_core::ssengine::{METHOD_GROUPS, is_supported_method, method_label, normalize_method};

/// 表单校验失败原因（对应 C# `Check*TextBox` 的提示文案）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormError {
    InvalidAddress,
    InvalidPort,
    InvalidTimeout,
    BlankPassword,
}

impl FormError {
    fn message(self) -> String {
        match self {
            FormError::InvalidAddress => t!("error.invalid_address"),
            FormError::InvalidPort => t!("error.invalid_port"),
            FormError::InvalidTimeout => t!("error.invalid_timeout"),
            FormError::BlankPassword => t!("error.blank_password"),
        }
        .to_string()
    }
}

/// 对话框确认后继续执行的动作。
#[derive(Debug, Clone, Copy)]
enum Pending {
    /// 丢弃未配置的服务器后切到目标项
    DiscardUnconfigured { target: usize },
    /// 丢弃当前表单修改后切到目标项
    DiscardEdits { target: usize },
}

/// 表单当前文本。
struct FormText {
    server: String,
    port: String,
    password: String,
    method: String,
    plugin: String,
    plugin_opts: String,
    plugin_args: String,
    remarks: String,
    timeout: String,
}

fn clamp_index(index: i32, len: usize) -> usize {
    usize::try_from(index).unwrap_or(0).min(len.saturating_sub(1))
}

/// 对应 C# `Uri.CheckHostName(..) != Unknown`：IP 或合法域名。
fn is_valid_host(host: &str) -> bool {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 64
                && label.starts_with(|c: char| c.is_ascii_alphanumeric())
                && label.ends_with(|c: char| c.is_ascii_alphanumeric())
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// 由表单文本组装服务器（对应 `GetServerDetailsFromUI`，仅做格式校验）。
fn build_server(form: &FormText, previous: &Server) -> Result<Server, FormError> {
    let host = form.server.trim();
    if !is_valid_host(host) {
        return Err(FormError::InvalidAddress);
    }
    let port: u16 = form.port.trim().parse().map_err(|_| FormError::InvalidPort)?;
    if form.password.trim().is_empty() {
        return Err(FormError::BlankPassword);
    }
    let timeout: u32 = form.timeout.trim().parse().map_err(|_| FormError::InvalidTimeout)?;
    Ok(Server {
        server: host.to_string(),
        server_port: port,
        password: form.password.clone(),
        method: form.method.clone(),
        plugin: form.plugin.trim().to_string(),
        plugin_opts: form.plugin_opts.trim().to_string(),
        plugin_args: form.plugin_args.trim().to_string(),
        remarks: form.remarks.trim().to_string(),
        timeout,
        // 分组由在线配置维护，不经表单编辑
        group: previous.group.clone(),
        warnLegacyUrl: previous.warnLegacyUrl,
    })
}

/// 范围校验错误的提示文案（沿用 `error.*` 文案键）。
fn range_error_message(error: ConfigError) -> String {
    match error {
        ConfigError::PortOutOfRange => t!("error.port_out_of_range").to_string(),
        ConfigError::InvalidTimeout(max) => {
            t!("error.timeout_too_large", max = max).to_string()
        }
        ConfigError::BlankPassword => t!("error.blank_password").to_string(),
        ConfigError::BlankServer => t!("error.invalid_address").to_string(),
        other => other.to_string(),
    }
}

fn set_text(
    input: &Entity<InputState>,
    value: &str,
    window: &mut Window,
    cx: &mut Context<ConfigWindow>,
) {
    input.update(cx, |state, cx| state.set_value(value.to_string(), window, cx));
}

fn text_input(
    value: &str,
    window: &mut Window,
    cx: &mut Context<ConfigWindow>,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(value.to_string())
            .clean_on_escape()
    })
}

pub struct ConfigWindow {
    app: AppHandle,
    /// 工作副本：未应用的修改都在这里
    cfg: GuiConfig,
    selected: usize,
    /// 有未应用的修改（决定"应用"按钮是否可用）
    dirty: bool,
    /// 打开窗口时配置仍处于首次运行状态：关闭时通知控制器结束引导
    first_run: bool,
    /// 配置已被外部改变（本窗口的应用，或托盘菜单），等渲染时同步
    pending_reload: bool,
    /// 正在把服务器载入表单：忽略控件在此期间发出的事件
    loading: bool,

    server: Entity<InputState>,
    port: Entity<InputState>,
    password: Entity<InputState>,
    method: Entity<SelectState<MethodList>>,
    plugin: Entity<InputState>,
    plugin_opts: Entity<InputState>,
    plugin_args: Entity<InputState>,
    remarks: Entity<InputState>,
    timeout: Entity<InputState>,
    local_port: Entity<InputState>,

    show_password: bool,
    plugin_args_visible: bool,
    portable_mode: bool,
    share_lan: bool,
    list_scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl ConfigWindow {
    pub fn new(
        app: AppHandle,
        model: Entity<AppModel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let cfg = app.snapshot();
        let first_run = cfg.firstRun;
        let selected = clamp_index(cfg.index, cfg.configs.len());
        let initial = cfg.configs.get(selected).cloned().unwrap_or_default();

        let server = text_input("", window, cx);
        let port = text_input("", window, cx);
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .clean_on_escape()
        });
        let plugin = text_input("", window, cx);
        let plugin_opts = text_input("", window, cx);
        let plugin_args = text_input("", window, cx);
        let remarks = text_input("", window, cx);
        let timeout = text_input("", window, cx);
        let local_port = text_input(&cfg.localPort.to_string(), window, cx);

        let (list, method_index) = method_list(&initial.method);
        let method = cx.new(|cx| {
            SelectState::new(list, Some(method_index), window, cx)
        });

        // 输入变化 → 标记未保存；回车 → 应用（对应 C# AcceptButton）
        let mut subs = Vec::new();
        for input in [
            &server, &port, &password, &plugin, &plugin_opts, &plugin_args, &remarks, &timeout,
        ] {
            subs.push(cx.subscribe(input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.mark_dirty(cx);
                }
            }));
            subs.push(cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.apply_config(window, cx);
                }
            }));
        }
        subs.push(cx.subscribe(&method, |this, _, event: &SelectEvent<MethodList>, cx| {
            if matches!(event, SelectEvent::Confirm(_)) {
                this.mark_dirty(cx);
            }
        }));
        subs.push(cx.subscribe(&local_port, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.mark_dirty(cx);
            }
        }));
        subs.push(cx.subscribe_in(&local_port, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.apply_config(window, cx);
            }
        }));
        // 托盘菜单或本窗口的应用使配置变化：未保存时保留用户的编辑，否则同步
        subs.push(cx.observe(&model, |this, _, cx| {
            this.pending_reload = true;
            cx.notify();
        }));

        let mut this = Self {
            app,
            cfg,
            selected,
            dirty: false,
            first_run,
            pending_reload: false,
            loading: false,
            server,
            port,
            password,
            method,
            plugin,
            plugin_opts,
            plugin_args,
            remarks,
            timeout,
            local_port,
            show_password: false,
            plugin_args_visible: false,
            portable_mode: false,
            share_lan: false,
            list_scroll: ScrollHandle::new(),
            _subs: subs,
        };
        this.reload_all(window, cx);
        this
    }

    fn mark_dirty(&mut self, cx: &mut Context<Self>) {
        if !self.loading {
            self.dirty = true;
            cx.notify();
        }
    }

    /// 仅供无头 UI 测试断言。
    #[cfg(test)]
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    // -----------------------------------------------------------------------
    // 表单 ↔ 工作副本
    // -----------------------------------------------------------------------

    fn read_form(&self, cx: &App) -> FormText {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        FormText {
            server: text(&self.server),
            port: text(&self.port),
            password: text(&self.password),
            method: self
                .method
                .read(cx)
                .selected_value()
                .cloned()
                .unwrap_or_else(|| SERVER_DEFAULT_METHOD.to_string()),
            plugin: text(&self.plugin),
            plugin_opts: text(&self.plugin_opts),
            plugin_args: text(&self.plugin_args),
            remarks: text(&self.remarks),
            timeout: text(&self.timeout),
        }
    }

    /// 把表单写回 `cfg.configs[selected]`（对应 `ValidateSelectedServerDetails`）。
    fn commit_selected(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), FormError> {
        let form = self.read_form(cx);
        let server = build_server(&form, &self.cfg.configs[self.selected])?;
        self.cfg.configs[self.selected] = server;
        self.dirty = true;
        Ok(())
    }

    /// 保存前校验全部服务器行的端口与超时范围（对应 `Configuration.CheckServer`）。
    /// 未配置的行本来就过不了 `build_server`，这里只管端口与超时范围。
    fn validate_all_servers(&self) -> Result<(), String> {
        for server in &self.cfg.configs {
            config::check_port(server.server_port)
                .and_then(|()| config::check_timeout(server.timeout, MAX_SERVER_TIMEOUT_SEC))
                .map_err(|error| {
                    format!("{}: {}", server_label(server), range_error_message(error))
                })?;
        }
        Ok(())
    }

    /// 把指定服务器载入表单并选中。
    fn load_server(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(server) = self.cfg.configs.get(index).cloned() else {
            return;
        };
        self.selected = index;
        self.loading = true;

        set_text(&self.server, &server.server, window, cx);
        set_text(&self.port, &server.server_port.to_string(), window, cx);
        set_text(&self.password, &server.password, window, cx);
        set_text(&self.plugin, &server.plugin, window, cx);
        set_text(&self.plugin_opts, &server.plugin_opts, window, cx);
        set_text(&self.plugin_args, &server.plugin_args, window, cx);
        set_text(&self.remarks, &server.remarks, window, cx);
        set_text(&self.timeout, &server.timeout.to_string(), window, cx);
        // 已有命令行参数的服务器直接把参数框显示出来，避免参数被悄悄藏住
        self.plugin_args_visible = !server.plugin_args.trim().is_empty();

        // 加密下拉：见 `method_list`
        let (list, index) = method_list(&server.method);
        self.method.update(cx, |state, cx| {
            state.set_items(list, window, cx);
            state.set_selected_index(Some(index), window, cx);
        });

        self.loading = false;
        self.list_scroll.scroll_to_item(self.selected);
    }

    /// 以控制器处的最新配置为准重建整个窗口内容。
    fn reload_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cfg = self.app.snapshot();
        self.portable_mode = self.cfg.portableMode;
        self.share_lan = self.cfg.shareOverLan;
        set_text(
            &self.local_port,
            &self.cfg.localPort.to_string(),
            window,
            cx,
        );
        let len = self.cfg.configs.len();
        let index = if self.selected < len {
            self.selected
        } else {
            clamp_index(self.cfg.index, len)
        };
        self.load_server(index, window, cx);
    }

    // -----------------------------------------------------------------------
    // 列表操作（对应 ConfigForm 各按钮）
    // -----------------------------------------------------------------------

    fn try_switch(&mut self, target: usize, window: &mut Window, cx: &mut Context<Self>) {
        if target == self.selected || target >= self.cfg.configs.len() {
            return;
        }
        let form = self.read_form(cx);
        match build_server(&form, &self.cfg.configs[self.selected]) {
            Ok(_) => {
                let _ = self.commit_selected(window, cx);
                self.load_server(target, window, cx);
                cx.notify();
            }
            // C#：离开一台未配置的"新服务器"时询问是否丢弃
            Err(_) if form.server.trim().is_empty() && self.cfg.configs.len() > 1 => {
                self.confirm(t!("config.discard_unconfigured"), Pending::DiscardUnconfigured { target }, window, cx);
            }
            // C#：有修改但无法自动保存时询问是否丢弃修改
            Err(error) if self.dirty => {
                self.confirm(
                    t!("config.cannot_autosave", reason = error.message()),
                    Pending::DiscardEdits { target },
                    window,
                    cx,
                );
            }
            Err(error) => self.alert(t!("config.operation_failed"), error.message(), window, cx),
        }
    }

    fn add_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.commit_or_alert(window, cx) {
            return;
        }
        self.cfg.configs.push(Server::default());
        let last = self.cfg.configs.len() - 1;
        self.load_server(last, window, cx);
        cx.notify();
    }

    fn delete_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 与 C# 一致：删除不确认；列表不会变空
        self.cfg.configs.remove(self.selected);
        if self.cfg.configs.is_empty() {
            self.cfg.configs.push(Server::default());
        }
        let index = self.selected.min(self.cfg.configs.len() - 1);
        self.dirty = true;
        self.load_server(index, window, cx);
        cx.notify();
    }

    fn duplicate_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.commit_or_alert(window, cx) {
            return;
        }
        let copy = self.cfg.configs[self.selected].clone();
        self.cfg.configs.insert(self.selected + 1, copy);
        self.load_server(self.selected + 1, window, cx);
        cx.notify();
    }

    fn move_selected(&mut self, offset: isize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.commit_or_alert(window, cx) {
            return;
        }
        let target = self.selected as isize + offset;
        if target < 0 || target as usize >= self.cfg.configs.len() {
            return;
        }
        self.cfg.configs.swap(self.selected, target as usize);
        self.selected = target as usize;
        self.list_scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn commit_or_alert(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.commit_selected(window, cx) {
            Ok(()) => true,
            Err(error) => {
                self.alert(t!("config.operation_failed"), error.message(), window, cx);
                false
            }
        }
    }

    // -----------------------------------------------------------------------
    // 保存
    // -----------------------------------------------------------------------

    /// 确定 / 应用 / 回车共用的保存流程（对应 `SaveValidConfiguration`）。
    /// 成功后把整份工作副本交给控制器；返回 false 表示校验失败、窗口保持原样。
    fn apply_config(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.commit_or_alert(window, cx) {
            return false;
        }
        if let Err(message) = self.validate_all_servers() {
            self.alert(t!("config.operation_failed"), message, window, cx);
            return false;
        }
        let port_text = self.local_port.read(cx).value().to_string();
        let Ok(port) = port_text.trim().parse::<u16>() else {
            self.alert(
                t!("config.operation_failed"),
                t!("error.invalid_port"),
                window,
                cx,
            );
            return false;
        };
        if let Err(error) = config::check_local_port(port) {
            let message = match error {
                ConfigError::ReservedPort => t!("error.port_8123").to_string(),
                _ => t!("error.port_out_of_range").to_string(),
            };
            self.alert(t!("config.operation_failed"), message, window, cx);
            return false;
        }

        self.cfg.localPort = port;
        self.cfg.portableMode = self.portable_mode;
        self.cfg.shareOverLan = self.share_lan;
        // 单服模式下才把选中行记为当前服务器；处于负载策略时保存不改策略与
        // 选中项（index 保持 -1），服务器列表的修改照常生效。
        if self.cfg.strategy.is_empty() {
            self.cfg.index = self.selected as i32;
        }

        self.app.send(Command::SaveConfig(Box::new(self.cfg.clone())));
        self.dirty = false;
        cx.notify();
        true
    }

    fn on_ok(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.apply_config(window, cx) {
            window.remove_window();
        }
    }

    // -----------------------------------------------------------------------
    // 对话框
    // -----------------------------------------------------------------------

    fn alert(
        &mut self,
        title: impl Into<SharedString>,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = title.into();
        let message: SharedString = message.into();
        window.open_alert_dialog(cx, move |alert, _, _| {
            alert
                .title(title.clone())
                .description(message.clone())
                .ok_text(t!("dialog.ok"))
        });
    }

    fn confirm(
        &mut self,
        message: impl Into<SharedString>,
        pending: Pending,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        let message: SharedString = message.into();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            alert
                .confirm()
                .title(t!("dialog.app_name"))
                .description(message.clone())
                .ok_text(t!("dialog.ok"))
                .cancel_text(t!("dialog.cancel"))
                .on_ok(move |_, window, cx| {
                    weak.update(cx, |this, cx| this.resolve(pending, window, cx))
                        .is_ok()
                })
        });
    }

    fn resolve(&mut self, pending: Pending, window: &mut Window, cx: &mut Context<Self>) {
        let mut target = match pending {
            Pending::DiscardUnconfigured { target } => {
                self.cfg.configs.remove(self.selected);
                if self.selected < target {
                    target - 1
                } else {
                    target
                }
            }
            Pending::DiscardEdits { target } => {
                // 放弃表单修改：把存储的服务器重新载入后再切换
                self.load_server(self.selected, window, cx);
                target
            }
        };
        self.dirty = true;
        target = target.min(self.cfg.configs.len() - 1);
        self.load_server(target, window, cx);
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // 渲染
    // -----------------------------------------------------------------------

    fn render_server_list(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.cfg.configs.len();
        v_flex()
            .size_full()
            .gap_2()
            .p_2()
            .child(
                div()
                    .id("server-list")
                    .flex_1()
                    .min_h_0()
                    .track_scroll(&self.list_scroll)
                    .overflow_y_scrollbar()
                    .child(
                        v_flex().gap_1().children(
                            self.cfg.configs.iter().enumerate().map(|(index, server)| {
                                // 策略模式（index == -1，未选中任何服务器）：列表不高亮任何行
                                let selected = self.cfg.strategy.is_empty() && index == self.selected;
                                div()
                                    .id(("server-row", index))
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
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.try_switch(index, window, cx)
                                    }))
                                    .child(
                                        Label::new(server_label(server))
                                            .id(("server-label", index))
                                            .text_color(if selected {
                                                theme.list_highlight_foreground
                                            } else {
                                                theme.foreground
                                            }),
                                    )
                            }),
                        ),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("add-server")
                            .label(t!("config.add").to_string())
                            .small()
                            .flex_1()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_server(window, cx)
                            })),
                    )
                    .child(
                        Button::new("delete-server")
                            .label(t!("config.delete").to_string())
                            .small()
                            .disabled(count == 0)
                            .flex_1()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.delete_server(window, cx)
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("duplicate-server")
                            .label(t!("config.duplicate").to_string())
                            .small()
                            .flex_1()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.duplicate_server(window, cx)
                            })),
                    )
                    .child(
                        Button::new("move-up")
                            .label(t!("config.move_up").to_string())
                            .small()
                            .flex_1()
                            .disabled(self.selected == 0)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.move_selected(-1, window, cx)
                            })),
                    )
                    .child(
                        Button::new("move-down")
                            .label(t!("config.move_down").to_string())
                            .small()
                            .flex_1()
                            .disabled(self.selected + 1 >= count)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.move_selected(1, window, cx)
                            })),
                    ),
            )
    }

    fn render_form(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let group = {
            let group = self.cfg.configs[self.selected].group.clone();
            if group.is_empty() {
                "—".to_string()
            } else {
                group
            }
        };
        v_flex()
            .size_full()
            .p_4()
            .gap_4()
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t!("config.server")),
            )
            .child(
                Form::vertical()
                    .label_width(px(88.))
                    .children(vec![
                        Field::new().label(t!("config.server").to_string()).child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .child(Input::new(&self.server).id("input-server").flex_1().min_w_0())
                                .child(Input::new(&self.port).id("input-port").w(px(120.))),
                        ),
                        Field::new().label(t!("config.password").to_string()).child(
                            v_flex()
                                .gap_1()
                                .child(Input::new(&self.password).id("input-password").w_full())
                                .child(
                                    Checkbox::new("show-password")
                                        .label(t!("config.show_password").to_string())
                                        .checked(self.show_password)
                                        .on_change(cx.listener(
                                            |this, checked: &bool, window, cx| {
                                                this.show_password = *checked;
                                                this.password.update(cx, |state, cx| {
                                                    state.set_masked(!*checked, window, cx)
                                                });
                                                cx.notify();
                                            },
                                        )),
                                ),
                        ),
                        Field::new().label(t!("config.encryption").to_string()).child(Select::new(&self.method).id("select-method").w_full()),
                        Field::new().label(t!("config.plugin_program").to_string()).child(Input::new(&self.plugin).id("input-plugin").w_full()),
                        Field::new().label(t!("config.plugin_options").to_string()).child(
                            v_flex()
                                .gap_1()
                                .child(Input::new(&self.plugin_opts).id("input-plugin-opts").w_full())
                                .child(
                                    Checkbox::new("need-plugin-args")
                                        .label(t!("config.need_plugin_args").to_string())
                                        .checked(self.plugin_args_visible)
                                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                            this.plugin_args_visible = *checked;
                                            this.mark_dirty(cx);
                                        })),
                                ),
                        ),
                        Field::new()
                            .label(t!("config.plugin_args").to_string())
                            .visible(self.plugin_args_visible)
                            .child(Input::new(&self.plugin_args).id("input-plugin-args").w_full()),
                        Field::new().label(t!("config.remarks").to_string()).child(Input::new(&self.remarks).id("input-remarks").w_full()),
                        Field::new().label(t!("config.timeout").to_string()).child(Input::new(&self.timeout).id("input-timeout").w_full()),
                        Field::new().label(t!("config.group").to_string()).child(
                            div()
                                .py(px(6.))
                                .text_color(theme.muted_foreground)
                                .child(group),
                        ),
                    ]),
            )
    }

    fn render_bottom_bar(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .w_full()
            .items_center()
            .gap_4()
            // 窗口窄或文案长（英文）时折行，不把右侧按钮挤出窗口
            .flex_wrap()
            .gap_y_2()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(Label::new(t!("config.proxy_port")))
            .child(Input::new(&self.local_port).id("input-local-port").w(px(120.)))
            .child(
                Checkbox::new("portable-mode")
                    .label(t!("config.portable_mode").to_string())
                    .checked(self.portable_mode)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.portable_mode = *checked;
                        this.mark_dirty(cx);
                    })),
            )
            .child(
                Checkbox::new("share-lan")
                    .label(t!("config.allow_lan").to_string())
                    .checked(self.share_lan)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.share_lan = *checked;
                        this.mark_dirty(cx);
                    })),
            )
            // 按钮成组靠右：折到下一行时也保持靠右
            .child(
                h_flex()
                    .ml_auto()
                    .gap_4()
                    .child(
                        Button::new("ok")
                            .label(t!("dialog.ok").to_string())
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| this.on_ok(window, cx))),
                    )
                    .child(
                        Button::new("cancel")
                            .label(t!("dialog.cancel").to_string())
                            .on_click(|_, window, _| window.remove_window()),
                    )
                    .child(
                        Button::new("apply")
                            .label(t!("dialog.apply").to_string())
                            .disabled(!self.dirty)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.apply_config(window, cx);
                            })),
                    ),
            )
    }
}

/// 加密下拉框的一项：算法名（存入配置的值）与显示文字。
#[derive(Clone, PartialEq)]
struct MethodItem {
    value: String,
    label: String,
}

impl MethodItem {
    fn new(method: &str) -> Self {
        Self {
            value: method.to_string(),
            label: method_label(method).to_string(),
        }
    }
}

impl SelectItem for MethodItem {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone().into()
    }

    fn value(&self) -> &String {
        &self.value
    }
}

/// 加密下拉框的数据：一组一组排列的算法，组与组之间画一条分隔线。
struct MethodList {
    groups: Vec<Vec<MethodItem>>,
}

impl SelectDelegate for MethodList {
    type Item = MethodItem;

    fn sections_count(&self, _: &App) -> usize {
        self.groups.len()
    }

    fn items_count(&self, section: usize) -> usize {
        self.groups.get(section).map_or(0, Vec::len)
    }

    fn item(&self, ix: IndexPath) -> Option<&Self::Item> {
        self.groups.get(ix.section)?.get(ix.row)
    }

    fn position<V>(&self, value: &V) -> Option<IndexPath>
    where
        Self::Item: SelectItem<Value = V>,
        V: PartialEq,
    {
        self.groups
            .iter()
            .enumerate()
            .find_map(|(section, group)| {
                group
                    .iter()
                    .position(|item| item.value() == value)
                    .map(|row| IndexPath::default().section(section).row(row))
            })
    }

    /// 第一组上方不画线，其余每组上方一条分隔线。
    fn render_section_header(
        &self,
        section: usize,
        _: &mut Window,
        _: &mut App,
    ) -> Option<AnyElement> {
        (section > 0).then(|| div().px_2().child(Separator::horizontal()).into_any_element())
    }
}

/// 加密下拉框的数据与当前算法选中的位置。
/// 引擎支持但不在清单里的算法补进最后一组；不受支持的按 C# 的做法换成默认算法。
fn method_list(method: &str) -> (MethodList, IndexPath) {
    let method = normalize_method(method);
    let mut groups: Vec<Vec<MethodItem>> = METHOD_GROUPS
        .iter()
        .map(|group| group.iter().map(|m| MethodItem::new(m)).collect())
        .collect();
    let listed = groups.iter().flatten().any(|item| item.value == method);
    if !listed {
        if is_supported_method(method) {
            if let Some(last) = groups.last_mut() {
                last.push(MethodItem::new(method));
            }
        } else {
            tracing::warn!(
                "encryption method \"{}\" is not supported, replacing with {}",
                method,
                SERVER_DEFAULT_METHOD
            );
        }
    }
    let list = MethodList { groups };
    let index = list
        .position(&method.to_string())
        .or_else(|| list.position(&SERVER_DEFAULT_METHOD.to_string()))
        .unwrap_or_default();
    (list, index)
}

impl Render for ConfigWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.pending_reload) && !self.dirty {
            self.reload_all(window, cx);
        }
        let theme = cx.theme().clone();

        v_flex()
            .size_full()
            .child(
                TitleBar::new().child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("config.title")),
                ),
            )
            .when(self.first_run, |this| {
                this.child(
                    div()
                        .w_full()
                        .px_4()
                        .py_2()
                        .bg(theme.info)
                        .text_color(theme.info_foreground)
                        .child(t!("config.first_run_hint")),
                )
            })
            .child(
                // 分栏容器自身铺满（size_full），外层负责分配剩余高度
                div().flex_1().min_h_0().child(
                    h_resizable("config-split")
                        .child(
                            resizable_panel()
                                .size(px(260.))
                                .size_range(px(180.)..px(420.))
                                .flex_none()
                                .child(self.render_server_list(&theme, cx)),
                        )
                        .child(resizable_panel().child(
                            div()
                                .id("server-form")
                                .size_full()
                                .overflow_y_scrollbar()
                                .child(self.render_form(&theme, cx)),
                        )),
                ),
            )
            .child(self.render_bottom_bar(&theme, cx))
    }
}

impl Drop for ConfigWindow {
    fn drop(&mut self) {
        // 对应 configForm_FormClosed：首次运行的引导以配置窗口关闭为结束
        if self.first_run {
            self.app.send(Command::FirstRunDone);
        }
    }
}
