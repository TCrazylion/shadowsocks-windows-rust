//! SIP008 订阅的控制器回环测试：进程内起 shadowsocks 服务端与订阅源站，
//! 控制器经引擎下载订阅，验证整组替换、选中项保持、来源管理、失败上报与启动后的自动更新。
//! 配置始终为"未启用系统代理"。

mod common;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ss_core::config::{GuiConfig, Server};
use ss_core::controller::{
    AppHandle, Command, CoreController, Event, OnlineConfigError, SourceStatus,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

/// 订阅里的服务器都指向回环 ss 服务端（这样选中订阅里的服务器后，经引擎的下载仍然通）：
/// A 用 `127.0.0.1`，B 用回环别名 `127.0.0.2`（服务端同时绑在这两个回环别名上）——同一个服务端，
/// 但作为选中项标识（host:port）两者不同，也都不同于用户自己的服务器（`localhost`）。
fn servers_json(ss_port: u16, remarks_a: &str, with_b: bool) -> String {
    let b = if with_b {
        format!(
            r#",
    {{"server": "127.0.0.2", "server_port": {ss_port}, "password": "{}", "method": "aes-256-gcm", "remarks": "B"}}"#,
            common::PASSWORD
        )
    } else {
        String::new()
    };
    format!(
        r#"{{
  "version": 1,
  "bytes_used": 329898119,
  "bytes_remaining": 689689,
  "servers": [
    {{"server": "127.0.0.1", "server_port": {ss_port}, "password": "{}", "method": "aes-256-gcm", "remarks": "{remarks_a}"}}{b}
  ]
}}"#,
        common::PASSWORD,
    )
}

/// 同时绑在 127.0.0.1 与 127.0.0.2 上的回环 ss 服务端：不绑通配地址，两个回环别名都能连到它。
async fn start_ss_server_on_loopback_aliases() -> u16 {
    use shadowsocks::config::ServerConfig;
    use shadowsocks_service::config::{Config as SsConfig, ConfigType, ServerInstanceConfig};

    let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let aliases = [Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 0, 0, 2)];
    let mut config = SsConfig::new(ConfigType::Server);
    for ip in aliases {
        let server = ServerConfig::new(
            SocketAddr::from((ip, port)),
            common::PASSWORD,
            "aes-256-gcm".parse().unwrap(),
        )
        .unwrap();
        config.server.push(ServerInstanceConfig::with_server_config(server));
    }
    tokio::spawn(async move {
        if let Err(e) = shadowsocks_service::server::run(config).await {
            eprintln!("ss server exited: {e}");
        }
    });
    for ip in aliases {
        let addr = SocketAddr::from((ip, port));
        tokio::time::timeout(Duration::from_secs(5), common::wait_port(addr))
            .await
            .unwrap();
    }
    port
}

/// 订阅源站。`/sub` 每次返回同一地址下的不同版本（A 的备注每次都变；B 只在第 1 次出现），
/// 其余路径返回 HTML（模拟登录页 / 错误页）。
async fn start_subscription_origin(ss_port: u16) -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let hits = hits.clone();
            tokio::spawn(async move {
                let _ = serve(stream, hits, ss_port).await;
            });
        }
    });
    addr
}

async fn serve(
    mut stream: tokio::net::TcpStream,
    hits: Arc<AtomicUsize>,
    ss_port: u16,
) -> std::io::Result<()> {
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).await.unwrap_or(0);
    let request = String::from_utf8_lossy(&buf[..n]).to_string();
    let path = request
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let body = match path.as_str() {
        "/sub" => {
            let hit = hits.fetch_add(1, Ordering::SeqCst) + 1;
            servers_json(ss_port, &format!("A{hit}"), hit == 1)
        }
        _ => "<html>please log in</html>".to_string(),
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

async fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// 一套回环环境：订阅源站 + ss 服务端 + 控制器（引擎在运行，订阅经引擎下载）。
struct Env {
    dir: tempfile::TempDir,
    app: AppHandle,
    origin: SocketAddr,
}

impl Env {
    fn url(&self, path: &str) -> String {
        format!("http://localhost:{}{path}", self.origin.port())
    }
}

async fn start(sources: Vec<String>, auto_update_delay: Duration) -> Env {
    let server = start_ss_server_on_loopback_aliases().await;
    let origin = start_subscription_origin(server).await;
    start_with_origin(server, origin, sources, auto_update_delay).await
}

async fn start_with_origin(
    server: u16,
    origin: SocketAddr,
    sources: Vec<String>,
    auto_update_delay: Duration,
) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GuiConfig {
        firstRun: false,
        enabled: false,
        localPort: free_port().await,
        pacPort: free_port().await,
        configs: vec![Server {
            server: "localhost".into(),
            server_port: server,
            password: common::PASSWORD.to_string(),
            method: "aes-256-gcm".into(),
            ..Default::default()
        }],
        onlineConfigSource: sources,
        ..Default::default()
    };
    let buffer = ss_core::logging::init(dir.path(), false);
    let (app, startup_error) = CoreController::start_with_auto_update_delay(
        dir.path().to_path_buf(),
        cfg,
        buffer,
        auto_update_delay,
    )
    .await;
    assert!(startup_error.is_none(), "{startup_error:?}");
    Env { dir, app, origin }
}

/// 等控制器处理完命令（它在 tokio 线程池上异步处理）。
async fn wait_until(mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("controller did not reach the expected state in time");
}

async fn next_update_result(
    events: &mut broadcast::Receiver<Event>,
) -> Result<usize, OnlineConfigError> {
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

async fn next_update_all_failed(events: &mut broadcast::Receiver<Event>) -> Vec<String> {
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

fn current_server(app: &AppHandle) -> Server {
    app.snapshot().current_server().cloned().expect("a selected server")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_replaces_the_group_and_keeps_the_selection_by_host_port() {
    let env = start(Vec::new(), Duration::from_secs(3600)).await;
    let app = env.app.clone();
    let url = env.url("/sub");

    let mut events = app.subscribe();
    app.send(Command::UpdateOnlineConfig {
        url: url.clone(),
        quiet: false,
    });
    assert_eq!(next_update_result(&mut events).await, Ok(2));

    let cfg = app.snapshot();
    let names: Vec<(&str, &str)> = cfg
        .configs
        .iter()
        .map(|s| (s.remarks.as_str(), s.group.as_str()))
        .collect();
    assert_eq!(names.len(), 3, "the user's own server plus two subscribed");
    assert_eq!(names[0], ("", ""), "ungrouped servers come first");
    assert!(names[1..].iter().all(|(_, group)| *group == url));
    assert_eq!(cfg.index, 0, "the user's own server stays selected");
    let saved = GuiConfig::load(env.dir.path());
    assert_eq!(saved.configs.len(), 3);
    assert!(
        saved.onlineConfigSource.is_empty(),
        "a one-off update does not register the source"
    );

    // 选中订阅里的 B，然后更新（第二版里 B 不在了）：选中项回到第 0 台
    let b_index = cfg.configs.iter().position(|s| s.remarks == "B").unwrap();
    app.send(Command::SelectServer(b_index));
    wait_until(|| current_server(&app).remarks == "B").await;
    app.send(Command::UpdateOnlineConfig {
        url: url.clone(),
        quiet: false,
    });
    assert_eq!(next_update_result(&mut events).await, Ok(1));
    let cfg = app.snapshot();
    let names: Vec<&str> = cfg.configs.iter().map(|s| s.remarks.as_str()).collect();
    assert_eq!(names, ["", "A2"]);
    assert_eq!(
        cfg.index, 0,
        "the selected server was replaced: back to the first one"
    );

    // 选中 A 再更新（A 的 host:port 不变，备注变了）：选中项保持，内容原位刷新
    let a_index = cfg.configs.iter().position(|s| s.remarks == "A2").unwrap();
    app.send(Command::SelectServer(a_index));
    wait_until(|| current_server(&app).remarks == "A2").await;
    app.send(Command::UpdateOnlineConfig {
        url: url.clone(),
        quiet: false,
    });
    assert_eq!(next_update_result(&mut events).await, Ok(1));
    let after = current_server(&app);
    assert_eq!(after.remarks, "A3", "content refreshed in place");
    assert_eq!(after.server, "127.0.0.1", "selection kept by host:port");
    assert_eq!(app.snapshot().index, a_index as i32);

    app.send(Command::Quit);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registered_sources_are_tracked_updated_immediately_and_removable() {
    let env = start(Vec::new(), Duration::from_secs(3600)).await;
    let app = env.app.clone();
    let url = env.url("/sub");

    // 保存来源列表：新来源立即更新（对 C# 的有意改进）
    app.send(Command::SaveOnlineConfigSource(vec![url.clone()]));
    wait_until(|| app.snapshot().configs.iter().any(|s| s.group == url)).await;

    let sources = app.online_sources();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].url, url);
    assert_eq!(sources[0].status, SourceStatus::Ok { count: 2 });
    assert_eq!(sources[0].usage.bytes_used, Some(329_898_119));
    assert_eq!(sources[0].usage.bytes_remaining, Some(689_689));
    assert_eq!(
        GuiConfig::load(env.dir.path()).onlineConfigSource,
        vec![url.clone()]
    );

    // "全部更新"：成功结束，failed 为空
    let mut events = app.subscribe();
    app.send(Command::UpdateAllOnlineConfig { quiet: false });
    assert_eq!(next_update_result(&mut events).await, Ok(1));
    assert!(next_update_all_failed(&mut events).await.is_empty());

    // 移除来源：订阅来的服务器一并移除，用户自己的服务器还在
    app.send(Command::RemoveOnlineConfig(url.clone()));
    wait_until(|| app.snapshot().onlineConfigSource.is_empty()).await;
    let cfg = app.snapshot();
    assert_eq!(cfg.configs.len(), 1);
    assert_eq!(cfg.configs[0].server, "localhost", "the user's own server survives");
    assert!(app.online_sources().is_empty());
    assert!(GuiConfig::load(env.dir.path()).onlineConfigSource.is_empty());

    app.send(Command::Quit);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_updates_are_reported_and_leave_the_servers_alone() {
    let env = start(Vec::new(), Duration::from_secs(3600)).await;
    let app = env.app.clone();
    let good = env.url("/sub");
    let bad = env.url("/bad");

    let mut events = app.subscribe();
    app.send(Command::SaveOnlineConfigSource(vec![good.clone(), bad.clone()]));
    let mut saw_bad = false;
    let mut saw_good = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !(saw_bad && saw_good) {
            if let Ok(Event::OnlineConfigUpdated { url, result, .. }) = events.recv().await {
                if url == bad {
                    assert!(
                        matches!(result, Err(OnlineConfigError::Parse(_))),
                        "HTML is not a subscription: {result:?}"
                    );
                    saw_bad = true;
                } else if url == good {
                    assert_eq!(result, Ok(2));
                    saw_good = true;
                }
            }
        }
    })
    .await
    .expect("both sources report");

    let statuses = app.online_sources();
    assert_eq!(statuses[0].status, SourceStatus::Ok { count: 2 });
    assert!(matches!(&statuses[1].status, SourceStatus::Failed { .. }));

    // "全部更新"：失败的来源列在汇总里
    let mut events = app.subscribe();
    app.send(Command::UpdateAllOnlineConfig { quiet: false });
    assert_eq!(next_update_result(&mut events).await, Ok(1));
    assert_eq!(next_update_all_failed(&mut events).await, vec![bad.clone()]);

    // 失败的来源不产生任何服务器
    let cfg = app.snapshot();
    assert!(cfg.configs.iter().all(|s| s.group != bad));
    assert_eq!(cfg.configs.iter().filter(|s| s.group == good).count(), 1);

    app.send(Command::Quit);
}

/// 对应 C# Program.cs：启动 10 秒后自动更新全部来源，失败只记日志（这里把延迟缩短）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sources_are_updated_automatically_after_startup() {
    let server = start_ss_server_on_loopback_aliases().await;
    let origin = start_subscription_origin(server).await;
    let url = format!("http://localhost:{}/sub", origin.port());
    let env = start_with_origin(
        server,
        origin,
        vec![url.clone()],
        Duration::from_millis(200),
    )
    .await;
    let app = env.app.clone();

    let mut events = app.subscribe();
    let quiet = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(Event::OnlineConfigUpdated { quiet, .. }) = events.recv().await {
                break quiet;
            }
        }
    })
    .await
    .expect("automatic update");
    assert!(quiet, "the startup update is quiet: no per-source notification");
    wait_until(|| {
        app.snapshot()
            .configs
            .iter()
            .filter(|s| s.group == url)
            .count()
            == 2
    })
    .await;
    assert_eq!(
        app.online_sources()[0].status,
        SourceStatus::Ok { count: 2 },
        "statuses are tracked for sources configured before startup"
    );

    app.send(Command::Quit);
}
