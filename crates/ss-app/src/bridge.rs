//! GPUI 主线程与托盘线程/控制器之间的桥。
//!
//! - [`UiCommand`]：托盘线程 → GPUI（开窗口、读剪贴板），经全局无界通道投递
//! - 控制器事件：`AppHandle::subscribe()` → GPUI 异步任务消费 → 更新 [`AppModel`]
//!   并 poke 托盘
//! - [`AppModel`]：全局 GPUI Entity，持有最新配置与窗口句柄

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use gpui_kit::component::notification::Notification;
use gpui_kit::component::{TitleBar, WindowExt, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use ss_core::config::{GuiConfig, LogViewerConfig};
use ss_core::controller::{AppHandle, Command, Event, OnlineConfigError, UpdateDownloadError};
use ss_core::qrcode::QrPayloadKind;
use ss_core::update::{Release, UpdateCheck, UpdateCheckError};

use crate::i18n;
use crate::windows::{
    about_window::AboutWindow, config_window::ConfigWindow,
    forward_proxy_window::ForwardProxyWindow, hotkey_window::HotkeyWindow, log_window::LogWindow,
    online_config_window::OnlineConfigWindow, share_window::ShareWindow,
    update_window::UpdateWindow,
};

/// 托盘线程发往 GPUI 主线程的命令。
#[derive(Debug, Clone)]
pub enum UiCommand {
    OpenConfigWindow,
    OpenLogWindow,
    /// 读取剪贴板并导入 ss:// 链接（剪贴板只能在 GPUI 主线程读）
    ImportFromClipboard,
    /// 导入指定文本中的 ss:// 链接；`confirm` 为 true 时先弹确认框（外部 URL / IPC）
    ImportText { text: String, confirm: bool },
    /// 在应用窗口中展示一条错误提示（供托盘线程在注册表更新失败等场景复用）
    ShowError(String),
    /// 把当前 PAC URL 复制到剪贴板
    CopyPacUrl,
    /// 编辑在线 PAC 地址；`enable_after`：保存成功后顺带切换到在线 PAC
    /// （对应 C# 选"在线 PAC"而地址为空时先弹输入框）
    EditOnlinePacUrl { enable_after: bool },
    /// 打开"在线配置"窗口
    OpenOnlineConfigWindow,
    /// 打开"正向代理设置"窗口
    OpenForwardProxyWindow,
    /// 打开"编辑快捷键"窗口
    OpenHotkeyWindow,
    /// 打开"服务器分享"窗口
    OpenShareWindow,
    /// 从屏幕扫描二维码
    ScanQrCodeFromScreen,
    /// 打开"关于"窗口
    OpenAboutWindow,
}

static UI_TX: OnceLock<mpsc::UnboundedSender<UiCommand>> = OnceLock::new();

/// 任意线程调用：向 GPUI 主线程发送 UI 命令。
pub fn send(cmd: UiCommand) {
    if let Some(tx) = UI_TX.get() {
        let _ = tx.send(cmd);
    }
}

/// 控制器已完成退出清理（供 main 判断是否需要补做清理）。
static QUIT_READY: AtomicBool = AtomicBool::new(false);

pub fn quit_ready() -> bool {
    QUIT_READY.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    Config,
    Log,
    OnlineConfig,
    ForwardProxy,
    Hotkey,
    Share,
    Update,
    About,
}

/// 全局应用模型（GPUI Entity）。
pub struct AppModel {
    pub app: AppHandle,
    pub cfg: GuiConfig,
    /// 各窗口的句柄，下标 = `WindowKind as usize`（长度 = `WindowKind` 的变体数）
    windows: [Option<AnyWindowHandle>; 8],
    pub update_view: Option<Entity<UpdateWindow>>,
    /// 监听窗口关闭；Subscription 被 drop 即取消，必须一直持有
    _on_window_closed: Subscription,
}

impl AppModel {
    /// 创建应用模型并开始监听窗口关闭。
    pub fn new(app: AppHandle, cx: &mut Context<Self>) -> Self {
        let cfg = app.snapshot();
        // 用弱引用回到自己，不依赖全局单例：窗口关闭时清掉对应句柄
        let weak = cx.entity().downgrade();
        let on_window_closed = cx.on_window_closed(move |cx, window_id| {
            let _ = weak.update(cx, |model, cx| {
                model.forget_window(window_id);
                cx.notify();
            });
        });
        Self {
            app,
            cfg,
            windows: [None; 8],
            update_view: None,
            _on_window_closed: on_window_closed,
        }
    }

    pub(crate) fn handle(&self, kind: WindowKind) -> Option<AnyWindowHandle> {
        self.windows[kind as usize]
    }

    pub(crate) fn set_handle(&mut self, kind: WindowKind, handle: Option<AnyWindowHandle>) {
        self.windows[kind as usize] = handle;
    }

    /// 窗口关闭时清除句柄（TitleBar 关闭按钮 / 系统关闭 / 窗口自行 remove）。
    fn forget_window(&mut self, window_id: WindowId) {
        let is = |handle: &Option<AnyWindowHandle>| {
            handle
                .as_ref()
                .is_some_and(|handle| handle.window_id() == window_id)
        };
        if is(&self.windows[WindowKind::Update as usize]) {
            self.update_view = None;
        }
        for handle in &mut self.windows {
            if is(handle) {
                *handle = None;
            }
        }
    }
}

static APP_MODEL: OnceLock<Entity<AppModel>> = OnceLock::new();

pub fn model() -> Entity<AppModel> {
    APP_MODEL.get().expect("bridge not initialized").clone()
}

/// 在 GPUI 启动闭包中调用：建立通道、实体与事件泵。
///
/// `startup_error`：控制器启动服务时的错误。那时还没有事件订阅者，走事件会丢失，
/// 由这里补展示。
pub fn init(
    cx: &mut App,
    app: AppHandle,
    startup_error: Option<ss_core::controller::AppError>,
    initial_open_url: Option<String>,
) {
    // 组件库的全局状态（主题、输入法、各类注册），必须先于任何 component 的调用
    gpui_kit::init(cx);
    // 托盘应用：关掉所有窗口也不退出，只在托盘菜单"退出"时调用 cx.quit()
    cx.set_quit_mode(QuitMode::Explicit);

    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiCommand>();
    let _ = UI_TX.set(ui_tx);

    let setup_needed = needs_setup_window(&app.snapshot());
    let entity = cx.new(|cx| AppModel::new(app.clone(), cx));
    let _ = APP_MODEL.set(entity);

    // 控制器事件泵
    let mut events = app.subscribe();
    cx.spawn(async move |cx: &mut AsyncApp| {
        loop {
            match events.recv().await {
                Ok(event) => {
                    if handle_event(event, cx).await {
                        return;
                    }
                }
                Err(RecvError::Lagged(n)) => tracing::warn!("skipped {n} controller events"),
                Err(RecvError::Closed) => return,
            }
        }
    })
    .detach();

    // UI 命令泵（托盘 → 主线程）
    cx.spawn(async move |cx: &mut AsyncApp| {
        while let Some(cmd) = ui_rx.recv().await {
            cx.update(|cx| match cmd {
                UiCommand::OpenConfigWindow => {
                    open_from_tray(cx, WindowKind::Config, open_config_window);
                }
                UiCommand::OpenLogWindow => {
                    open_from_tray(cx, WindowKind::Log, open_log_window);
                }
                UiCommand::ImportFromClipboard => import_from_clipboard(cx),
                UiCommand::ImportText { text, confirm } => import_text(cx, text, confirm),
                UiCommand::ShowError(message) => show_error(cx, message),
                UiCommand::CopyPacUrl => copy_pac_url(cx),
                UiCommand::EditOnlinePacUrl { enable_after } => {
                    edit_online_pac_url(cx, enable_after)
                }
                UiCommand::OpenOnlineConfigWindow => {
                    open_from_tray(cx, WindowKind::OnlineConfig, open_online_config_window);
                }
                UiCommand::OpenForwardProxyWindow => {
                    open_from_tray(cx, WindowKind::ForwardProxy, open_forward_proxy_window);
                }
                UiCommand::OpenHotkeyWindow => {
                    open_from_tray(cx, WindowKind::Hotkey, open_hotkey_window);
                }
                UiCommand::OpenShareWindow => {
                    open_from_tray(cx, WindowKind::Share, open_share_window);
                }
                UiCommand::ScanQrCodeFromScreen => scan_qrcode_from_screen(cx),
                UiCommand::OpenAboutWindow => {
                    open_from_tray(cx, WindowKind::About, open_about_window);
                }
            });
        }
    })
    .detach();

    // 首次运行、或当前服务器尚未配置时自动打开配置窗口：
    // 没有服务器程序无从工作，那正是要去的地方（对应 MenuViewController 构造函数的 firstRun）
    if setup_needed {
        open_config_window(cx);
    }
    if let Some(error) = startup_error {
        show_error(cx, i18n::error_message(&error));
    }
    if let Some(url) = initial_open_url {
        send(UiCommand::ImportText {
            text: url,
            confirm: true,
        });
    }

    // 冒烟测试用：先制造一次配置变化（事件 → 托盘刷新），到点后走与托盘"退出"
    // 相同的清理路径退出
    if let Some(seconds) = exit_after_seconds() {
        let app = model().read(cx).app.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let prefs = app.snapshot().logViewer;
            app.send(Command::SaveLogViewerConfig(prefs));
            cx.background_executor()
                .timer(std::time::Duration::from_secs(seconds))
                .await;
            app.send(Command::Quit);
        })
        .detach();
    }
}

/// `SS_RUST_EXIT_AFTER=<秒>`：未设置或无法解析时为 None。
fn exit_after_seconds() -> Option<u64> {
    std::env::var("SS_RUST_EXIT_AFTER")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|seconds| *seconds > 0)
}

/// 返回 true 表示收到 QuitReady。
async fn handle_event(event: Event, cx: &mut AsyncApp) -> bool {
    match event {
        Event::ConfigChanged(cfg) => {
            cx.update(|cx| {
                model().update(cx, |model, cx| {
                    model.cfg = *cfg;
                    cx.notify();
                });
                crate::tray::poke();
            });
        }
        Event::ServersImported { count, legacy } => {
            cx.update(|cx| import_result(cx, count, legacy));
        }
        Event::OnlineConfigUpdated { url: _, result, quiet } => {
            cx.update(|cx| online_config_updated(cx, result, quiet));
        }
        Event::OnlineConfigUpdateAllDone { failed, quiet } => {
            cx.update(|cx| online_config_update_all_done(cx, failed, quiet));
        }
        Event::UpdateChecked { result, quiet } => {
            cx.update(|cx| handle_update_checked(cx, result, quiet));
        }
        Event::UpdateDownloadFinished { result } => {
            cx.update(|cx| handle_update_download_finished(cx, result));
        }
        Event::Errored(error) => {
            cx.update(|cx| show_error(cx, i18n::error_message(&error)));
        }
        Event::QuitReady => {
            QUIT_READY.store(true, Ordering::SeqCst);
            cx.update(|cx| {
                save_log_window_geometry_on_quit(&model(), cx);
                cx.quit();
            });
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 窗口管理（单例：已打开则前置）
// ---------------------------------------------------------------------------

pub(crate) fn open_config_window(cx: &mut App) -> Option<AnyWindowHandle> {
    open_window(
        cx,
        WindowKind::Config,
        config_window_options(),
        |app, model, window, cx| cx.new(|cx| ConfigWindow::new(app, model, window, cx)),
    )
}

pub(crate) fn open_forward_proxy_window(cx: &mut App) -> Option<AnyWindowHandle> {
    open_window(
        cx,
        WindowKind::ForwardProxy,
        forward_proxy_window_options(),
        |app, model, window, cx| {
            cx.new(|cx| ForwardProxyWindow::new(app, model, window, cx))
        },
    )
}

pub(crate) fn open_hotkey_window(cx: &mut App) -> Option<AnyWindowHandle> {
    open_window(
        cx,
        WindowKind::Hotkey,
        hotkey_window_options(),
        |app, _, window, cx| cx.new(|cx| HotkeyWindow::new(app, window, cx)),
    )
}

pub(crate) fn open_share_window(cx: &mut App) -> Option<AnyWindowHandle> {
    open_window(
        cx,
        WindowKind::Share,
        share_window_options(),
        |app, model, window, cx| cx.new(|cx| ShareWindow::new(app, model, window, cx)),
    )
}

pub(crate) fn open_update_window(cx: &mut App, release: Release) -> Option<AnyWindowHandle> {
    let model = model();
    if let Some(old_handle) = model.read(cx).handle(WindowKind::Update) {
        let _ = old_handle.update(cx, |_, window, _| window.remove_window());
    }
    let app = model.read(cx).app.clone();
    match gpui_kit::open_window(update_window_options(), cx, |window, cx| {
        cx.new(|cx| UpdateWindow::new(app, release, window, cx))
    }) {
        Ok((handle, view)) => {
            model.update(cx, |model, cx| {
                model.set_handle(WindowKind::Update, Some(handle));
                model.update_view = Some(view);
                cx.notify();
            });
            Some(handle)
        }
        Err(e) => {
            tracing::error!("failed to open update window: {e}");
            None
        }
    }
}

pub(crate) fn open_online_config_window(cx: &mut App) -> Option<AnyWindowHandle> {
    open_window(
        cx,
        WindowKind::OnlineConfig,
        online_config_window_options(),
        |app, model, window, cx| {
            cx.new(|cx| OnlineConfigWindow::new(app, model, window, cx))
        },
    )
}

fn open_log_window(cx: &mut App) -> Option<AnyWindowHandle> {
    // 恢复上次保存的日志窗口几何；显示器可见区域交给 sanitize 做位置校验。
    // 从未保存过（宽或高为 0）时与历史默认几何完全一致。
    let prefs = model().read(cx).app.snapshot().logViewer;
    let displays: Vec<Bounds<Pixels>> = cx
        .displays()
        .iter()
        .map(|display| display.visible_bounds())
        .collect();
    open_window(
        cx,
        WindowKind::Log,
        log_window_options(&prefs, &displays),
        |app, _, window, cx| cx.new(|cx| LogWindow::new(app, window, cx)),
    )
}

pub(crate) fn open_about_window(cx: &mut App) -> Option<AnyWindowHandle> {
    open_window(
        cx,
        WindowKind::About,
        about_window_options(),
        |_, _, window, cx| cx.new(|cx| AboutWindow::new(window, cx)),
    )
}

fn open_window<V: Render>(
    cx: &mut App,
    kind: WindowKind,
    options: WindowOptions,
    build: impl FnOnce(AppHandle, Entity<AppModel>, &mut Window, &mut App) -> Entity<V>,
) -> Option<AnyWindowHandle> {
    let model = model();
    if let Some(handle) = model.read(cx).handle(kind) {
        if handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            return Some(handle);
        }
    }

    let app = model.read(cx).app.clone();
    // 日志窗口关窗前要经关窗回调保存几何：clone 一份句柄给它（回调要求 'static）
    let close_app = app.clone();
    match gpui_kit::open_window(options, cx, |window, cx| build(app, model.clone(), window, cx)) {
        Ok((handle, _)) => {
            // 拦截系统关窗请求：回调恒为「标记移除并返回 false」，让平台窗口对象
            // 在原生窗口销毁前由 gpui 的移除路径（下一帧）释放，不放行默认销毁。
            // 唯一注册点：八个窗口的关窗行为必须一致，退出路径不走这里。
            let _ = handle.update(cx, |_, window, cx| {
                // move：回调要求 'static，close_app 必须按值捕获
                window.on_window_should_close(cx, move |window, _cx| {
                    // 日志窗口关闭前保存当前几何与最大化状态（对应 C#
                    // LogForm_FormClosing），必须在 remove_window() 之前；其他窗口不受影响
                    if kind == WindowKind::Log {
                        save_log_window_geometry(&close_app, window);
                    }
                    window.remove_window();
                    false
                })
            });
            model.update(cx, |model, cx| {
                model.set_handle(kind, Some(handle));
                cx.notify();
            });
            Some(handle)
        }
        Err(e) => {
            tracing::error!("failed to open window: {e}");
            None
        }
    }
}

/// 托盘 / 热键发来的「打开 xx」命令：新开的窗口要前置（Windows 不保证新显示的
/// 窗口成为前台，它可能被压在已开着的窗口后面）；已开着的窗口由 [`open_window`]
/// 前置。程序自己的流程开窗不切前台，所以只在这里做。
fn open_from_tray(
    cx: &mut App,
    kind: WindowKind,
    open: fn(&mut App) -> Option<AnyWindowHandle>,
) -> Option<AnyWindowHandle> {
    let opened = model().read(cx).handle(kind);
    let handle = open(cx);
    // 只有新开的窗口（返回的句柄和原先登记的不同）才前置，已开着的上面已经前置过
    if let Some(new) = handle.filter(|handle| Some(*handle) != opened) {
        let _ = new.update(cx, |_, window, _| window.activate_window());
    }
    handle
}

/// 日志窗口关闭时读取当前几何与最大化状态，合并进当前配置后经
/// `Command::SaveLogViewerConfig` 持久化（对应 C# `LogForm_FormClosing`）。
/// 最大化时 `WindowBounds::Maximized` 携带的即还原后的非最大化几何
/// （Windows 实现取自 `GetWindowPlacement` 的 `rcNormalPosition`）。
fn save_log_window_geometry(app: &AppHandle, window: &Window) {
    let mut prefs = app.snapshot().logViewer;
    let bounds = window.window_bounds().get_bounds();
    prefs.left = bounds.origin.x.as_f32() as i32;
    prefs.top = bounds.origin.y.as_f32() as i32;
    prefs.width = bounds.size.width.as_f32();
    prefs.height = bounds.size.height.as_f32();
    prefs.maximized = window.is_maximized();
    app.send(Command::SaveLogViewerConfig(prefs));
}

/// 应用退出（`Event::QuitReady`）前日志窗口若还开着，补存一次几何：
/// 托盘「退出」不经过关窗回调，不补存则「开着日志窗口退出」永远记不住
/// 位置。与关窗回调共用 [`save_log_window_geometry`]，其他窗口不受影响；
/// 窗口已被手动关闭时句柄升级失败，静默跳过。
/// model 由调用方传入（生产传全局 [`model`]，无头测试传局部 AppModel）。
pub(crate) fn save_log_window_geometry_on_quit(model: &Entity<AppModel>, cx: &mut App) {
    let app = model.read(cx).app.clone();
    if let Some(handle) = model.read(cx).handle(WindowKind::Log) {
        let _ = handle.update(cx, |_, window, _| save_log_window_geometry(&app, window));
    }
}

// ---------------------------------------------------------------------------
// 面向用户的提示
// ---------------------------------------------------------------------------

/// 对应 C# 的 MessageBox / BalloonTip：对话框需要一个窗口承载，没有窗口时打开日志窗口。
fn show_dialog(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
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

/// 启动时是否自动打开配置窗口：首次运行，或当前服务器还没有填地址。
pub(crate) fn needs_setup_window(cfg: &GuiConfig) -> bool {
    cfg.firstRun
        || cfg
            .current_server()
            .is_none_or(|server| server.is_unconfigured())
}

/// 需要用户处理的错误：有窗口开着就在其中提示，否则打开配置窗口。
///
/// 端口被占、保存失败这类问题都要回到配置窗口处理，所以由它充当错误的宿主；
/// 日志窗口只在它已经开着时借用，不会为了弹一个错误而无故出现。
fn show_error(cx: &mut App, message: impl Into<SharedString>) {
    let model = model();
    let existing = model
        .read(cx)
        .handle(WindowKind::Config)
        .or_else(|| model.read(cx).handle(WindowKind::Log));
    let handle = existing.or_else(|| open_config_window(cx));
    if let Some(handle) = handle {
        let message = message.into();
        let _ = handle.update(cx, |_, window, cx| {
            show_dialog(window, cx, t!("dialog.error_title"), message)
        });
    }
}

/// 单个订阅来源更新结束：刷新"在线配置"窗口；`quiet`（自动更新 / 全部更新里的逐条）只刷新不提示。
fn online_config_updated(cx: &mut App, result: Result<usize, OnlineConfigError>, quiet: bool) {
    refresh_online_config_window(cx);
    if quiet {
        return;
    }
    let note = match result {
        Ok(_) => Notification::info(t!("online.update_success").to_string()),
        Err(error) => Notification::error(format!(
            "{}",
            t!(
                "online.update_failure",
                message = i18n::online_config_error_message(&error, &rust_i18n::locale())
            )
        )),
    };
    notify_online_config_window(cx, note);
}

/// 全部来源更新结束（对应 C# 的 sip008UpdateAllSuccess / sip008UpdateAllFailure）；
/// 启动后的自动更新是 quiet 的，只记日志。
fn online_config_update_all_done(cx: &mut App, failed: Vec<String>, quiet: bool) {
    refresh_online_config_window(cx);
    if quiet {
        return;
    }
    let note = if failed.is_empty() {
        Notification::info(t!("online.update_all_success").to_string())
    } else {
        Notification::error(t!("online.update_all_failure", urls = failed.join("\n")).to_string())
    };
    notify_online_config_window(cx, note);
}

fn handle_update_checked(
    cx: &mut App,
    result: Result<UpdateCheck, UpdateCheckError>,
    quiet: bool,
) {
    match result {
        Ok(UpdateCheck::Available(release)) => {
            open_update_window(cx, *release);
        }
        Ok(UpdateCheck::UpToDate) => {
            if !quiet {
                if let Some(handle) = open_config_window(cx) {
                    let _ = handle.update(cx, |_, window, cx| {
                        show_dialog(window, cx, t!("update.title"), t!("update.up_to_date"));
                    });
                }
            }
        }
        Err(err) => {
            if !quiet {
                show_error(cx, i18n::update_check_error_message(&err));
            }
        }
    }
}

fn handle_update_download_finished(
    cx: &mut App,
    result: Result<std::path::PathBuf, UpdateDownloadError>,
) {
    let model = model();
    match result {
        Ok(path) => {
            if let Some(handle) = model.read(cx).handle(WindowKind::Update) {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            reveal_in_explorer(&path);
        }
        Err(err) => {
            if let Some(view) = model.read(cx).update_view.clone() {
                view.update(cx, |win, cx| win.set_downloading(false, cx));
            }
            show_error(cx, i18n::update_download_error_message(&err));
        }
    }
}

/// 让"在线配置"窗口重新渲染（来源状态变了）。
fn refresh_online_config_window(cx: &mut App) {
    if let Some(handle) = model().read(cx).handle(WindowKind::OnlineConfig) {
        let _ = handle.update(cx, |_, window, _| window.refresh());
    }
}

/// 提示优先显示在"在线配置"窗口里；它没开着就退回配置窗口（用户从托盘点"更新"时可能如此）。
fn notify_online_config_window(cx: &mut App, note: Notification) {
    let model = model();
    let handle = model
        .read(cx)
        .handle(WindowKind::OnlineConfig)
        .or_else(|| model.read(cx).handle(WindowKind::Config));
    if let Some(handle) = handle {
        let _ = handle.update(cx, |_, window, cx| window.push_notification(note, cx));
    }
}

/// 导入完成后打开配置窗口并反馈结果（对应 ImportURLItem_Click）。
fn import_result(cx: &mut App, count: usize, legacy: usize) {
    let handle = open_config_window(cx);
    let Some(handle) = handle else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        if count == 0 {
            show_dialog(
                window,
                cx,
                t!("dialog.import_title"),
                t!("dialog.import_failed"),
            );
            return;
        }
        let mut text = t!("dialog.imported", count = count).to_string();
        if legacy > 0 {
            text.push_str(&t!("dialog.imported_legacy_suffix", count = legacy));
        }
        window.push_notification(Notification::info(text), cx);
    });
}

fn import_from_clipboard(cx: &mut App) {
    let text = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .filter(|text| !text.trim().is_empty());
    let Some(text) = text else {
        if let Some(handle) = open_config_window(cx) {
            let _ = handle.update(cx, |_, window, cx| {
                show_dialog(
                    window,
                    cx,
                    t!("dialog.import_title"),
                    t!("dialog.clipboard_empty"),
                )
            });
        }
        return;
    };
    import_text(cx, text, false);
}

fn import_text(cx: &mut App, text: String, confirm: bool) {
    if text.trim().is_empty() {
        tracing::warn!("ignoring empty import text");
        return;
    }
    let app = model().read(cx).app.clone();
    if !confirm {
        app.send(Command::ImportServersFromText(text));
        return;
    }
    if let Some(handle) = open_config_window(cx) {
        let _ = handle.update(cx, |_, window, cx| {
            show_import_confirm_dialog(window, cx, app, text);
        });
    }
}

/// 在后台线程抓取全屏二维码，识别后回到主线程打开配置窗口并分发结果。
fn scan_qrcode_from_screen(cx: &mut App) {
    let app = model().read(cx).app.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = cx
            .background_executor()
            .spawn(async { crate::screen_capture::scan_all_monitors_for_qr() })
            .await;
        cx.update(|cx| {
            if let Some(handle) = open_config_window(cx) {
                let _ = handle.update(cx, |_, window, cx| {
                    handle_scanned_qr_result_in_window(window, cx, app.clone(), result);
                });
            }
        });
    })
    .detach();
}

/// 扫屏结果安全分发（生产路径与无头 UI 测试共用）。
pub(crate) fn handle_scanned_qr_result_in_window(
    window: &mut Window,
    cx: &mut App,
    app: AppHandle,
    result: Option<String>,
) {
    let Some(raw) = result else {
        show_dialog(
            window,
            cx,
            t!("dialog.qr_scan_title"),
            t!("dialog.qr_not_found"),
        );
        return;
    };

    match ss_core::qrcode::classify_qr_payload(&raw) {
        QrPayloadKind::HttpUrl(url) => {
            window.open_alert_dialog(cx, move |alert, _, _| {
                let url_for_ok = url.clone();
                alert
                    .confirm()
                    .title(t!("dialog.qr_open_url_title").to_string())
                    .description(t!("dialog.qr_open_url_confirm", url = &url).to_string())
                    .ok_text(t!("dialog.ok").to_string())
                    .cancel_text(t!("dialog.cancel").to_string())
                    .on_ok(move |_, _, _| {
                        open_http_url(&url_for_ok);
                        true
                    })
            });
        }
        QrPayloadKind::ShadowsocksUrl(text) => {
            // 用户主动扫屏动作：免二次确认直接导入，导入结果走现有 Event::ServersImported
            app.send(Command::ImportServersFromText(text));
        }
        QrPayloadKind::Invalid(content) => {
            show_dialog(
                window,
                cx,
                t!("dialog.qr_scan_title"),
                t!("dialog.qr_invalid", content = &content),
            );
        }
    }
}

/// 仅安全打开已确认的 `http://` / `https://` URL（直接调用 `ShellExecuteW`，绝不走 `cmd /c start`）。
pub(crate) fn open_http_url(url: &str) {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) || trimmed.contains('\0') {
        tracing::warn!("refusing to open non-http(s) URL");
        return;
    }
    #[cfg(windows)]
    {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let op: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = trimmed.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: op 与 target 均以 NUL 结尾且在调用期间存活；仅传入已校验的 http(s) URL。
        let res = unsafe {
            ShellExecuteW(
                null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        if (res as isize) <= 32 {
            tracing::warn!("ShellExecuteW failed with code {}", res as isize);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = trimmed;
    }
}

/// 在指定窗口上弹出"从 URL 导入服务器"确认框（生产路径与无头 UI 测试共用）。
pub(crate) fn show_import_confirm_dialog(
    window: &mut Window,
    cx: &mut App,
    app: AppHandle,
    text: String,
) {
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return;
    }
    let text_for_ok = text;
    window.open_alert_dialog(cx, move |alert, _, _| {
        let app = app.clone();
        let text_for_ok = text_for_ok.clone();
        alert
            .confirm()
            .title(t!("dialog.import_url_title").to_string())
            .description(t!("dialog.import_url_confirm", url = trimmed).to_string())
            .ok_text(t!("dialog.ok").to_string())
            .cancel_text(t!("dialog.cancel").to_string())
            .on_ok(move |_, _, _| {
                app.send(Command::ImportServersFromText(text_for_ok.clone()));
                true
            })
    });
}

fn copy_pac_url(cx: &mut App) {
    let model = model();
    let url = model.read(cx).app.pac_url();
    if url.is_empty() {
        show_error(cx, t!("dialog.no_pac_url"));
        return;
    }
    cx.write_to_clipboard(ClipboardItem::new_string(url));
    // 有窗口开着就提示一下，没有则不为了提示而开窗
    let open = model
        .read(cx)
        .handle(WindowKind::Config)
        .or_else(|| model.read(cx).handle(WindowKind::Log));
    if let Some(handle) = open {
        let _ = handle.update(cx, |_, window, cx| {
            window.push_notification(Notification::info(t!("dialog.pac_url_copied").to_string()), cx)
        });
    }
}

/// 在线 PAC 地址输入框的控件 id（无头测试用）。
pub const PAC_URL_INPUT_ID: &str = "pac-url-input";

/// "编辑在线 PAC 网址"（对应 C# `UpdateOnlinePACURLItem_Click` 的 InputBox）。
/// 地址不合法时对话框保持打开并提示；保存后若 `enable_after` 则切换到在线 PAC。
fn edit_online_pac_url(cx: &mut App, enable_after: bool) {
    let model = model();
    let existing = model
        .read(cx)
        .handle(WindowKind::Config)
        .or_else(|| model.read(cx).handle(WindowKind::Log));
    let Some(handle) = existing.or_else(|| open_config_window(cx)) else {
        return;
    };
    let app = model.read(cx).app.clone();
    edit_online_pac_url_in(handle, cx, &app, enable_after);
}

/// [`edit_online_pac_url`] 的主体，窗口与控制器由调用方给出（无头测试直接调它）。
pub(crate) fn edit_online_pac_url_in(
    handle: AnyWindowHandle,
    cx: &mut App,
    app: &AppHandle,
    enable_after: bool,
) {
    let app = app.clone();
    let current = app.snapshot().pacUrl;
    let _ = handle.update(cx, |_, window, cx| {
        prompt(
            window,
            cx,
            PAC_URL_INPUT_ID,
            t!("dialog.pac_url_title"),
            t!("dialog.pac_url_hint"),
            &current,
            move |value, _, _| {
                match ss_core::net::validate_http_url(value) {
                    Ok(url) => {
                        app.send(Command::SetPacUrl(url));
                        if enable_after {
                            app.send(Command::SetUseOnlinePac(true));
                        }
                        Ok(())
                    }
                    Err(_) => Err(t!("dialog.pac_url_invalid").to_string().into()),
                }
            },
        );
    });
}

/// 带一个输入框的对话框（对应 C# 的 `Interaction.InputBox`）。
/// `on_submit` 返回 `Err` 时对话框保持打开并提示原因；回车即确认（输入框把回车传播给对话框）。
fn prompt(
    window: &mut Window,
    cx: &mut App,
    input_id: &'static str,
    title: impl Into<SharedString>,
    hint: impl Into<SharedString>,
    initial: &str,
    on_submit: impl Fn(&str, &mut Window, &mut App) -> Result<(), SharedString> + 'static,
) {
    use gpui_kit::component::input::{Input, InputState};

    // 输入框是持久实体，必须在打开对话框之前创建（builder 可能被多次调用）
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(initial.to_string())
            .clean_on_escape()
    });
    let field = input.clone();
    let initial_focus = Cell::new(true);
    let title = title.into();
    let hint = hint.into();
    // builder 是 Fn，可能被多次调用：回调只能按引用捕获
    let on_submit = std::rc::Rc::new(on_submit);
    window.open_alert_dialog(cx, move |alert, window, cx| {
        if initial_focus.replace(false) {
            input.focus_handle(cx).focus(window, cx);
        }
        let value = field.read(cx).value().to_string();
        let on_submit = on_submit.clone();
        alert
            .confirm()
            .title(title.clone())
            .description(
                v_flex()
                    .gap_2()
                    .child(hint.clone())
                    .child(Input::new(&field).id(input_id).w_full()),
            )
            .ok_text(t!("dialog.ok"))
            .cancel_text(t!("dialog.cancel"))
            .width(gpui_kit::px(420.))
            .on_ok(move |_, window, cx| match on_submit(&value, window, cx) {
                Ok(()) => true,
                Err(message) => {
                    window.push_notification(Notification::error(message.to_string()), cx);
                    false
                }
            })
    });
}

// ---------------------------------------------------------------------------
// 窗口选项
// ---------------------------------------------------------------------------

/// 在资源管理器中定位文件（对应 C# 的 `explorer.exe /select,<path>`）。
/// 只给路径加引号并原样传入，含空格的路径才不会被拆开。
pub fn reveal_in_explorer(path: &std::path::Path) {
    let mut command = std::process::Command::new("explorer.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.raw_arg(format!("/select,\"{}\"", path.display()));
    }
    #[cfg(not(windows))]
    command.arg(format!("/select,{}", path.display()));
    if let Err(e) = command.spawn() {
        tracing::warn!("failed to open explorer: {e}");
    }
}

/// 各窗口共用的窗口选项：标题、位置、初始尺寸、最小尺寸。
fn titled_window_options(
    title: String,
    origin: Point<Pixels>,
    size: Size<Pixels>,
    min_size: Size<Pixels>,
) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds { origin, size })),
        window_min_size: Some(min_size),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    }
}

pub fn config_window_options() -> WindowOptions {
    titled_window_options(
        t!("config.title").to_string(),
        point(px(180.), px(140.)),
        size(px(760.), px(800.)),
        size(px(760.), px(520.)),
    )
}

pub fn forward_proxy_window_options() -> WindowOptions {
    titled_window_options(
        t!("forward.title").to_string(),
        point(px(460.), px(220.)),
        size(px(520.), px(460.)),
        size(px(460.), px(360.)),
    )
}

pub fn online_config_window_options() -> WindowOptions {
    titled_window_options(
        t!("online.title").to_string(),
        point(px(420.), px(220.)),
        size(px(560.), px(440.)),
        size(px(480.), px(360.)),
    )
}

pub fn update_window_options() -> WindowOptions {
    titled_window_options(
        t!("update.title").to_string(),
        point(px(440.), px(220.)),
        size(px(540.), px(420.)),
        size(px(460.), px(340.)),
    )
}

/// 日志窗口默认位置与大小（从未保存过几何时使用，与历史行为一致）。
const LOG_WINDOW_DEFAULT_BOUNDS: Bounds<Pixels> = Bounds {
    origin: Point {
        x: px(320.),
        y: px(180.),
    },
    size: Size {
        width: px(860.),
        height: px(640.),
    },
};

/// 日志窗口最小尺寸（与历史 `window_min_size` 一致）。
const LOG_WINDOW_MIN_SIZE: Size<Pixels> = Size {
    width: px(600.),
    height: px(360.),
};

/// 日志窗口选项：保存过几何就恢复位置与大小，`maximized` 为真则以最大化打开；
/// 从未保存（宽或高为 0）时与历史行为完全一致。
pub fn log_window_options(prefs: &LogViewerConfig, displays: &[Bounds<Pixels>]) -> WindowOptions {
    let mut options = titled_window_options(
        t!("log.title").to_string(),
        LOG_WINDOW_DEFAULT_BOUNDS.origin,
        LOG_WINDOW_DEFAULT_BOUNDS.size,
        LOG_WINDOW_MIN_SIZE,
    );
    if let Some(bounds) = sanitize_window_bounds(prefs, displays) {
        options.window_bounds = Some(if prefs.maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        });
    }
    options
}

/// 校验保存的日志窗口几何（纯函数，显示器可见区域由调用方传入，便于单测）。
///
/// - 从未保存（宽或高为 0）→ `None`，调用方沿用默认几何；
/// - 位置：保存的矩形与任一显示器可见区域求交，可见部分宽和高都 ≥ 100px
///   才沿用保存位置，否则回默认位置；大小不受位置校验影响；
/// - 大小：夹在最小尺寸与显示器可见区域之间（多显示器取最大；没有显示器
///   信息时不设上限）。
pub fn sanitize_window_bounds(
    saved: &LogViewerConfig,
    displays: &[Bounds<Pixels>],
) -> Option<Bounds<Pixels>> {
    const MIN_VISIBLE: f32 = 100.0;

    if saved.width == 0.0 || saved.height == 0.0 {
        return None;
    }
    let saved_bounds = Bounds {
        origin: point(px(saved.left as f32), px(saved.top as f32)),
        size: size(px(saved.width), px(saved.height)),
    };
    let position_visible = displays.iter().any(|display| {
        let visible = saved_bounds.intersect(display);
        visible.size.width.as_f32() >= MIN_VISIBLE && visible.size.height.as_f32() >= MIN_VISIBLE
    });
    let origin = if position_visible {
        saved_bounds.origin
    } else {
        LOG_WINDOW_DEFAULT_BOUNDS.origin
    };
    let max_width = displays
        .iter()
        .map(|display| display.size.width.as_f32())
        .fold(0.0_f32, f32::max);
    let max_height = displays
        .iter()
        .map(|display| display.size.height.as_f32())
        .fold(0.0_f32, f32::max);
    let mut width = saved.width.max(LOG_WINDOW_MIN_SIZE.width.as_f32());
    let mut height = saved.height.max(LOG_WINDOW_MIN_SIZE.height.as_f32());
    if max_width > 0.0 {
        width = width.min(max_width.max(LOG_WINDOW_MIN_SIZE.width.as_f32()));
    }
    if max_height > 0.0 {
        height = height.min(max_height.max(LOG_WINDOW_MIN_SIZE.height.as_f32()));
    }
    Some(Bounds {
        origin,
        size: size(px(width), px(height)),
    })
}

pub fn hotkey_window_options() -> WindowOptions {
    titled_window_options(
        t!("hotkey.title").to_string(),
        point(px(340.), px(200.)),
        size(px(620.), px(420.)),
        size(px(540.), px(360.)),
    )
}

pub fn share_window_options() -> WindowOptions {
    titled_window_options(
        t!("share.title").to_string(),
        point(px(360.), px(200.)),
        size(px(660.), px(400.)),
        size(px(560.), px(360.)),
    )
}

pub fn about_window_options() -> WindowOptions {
    titled_window_options(
        t!("about.title").to_string(),
        point(px(460.), px(240.)),
        size(px(500.), px(380.)),
        size(px(440.), px(340.)),
    )
}

#[cfg(test)]
mod tests {
    // 不能 `use super::*`：bridge.rs 顶部的 `gpui_kit::*` 会把 GPUI 自己的
    // `#[test]` 宏带进作用域，与内置 `#[test]` 相互展开直至递归上限
    // （同 ui_tests.rs 顶部的说明）。
    use super::{
        log_window_options, sanitize_window_bounds, LOG_WINDOW_DEFAULT_BOUNDS,
        LOG_WINDOW_MIN_SIZE,
    };
    use gpui_kit::{point, px, size, Bounds, Pixels, WindowBounds};
    use ss_core::config::LogViewerConfig;

    fn display(origin_xy: (f32, f32), size_wh: (f32, f32)) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(origin_xy.0), px(origin_xy.1)),
            size: size(px(size_wh.0), px(size_wh.1)),
        }
    }

    fn saved(left: i32, top: i32, width: f32, height: f32) -> LogViewerConfig {
        LogViewerConfig {
            left,
            top,
            width,
            height,
            ..Default::default()
        }
    }

    fn rect_of(bounds: &Bounds<Pixels>) -> (f32, f32, f32, f32) {
        (
            bounds.origin.x.as_f32(),
            bounds.origin.y.as_f32(),
            bounds.size.width.as_f32(),
            bounds.size.height.as_f32(),
        )
    }

    /// 1920×1080 单显示器（原点在屏幕左上角）。
    fn one_display() -> Vec<Bounds<Pixels>> {
        vec![display((0., 0.), (1920., 1080.))]
    }

    #[test]
    fn saved_bounds_on_screen_are_kept() {
        let bounds = sanitize_window_bounds(&saved(100, 200, 800., 600.), &one_display())
            .expect("valid saved bounds");
        assert_eq!(rect_of(&bounds), (100., 200., 800., 600.));
    }

    #[test]
    fn offscreen_saved_bounds_fall_back_to_default_position_keep_size() {
        let bounds =
            sanitize_window_bounds(&saved(-5000, -3000, 800., 600.), &one_display())
                .expect("size still adopted");
        assert_eq!(rect_of(&bounds), (320., 180., 800., 600.));
    }

    #[test]
    fn barely_visible_saved_bounds_fall_back_to_default_position() {
        // x 方向只露出 40px（< 100px）：位置回默认，大小仍采用
        let bounds = sanitize_window_bounds(&saved(1880, 100, 800., 600.), &one_display())
            .expect("size still adopted");
        assert_eq!(rect_of(&bounds), (320., 180., 800., 600.));
    }

    #[test]
    fn saved_size_is_clamped_to_min_and_display() {
        // 过小 → 夹到最小尺寸；位置可见部分 100×100 ≥ 100px，位置保留
        let small = sanitize_window_bounds(&saved(100, 100, 100., 100.), &one_display())
            .expect("valid saved bounds");
        assert_eq!(rect_of(&small), (100., 100., 600., 360.));
        // 过大 → 夹到显示器可见区域
        let large = sanitize_window_bounds(&saved(0, 0, 5000., 3000.), &one_display())
            .expect("valid saved bounds");
        assert_eq!(rect_of(&large), (0., 0., 1920., 1080.));
    }

    #[test]
    fn never_saved_returns_none() {
        assert_eq!(sanitize_window_bounds(&saved(320, 180, 0., 0.), &one_display()), None);
        assert_eq!(sanitize_window_bounds(&LogViewerConfig::default(), &[]), None);
    }

    /// 从未保存时（默认配置 + 空显示器）与历史行为完全一致；保存过则以
    /// 保存值打开，maximized 时带 WindowBounds::Maximized。
    #[test]
    fn log_window_options_default_matches_legacy_and_saved_restores() {
        let legacy = log_window_options(&LogViewerConfig::default(), &[]);
        assert_eq!(
            legacy.window_bounds,
            Some(WindowBounds::Windowed(LOG_WINDOW_DEFAULT_BOUNDS))
        );
        assert_eq!(legacy.window_min_size, Some(LOG_WINDOW_MIN_SIZE));

        let restored = log_window_options(&saved(50, 60, 900., 700.), &one_display());
        assert_eq!(
            restored.window_bounds,
            Some(WindowBounds::Windowed(Bounds {
                origin: point(px(50.), px(60.)),
                size: size(px(900.), px(700.)),
            }))
        );

        let maximized = log_window_options(
            &LogViewerConfig {
                maximized: true,
                ..saved(50, 60, 900., 700.)
            },
            &one_display(),
        );
        assert!(matches!(maximized.window_bounds, Some(WindowBounds::Maximized(_))));
    }

    /// gpui 启动时从主模块加载资源 ID 为 1 的图标作为窗口类图标（任务栏、Alt+Tab 都取它），
    /// 缺失时回落成系统默认的空白图标；由 build.rs 负责把它嵌进本包的可执行文件。
    #[test]
    fn host_module_carries_the_window_class_icon() {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            LoadImageW, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED,
        };

        let module = unsafe { GetModuleHandleW(std::ptr::null()) };
        let icon = unsafe {
            LoadImageW(
                module,
                1 as _,
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE | LR_SHARED,
            )
        };
        assert!(!icon.is_null(), "icon resource #1 missing from the host module");
    }
}
