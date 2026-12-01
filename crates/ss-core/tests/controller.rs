//! 控制器的启动行为：服务器尚未配置不算错误；端口被占要给出可读的错误。
//!
//! 配置始终为"未启用系统代理"，这些测试不会改动系统设置。

use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::time::Duration;

use ss_core::config::{GuiConfig, Server};
use ss_core::controller::{AppError, AppHandle, Command, CoreController, Event};
use ss_core::ssengine::EngineStartError;

fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn start(dir: &Path, cfg: GuiConfig) -> (AppHandle, Option<AppError>) {
    let buffer = ss_core::logging::init(dir, false);
    CoreController::start(dir.to_path_buf(), cfg, buffer).await
}

/// 请求退出并等到控制器清理完毕。
async fn quit(app: &AppHandle) {
    let mut events = app.subscribe();
    app.send(Command::Quit);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(Event::QuitReady) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
    .await
    .expect("controller should quit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unconfigured_server_is_not_a_startup_error() {
    let dir = tempfile::tempdir().unwrap();
    // 首次运行的默认配置：只有一台空服务器
    let (app, startup_error) = start(dir.path(), GuiConfig::default()).await;
    assert!(
        startup_error.is_none(),
        "having no server yet is the normal initial state, not an error: {startup_error:?}"
    );
    quit(&app).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_occupied_local_port_is_reported_in_plain_words() {
    let dir = tempfile::tempdir().unwrap();
    let hogger = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let occupied = hogger.local_addr().unwrap().port();
    let cfg = GuiConfig {
        localPort: occupied,
        pacPort: free_port(),
        configs: vec![Server {
            server: "127.0.0.1".into(),
            password: "secret".into(),
            ..Default::default()
        }],
        ..Default::default()
    };

    let (app, startup_error) = start(dir.path(), cfg).await;
    // 结构化错误：界面层据此翻译成当前语言的文案
    assert!(
        matches!(
            startup_error,
            Some(AppError::Engine(EngineStartError::PortInUse(port))) if port == occupied
        ),
        "unexpected startup error: {startup_error:?}"
    );
    quit(&app).await;
}

/// 下载器靠它决定直连还是经引擎：引擎没起来（未配置 / 失败 / 已退出）都必须是 None。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_port_is_published_only_while_the_engine_runs() {
    let dir = tempfile::tempdir().unwrap();
    let local_port = free_port();
    let configured = GuiConfig {
        localPort: local_port,
        pacPort: free_port(),
        configs: vec![Server {
            server: "127.0.0.1".into(),
            password: "secret".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (app, startup_error) = start(dir.path(), configured).await;
    assert!(startup_error.is_none(), "{startup_error:?}");
    assert_eq!(app.engine_port(), Some(local_port));
    let fetcher = app.fetcher();
    assert!(fetcher.proxies_through_engine());
    quit(&app).await;
    assert_eq!(app.engine_port(), None);
    assert!(!app.fetcher().proxies_through_engine());

    // 未配置服务器：引擎不启动
    let (app, _) = start(dir.path(), GuiConfig::default()).await;
    assert_eq!(app.engine_port(), None);
    quit(&app).await;
}
