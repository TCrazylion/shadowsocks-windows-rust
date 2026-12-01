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
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AnyWindowHandle, Entity, TestAppContext};

use ss_core::config::GuiConfig;
use ss_core::controller::{AppHandle, Command, CoreController};

use crate::bridge::AppModel;
use crate::windows::{config_window::ConfigWindow, log_window::LogWindow};

/// 让本文件里的 UI 测试串行执行。
///
/// `rust_i18n::set_locale` 是进程全局的：`windows_render_in_every_language` 切换语言时，
/// 并行运行的其他测试正在点击的按钮会因为文案变宽变窄而在指针底下挪位，
/// 点击落空。真实程序只在启动时设定一次语言，不存在这个问题；这里串行即可。
fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: OnceLock<Mutex<()>> = OnceLock::new();
    SERIAL
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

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
    let _serial = serial();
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
fn config_window_blocks_an_invalid_server_with_a_dialog(cx: &mut TestAppContext) {
    let _serial = serial();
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
    // 对话框在 update 结束后的延迟任务里打开：跑完待执行任务、推进时钟，再找它
    let mut shown = false;
    for _ in 0..200 {
        cx.run_until_parked();
        shown = cx
            .update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                window.try_find("dialog").is_some()
            })
            .unwrap();
        if shown {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(10));
    }
    assert!(shown, "the invalid form must raise a dialog");

    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !dir.path().join("gui-config.json").exists(),
        "nothing may be saved for an invalid form"
    );
    assert!(app.snapshot().configs[0].server.is_empty());
}

#[gpui_kit::test]
fn log_window_shows_new_lines_and_persists_preferences(cx: &mut TestAppContext) {
    let _serial = serial();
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
    let _serial = serial();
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

/// 两种语言下各渲染一遍配置窗口与日志窗口：不 panic，且文案随语言切换。
///
/// 语言是进程全局的，这个测试会来回切换，所以要先拿到 [`serial`]。
#[gpui_kit::test]
fn windows_render_in_every_language(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (config, _config_view) = open_config_window(cx, &app);
    let (log, _log_view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(),
            cx,
            |window, cx| {
                cx.new(|cx| LogWindow::new(app.clone(), window, cx))
            },
        )
        .expect("open log window")
    });

    for locale in crate::i18n::LOCALES {
        rust_i18n::set_locale(locale);
        cx.update_window(config, |_, window, cx| {
            window.render_frame(cx);
            let expected = rust_i18n::t!("dialog.ok", locale = locale).to_string();
            assert_eq!(window.find("ok").label(), Some(expected.as_str()), "locale {locale}");
            // 文案长度不同（英文普遍更长），两种布局都要能算出来
            assert!(window.find("apply").bounds().size.width > gpui_kit::px(0.));
        })
        .unwrap();
        cx.update_window(log, |_, window, cx| {
            window.render_frame(cx);
            let expected = rust_i18n::t!("log.wrap_text", locale = locale).to_string();
            assert_eq!(window.find("log-wrap").label(), Some(expected.as_str()), "locale {locale}");
        })
        .unwrap();
    }
    // 还原为默认语言
    rust_i18n::set_locale("en");
}

/// "编辑在线 PAC 网址"：地址不合法时对话框保持打开、什么也不保存；合法时经控制器保存，
/// 并按需切换到在线 PAC（对应 C# 选"在线 PAC"而地址为空时先弹输入框）。
#[gpui_kit::test]
fn online_pac_url_prompt_validates_then_saves(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, _view) = open_config_window(cx, &app);
    cx.update(|cx| crate::bridge::edit_online_pac_url_in(handle, cx, &app, true));

    // 不合法的地址：对话框还在，配置没动
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("dialog").is_some(), "the prompt opens");
        window.within("dialog").click("pac-url-input", cx);
        window.input("ftp://bad", cx);
        window.within("dialog").click("ok", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("dialog").is_some(), "an invalid URL keeps the prompt open");
    })
    .unwrap();
    assert!(app.snapshot().pacUrl.is_empty());
    assert!(!app.snapshot().useOnlinePac);

    // 改成合法地址：对话框关闭，地址落盘并切到在线 PAC；系统代理保持未启用
    cx.update_window(handle, |_, window, cx| {
        window.within("dialog").click("pac-url-input", cx);
        window.press("ctrl-a", cx);
        window.input("https://example.com/pac", cx);
        window.within("dialog").click("ok", cx);
    })
    .unwrap();
    wait_until(|| app.snapshot().useOnlinePac);
    assert_eq!(app.snapshot().pacUrl, "https://example.com/pac");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("dialog").is_none(), "a valid URL closes the prompt");
    })
    .unwrap();
    wait_until(|| GuiConfig::load(dir.path()).useOnlinePac);
    let saved = GuiConfig::load(dir.path());
    assert_eq!(saved.pacUrl, "https://example.com/pac");
    assert!(!saved.enabled, "the system proxy stays off in tests");
}

/// 托盘"本地 / 在线 PAC"开关经控制器保存；在线 PAC 只在开关打开且地址非空时生效。
#[gpui_kit::test]
fn switching_between_local_and_online_pac_is_persisted(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    app.send(Command::SetPacUrl("https://example.com/pac".into()));
    wait_until(|| app.snapshot().pacUrl == "https://example.com/pac");
    assert_eq!(app.snapshot().online_pac_url(), None, "local PAC until switched");

    app.send(Command::SetUseOnlinePac(true));
    wait_until(|| app.snapshot().useOnlinePac);
    assert_eq!(app.snapshot().online_pac_url(), Some("https://example.com/pac"));
    assert!(GuiConfig::load(dir.path()).useOnlinePac);

    app.send(Command::SetUseOnlinePac(false));
    wait_until(|| !app.snapshot().useOnlinePac);
    assert_eq!(app.snapshot().online_pac_url(), None);
    assert!(!GuiConfig::load(dir.path()).useOnlinePac);
    let _ = cx;
}
