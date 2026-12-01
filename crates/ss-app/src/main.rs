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
mod i18n;
mod tray;
mod windows;

#[cfg(test)]
mod ui_tests;

use std::time::Duration;

use rust_i18n::t;

use ss_core::controller::{Command, CoreController, Event};

// 文案表（编译期嵌入本 crate）。
rust_i18n::i18n!("locales", fallback = "en");

fn main() {
    let dir = ss_core::working_dir();
    let exe = std::env::current_exe().unwrap_or_default();

    // 语言要先于一切用户可见文案确定：托盘菜单、对话框都从它取文案
    let cfg = ss_core::config::GuiConfig::load(&dir);
    let language = i18n::init(&cfg.language);

    // 单实例：守卫必须存活到进程结束——它一被 drop 互斥就随之释放
    // （此时日志还没初始化，检测失败的提示留到之后再用日志记下）
    let mut instance_check_error = None;
    let _instance = match ss_core::startup::acquire_single_instance(&exe) {
        Ok(Some(instance)) => Some(instance),
        Ok(None) => {
            show_message(
                &t!("dialog.already_running_title"),
                &t!("dialog.already_running_body"),
            );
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

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to create tokio runtime");
    let (app, startup_error) = runtime.block_on(CoreController::start(dir, cfg, log_buffer));

    let tray_thread = tray::spawn(app.clone());
    let cleanup_app = app.clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| bridge::init(cx, app, startup_error));

    // GPUI 主循环已退出：拆掉托盘图标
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
