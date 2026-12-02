//! 程序入口（对应 C# `Program.cs`）：
//! 单实例 → 日志 → 配置 → tokio 运行时 → 控制器 → 托盘线程 → GPUI 主循环。
//!
//! 线程模型：
//! - 主线程：GPUI 事件循环（配置窗口、日志窗口）
//! - 托盘线程：Win32 消息泵 + tray-icon/muda
//! - tokio 线程池：引擎、PAC 服务、控制器
//!
//! 图形子系统程序：从资源管理器启动时不会带出控制台窗口（对应 C# 版的 WinExe）。
//! 因此本程序不用 `println!` / `eprintln!`——没有控制台时写入标准流可能失败并 panic，
//! 诊断信息一律走日志文件与日志窗口。

// 图形子系统：没有控制台窗口
#![windows_subsystem = "windows"]

mod bridge;
mod cli;
mod hotkey;
mod i18n;
mod screen_capture;
mod tray;
mod windows;

#[cfg(test)]
mod ui_tests;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rust_i18n::t;

use ss_core::controller::{Command, CoreController, Event};

// 文案表（编译期嵌入本 crate）。
rust_i18n::i18n!("locales", fallback = "en");

fn main() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        // SAFETY: 进程启动最早期设置 DPI 感知上下文；返回 0（已被 manifest/外部设定或旧系统不支持）安全忽略。
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    let dir = ss_core::working_dir();
    let exe = std::env::current_exe().unwrap_or_default();

    // 语言要先于一切用户可见文案确定：托盘菜单、对话框都从它取文案
    let saved_version = ss_core::config::saved_version_on_disk(&dir);
    let cfg = ss_core::config::GuiConfig::load(&dir);
    let language = i18n::init(&cfg.language);
    let cli_args = cli::parse_args(std::env::args().skip(1));
    let pipe_name = ss_core::ipc::pipe_name(&exe);

    // 单实例：守卫必须存活到进程结束——它一被 drop 互斥就随之释放
    // （此时日志还没初始化，检测失败的提示留到之后再用日志记下）
    let mut instance_check_error = None;
    let _instance = match ss_core::startup::acquire_single_instance(&exe) {
        Ok(Some(instance)) => Some(instance),
        Ok(None) => {
            if let Some(url) = cli_args.open_url {
                // 第二实例携带 --open-url：转发给首实例后静默退出，不弹"已在运行"提示
                let _ = ss_core::ipc::send_open_url_blocking(
                    &pipe_name,
                    &url,
                    ss_core::ipc::CLIENT_TIMEOUT,
                );
            } else {
                show_message(
                    &t!("dialog.already_running_title"),
                    &t!("dialog.already_running_body"),
                );
            }
            return;
        }
        // 检测失败时放行：宁可多开也不误杀
        Err(e) => {
            instance_check_error = Some(e);
            None
        }
    };

    let log_buffer = ss_core::logging::init(&dir, cfg.isVerboseLogging);
    tracing::info!("{} starting in {}", ss_core::APP_VERSION, dir.display());
    language.log();
    if let Some(e) = instance_check_error {
        tracing::warn!("single instance check failed: {e}");
    }
    if let Some(saved) = saved_version.as_deref() {
        let _ = ss_core::update::migrate_pac_on_version_change(&dir, &cfg, saved);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to create tokio runtime");
    let (app, startup_error) = runtime.block_on(CoreController::start(dir, cfg, log_buffer));

    let tray_thread = tray::spawn(app.clone());
    let cleanup_app = app.clone();
    let initial_open_url = cli_args.open_url;
    let rt_handle = runtime.handle().clone();
    let ipc_guard: Arc<Mutex<Option<ss_core::ipc::IpcServerGuard>>> = Arc::new(Mutex::new(None));
    let ipc_guard_for_run = ipc_guard.clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            let startup_hotkey = app.snapshot().hotkey.clone();
            bridge::init(cx, app, startup_error, initial_open_url);
            if startup_hotkey.RegHotkeysAtStartup {
                let report = hotkey::apply_hotkeys(&startup_hotkey, true);
                if !hotkey::report_all_ok(&report) {
                    bridge::send(bridge::UiCommand::ShowError(
                        t!("error.register_hotkey_failed").to_string(),
                    ));
                }
            }
            let _enter = rt_handle.enter();
            match ss_core::ipc::spawn_server(pipe_name, |url| {
                bridge::send(bridge::UiCommand::ImportText {
                    text: url,
                    confirm: true,
                });
            }) {
                Ok(guard) => {
                    *ipc_guard_for_run
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(guard);
                }
                Err(e) => {
                    tracing::warn!("failed to start IPC server: {e:#}");
                }
            }
        });

    // GPUI 主循环已退出：停止 IPC 监听并拆掉托盘图标
    let taken_guard = ipc_guard
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(mut guard) = taken_guard {
        guard.shutdown();
    }
    tray::quit(tray_thread);

    // 正常退出走 托盘"退出" → Quit → QuitReady → cx.quit()，控制器此时已清理完毕。
    // 若 GPUI 因其他原因结束，补做退出清理（恢复系统代理、停引擎、杀插件）。
    if !bridge::quit_ready() {
        tracing::warn!("app exited without controller shutdown, cleaning up");
        let mut events = cleanup_app.subscribe();
        cleanup_app.send(Command::Quit);
        runtime.block_on(async {
            let deadline = Duration::from_secs(3);
            let _ = tokio::time::timeout(deadline, async {
                loop {
                    match events.recv().await {
                        Ok(Event::QuitReady) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            })
            .await;
        });
    }
    runtime.shutdown_timeout(Duration::from_secs(2));
    tracing::info!("bye");
}

/// 原生消息框（无需 GPUI，可在单实例检测失败时直接使用）。
fn show_message(title: &str, text: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONINFORMATION, MB_OK, MessageBoxW,
        };
        let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();        // SAFETY: 两个缓冲区均以 NUL 结尾且在调用期间存活。
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("{title}: {text}");
    }
}
