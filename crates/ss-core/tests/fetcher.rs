//! 下载器的回环测试：进程内起一个可编程的 HTTP 源站与 shadowsocks 服务端，
//! 经 [`Fetcher`]（走引擎的 SOCKS5 端口）验证路由、User-Agent、重定向、超时、
//! 体积上限与各类失败路径。不依赖任何外网地址。

mod common;

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use ss_core::config::{GuiConfig, Server};
use ss_core::net::{FetchError, Fetcher};
use ss_core::ssengine::SsEngine;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// 可编程源站：
/// - `/ua`        → 200，正文为请求里的 User-Agent
/// - `/redirect`  → 302 → `/ua`
/// - `/loop`      → 302 → `/loop`（无限重定向）
/// - `/slow`      → 2 秒后才应答
/// - `/big`       → 200，64 KiB 正文
/// - `/status/NNN`→ 状态码 NNN
async fn start_http_origin() -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = serve(stream).await;
            });
        }
    });
    addr
}

async fn serve(stream: TcpStream) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut head = String::new();
    // 读到空行为止；只处理一条请求就关闭（响应里带 Connection: close）
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        head.push_str(&line);
    }
    let mut lines = head.lines();
    let path = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let user_agent = headers.get("user-agent").cloned().unwrap_or_default();

    let (status, extra, body): (&str, &[(&str, &str)], Vec<u8>) = match path.as_str() {
        "/ua" => ("200 OK", &[], user_agent.into_bytes()),
        "/redirect" => ("302 Found", &[("Location", "/ua")], Vec::new()),
        "/loop" => ("302 Found", &[("Location", "/loop")], Vec::new()),
        "/slow" => {
            tokio::time::sleep(Duration::from_secs(2)).await;
            ("200 OK", &[], b"late".to_vec())
        }
        "/big" => ("200 OK", &[], vec![b'x'; 64 * 1024]),
        p if p.starts_with("/status/") => {
            let code = p.trim_start_matches("/status/");
            (match code {
                "404" => "404 Not Found",
                "503" => "503 Service Unavailable",
                _ => "500 Internal Server Error",
            }, &[], format!("status {code}").into_bytes())
        }
        _ => ("404 Not Found", &[], b"nope".to_vec()),
    };
    let mut response = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in extra {
        response.push_str(&format!("{k}: {v}\r\n"));
    }
    response.push_str("\r\n");
    writer.write_all(response.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.shutdown().await
}

/// 一套回环环境：HTTP 源站 + shadowsocks 服务端 + 本地引擎 + 经引擎转发的下载器。
struct Env {
    _engine: SsEngine,
    origin: SocketAddr,
    fetcher: Fetcher,
    proxy_port: u16,
}

async fn start_env() -> Env {
    let origin = start_http_origin().await;
    let server = common::start_ss_server("aes-256-gcm").await;
    let local_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg = GuiConfig {
        localPort: local_port,
        configs: vec![Server {
            server: server.ip().to_string(),
            server_port: server.port(),
            password: common::PASSWORD.to_string(),
            method: "aes-256-gcm".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let engine = SsEngine::start(&cfg, None).await.unwrap();
    let proxy: SocketAddr = format!("127.0.0.1:{local_port}").parse().unwrap();
    common::wait_port(proxy).await;
    let fetcher = Fetcher::new(&cfg, Some(local_port));
    Env {
        _engine: engine,
        origin,
        fetcher,
        proxy_port: local_port,
    }
}

impl Env {
    fn url(&self, path: &str) -> String {
        format!("http://localhost:{}{path}", self.origin.port())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fetches_through_the_engine_with_the_configured_user_agent() {
    let env = start_env().await;
    assert!(env.fetcher.proxies_through_engine());
    let body = env.fetcher.fetch(&env.url("/ua"), 1 << 20).await.unwrap();
    assert_eq!(
        String::from_utf8(body).unwrap(),
        env.fetcher.user_agent(),
        "the origin must see the config's User-Agent (host name resolved by the proxy)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn goes_direct_when_the_engine_is_not_running() {
    let origin = start_http_origin().await;
    let mut cfg = GuiConfig {
        userAgent: "direct-$version".into(),
        ..Default::default()
    };
    cfg.process();
    let fetcher = Fetcher::new(&cfg, None);
    assert!(!fetcher.proxies_through_engine());
    let body = fetcher
        .fetch(&format!("http://127.0.0.1:{}/ua", origin.port()), 1 << 20)
        .await
        .unwrap();
    assert_eq!(String::from_utf8(body).unwrap(), cfg.user_agent_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follows_redirects_up_to_the_limit() {
    let env = start_env().await;
    let body = env.fetcher.fetch(&env.url("/redirect"), 1 << 20).await.unwrap();
    assert_eq!(String::from_utf8(body).unwrap(), env.fetcher.user_agent());

    assert_eq!(
        env.fetcher.fetch(&env.url("/loop"), 1 << 20).await.unwrap_err(),
        FetchError::TooManyRedirects
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn times_out_when_the_origin_is_slow() {
    let env = start_env().await;
    let fetcher = env.fetcher.clone().with_timeouts(Duration::from_secs(5), Duration::from_millis(800));
    let started = std::time::Instant::now();
    assert_eq!(
        fetcher.fetch(&env.url("/slow"), 1 << 20).await.unwrap_err(),
        FetchError::Timeout
    );
    assert!(started.elapsed() < Duration::from_secs(2), "total timeout must fire before the origin answers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejects_bodies_over_the_limit() {
    let env = start_env().await;
    assert_eq!(
        env.fetcher.fetch(&env.url("/big"), 1024).await.unwrap_err(),
        FetchError::TooLarge { limit: 1024 }
    );
    let body = env.fetcher.fetch(&env.url("/big"), 1 << 20).await.unwrap();
    assert_eq!(body.len(), 64 * 1024);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reports_http_errors_with_their_status() {
    let env = start_env().await;
    assert_eq!(
        env.fetcher.fetch(&env.url("/status/503"), 1 << 20).await.unwrap_err(),
        FetchError::Status(503)
    );
    assert_eq!(
        env.fetcher.fetch(&env.url("/status/404"), 1 << 20).await.unwrap_err(),
        FetchError::Status(404)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fails_when_the_engine_port_is_closed() {
    let env = start_env().await;
    // 引擎端口填成一个没人监听的端口：请求确实会去连代理，而不是悄悄直连
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    assert_ne!(closed_port, env.proxy_port);
    let cfg = GuiConfig::default();
    // 本机对回环空端口的拒绝要 ~2 秒才返回（Windows 会重发 SYN），连接超时要留够
    let fetcher = Fetcher::new(&cfg, Some(closed_port))
        .with_timeouts(Duration::from_secs(5), Duration::from_secs(10));
    let error = fetcher.fetch(&env.url("/ua"), 1 << 20).await.unwrap_err();
    assert!(
        matches!(error, FetchError::Connect(_)),
        "expected a connection failure, got {error:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejects_non_http_urls_before_touching_the_network() {
    let cfg = GuiConfig::default();
    let fetcher = Fetcher::new(&cfg, None);
    for url in ["ftp://example.com/x", "file:///C:/Windows", "ss://abc@example.com:8388", ""] {
        assert!(
            matches!(fetcher.fetch(url, 1024).await.unwrap_err(), FetchError::InvalidUrl(_, _)),
            "{url:?} must be rejected"
        );
    }
}
