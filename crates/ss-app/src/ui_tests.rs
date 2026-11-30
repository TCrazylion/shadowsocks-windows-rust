//! 无头 UI 测试：在不可见的测试窗口里渲染真实的配置窗口 / 日志窗口，
//! 模拟点击与输入，断言界面状态以及经由控制器落盘的结果。
//!
//! 这些测试不创建任何可见窗口，也不改动系统代理（配置始终为未启用）。
//!
//! 注意：实体发出的事件在整个 update 结束时才派发，所以"操作"与"断言"要放在
//! 不同的 `update_window` 调用里。

// 不能 `use gpui_kit::*`——test-support 特性下它会把 GPUI 自己的 `#[test]`
// 宏带进作用域，与内置 `#[test]` 相互展开直至递归上限。
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::test::{TestAppContextExt, TestWindowExt};
use gpui_kit::{AnyWindowHandle, Entity, TestAppContext};

use ss_core::config::GuiConfig;
use ss_core::controller::{AppHandle, CoreController};

use crate::bridge::AppModel;
use crate::windows::{config_window::ConfigWindow, log_window::LogWindow};

fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// 起一个真实的控制器。服务器为空，引擎启动失败属预期；系统代理保持未启用。
fn start_controller(dir: &Path) -> (tokio::runtime::Runtime, AppHandle) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let cfg = GuiConfig {
        firstRun: false,
        localPort: free_port(),
        pacPort: free_port(),
        ..Default::default()
    };
    let buffer = ss_core::logging::init(dir, false);
    let (app, _startup_error) =
        runtime.block_on(CoreController::start(dir.to_path_buf(), cfg, buffer));
    (runtime, app)
}

/// 等控制器处理完命令（它在 tokio 线程池上异步处理）。
fn wait_until(done: impl Fn() -> bool) {
    for _ in 0..300 {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("controller did not process the command in time");
}

fn open_config_window(
    cx: &mut TestAppContext,
    app: &AppHandle,
) -> (AnyWindowHandle, Entity<ConfigWindow>) {
    let app = app.clone();
    cx.update(|cx| {
        let model = cx.new(|cx| AppModel::new(app.clone(), cx));
        gpui_kit::open_window(
            crate::bridge::config_window_options(),
            cx,
            |window, cx| cx.new(|cx| ConfigWindow::new(app.clone(), model, window, cx)),
        )
        .expect("open config window")
    })
}

#[gpui_kit::test]
fn config_window_applies_edits_through_the_controller(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, view) = open_config_window(cx, &app);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // 初始：列表只有一台未配置的服务器，"应用"不可用
        assert!(window.try_find(("server-row", 0usize)).is_some(), "one server row");
        assert!(window.try_find(("server-row", 1usize)).is_none(), "no second row");
        assert_eq!(window.find("apply").disabled(), Some(true));

        window.click("input-server", cx);
        window.input("127.0.0.1", cx);
        window.click("input-password", cx);
        window.input("secret", cx);
        window.click("input-remarks", cx);
        window.input("loopback", cx);
    })
    .unwrap();

    // 输入让表单变为"未保存"，"应用"随之可用
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).is_dirty());
        assert_eq!(window.find("input-server").value(), Some("127.0.0.1"));
        assert_eq!(window.find("input-remarks").value(), Some("loopback"));
        // 已启用的按钮不上报 disabled 状态（None），只有禁用才是 Some(true)
        assert_ne!(window.find("apply").disabled(), Some(true));
        window.click("apply", cx);
    })
    .unwrap();

    // 控制器收到 SaveConfig：内存快照与磁盘上的文件都已更新
    wait_until(|| app.snapshot().configs[0].server == "127.0.0.1");
    let saved = GuiConfig::load(dir.path());
    assert_eq!(saved.configs[0].password, "secret");
    assert_eq!(saved.configs[0].remarks, "loopback");
    // 端口保留表单里的默认值
    assert_eq!(saved.configs[0].server_port, 8388);

    // 当前服务器有效时"添加"可用：追加一台未配置的服务器并选中它
    cx.update_window(handle, |_, window, cx| window.click("add-server", cx))
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find(("server-row", 1usize)).is_some(),
            "second server row after add"
        );
        assert_eq!(window.find("input-server").value(), Some(""));
    })
    .unwrap();
    // 尚未应用的新服务器不会落盘
    assert_eq!(GuiConfig::load(dir.path()).configs.len(), 1);
}

#[gpui_kit::test]
async fn config_window_blocks_an_invalid_server_with_a_dialog(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, _view) = open_config_window(cx, &app);

    // 地址留空直接点"确定"：表单无效，不应提交
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("ok", cx);
    })
    .unwrap();
    // wait_for 在超时仍未满足时自行 panic
    cx.wait_for(handle, Duration::from_secs(2), |window, _| {
        window.try_find("dialog").is_some()
    })
    .await;

    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !dir.path().join("gui-config.json").exists(),
        "nothing may be saved for an invalid form"
    );
    assert!(app.snapshot().configs[0].server.is_empty());
}

#[gpui_kit::test]
fn log_window_shows_new_lines_and_persists_preferences(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let marker = "hello from the headless log test";
    let (handle, _view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    tracing::info!("{marker}");
    // 窗口用 GPUI 定时器轮询日志缓冲：推进时钟并跑完待执行的任务
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();

    let (lines, generation) = app.log_buffer.lines_since(0);
    assert!(
        lines.iter().any(|line| line.message.contains(marker)),
        "the emitted line must reach the log buffer"
    );

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("log-wrap").checked(), Some(false));
        window.click("log-wrap", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("log-wrap").checked(), Some(true));
        // 换行模式下普通滚动容器照常渲染，不 panic
        window.click("clear-logs", cx);
    })
    .unwrap();
    // "清空"只清空视图与缓冲；世代号不回退，增量拉取方不会重收旧行
    let (lines, after) = app.log_buffer.lines_since(0);
    assert!(lines.is_empty());
    assert_eq!(after, generation);

    // 偏好经控制器持久化
    wait_until(|| app.snapshot().logViewer.wrapText);
    assert!(GuiConfig::load(dir.path()).logViewer.wrapText);
}

#[gpui_kit::test]
fn setup_window_opens_on_first_run_or_without_a_server(_: &mut TestAppContext) {
    use crate::bridge::needs_setup_window;
    use ss_core::config::Server;

    let configured = GuiConfig {
        firstRun: false,
        configs: vec![Server {
            server: "example.com".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(!needs_setup_window(&configured), "already set up: tray only");
    assert!(
        needs_setup_window(&GuiConfig {
            firstRun: true,
            ..configured
        }),
        "first run"
    );
    assert!(
        needs_setup_window(&GuiConfig::default()),
        "no server at all"
    );
    assert!(
        needs_setup_window(&GuiConfig {
            configs: vec![Server {
                server: "   ".into(),
                ..Default::default()
            }],
            ..Default::default()
        }),
        "blank address"
    );
}

/// 用户实际遇到的场景：首次运行（只有一台空服务器）打开的是配置窗口，而不是
/// 带着错误对话框的日志窗口。
#[gpui_kit::test]
fn first_run_opens_the_config_window_without_an_error_dialog(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    // 默认配置即"空服务器"；启动错误为 None（控制器测试另有覆盖）
    let (_runtime, app) = start_controller(dir.path());
    cx.update(|cx| crate::bridge::init(cx, app.clone(), None));

    let log_window = cx.update(|cx| crate::bridge::model().read(cx).log_window);
    assert!(log_window.is_none(), "the log window must not open on its own");

    let handle = cx.update(|cx| {
        crate::bridge::model()
            .read(cx)
            .config_window
            .expect("the config window opens when no server is configured")
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("dialog").is_none(), "no error dialog");
        assert!(window.try_find(("server-row", 0usize)).is_some());
    })
    .unwrap();
}
