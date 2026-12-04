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
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AnyWindowHandle, Entity, TestAppContext};

use ss_core::config::{GuiConfig, HotkeyConfig, LogViewerConfig, Server};
use ss_core::controller::{AppHandle, Command, CoreController};
use ss_core::hotkey::{HotkeySlotStatus, validate_hotkey_config};

use crate::bridge::{AppModel, UiCommand, WindowKind};
use crate::hotkey::{ApplyReport, HotkeyApplyFn, SlotApplyResult};
use crate::windows::{
    config_window::ConfigWindow, forward_proxy_window::ForwardProxyWindow,
    hotkey_window::HotkeyWindow, log_window::{line_text, LogWindow},
    online_config_window::OnlineConfigWindow, share_window::ShareWindow,
};

/// 让本文件里的 UI 测试串行执行。
///
/// `rust_i18n::set_locale` 是进程全局的：`windows_render_in_every_language` 切换语言时，
/// 并行运行的其他测试正在点击的按钮会因为文案变宽变窄而在指针底下挪位，
/// 点击落空。真实程序只在启动时设定一次语言，不存在这个问题；这里串行即可。
pub(crate) fn serial() -> MutexGuard<'static, ()> {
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
    let cfg = GuiConfig {
        firstRun: false,
        localPort: free_port(),
        pacPort: free_port(),
        ..Default::default()
    };
    start_controller_with(dir, cfg)
}

/// 同 [`start_controller`]，但用给定的初始配置（系统代理保持未启用）。
fn start_controller_with(dir: &Path, cfg: GuiConfig) -> (tokio::runtime::Runtime, AppHandle) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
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

/// 等错误/确认对话框出现（对话框在 update 结束后的延迟任务里打开）。
fn wait_for_dialog(cx: &mut TestAppContext, handle: AnyWindowHandle) -> bool {
    for _ in 0..200 {
        cx.run_until_parked();
        let shown = cx
            .update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                window.try_find("dialog").is_some()
            })
            .unwrap();
        if shown {
            return true;
        }
        cx.executor().advance_clock(Duration::from_millis(10));
    }
    false
}

/// 一台已配置的测试服务器：loopback 地址 + 密码，端口与超时可指定。
fn test_server(host: &str, port: u16, timeout: u32) -> Server {
    Server {
        server: host.into(),
        server_port: port,
        password: "secret".into(),
        timeout,
        ..Default::default()
    }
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

/// 策略模式（index == -1 + strategy）打开配置窗口：正常渲染、不报错、不 panic。
#[gpui_kit::test]
fn config_window_renders_in_strategy_mode(cx: &mut TestAppContext) {
    use ss_core::config::Server;
    use ss_core::strategy::STRATEGY_BALANCING_ID;

    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let cfg = GuiConfig {
        firstRun: false,
        localPort: free_port(),
        pacPort: free_port(),
        strategy: STRATEGY_BALANCING_ID.into(),
        index: -1,
        configs: vec![Server {
            server: "127.0.0.1".into(),
            password: "secret".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    // 引擎在策略模式下监听本地回环端口属预期；系统代理保持未启用
    let buffer = ss_core::logging::init(dir.path(), false);
    let (app, _startup_error) =
        runtime.block_on(CoreController::start(dir.path().to_path_buf(), cfg, buffer));
    cx.update(gpui_kit::init);
    let (handle, _view) = open_config_window(cx, &app);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find(("server-row", 0usize)).is_some(),
            "server rows still render in strategy mode"
        );
        assert!(
            window.try_find("dialog").is_none(),
            "strategy mode must not raise an error dialog"
        );
    })
    .unwrap();
}

/// 越界值不在当前选中行也拦得住：切换选中行会把表单写回工作副本，
/// 之后点"确定"必须弹错误提示且不发 SaveConfig。
#[gpui_kit::test]
fn config_window_rejects_out_of_range_values_on_any_row(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let cfg = GuiConfig {
        firstRun: false,
        localPort: free_port(),
        pacPort: free_port(),
        index: 0,
        configs: vec![test_server("127.0.0.1", 8388, 5), test_server("127.0.0.2", 8389, 10)],
        ..Default::default()
    };
    let (_runtime, app) = start_controller_with(dir.path(), cfg);
    cx.update(gpui_kit::init);
    let (handle, _view) = open_config_window(cx, &app);

    // 行 0 在表单里：超时框在折叠线以下点不到，点"备注"后用 Tab 把焦点移过去再改值
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("input-remarks", cx);
        window.press("tab", cx);
        window.press("ctrl-a", cx);
        window.input("999", cx);
    })
    .unwrap();
    // 切到行 1：行 0 连同超时 999 被写回工作副本，越界值不再处于选中行
    cx.update_window(handle, |_, window, cx| window.click(("server-row", 1usize), cx))
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("ok", cx);
    })
    .unwrap();

    assert!(
        wait_for_dialog(cx, handle),
        "an out-of-range value on any row must raise a dialog"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        app.snapshot().configs[0].timeout, 5,
        "no SaveConfig may leave the window"
    );
    assert!(
        !dir.path().join("gui-config.json").exists(),
        "nothing may be saved"
    );
}

/// 高可用策略下保存：策略与 index(-1) 原样保留，其他开关（便携模式）照常生效并落盘。
/// 不碰"允许其他设备连入"：那会让本地服务绑定通配地址并触发防火墙弹窗。
#[gpui_kit::test]
fn config_window_save_keeps_strategy_and_selection_in_strategy_mode(cx: &mut TestAppContext) {
    use ss_core::strategy::STRATEGY_HA_ID;

    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let cfg = GuiConfig {
        firstRun: false,
        localPort: free_port(),
        pacPort: free_port(),
        portableMode: false,
        strategy: STRATEGY_HA_ID.into(),
        index: -1,
        configs: vec![
            test_server("127.0.0.1", 8388, 5),
            test_server("127.0.0.2", 8389, 5),
            test_server("127.0.0.3", 8390, 5),
        ],
        ..Default::default()
    };
    let (_runtime, app) = start_controller_with(dir.path(), cfg);
    cx.update(gpui_kit::init);
    let (handle, _view) = open_config_window(cx, &app);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("portable-mode", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("ok", cx);
    })
    .unwrap();

    // 策略模式下控制器要先走完启动期的引擎流程才轮到新命令：放宽等待预算
    let mut saved = None;
    for _ in 0..300 {
        if app.snapshot().portableMode && GuiConfig::load(dir.path()).portableMode {
            saved = Some(GuiConfig::load(dir.path()));
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let saved = saved.expect("the save must turn portableMode on");
    assert_eq!(
        app.snapshot().strategy, STRATEGY_HA_ID,
        "the strategy must survive the save"
    );
    assert_eq!(app.snapshot().index, -1, "index must stay -1 in strategy mode");
    assert!(!app.snapshot().shareOverLan, "shareOverLan must stay off in tests");
    assert_eq!(saved.strategy, STRATEGY_HA_ID);
    assert_eq!(saved.index, -1);
}

/// 单服模式照旧：保存后 index 记为当前选中行，strategy 保持为空。
#[gpui_kit::test]
fn config_window_save_records_selection_in_single_server_mode(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let cfg = GuiConfig {
        firstRun: false,
        localPort: free_port(),
        pacPort: free_port(),
        index: 0,
        configs: vec![test_server("127.0.0.1", 8388, 5), test_server("127.0.0.2", 8389, 5)],
        ..Default::default()
    };
    let (_runtime, app) = start_controller_with(dir.path(), cfg);
    cx.update(gpui_kit::init);
    let (handle, _view) = open_config_window(cx, &app);

    // 切到行 1 再点"确定"
    cx.update_window(handle, |_, window, cx| window.click(("server-row", 1usize), cx))
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("ok", cx);
    })
    .unwrap();

    wait_until(|| app.snapshot().index == 1);
    assert!(
        app.snapshot().strategy.is_empty(),
        "strategy must stay empty in single-server mode"
    );
    wait_until(|| GuiConfig::load(dir.path()).index == 1);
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
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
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

/// 标题栏显示累计收发字节：喂一次采样并推进 200ms 轮询时钟后，
/// 不发任何新日志行，标题也要刷新（刷新由定时器驱动，不由日志驱动）。
/// 采样入参是 `(tx, rx)`：inbound 取 rx、outbound 取 tx。
#[gpui_kit::test]
fn log_window_title_shows_totals_and_refreshes_without_new_logs(cx: &mut TestAppContext) {
    use ss_core::traffic::format_bytes;

    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let (handle, _view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    app.traffic.sample(Some((329_898_119, 1_572_864)));
    // 窗口用 GPUI 定时器轮询流量快照：推进时钟并跑完待执行的任务
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();

    let expected = format!(
        "{} [in: {}, out: {}]",
        rust_i18n::t!("log.title"),
        format_bytes(1_572_864),
        format_bytes(329_898_119),
    );
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let texts = gpui_kit::base::test_support::texts(window);
        let title = texts
            .iter()
            .find(|t| t.path().iter().any(|id| format!("{id:?}").contains("log-title")))
            .unwrap_or_else(|| panic!("no text under log-title; texts = {texts:?}"));
        assert_eq!(title.text(), expected.as_str());
    })
    .unwrap();
}

/// 图表在日志正文下方：默认窗口下正文与图表均可见且有高度，正文底边等于图表顶边，
/// 且图表默认占约六成（高于正文）。
#[gpui_kit::test]
fn log_window_chart_sits_below_the_log_body(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let (handle, _view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let body = window.find("log-body");
        let chart = window.find("traffic-chart");
        assert!(body.visible() && body.bounds().size.height > gpui_kit::px(0.));
        assert!(chart.visible() && chart.bounds().size.height > gpui_kit::px(0.));
        assert_eq!(body.bounds().bottom(), chart.bounds().origin.y);
        assert!(chart.bounds().size.height > body.bounds().size.height);
    })
    .unwrap();
}

/// 最小窗口（600×360，`log_window_options` 的最小尺寸）下布局仍成立：
/// 正文高度不小于 100px、图表高度不小于 120px，四个工具栏控件都可见。
#[gpui_kit::test]
fn log_window_layout_holds_at_the_minimum_size(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let mut options = crate::bridge::log_window_options(&LogViewerConfig::default(), &[]);
    options.window_bounds = Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(
        gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.)),
        gpui_kit::size(gpui_kit::px(600.), gpui_kit::px(360.)),
    )));
    let (handle, _view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| LogWindow::new(app.clone(), window, cx))
        })
        .expect("open log window")
    });

    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let body = window.find("log-body");
        let chart = window.find("traffic-chart");
        assert!(body.visible() && body.bounds().size.height >= gpui_kit::px(100.));
        assert!(chart.visible() && chart.bounds().size.height >= gpui_kit::px(120.));
        for id in ["clear-logs", "log-wrap", "log-top-most", "open-log-location"] {
            assert!(window.find(id).visible(), "{id} must stay visible at 600x360");
        }
    })
    .unwrap();
}

/// 分隔条可拖：往上拖到头后日志正文停在下限 100px、图表相应变高，两边仍可见。
#[gpui_kit::test]
fn log_window_splitter_can_be_dragged(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let (handle, _view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
    let chart_before = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let chart_h = window.find("traffic-chart").bounds().size.height;
            let handle_center = window.find(("resizable-handle", 0usize)).bounds().center();
            window.drag(
                handle_center,
                gpui_kit::point(handle_center.x, gpui_kit::px(0.)),
                cx,
            );
            chart_h
        })
        .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let body = window.find("log-body");
        let chart = window.find("traffic-chart");
        assert_eq!(body.bounds().size.height, gpui_kit::px(100.));
        assert!(chart.bounds().size.height > chart_before);
        assert!(body.visible() && chart.visible());
    })
    .unwrap();
}

/// 不换行模式自动跟随：(1) 停在底部时新日志自动滚到底；(2) 向上滚到历史日志后新日志不拽回底部；
/// (3) 滚回底部后新日志恢复跟随。
#[gpui_kit::test]
fn log_window_auto_follows_bottom_and_pauses_on_scroll_up(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let (handle, view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    // 先清空启动残留行并完成初始帧布局
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("clear-logs", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let emit_and_poll = |cx: &mut TestAppContext, range: std::ops::Range<usize>| {
        for i in range {
            tracing::info!("AUTO_FOLLOW_LINE_{i:03}");
        }
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };
    let scroll_state = |cx: &mut TestAppContext| cx.update(|cx| view.read(cx).scroll_state());

    // (1) 停在底部，写入超过视口高度的日志后再追加一批，视图必须跟到最新底部
    emit_and_poll(cx, 0..30);
    let (offset1, max1) = scroll_state(cx);
    assert!(
        max1 > gpui_kit::px(0.) && offset1 <= -max1 + gpui_kit::px(2.),
        "stage 1a: expected view at bottom after initial overflow, offset = {offset1:?}, max = {max1:?}"
    );
    emit_and_poll(cx, 30..40);
    let (offset2, max2) = scroll_state(cx);
    assert!(
        max2 > max1 && offset2 <= -max2 + gpui_kit::px(2.),
        "stage 1b: expected view at bottom to follow appended logs, offset = {offset2:?}, max = {max2:?} (prev max = {max1:?})"
    );

    // (2) 向上滚动到历史日志，再写入新日志，视图不得被拽回底部
    cx.update_window(handle, |_, window, cx| {
        window.scroll(
            "log-body",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(300.))),
            cx,
        );
    })
    .unwrap();
    let (offset_up, max_up) = scroll_state(cx);
    assert!(
        offset_up > -max_up + gpui_kit::px(20.),
        "stage 2a: scrolling up should move away from bottom, offset = {offset_up:?}, max = {max_up:?}"
    );

    emit_and_poll(cx, 40..50);
    let (offset_after_append, max_after_append) = scroll_state(cx);
    assert!(
        max_after_append > max_up && offset_after_append == offset_up,
        "stage 2b: new logs must not pull view back to bottom, offset = {offset_after_append:?} (expected {offset_up:?}), max = {max_after_append:?}"
    );

    // (3) 滚回底部，再写入新日志，视图必须恢复跟随
    cx.update_window(handle, |_, window, cx| {
        window.scroll(
            "log-body",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-2000.))),
            cx,
        );
    })
    .unwrap();
    let (offset_back, max_back) = scroll_state(cx);
    assert!(
        offset_back <= -max_back + gpui_kit::px(2.),
        "stage 3a: scrolling down should reach bottom, offset = {offset_back:?}, max = {max_back:?}"
    );

    emit_and_poll(cx, 50..60);
    let (offset_resumed, max_resumed) = scroll_state(cx);
    assert!(
        max_resumed > max_back && offset_resumed <= -max_resumed + gpui_kit::px(2.),
        "stage 3b: auto-follow must resume after returning to bottom, offset = {offset_resumed:?}, max = {max_resumed:?} (prev max = {max_back:?})"
    );
}

/// 不换行模式下日志正文存在可见的垂直滚动条，且与日志正文区域对齐并可交互。
#[gpui_kit::test]
fn log_window_non_wrap_mode_shows_scrollbar(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let (handle, view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("clear-logs", cx);
    })
    .unwrap();
    cx.run_until_parked();

    for i in 0..40 {
        tracing::info!("SCROLLBAR_LINE_{i:03}");
    }
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();

    let body_bounds = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("log-wrap").checked(), Some(false));
            let body = window.find("log-body");
            assert!(body.visible());
            body.bounds()
        })
        .unwrap();

    let (offset_before, max_before) = cx.update(|cx| view.read(cx).scroll_state());
    assert!(max_before > gpui_kit::px(0.) && offset_before <= -max_before + gpui_kit::px(2.));

    let mut visual = gpui_kit::VisualTestContext::from_window(handle, cx);
    let overlay = visual.debug_bounds("scrollbar-overlay");
    assert_eq!(
        overlay,
        Some(body_bounds),
        "non-wrap log body must render a scrollbar overlay matching log-body bounds"
    );

    // 点击右侧滚动条轨道靠顶部位置，确认滚动条真正绑定了虚拟列表滚动句柄
    cx.update_window(handle, |_, window, cx| {
        window.click_at(
            "log-body",
            gpui_kit::point(body_bounds.size.width - gpui_kit::px(4.), gpui_kit::px(10.)),
            cx,
        );
    })
    .unwrap();
    let (offset_after, _) = cx.update(|cx| view.read(cx).scroll_state());
    assert!(
        offset_after > offset_before + gpui_kit::px(100.),
        "clicking near top of non-wrap scrollbar track should jump up, before = {offset_before:?}, after = {offset_after:?}"
    );
}

/// 不换行模式横向滚动之一：写入超长行后内容层（`log-lines-width`）宽于可视区、
/// 横向滚动条出现（横向 max_offset > 0，内容不溢出时 gpui 按此规则跳过轨道渲染）；
/// 清空日志后内容层回到可视宽以内、横向滚动条随之消失。
#[gpui_kit::test]
fn log_window_long_line_widens_body_and_shows_h_scrollbar(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let (handle, view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    // 清掉启动残留行并完成初始帧布局
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("clear-logs", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let body_and_inner_w = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let body_w = window.find("log-body").bounds().size.width;
            let inner_w = window.find("log-lines-width").bounds().size.width;
            (body_w, inner_w)
        })
        .unwrap()
    };
    let h_state = |cx: &mut TestAppContext| cx.update(|cx| view.read(cx).h_scroll_state());

    // 没有长行：内容层不宽于可视区，横向滚动条隐藏
    let (body_w0, inner_w0) = body_and_inner_w(cx);
    let (_, h_max0) = h_state(cx);
    assert!(
        inner_w0 <= body_w0,
        "without a long line the inner layer must not exceed the viewport, inner = {inner_w0:?}, body = {body_w0:?}"
    );
    assert_eq!(h_max0, gpui_kit::px(0.), "no overflow must hide the horizontal scrollbar");

    // 写入一条超长行：内容层宽于可视区，横向滚动条出现
    tracing::info!("{}", "X".repeat(400));
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    let (body_w1, inner_w1) = body_and_inner_w(cx);
    let (_, h_max1) = h_state(cx);
    assert!(
        inner_w1 > body_w1,
        "a long line must widen the inner layer beyond the viewport, inner = {inner_w1:?}, body = {body_w1:?}"
    );
    assert!(
        h_max1 > gpui_kit::px(0.),
        "horizontal overflow must show the horizontal scrollbar, max = {h_max1:?}"
    );

    // 清空日志：内容层回到可视宽以内，横向滚动条消失
    cx.update_window(handle, |_, window, cx| window.click("clear-logs", cx))
        .unwrap();
    let (body_w2, inner_w2) = body_and_inner_w(cx);
    let (_, h_max2) = h_state(cx);
    assert!(
        inner_w2 <= body_w2,
        "after clearing logs the inner layer must not exceed the viewport, inner = {inner_w2:?}, body = {body_w2:?}"
    );
    assert_eq!(
        h_max2,
        gpui_kit::px(0.),
        "after clearing logs the horizontal scrollbar must be hidden, max = {h_max2:?}"
    );
}

/// 不换行模式横向滚动之二：横向滚轮只动横向句柄、纵向偏移不动；纵向滚轮只动纵向句柄、
/// 横向偏移不动——两个句柄互不干扰。
#[gpui_kit::test]
fn log_window_h_and_v_scroll_are_independent(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let (handle, view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("clear-logs", cx);
    })
    .unwrap();
    cx.run_until_parked();

    // 40 行短日志（纵向溢出，停在底部）+ 1 条超长行（横向溢出）
    for i in 0..40 {
        tracing::info!("HSCROLL_LINE_{i:03}");
    }
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    tracing::info!("{}", "X".repeat(400));
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    let state = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let (h_off, h_max) = view.read(cx).h_scroll_state();
            let (v_off, _) = view.read(cx).scroll_state();
            (h_off, h_max, v_off)
        })
    };

    let (h_before, h_max, v_before) = state(cx);
    assert!(
        h_max > gpui_kit::px(0.),
        "precondition: the long line must give the horizontal handle room, max = {h_max:?}"
    );

    // 横向滚轮：横向偏移变化，纵向偏移不动
    cx.update_window(handle, |_, window, cx| {
        window.scroll(
            "log-body",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(-300.), gpui_kit::px(0.))),
            cx,
        );
    })
    .unwrap();
    let (h_after_h, _, v_after_h) = state(cx);
    assert!(
        h_after_h < h_before,
        "horizontal wheel must move the horizontal handle, before = {h_before:?}, after = {h_after_h:?}"
    );
    assert_eq!(
        v_after_h, v_before,
        "horizontal wheel must not move the vertical handle"
    );

    // 纵向滚轮：纵向偏移离开底部，横向偏移不动
    cx.update_window(handle, |_, window, cx| {
        window.scroll(
            "log-body",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(300.))),
            cx,
        );
    })
    .unwrap();
    let (h_after_v, _, v_after_v) = state(cx);
    assert!(
        v_after_v > v_after_h,
        "vertical wheel must move the vertical handle away from the bottom, before = {v_after_h:?}, after = {v_after_v:?}"
    );
    assert_eq!(
        h_after_v, h_after_h,
        "vertical wheel must not move the horizontal handle"
    );
}

/// 行级选中与复制的共用准备：开日志窗口、清启动残留、种入 3 行种子日志，
/// 返回（窗口句柄、实体）。断言行号一律按种子消息在缓冲里的实际位置找，不依赖启动期残余。
fn open_log_window_with_seed_lines(
    cx: &mut TestAppContext,
    app: &AppHandle,
) -> (AnyWindowHandle, Entity<LogWindow>) {
    let (handle, view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });
    // 清掉启动残留，并空跑一拍轮询让迟到的残留消化掉
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("clear-logs", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();

    for marker in ["SEED_LINE_A", "SEED_LINE_B", "SEED_LINE_C"] {
        tracing::info!("{marker}");
    }
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    (handle, view)
}

/// 种子行在缓冲里的行号（找不到即 panic）。
fn seed_line_index(cx: &mut TestAppContext, app: &AppHandle, marker: &str) -> usize {
    cx.update(|_cx| {
        let (lines, _) = app.log_buffer.lines_since(0);
        lines
            .iter()
            .position(|line| line.message.contains(marker))
            .unwrap_or_else(|| panic!("{marker} not in log buffer"))
    })
}

/// 点击一行 → 选区就是这一行。
#[gpui_kit::test]
fn log_body_click_selects_a_single_line(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, view) = open_log_window_with_seed_lines(cx, &app);

    let index = seed_line_index(cx, &app, "SEED_LINE_B");
    cx.update_window(handle, |_, window, cx| {
        window.click(("log-line", index), cx);
    })
    .unwrap();
    assert_eq!(
        cx.update(|cx| view.read(cx).selection(cx)),
        Some((index, index)),
        "clicking a line must select exactly that line"
    );
}

/// Shift + 点击另一行 → 选区扩展到两行之间。
#[gpui_kit::test]
fn log_body_shift_click_extends_selection(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, view) = open_log_window_with_seed_lines(cx, &app);

    let first = seed_line_index(cx, &app, "SEED_LINE_A");
    let last = seed_line_index(cx, &app, "SEED_LINE_C");
    cx.update_window(handle, |_, window, cx| {
        window.click(("log-line", first), cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.click_with_options(
            ("log-line", last),
            gpui_kit::test::ClickOptions::new()
                .with_modifiers(gpui_kit::Modifiers {
                    shift: true,
                    ..Default::default()
                }),
            cx,
        );
    })
    .unwrap();
    assert_eq!(
        cx.update(|cx| view.read(cx).selection(cx)),
        Some((first, last)),
        "shift-click must extend the selection from the anchor to the clicked line"
    );
}

/// 从一行拖到另一行 → 选区是这两行之间的范围。
#[gpui_kit::test]
fn log_body_drag_selects_a_range(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, view) = open_log_window_with_seed_lines(cx, &app);

    let first = seed_line_index(cx, &app, "SEED_LINE_A");
    let last = seed_line_index(cx, &app, "SEED_LINE_C");
    cx.update_window(handle, |_, window, cx| {
        let from = window.find(("log-line", first)).bounds().center();
        let to = window.find(("log-line", last)).bounds().center();
        window.drag(from, to, cx);
    })
    .unwrap();
    assert_eq!(
        cx.update(|cx| view.read(cx).selection(cx)),
        Some((first, last)),
        "dragging from one line to another must select the range between them"
    );
}

/// 点选一行后按 Ctrl+C → 剪贴板里的文字等于该行的显示文字。
#[gpui_kit::test]
fn log_body_ctrl_c_copies_the_selected_line(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, _view) = open_log_window_with_seed_lines(cx, &app);

    let index = seed_line_index(cx, &app, "SEED_LINE_B");
    let expected = cx.update(|_cx| {
        let (lines, _) = app.log_buffer.lines_since(0);
        line_text(&lines[index])
    });
    cx.update_window(handle, |_, window, cx| {
        window.click(("log-line", index), cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-c", cx);
    })
    .unwrap();
    let clipboard = cx
        .update(|cx| cx.read_from_clipboard())
        .expect("clipboard must hold the copied line")
        .text()
        .expect("clipboard item text");
    assert_eq!(
        clipboard, expected,
        "Ctrl+C must copy the selected line's display text"
    );
}

/// 按 Ctrl+A → 选区是全部行；再复制，剪贴板文字的行数等于总行数。
#[gpui_kit::test]
fn log_body_ctrl_a_selects_all_lines(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, view) = open_log_window_with_seed_lines(cx, &app);

    let total = cx.update(|_cx| app.log_buffer.lines_since(0).0.len());
    cx.update_window(handle, |_, window, cx| {
        window.click(("log-line", 0usize), cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-a", cx);
    })
    .unwrap();
    assert_eq!(
        cx.update(|cx| view.read(cx).selection(cx)),
        Some((0, total - 1)),
        "Ctrl+A must select all lines"
    );
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-c", cx);
    })
    .unwrap();
    let clipboard = cx
        .update(|cx| cx.read_from_clipboard())
        .expect("clipboard must hold the copied lines")
        .text()
        .expect("clipboard item text");
    assert_eq!(
        clipboard.lines().count(),
        total,
        "copying the full selection must yield one line per log line"
    );
}

/// 点选一行后右键正文、用方向键加回车选第一项（复制）→ 剪贴板等于该行文字。
#[gpui_kit::test]
fn log_body_context_menu_copies_the_selected_line(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, _view) = open_log_window_with_seed_lines(cx, &app);

    let index = seed_line_index(cx, &app, "SEED_LINE_B");
    let expected = cx.update(|_cx| {
        let (lines, _) = app.log_buffer.lines_since(0);
        line_text(&lines[index])
    });
    cx.update_window(handle, |_, window, cx| {
        window.click(("log-line", index), cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.right_click("log-body", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.press("down", cx);
        window.press("enter", cx);
    })
    .unwrap();
    let clipboard = cx
        .update(|cx| cx.read_from_clipboard())
        .expect("context menu copy must fill the clipboard")
        .text()
        .expect("clipboard item text");
    assert_eq!(
        clipboard, expected,
        "context menu copy must copy the selected line's display text"
    );
}

/// 没有选区时按 Ctrl+C → 剪贴板不被改写。
#[gpui_kit::test]
fn log_body_ctrl_c_without_selection_keeps_clipboard(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, view) = open_log_window_with_seed_lines(cx, &app);

    cx.update(|cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("clipboard-seed".to_string()));
    });
    // 点击正文下方的空白处：获得焦点但不产生选区
    cx.update_window(handle, |_, window, cx| {
        let height = window.find("log-body").bounds().size.height;
        window.click_at(
            "log-body",
            gpui_kit::point(gpui_kit::px(10.), height - gpui_kit::px(10.)),
            cx,
        );
    })
    .unwrap();
    assert_eq!(
        cx.update(|cx| view.read(cx).selection(cx)),
        None,
        "pressing and releasing on the blank area must clear the selection"
    );
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-c", cx);
    })
    .unwrap();
    let clipboard = cx
        .update(|cx| cx.read_from_clipboard())
        .expect("clipboard must keep its previous value")
        .text()
        .expect("clipboard item text");
    assert_eq!(
        clipboard, "clipboard-seed",
        "Ctrl+C without a selection must not touch the clipboard"
    );
}

/// 换行模式自动跟随：(1) 停在底部时新日志自动滚到底；(2) 向上滚动后新日志不拽回底部；
/// (3) 滚回底部后新日志恢复跟随。
#[gpui_kit::test]
fn log_window_wrap_mode_auto_follows_bottom_and_pauses_on_scroll_up(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let (handle, view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("log-wrap", cx);
        window.click("clear-logs", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let emit_and_poll = |cx: &mut TestAppContext, range: std::ops::Range<usize>| {
        for i in range {
            tracing::info!("WRAP_FOLLOW_LINE_{i:03}");
        }
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };
    let scroll_state = |cx: &mut TestAppContext| cx.update(|cx| view.read(cx).scroll_state());

    // (1) 停在底部写入多行日志，视图必须跟到底部
    emit_and_poll(cx, 0..30);
    let (offset1, max1) = scroll_state(cx);
    assert!(
        max1 > gpui_kit::px(0.) && offset1 <= -max1 + gpui_kit::px(2.),
        "wrap stage 1a: expected view at bottom, offset = {offset1:?}, max = {max1:?}"
    );
    emit_and_poll(cx, 30..40);
    let (offset2, max2) = scroll_state(cx);
    assert!(
        max2 > max1 && offset2 <= -max2 + gpui_kit::px(2.),
        "wrap stage 1b: expected view at bottom to follow appended logs, offset = {offset2:?}, max = {max2:?} (prev max = {max1:?})"
    );

    // (2) 向上滚动后写入新日志，视图不得被拽回底部
    cx.update_window(handle, |_, window, cx| {
        window.scroll(
            "log-wrapped",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(300.))),
            cx,
        );
    })
    .unwrap();
    let (offset_up, max_up) = scroll_state(cx);
    assert!(
        offset_up > -max_up + gpui_kit::px(20.),
        "wrap stage 2a: scrolling up should move away from bottom, offset = {offset_up:?}, max = {max_up:?}"
    );

    emit_and_poll(cx, 40..50);
    let (offset_after_append, max_after_append) = scroll_state(cx);
    assert!(
        max_after_append > max_up && offset_after_append == offset_up,
        "wrap stage 2b: new logs must not pull view back to bottom, offset = {offset_after_append:?} (expected {offset_up:?}), max = {max_after_append:?}"
    );

    // (3) 滚回底部后写入新日志，视图恢复跟随
    cx.update_window(handle, |_, window, cx| {
        window.scroll(
            "log-wrapped",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-2000.))),
            cx,
        );
    })
    .unwrap();
    let (offset_back, max_back) = scroll_state(cx);
    assert!(
        offset_back <= -max_back + gpui_kit::px(2.),
        "wrap stage 3a: scrolling down should reach bottom, offset = {offset_back:?}, max = {max_back:?}"
    );

    emit_and_poll(cx, 50..60);
    let (offset_resumed, max_resumed) = scroll_state(cx);
    assert!(
        max_resumed > max_back && offset_resumed <= -max_resumed + gpui_kit::px(2.),
        "wrap stage 3b: auto-follow must resume after returning to bottom, offset = {offset_resumed:?}, max = {max_resumed:?} (prev max = {max_back:?})"
    );
}

/// 只有手动向上滚动才取消跟随，拖分隔条改变日志面板高度不打断或误恢复跟随：
/// (a) 停在底部拖矮日志面板后视图立刻仍在底部；(b) 接着写入新日志继续跟随；
/// (c) 手动上滚后再拖分隔条，新日志不得把视图拽回底部。
#[gpui_kit::test]
fn log_window_resize_preserves_follow_state(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let (handle, view) = cx.update(|cx| {
        let app = app.clone();
        gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window")
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("clear-logs", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let emit_and_poll = |cx: &mut TestAppContext, range: std::ops::Range<usize>| {
        for i in range {
            tracing::info!("RESIZE_FOLLOW_LINE_{i:03}");
        }
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };
    let scroll_state = |cx: &mut TestAppContext| cx.update(|cx| view.read(cx).scroll_state());

    // 先停在底部并溢出视口
    emit_and_poll(cx, 0..30);
    let (offset_initial, max_initial) = scroll_state(cx);
    assert!(
        max_initial > gpui_kit::px(0.) && offset_initial <= -max_initial + gpui_kit::px(2.),
        "initial view must be at bottom, offset = {offset_initial:?}, max = {max_initial:?}"
    );

    // (a) 把分隔条往上拖，让日志面板变矮，视图必须立刻仍在底部
    let body_height_before = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let h = window.find("log-body").bounds().size.height;
            let handle_center = window.find(("resizable-handle", 0usize)).bounds().center();
            window.drag(
                handle_center,
                gpui_kit::point(handle_center.x, gpui_kit::px(0.)),
                cx,
            );
            h
        })
        .unwrap();
    cx.run_until_parked();
    let body_height_after = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find("log-body").bounds().size.height
        })
        .unwrap();
    let (offset_resized, max_resized) = scroll_state(cx);
    assert!(
        body_height_after < body_height_before && max_resized > max_initial,
        "dragging splitter up should shrink log body and grow max_offset, height: {body_height_before:?} -> {body_height_after:?}, max: {max_initial:?} -> {max_resized:?}"
    );
    assert!(
        offset_resized <= -max_resized + gpui_kit::px(2.),
        "(a) view must stay pinned at bottom immediately after shrinking panel, offset = {offset_resized:?}, max = {max_resized:?}"
    );

    // (b) 接着写入新日志，必须继续跟随
    emit_and_poll(cx, 30..40);
    let (offset_followed, max_followed) = scroll_state(cx);
    assert!(
        max_followed > max_resized && offset_followed <= -max_followed + gpui_kit::px(2.),
        "(b) new logs after resize must keep auto-following, offset = {offset_followed:?}, max = {max_followed:?}"
    );

    // (c) 手动向上滚动到历史，再拖一次分隔条，写入新日志不得把视图拽回底部
    cx.update_window(handle, |_, window, cx| {
        window.scroll(
            "log-body",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(300.))),
            cx,
        );
    })
    .unwrap();
    let (offset_up, max_up) = scroll_state(cx);
    assert!(
        offset_up > -max_up + gpui_kit::px(20.),
        "manual scroll up must leave bottom, offset = {offset_up:?}, max = {max_up:?}"
    );

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let handle_center = window.find(("resizable-handle", 0usize)).bounds().center();
        window.drag(
            handle_center,
            gpui_kit::point(handle_center.x, handle_center.y + gpui_kit::px(80.)),
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    emit_and_poll(cx, 40..50);
    let (offset_after_append, max_after_append) = scroll_state(cx);
    assert!(
        offset_after_append == offset_up && offset_after_append > -max_after_append + gpui_kit::px(20.),
        "(c) resizing after manual scroll-up must not resume auto-follow, offset = {offset_after_append:?} (expected {offset_up:?}), max = {max_after_append:?}"
    );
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
    cx.update(|cx| crate::bridge::init(cx, app.clone(), None, None));

    let log_window = cx.update(|cx| crate::bridge::model().read(cx).handle(WindowKind::Log));
    assert!(log_window.is_none(), "the log window must not open on its own");

    let handle = cx.update(|cx| {
        crate::bridge::model()
            .read(cx)
            .handle(WindowKind::Config)
            .expect("the config window opens when no server is configured")
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("dialog").is_none(), "no error dialog");
        assert!(window.try_find(("server-row", 0usize)).is_some());
    })
    .unwrap();

    // 托盘上点"打开"（这里投递同一条命令）：已开着配置窗口时，新开的窗口必须被
    // 前置。测试平台开窗时不会自动激活，只有显式前置才成为活动窗口。
    // `bridge::init` 的全局 model 整个进程只登记一次，这两条规则只能钉在这个测试里
    crate::bridge::send(UiCommand::OpenAboutWindow);
    cx.run_until_parked();
    let about = cx
        .update(|cx| crate::bridge::model().read(cx).handle(WindowKind::About))
        .expect("the about window opens");
    let is_active = cx
        .update_window(about, |_, window, _| window.is_window_active())
        .unwrap();
    assert!(
        is_active,
        "a window opened from the tray must be brought to the front"
    );

    // 程序自己的流程开窗：不切到前台
    let forward_proxy = cx
        .update(|cx| crate::bridge::open_forward_proxy_window(cx))
        .expect("open forward proxy window");
    cx.run_until_parked();
    let is_active = cx
        .update_window(forward_proxy, |_, window, _| window.is_window_active())
        .unwrap();
    assert!(
        !is_active,
        "a window the program opens on its own must not come to the front"
    );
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
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| {
                cx.new(|cx| LogWindow::new(app.clone(), window, cx))
            },
        )
        .expect("open log window")
    });
    let (online, _online_view) = open_online_config_window(cx, &app);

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
        cx.update_window(online, |_, window, cx| {
            window.render_frame(cx);
            let expected = rust_i18n::t!("online.update_all", locale = locale).to_string();
            assert_eq!(
                window.find("update-all-sources").label(),
                Some(expected.as_str()),
                "locale {locale}"
            );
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

// ---------------------------------------------------------------------------
// 在线配置窗口的纯逻辑（这个模块不能 `use gpui_kit::*`，所以单测放在这里）
// ---------------------------------------------------------------------------

#[test]
fn online_config_bytes_and_expiry_are_human_readable() {
    use crate::windows::online_config_window::format_expiry;
    use ss_core::traffic::format_bytes;

    // 期望值随 A1 对齐 C# FormatBytes 的新档位（KiB/MiB、分段小数位）同步更新；
    // 1024 在 C# 里仍归 B 档（KiB 档要求严格大于 K*2）
    assert_eq!(format_bytes(0), "0B");
    assert_eq!(format_bytes(1023), "1023B");
    assert_eq!(format_bytes(1024), "1024B");
    assert_eq!(format_bytes(329_898_119), "314.6MiB");
    // 恰好 1 TiB：落在 G*990 分支（TiB，F5），不会到 GiB
    assert_eq!(format_bytes(1u64 << 40), "1.00000TiB");
    assert!(format_expiry(1_700_000_000).is_some());
    assert_eq!(format_expiry(i64::MAX), None, "out of range is not a crash");
}

#[test]
fn online_config_source_lines_describe_every_status() {
    use crate::windows::online_config_window::source_lines;
    use ss_core::controller::{OnlineConfigError, OnlineSource, SourceStatus};
    use ss_core::subscription::{ParseError, Usage};

    let url = "https://example.com/sub";
    let never = OnlineSource {
        url: url.into(),
        usage: Usage::default(),
        status: SourceStatus::NeverUpdated,
    };
    let (_, status, traffic) = source_lines(&never, "en");
    assert_eq!(status, "not updated yet");
    assert_eq!(traffic, None);

    let ok = OnlineSource {
        url: url.into(),
        usage: Usage {
            bytes_used: Some(1024),
            bytes_remaining: Some(2 * 1024 * 1024),
            expiry: Some(1_700_000_000),
        },
        status: SourceStatus::Ok { count: 3 },
    };
    let (shown_url, status, traffic) = source_lines(&ok, "en");
    assert_eq!(shown_url, url);
    assert_eq!(status, "updated 3 server(s)");
    let traffic = traffic.unwrap();
    // 期望值随 A1 对齐 C# FormatBytes 的新档位同步更新：
    // 1024 仍归 B 档（KiB 档要求严格大于 K*2），2MiB 落 F3 档 → 2.000MiB
    assert!(traffic.starts_with("Used 1024B / 2.000MiB left"), "{traffic}");
    // 2023-11-14T22:13:20Z：本地日期只可能是 11-14 或 11-15
    assert!(traffic.ends_with("2023-11-14") || traffic.ends_with("2023-11-15"), "{traffic}");

    let failed = OnlineSource {
        url: url.into(),
        usage: Usage::default(),
        status: SourceStatus::Failed {
            error: OnlineConfigError::Parse(ParseError::Empty),
        },
    };
    let (_, status, _) = source_lines(&failed, "zh-CN");
    assert_eq!(status, "更新失败: 响应里没有服务器");
}

/// 打开真实的"在线配置"窗口（单例逻辑在桥接层，这里直接建窗口实体）。
fn open_online_config_window(
    cx: &mut TestAppContext,
    app: &AppHandle,
) -> (AnyWindowHandle, Entity<OnlineConfigWindow>) {
    let app = app.clone();
    cx.update(|cx| {
        let model = cx.new(|cx| AppModel::new(app.clone(), cx));
        gpui_kit::open_window(
            crate::bridge::online_config_window_options(),
            cx,
            |window, cx| {
                cx.new(|cx| OnlineConfigWindow::new(app.clone(), model, window, cx))
            },
        )
        .expect("open online config window")
    })
}

/// "在线配置"窗口：添加来源要过地址校验；加进来的来源立即更新（这里没有 ss 服务端，
/// 更新会失败并把结果显示在列表里）；明文 http 地址有警告；移除要确认。
#[gpui_kit::test]
fn online_config_window_adds_updates_and_removes_sources(cx: &mut TestAppContext) {
    use ss_core::controller::SourceStatus;

    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, view) = open_online_config_window(cx, &app);

    // 初始：空列表提示，与来源相关的按钮不可用
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("no-sources").is_some());
        assert_eq!(window.find("update-all-sources").disabled(), Some(true));
        assert_eq!(window.find("remove-source").disabled(), Some(true));
        assert_ne!(window.find("add-source").disabled(), Some(true));
    })
    .unwrap();

    // 非法地址：不保存
    cx.update_window(handle, |_, window, cx| {
        window.click("online-url", cx);
        window.input("not a url", cx);
        window.click("add-source", cx);
    })
    .unwrap();
    assert!(app.snapshot().onlineConfigSource.is_empty());

    // 合法地址：保存并立即更新；更新失败的结果显示在列表里
    let url = "http://127.0.0.1:1/sub";
    cx.update_window(handle, |_, window, cx| {
        window.click("online-url", cx);
        window.press("ctrl-a", cx);
        window.input(url, cx);
        window.click("add-source", cx);
    })
    .unwrap();
    wait_until(|| app.snapshot().onlineConfigSource == vec![url.to_string()]);
    wait_until(|| {
        matches!(
            app.online_sources().first().map(|s| &s.status),
            Some(SourceStatus::Failed { .. })
        )
    });
    wait_until(|| GuiConfig::load(dir.path()).onlineConfigSource == vec![url.to_string()]);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find(("source-row", 0usize)).is_some(), "the source is listed");
        assert!(window.try_find("no-sources").is_none());
        assert_eq!(window.find("update-all-sources").disabled(), None, "enabled once a source exists");
        assert_eq!(window.find("online-url").value(), Some(""), "the input is cleared after adding");
        assert!(view.read(cx).is_selected(url), "the new source becomes the selection");
    })
    .unwrap();

    // 明文 http 地址：显示警告
    cx.update_window(handle, |_, window, cx| {
        window.click("online-url", cx);
        window.input("http://example.com/sub", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("http-warning").is_some());
    })
    .unwrap();

    // 移除：先确认，确定后来源消失
    cx.update_window(handle, |_, window, cx| {
        window.click("remove-source", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("dialog").is_some(), "removal asks for confirmation");
        window.within("dialog").click("ok", cx);
    })
    .unwrap();
    wait_until(|| app.snapshot().onlineConfigSource.is_empty());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find(("source-row", 0usize)).is_none());
        assert!(window.try_find("no-sources").is_some());
    })
    .unwrap();
    assert!(GuiConfig::load(dir.path()).onlineConfigSource.is_empty());
}

/// 打开真实的"正向代理设置"窗口。
fn open_forward_proxy_window(
    cx: &mut TestAppContext,
    app: &AppHandle,
) -> (AnyWindowHandle, Entity<ForwardProxyWindow>) {
    let app = app.clone();
    cx.update(|cx| {
        let model = cx.new(|cx| AppModel::new(app.clone(), cx));
        gpui_kit::open_window(
            crate::bridge::forward_proxy_window_options(),
            cx,
            |window, cx| {
                cx.new(|cx| ForwardProxyWindow::new(app.clone(), model, window, cx))
            },
        )
        .expect("open forward proxy window")
    })
}

/// "正向代理设置"窗口：三种模式切换、字段随之可用、校验门控"保存"、HTTP 的 UDP 提示，
/// 保存后经控制器落盘（隐藏的 proxyTimeout 原值保留）。
#[gpui_kit::test]
fn forward_proxy_window_validates_and_saves(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, _view) = open_forward_proxy_window(cx, &app);

    // 初始（未启用）：不使用代理，保存可用，没有错误提示
    // （Input 的 disabled 状态不上报给测试框架，字段是否变灰留给目测）
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // RadioGroup 给单选项分配的是下标 id：0 = 不使用代理，1 = SOCKS5，2 = HTTP
        let radio = window.within("proxy-mode").find(0usize);
        assert_eq!(radio.checked(), Some(true));
        assert_ne!(window.find("save").disabled(), Some(true));
        assert!(window.try_find("forward-error").is_none());
        assert!(window.try_find("udp-hint").is_none());
    })
    .unwrap();

    // 选 SOCKS5：地址为空 → 保存不可用并提示（说明校验已把字段当作启用）
    cx.update_window(handle, |_, window, cx| window.within("proxy-mode").click(1usize, cx))
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let socks5 = window.within("proxy-mode").find(1usize);
        assert_eq!(socks5.checked(), Some(true));
        let no_proxy = window.within("proxy-mode").find(0usize);
        assert_eq!(no_proxy.checked(), Some(false), "the previous mode is unchecked");
        assert_eq!(window.find("save").disabled(), Some(true));
        assert!(window.try_find("forward-error").is_some());
        assert!(window.try_find("udp-hint").is_none());
    })
    .unwrap();

    // 填地址与端口 → 可保存
    cx.update_window(handle, |_, window, cx| {
        window.click("forward-address", cx);
        window.input("127.0.0.1", cx);
        window.click("forward-port", cx);
        window.input("1081", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_ne!(window.find("save").disabled(), Some(true));
        assert!(window.try_find("forward-error").is_none());
        // 只填用户名 → 用户名与密码必须同时提供
        window.click("forward-username", cx);
        window.input("alice", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("save").disabled(), Some(true));
        window.click("forward-password", cx);
        window.input("s3cret", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_ne!(window.find("save").disabled(), Some(true));
        // 切到 HTTP：出现 UDP 提示
        window.within("proxy-mode").click(2usize, cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("udp-hint").is_some());
        // 按钮固定在底部，不被表单挤出窗口
        let save = window.find("save");
        assert!(
            save.bounds().bottom() <= window.viewport_size().height,
            "{:?}",
            save.bounds()
        );
        window.click("save", cx);
    })
    .unwrap();

    wait_until(|| app.snapshot().proxy.useProxy);
    let proxy = app.snapshot().proxy;
    assert_eq!(proxy.proxyType, 1);
    assert_eq!(proxy.proxyServer, "127.0.0.1");
    assert_eq!(proxy.proxyPort, 1081);
    assert_eq!(proxy.authUser, "alice");
    assert_eq!(proxy.authPwd, "s3cret");
    assert!(proxy.useAuth);
    assert_eq!(proxy.proxyTimeout, 3, "the hidden timeout keeps its value");
    wait_until(|| GuiConfig::load(dir.path()).proxy == proxy);

    // 保存后窗口关闭
    cx.update_window(handle, |_, _, _| {})
        .expect_err("the window closes after saving");
}

/// 当前服务器带插件时，窗口提示正向代理对它不生效（C# 是静默跳过）。
#[gpui_kit::test]
fn forward_proxy_window_warns_when_the_server_has_a_plugin(cx: &mut TestAppContext) {
    use ss_core::config::{ForwardProxyConfig, Server};

    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let cfg = GuiConfig {
        firstRun: false,
        localPort: free_port(),
        pacPort: free_port(),
        configs: vec![Server {
            server: "127.0.0.1".into(),
            password: "secret".into(),
            plugin: "obfs-local".into(),
            ..Default::default()
        }],
        proxy: ForwardProxyConfig {
            useProxy: true,
            proxyServer: "127.0.0.1".into(),
            proxyPort: 1081,
            ..Default::default()
        },
        ..Default::default()
    };
    // 插件程序不存在：引擎与插件都起不来属预期，这里只看窗口
    let buffer = ss_core::logging::init(dir.path(), false);
    let (app, _startup_error) =
        runtime.block_on(CoreController::start(dir.path().to_path_buf(), cfg, buffer));
    cx.update(gpui_kit::init);
    let (handle, _view) = open_forward_proxy_window(cx, &app);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("plugin-hint").is_some());
        let socks5 = window.within("proxy-mode").find(1usize);
        assert_eq!(socks5.checked(), Some(true), "restored from the config");
        assert_eq!(window.find("forward-address").value(), Some("127.0.0.1"));
        assert_eq!(window.find("forward-port").value(), Some("1081"));
    })
    .unwrap();
}

/// 外部 URL / IPC 导入确认对话框：中英文下均可正常渲染，未确认前不修改服务器列表。
#[gpui_kit::test]
fn import_url_confirm_dialog_renders_and_waits_for_confirmation(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, _view) = open_config_window(cx, &app);

    let initial_len = app.snapshot().configs.len();
    let url = "ss://YWVzLTI1Ni1nY206cGFzcw@127.0.0.1:8388#confirm-test";

    for locale in ["en", "zh-CN"] {
        rust_i18n::set_locale(locale);
        cx.update_window(handle, |_, window, cx| {
            crate::bridge::show_import_confirm_dialog(window, cx, app.clone(), url.to_string());
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("dialog").is_some(),
                "import confirm dialog must render in {locale}"
            );
            window.within("dialog").click("cancel", cx);
        })
        .unwrap();
        assert_eq!(
            app.snapshot().configs.len(),
            initial_len,
            "configs must not change before confirmation ({locale})"
        );
    }
    rust_i18n::set_locale("en");
}

fn stub_hotkey_report(cfg: &HotkeyConfig, fail_all_valid: bool) -> ApplyReport {
    let validated = validate_hotkey_config(cfg);
    std::array::from_fn(|idx| {
        let (action, status) = &validated[idx];
        let res = match status {
            HotkeySlotStatus::Empty => SlotApplyResult::Empty,
            HotkeySlotStatus::Invalid(_) => SlotApplyResult::ParseError,
            HotkeySlotStatus::Duplicate { .. } => SlotApplyResult::Duplicate,
            HotkeySlotStatus::Valid(_) => {
                if fail_all_valid {
                    SlotApplyResult::RegisterFailed
                } else {
                    SlotApplyResult::Registered
                }
            }
        };
        (*action, res)
    })
}

fn open_hotkey_window(
    cx: &mut TestAppContext,
    app: &AppHandle,
    apply_fn: HotkeyApplyFn,
) -> (AnyWindowHandle, Entity<HotkeyWindow>) {
    let app = app.clone();
    cx.update(|cx| {
        gpui_kit::open_window(
            crate::bridge::hotkey_window_options(),
            cx,
            |_, cx| cx.new(|cx| HotkeyWindow::new_with_registrar(app.clone(), apply_fn, cx)),
        )
        .expect("open hotkey window")
    })
}

/// U1 + U3：录制热键、忽略 Win 键、Backspace 清空、重新录制并保存落盘。
#[gpui_kit::test]
fn hotkey_window_record_clear_and_save(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let apply_fn: HotkeyApplyFn = Arc::new(|cfg| stub_hotkey_report(cfg, false));
    let (handle, view) = open_hotkey_window(cx, &app, apply_fn);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("hotkey-slot", 0usize), cx);
    })
    .unwrap();

    cx.dispatch_keystroke(handle, gpui_kit::Keystroke::parse("ctrl-alt-f6").unwrap());
    cx.dispatch_keystroke(handle, gpui_kit::Keystroke::parse("cmd-a").unwrap());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).draft.SwitchSystemProxy, "Ctrl+Alt+F6");
    })
    .unwrap();

    cx.dispatch_keystroke(handle, gpui_kit::Keystroke::parse("backspace").unwrap());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).draft.SwitchSystemProxy.is_empty());
    })
    .unwrap();

    cx.dispatch_keystroke(handle, gpui_kit::Keystroke::parse("ctrl-alt-f6").unwrap());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("hotkey-reg-at-startup", cx);
        window.click("hotkey-save", cx);
    })
    .unwrap();

    wait_until(|| app.snapshot().hotkey.SwitchSystemProxy == "Ctrl+Alt+F6");
    let saved = app.snapshot().hotkey;
    assert_eq!(saved.SwitchSystemProxy, "Ctrl+Alt+F6");
    assert!(saved.RegHotkeysAtStartup);
}

/// U2 + U4：重复/注册失败拦截保存，点过「全部注册」后点「取消」按原配置回滚。
#[gpui_kit::test]
fn hotkey_window_blocks_invalid_and_rolls_back_on_cancel(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let calls: Arc<Mutex<Vec<HotkeyConfig>>> = Arc::new(Mutex::new(Vec::new()));
    let fail_valid = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let calls_cb = calls.clone();
    let fail_cb = fail_valid.clone();
    let apply_fn: HotkeyApplyFn = Arc::new(move |cfg| {
        calls_cb.lock().unwrap().push(cfg.clone());
        stub_hotkey_report(cfg, fail_cb.load(std::sync::atomic::Ordering::SeqCst))
    });
    let (handle, view) = open_hotkey_window(cx, &app, apply_fn);

    // 两个槽位录成相同热键 → 保存被拦截
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("hotkey-slot", 0usize), cx);
    })
    .unwrap();
    cx.dispatch_keystroke(handle, gpui_kit::Keystroke::parse("ctrl-alt-f7").unwrap());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("hotkey-slot", 1usize), cx);
    })
    .unwrap();
    cx.dispatch_keystroke(handle, gpui_kit::Keystroke::parse("ctrl-alt-f7").unwrap());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("hotkey-save", cx);
    })
    .unwrap();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("hotkey-error-banner").is_some());
        assert_eq!(view.read(cx).slot_results[0], SlotApplyResult::Duplicate);
    })
    .unwrap();
    assert!(app.snapshot().hotkey.SwitchSystemProxy.is_empty());

    // 清空槽位 1，模拟注册失败，点「全部注册」后点「取消」→ 触发按已保存配置回滚
    fail_valid.store(true, std::sync::atomic::Ordering::SeqCst);
    cx.update_window(handle, |_, window, cx| {
        window.click(("hotkey-clear", 1usize), cx);
        window.click("hotkey-reg-all", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).slot_results[0],
            SlotApplyResult::RegisterFailed
        );
        window.click("hotkey-cancel", cx);
    })
    .unwrap();

    let recorded = calls.lock().unwrap();
    assert_eq!(
        serde_json::to_value(recorded.last().unwrap()).unwrap(),
        serde_json::to_value(&app.snapshot().hotkey).unwrap()
    );
}

/// U5：编辑快捷键窗口在中英文下均可正常渲染。
#[gpui_kit::test]
fn hotkey_window_renders_in_both_languages(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let apply_fn: HotkeyApplyFn = Arc::new(|cfg| stub_hotkey_report(cfg, false));
    let (handle, _view) = open_hotkey_window(cx, &app, apply_fn);

    for locale in ["en", "zh-CN"] {
        rust_i18n::set_locale(locale);
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("hotkey-save").is_some(),
                "hotkey window must render in {locale}"
            );
        })
        .unwrap();
    }
    rust_i18n::set_locale("en");
}

#[gpui_kit::test]
fn share_window_switches_servers_copies_url_and_renders_both_locales(cx: &mut TestAppContext) {
    use ss_core::config::Server;

    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let s1 = Server {
        server: "127.0.0.1".into(),
        server_port: 8388,
        password: "pass1".into(),
        method: "aes-256-gcm".into(),
        remarks: "node-1".into(),
        ..Default::default()
    };
    let s2 = Server {
        server: "127.0.0.2".into(),
        server_port: 8389,
        password: "pass2".into(),
        method: "chacha20-ietf-poly1305".into(),
        remarks: "node-2".into(),
        ..Default::default()
    };
    let expected_url_1 = s1.get_url(false);
    let expected_url_2 = s2.get_url(false);
    let cfg = GuiConfig {
        firstRun: false,
        localPort: free_port(),
        pacPort: free_port(),
        index: 0,
        configs: vec![s1, s2],
        ..Default::default()
    };
    let buffer = ss_core::logging::init(dir.path(), false);
    let (app, _startup_error) =
        runtime.block_on(CoreController::start(dir.path().to_path_buf(), cfg, buffer));
    cx.update(gpui_kit::init);

    let (handle, view) = cx.update(|cx| {
        let model = cx.new(|cx| AppModel::new(app.clone(), cx));
        gpui_kit::open_window(
            crate::bridge::share_window_options(),
            cx,
            |window, cx| cx.new(|cx| ShareWindow::new(app.clone(), model, window, cx)),
        )
        .expect("open share window")
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).cached_url, expected_url_1);
        assert!(view.read(cx).cached_qr.is_some());
        window.click(("share-server", 1usize), cx);
    })
    .unwrap();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).cached_url, expected_url_2);
        assert!(view.read(cx).cached_qr.is_some());
        window.click("share-copy-btn", cx);
    })
    .unwrap();

    for locale in ["en", "zh-CN"] {
        rust_i18n::set_locale(locale);
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let expected = rust_i18n::t!("share.copy", locale = locale).to_string();
            assert_eq!(
                window.find("share-copy-btn").label(),
                Some(expected.as_str()),
                "share window must render in {locale}"
            );
        })
        .unwrap();
    }
    rust_i18n::set_locale("en");
}

#[gpui_kit::test]
fn share_window_follows_selected_server_when_list_reorders(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let s1 = Server {
        server: "127.0.0.1".into(),
        server_port: 8388,
        password: "pass1".into(),
        method: "aes-256-gcm".into(),
        remarks: "node-1".into(),
        ..Default::default()
    };
    let s2 = Server {
        server: "127.0.0.2".into(),
        server_port: 8389,
        password: "pass2".into(),
        method: "chacha20-ietf-poly1305".into(),
        remarks: "node-2".into(),
        ..Default::default()
    };
    let expected_url_1 = s1.get_url(false);
    let expected_url_2 = s2.get_url(false);
    let cfg = GuiConfig {
        firstRun: false,
        localPort: free_port(),
        pacPort: free_port(),
        shareOverLan: false,
        index: 0,
        configs: vec![s1.clone(), s2.clone()],
        ..Default::default()
    };
    let (_runtime, app) = start_controller_with(dir.path(), cfg);
    cx.update(gpui_kit::init);

    let (handle, view, model) = cx.update(|cx| {
        let model = cx.new(|cx| AppModel::new(app.clone(), cx));
        let model_for_window = model.clone();
        let (handle, view) = gpui_kit::open_window(
            crate::bridge::share_window_options(),
            cx,
            |window, cx| cx.new(|cx| ShareWindow::new(app.clone(), model_for_window, window, cx)),
        )
        .expect("open share window");
        (handle, view, model)
    });

    // 点击选中下标 1 的 s2
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("share-server", 1usize), cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).cached_url, expected_url_2);
    })
    .unwrap();

    // 重排服务器列表为 [s2, s1]（s2 从下标 1 移到下标 0）
    let mut reordered = app.snapshot();
    reordered.configs = vec![s2.clone(), s1.clone()];
    app.send(Command::SaveConfig(Box::new(reordered)));
    wait_until(|| app.snapshot().configs.first() == Some(&s2));
    cx.update(|cx| {
        model.update(cx, |m, cx| {
            m.cfg = app.snapshot();
            cx.notify();
        });
    });
    cx.run_until_parked();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).cached_url, expected_url_2);
        assert_eq!(view.read(cx).selected_index, 0);
    })
    .unwrap();

    // 删除 s2、只剩 [s1]，自动回退到剩余项且不越界
    let mut trimmed = app.snapshot();
    trimmed.configs = vec![s1.clone()];
    app.send(Command::SaveConfig(Box::new(trimmed)));
    wait_until(|| app.snapshot().configs.len() == 1);
    cx.update(|cx| {
        model.update(cx, |m, cx| {
            m.cfg = app.snapshot();
            cx.notify();
        });
    });
    cx.run_until_parked();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).cached_url, expected_url_1);
        assert_eq!(view.read(cx).selected_index, 0);
    })
    .unwrap();
}

#[gpui_kit::test]
fn scanned_qr_result_handles_http_ss_invalid_and_none(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);
    let (handle, _view) = open_config_window(cx, &app);

    // 1. None → 弹未找到提示框
    cx.update_window(handle, |_, window, cx| {
        crate::bridge::handle_scanned_qr_result_in_window(window, cx, app.clone(), None);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("dialog").is_some(), "None must open dialog");
        window.within("dialog").click("ok", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    // 2. HttpUrl → 弹确认框，点取消关闭且不拉起浏览器
    cx.update_window(handle, |_, window, cx| {
        crate::bridge::handle_scanned_qr_result_in_window(
            window,
            cx,
            app.clone(),
            Some("https://example.com/qr".to_string()),
        );
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("dialog").is_some(), "HttpUrl must open confirm dialog");
        window.within("dialog").click("cancel", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    // 3. Invalid → 弹无效提示框
    cx.update_window(handle, |_, window, cx| {
        crate::bridge::handle_scanned_qr_result_in_window(
            window,
            cx,
            app.clone(),
            Some("invalid-qr-payload".to_string()),
        );
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("dialog").is_some(), "Invalid must open error dialog");
        window.within("dialog").click("ok", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    // 4. ShadowsocksUrl → 免确认直接导入并增加服务器数量
    let before = app.snapshot().configs.len();
    let ss_url = "ss://YWVzLTI1Ni1nY206cGFzcw@127.0.0.1:8388#qr-imported".to_string();
    cx.update_window(handle, |_, window, cx| {
        crate::bridge::handle_scanned_qr_result_in_window(window, cx, app.clone(), Some(ss_url));
    })
    .unwrap();
    wait_until(|| app.snapshot().configs.len() == before + 1);
    assert_eq!(
        app.snapshot().configs.last().unwrap().remarks,
        "qr-imported"
    );
}

#[gpui_kit::test]
fn update_window_skip_persists_tag_and_download_guards_zip_asset(cx: &mut TestAppContext) {
    use crate::windows::update_window::UpdateWindow;
    use ss_core::update::{Release, ReleaseAsset};

    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    let with_zip = Release {
        tag_name: "4.5.0".into(),
        prerelease: false,
        body: "plain text release notes".into(),
        assets: vec![ReleaseAsset {
            name: "Shadowsocks-4.5.0.zip".into(),
            url: "http://127.0.0.1:1/Shadowsocks-4.5.0.zip".into(),
            size: Some(1024),
        }],
    };
    let without_zip = Release {
        tag_name: "4.5.1".into(),
        prerelease: false,
        body: String::new(),
        assets: Vec::new(),
    };

    // A1: trigger_skip 更新 skippedUpdateVersion
    let (h_skip, v_skip) = cx.update(|cx| {
        gpui_kit::open_window(
            crate::bridge::update_window_options(),
            cx,
            |window, cx| cx.new(|cx| UpdateWindow::new(app.clone(), with_zip.clone(), window, cx)),
        )
        .expect("open update window for skip")
    });
    cx.update_window(h_skip, |_, window, cx| {
        window.render_frame(cx);
        v_skip.update(cx, |win, cx| win.trigger_skip(window, cx));
    })
    .unwrap();
    wait_until(|| app.snapshot().skippedUpdateVersion == "4.5.0");
    assert_eq!(app.snapshot().skippedUpdateVersion, "4.5.0");

    // A2a: 有 .zip 附件时 trigger_update 进入 downloading
    let (h_zip, v_zip) = cx.update(|cx| {
        gpui_kit::open_window(
            crate::bridge::update_window_options(),
            cx,
            |window, cx| cx.new(|cx| UpdateWindow::new(app.clone(), with_zip.clone(), window, cx)),
        )
        .expect("open update window with zip")
    });
    cx.update_window(h_zip, |_, window, cx| {
        window.render_frame(cx);
        v_zip.update(cx, |win, cx| win.trigger_update(window, cx));
        assert!(v_zip.read(cx).is_downloading());
    })
    .unwrap();

    // A2b: 无 .zip 附件时 trigger_update 保持 downloading == false
    let (h_no_zip, v_no_zip) = cx.update(|cx| {
        gpui_kit::open_window(
            crate::bridge::update_window_options(),
            cx,
            |window, cx| {
                cx.new(|cx| UpdateWindow::new(app.clone(), without_zip.clone(), window, cx))
            },
        )
        .expect("open update window without zip")
    });
    cx.update_window(h_no_zip, |_, window, cx| {
        window.render_frame(cx);
        v_no_zip.update(cx, |win, cx| win.trigger_update(window, cx));
        assert!(!v_no_zip.read(cx).is_downloading());
    })
    .unwrap();
}

/// 窗口关闭后 AppModel 自动清掉句柄，避免后续再次打开时命中失效句柄。
#[gpui_kit::test]
fn closing_config_window_clears_handle_in_app_model(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    // 句柄登记在哪个 AppModel 上，窗口关闭时就由它清掉；窗口本身用现成的辅助函数打开
    let (handle, _view) = open_config_window(cx, &app);
    let model = cx.update(|cx| cx.new(|cx| AppModel::new(app.clone(), cx)));
    model.update(cx, |m, _| m.set_handle(WindowKind::Config, Some(handle)));
    assert!(cx.update(|cx| model.read(cx).handle(WindowKind::Config)).is_some());

    cx.update_window(handle, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();

    assert!(
        cx.update(|cx| model.read(cx).handle(WindowKind::Config))
            .is_none(),
        "closing the window must clear its handle in AppModel"
    );
}

#[gpui_kit::test]
fn about_window_renders_in_both_languages(cx: &mut TestAppContext) {
    use crate::windows::about_window::AboutWindow;

    let _serial = serial();
    cx.update(gpui_kit::init);

    let (handle, _view) = cx.update(|cx| {
        gpui_kit::open_window(
            crate::bridge::about_window_options(),
            cx,
            |window, cx| cx.new(|cx| AboutWindow::new(window, cx)),
        )
        .expect("open about window")
    });

    for locale in ["en", "zh-CN"] {
        rust_i18n::set_locale(locale);
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let expected = rust_i18n::t!("about.open_repo", locale = locale).to_string();
            assert_eq!(
                window.find("about-open-repo").label(),
                Some(expected.as_str()),
                "about window must render in {locale}"
            );
            assert!(window.try_find("about-close").is_some());
        })
        .unwrap();
    }
    rust_i18n::set_locale("en");
}

/// 托盘「退出」不经过关窗回调：退出前的几何补存（`Event::QuitReady` →
/// `save_log_window_geometry_on_quit`）必须把还开着的日志窗口几何写进配置，
/// 否则「开着日志窗口退出」永远记不住位置。这里直接调 QuitReady 分支用的
/// 同一个函数（不经 `cx.quit()`，那会终止测试应用）。
/// 用局部 AppModel：`bridge::init` 登记的全局 `APP_MODEL` 是进程级 OnceLock，
/// 进程里第二个调 init 的测试会拿到前一个（已结束）App 的 entity 而炸。
#[gpui_kit::test]
fn quit_save_preserves_open_log_window_geometry(cx: &mut TestAppContext) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, app) = start_controller(dir.path());
    cx.update(gpui_kit::init);

    // 从未保存过几何
    assert_eq!(app.snapshot().logViewer.width, 0.0);

    let bounds = cx.update(|cx| {
        let model = cx.new(|cx| AppModel::new(app.clone(), cx));
        let (opened, _view) = gpui_kit::open_window(
            crate::bridge::log_window_options(&LogViewerConfig::default(), &[]),
            cx,
            |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
        )
        .expect("open log window");
        let mut bounds = None;
        opened
            .update(cx, |_, window, _| bounds = Some(window.bounds()))
            .expect("log window is alive");
        // 与 open_window 包装函数相同：把句柄登记进 model，退出补存按 kind 取用
        model.update(cx, |m, _| m.set_handle(WindowKind::Log, Some(opened)));
        crate::bridge::save_log_window_geometry_on_quit(&model, cx);
        bounds.expect("window bounds")
    });

    // SaveLogViewerConfig 经控制器线程异步处理，等它生效
    wait_until(|| {
        let prefs = app.snapshot().logViewer;
        prefs.width > 0.0 && prefs.height > 0.0
    });
    let prefs = app.snapshot().logViewer;
    assert_eq!(prefs.width, bounds.size.width.as_f32());
    assert_eq!(prefs.height, bounds.size.height.as_f32());
    assert_eq!(prefs.left, bounds.origin.x.as_f32() as i32);
    assert_eq!(prefs.top, bounds.origin.y.as_f32() as i32);
    assert!(!prefs.maximized);
}
