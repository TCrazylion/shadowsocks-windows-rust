//! 控制器的启动行为与命令循环：服务器尚未配置不算错误；端口被占要给出可读的错误；
//! 订阅下载不阻塞其他命令。
//!
//! 配置始终为"未启用系统代理"，这些测试不会改动系统设置；只绑定回环地址。

mod common;

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::time::Duration;

use ss_core::config::{GuiConfig, Server};
use ss_core::controller::{AppError, AppHandle, Command, CoreController, Event};
use ss_core::ssengine::EngineStartError;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

/// 回环订阅源站：收到请求后先等 `delay` 再返回一台服务器（只绑 127.0.0.1）。
async fn start_slow_subscription_origin(delay: Duration) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                tokio::time::sleep(delay).await;
                let body = format!(
                    r#"{{"servers":[{{"server":"127.0.0.1","server_port":8388,"password":"p","method":"{}"}}]}}"#,
                    common::DEFAULT_METHOD
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    addr
}

async fn next_config_changed(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
) -> GuiConfig {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(Event::ConfigChanged(cfg)) = events.recv().await {
                break *cfg;
            }
        }
    })
    .await
    .expect("config changed event")
}

async fn next_update_result(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
) -> Result<usize, ss_core::controller::OnlineConfigError> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(Event::OnlineConfigUpdated { result, .. }) = events.recv().await {
                break result;
            }
        }
    })
    .await
    .expect("update event")
}

async fn next_update_all_failed(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(Event::OnlineConfigUpdateAllDone { failed, .. }) = events.recv().await {
                break failed;
            }
        }
    })
    .await
    .expect("update-all event")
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

/// 当前服务器配置了插件而插件起不来：引擎不启动。带着插件配置的服务器若直连，
/// 本应经插件混淆的握手会被直接发往服务器。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_plugin_keeps_the_engine_off() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GuiConfig {
        localPort: free_port(),
        pacPort: free_port(),
        configs: vec![Server {
            server: "127.0.0.1".into(),
            password: "secret".into(),
            plugin: "ss-rust-test-no-such-plugin".into(),
            ..Default::default()
        }],
        ..Default::default()
    };

    let (app, startup_error) = start(dir.path(), cfg).await;
    assert!(
        matches!(startup_error, Some(AppError::Plugin { .. })),
        "the plugin failure is still reported: {startup_error:?}"
    );
    assert_eq!(
        app.engine_port(),
        None,
        "the engine must not bypass a plugin that failed to start"
    );
    quit(&app).await;
}

/// 一套回环环境：慢速订阅源站 + 经它可达的 ss 服务端 + 控制器（引擎在运行，订阅经引擎下载）。
/// 返回临时目录、控制器句柄与订阅地址；启动后的自动更新推到一小时以后，由用例手动触发。
async fn start_with_slow_subscription(
    delay: Duration,
) -> (tempfile::TempDir, AppHandle, String) {
    let dir = tempfile::tempdir().unwrap();
    let ss_server = common::start_ss_server(common::DEFAULT_METHOD).await;
    let origin = start_slow_subscription_origin(delay).await;
    let url = format!("http://127.0.0.1:{}/sub", origin.port());
    let cfg = GuiConfig {
        firstRun: false,
        enabled: false,
        localPort: free_port(),
        pacPort: free_port(),
        configs: vec![Server {
            server: "localhost".into(),
            server_port: ss_server.port(),
            password: common::PASSWORD.into(),
            method: common::DEFAULT_METHOD.into(),
            ..Default::default()
        }],
        onlineConfigSource: vec![url.clone()],
        ..Default::default()
    };
    let buffer = ss_core::logging::init(dir.path(), false);
    let (app, startup_error) = CoreController::start_with_auto_update_delay(
        dir.path().to_path_buf(),
        cfg,
        buffer,
        Duration::from_secs(3600),
    )
    .await;
    assert!(startup_error.is_none(), "{startup_error:?}");
    (dir, app, url)
}

/// 订阅下载放到独立任务：下载进行中其他命令照常处理，不必等网络。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_subscription_download_does_not_block_other_commands() {
    // 下载要等 3 秒；另一条命令必须在 2 秒内被处理
    const DOWNLOAD_DELAY: Duration = Duration::from_secs(3);
    const MUST_ANSWER_WITHIN: Duration = Duration::from_secs(2);

    let (_dir, app, url) = start_with_slow_subscription(DOWNLOAD_DELAY).await;
    let mut events = app.subscribe();

    // 更新单个来源：下载进行中发一条普通命令，它必须先于下载完成被处理
    app.send(Command::UpdateOnlineConfig {
        url,
        quiet: true,
    });
    app.send(Command::SetAutoCheckUpdate(true));
    let answered = tokio::time::timeout(MUST_ANSWER_WITHIN, next_config_changed(&mut events)).await;
    assert!(
        answered.is_ok_and(|cfg| cfg.autoCheckUpdate),
        "other commands must be handled while a subscription download is in flight"
    );
    assert_eq!(next_update_result(&mut events).await, Ok(1));

    // 全部更新：同样不阻塞
    app.send(Command::UpdateAllOnlineConfig { quiet: true });
    app.send(Command::SetAutoCheckUpdate(false));
    let answered = tokio::time::timeout(MUST_ANSWER_WITHIN, next_config_changed(&mut events)).await;
    assert!(
        answered.is_ok_and(|cfg| !cfg.autoCheckUpdate),
        "update-all must not block other commands"
    );
    assert!(next_update_all_failed(&mut events).await.is_empty());

    quit(&app).await;
}

/// 下载期间被移除的来源：下载结果不再应用，它的服务器不会去而复返。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_removed_during_its_download_is_not_applied() {
    let (_dir, app, url) = start_with_slow_subscription(Duration::from_secs(3)).await;
    let mut events = app.subscribe();

    app.send(Command::UpdateAllOnlineConfig { quiet: true });
    app.send(Command::RemoveOnlineConfig(url.clone()));
    assert!(next_update_all_failed(&mut events).await.is_empty());
    assert!(
        app.snapshot().configs.iter().all(|server| server.group != url),
        "a removed source must not come back with its download"
    );

    quit(&app).await;
}
