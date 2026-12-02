//! 正向代理的回环测试：进程内起一个最小 SOCKS5 上游（RFC 1928，可选 RFC 1929 用户名密码认证）、
//! shadowsocks 服务端与回声源站，验证引擎经上游到 ss 服务端的 TCP 链路、认证，
//! 以及上游不可用时不会退回直连。

mod common;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ss_core::config::{ForwardProxyConfig, GuiConfig, Server};
use ss_core::ssengine::SsEngine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const ECHO_TEXT: &[u8] = b"hello through the forward proxy";

/// 最小 SOCKS5 上游：只支持 CONNECT；`credentials` 为 `Some` 时要求用户名密码认证。
/// 记录收到的 CONNECT 目标与认证失败次数，供断言"流量确实经过了上游"。
struct Socks5Upstream {
    addr: SocketAddr,
    connects: Arc<Mutex<Vec<(String, u16)>>>,
    rejected: Arc<Mutex<usize>>,
}

async fn start_socks5_upstream(credentials: Option<(&str, &str)>) -> Socks5Upstream {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connects = Arc::new(Mutex::new(Vec::new()));
    let rejected = Arc::new(Mutex::new(0));
    let credentials = credentials.map(|(u, p)| (u.to_string(), p.to_string()));
    let (connects_task, rejected_task) = (connects.clone(), rejected.clone());
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let connects = connects_task.clone();
            let rejected = rejected_task.clone();
            let credentials = credentials.clone();
            tokio::spawn(async move {
                let _ = serve(stream, credentials, connects, rejected).await;
            });
        }
    });
    Socks5Upstream {
        addr,
        connects,
        rejected,
    }
}

async fn read_port(stream: &mut TcpStream) -> std::io::Result<u16> {
    let mut p = [0u8; 2];
    stream.read_exact(&mut p).await?;
    Ok(u16::from_be_bytes(p))
}

async fn serve(
    mut client: TcpStream,
    credentials: Option<(String, String)>,
    connects: Arc<Mutex<Vec<(String, u16)>>>,
    rejected: Arc<Mutex<usize>>,
) -> std::io::Result<()> {
    // 问候：版本、方法数、方法列表
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Ok(());
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await?;
    client
        .write_all(&[0x05, if credentials.is_some() { 0x02 } else { 0x00 }])
        .await?;

    if let Some((user, pass)) = credentials {
        // RFC 1929：版本、用户名长度、用户名、密码长度、密码
        let mut version = [0u8; 2];
        client.read_exact(&mut version).await?;
        let mut name = vec![0u8; version[1] as usize];
        client.read_exact(&mut name).await?;
        let mut plen = [0u8; 1];
        client.read_exact(&mut plen).await?;
        let mut password = vec![0u8; plen[0] as usize];
        client.read_exact(&mut password).await?;
        let ok = version[0] == 0x01 && name == user.as_bytes() && password == pass.as_bytes();
        client
            .write_all(&[0x01, u8::from(!ok)])
            .await?;
        if !ok {
            *rejected.lock().unwrap() += 1;
            return client.shutdown().await;
        }
    }

    // 请求：版本、命令 CONNECT、保留、地址类型
    let mut request = [0u8; 4];
    client.read_exact(&mut request).await?;
    if request[0] != 0x05 || request[1] != 0x01 {
        return Ok(());
    }
    let (host, port) = match request[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip).await?;
            (Ipv4Addr::from(ip).to_string(), read_port(&mut client).await?)
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            client.read_exact(&mut name).await?;
            (
                String::from_utf8_lossy(&name).to_string(),
                read_port(&mut client).await?,
            )
        }
        _ => return Ok(()),
    };
    connects.lock().unwrap().push((host.clone(), port));

    // 应答：版本、状态、保留、地址类型 IPv4、地址 0、端口 0
    const REPLY: [u8; 4] = [0x05, 0x00, 0x00, 0x01];
    let mut upstream = match TcpStream::connect((host.as_str(), port)).await {
        Ok(stream) => {
            let mut reply = REPLY.to_vec();
            reply.extend_from_slice(&[0; 6]);
            client.write_all(&reply).await?;
            stream
        }
        Err(_) => {
            // 一般性失败（0x01）
            let mut reply = REPLY.to_vec();
            reply[1] = 0x01;
            reply.extend_from_slice(&[0; 6]);
            client.write_all(&reply).await?;
            return client.shutdown().await;
        }
    };
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

async fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn proxy_to(addr: SocketAddr, auth: Option<(&str, &str)>) -> ForwardProxyConfig {
    let mut proxy = ForwardProxyConfig {
        useProxy: true,
        proxyType: ForwardProxyConfig::PROXY_SOCKS5,
        proxyServer: addr.ip().to_string(),
        proxyPort: addr.port(),
        ..Default::default()
    };
    if let Some((user, pass)) = auth {
        proxy.useAuth = true;
        proxy.authUser = user.into();
        proxy.authPwd = pass.into();
    }
    proxy
}

/// 本地引擎（经上游）+ 回声源站的端口。
struct Env {
    engine: SsEngine,
    /// 本地 SOCKS5 端口
    proxy: SocketAddr,
    /// ss 服务端的端口（上游应当被要求连到它）
    ss_port: u16,
    /// 回声源站
    origin: SocketAddr,
}

async fn start_env(proxy: ForwardProxyConfig) -> Env {
    let (origin, _udp_origin) = common::start_origin().await;
    let server = common::start_ss_server("aes-256-gcm").await;
    let cfg = GuiConfig {
        localPort: free_port().await,
        proxy,
        configs: vec![Server {
            server: server.ip().to_string(),
            server_port: server.port(),
            password: common::PASSWORD.to_string(),
            method: "aes-256-gcm".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let engine = SsEngine::start(&cfg, None)
        .await
        .unwrap_or_else(|e| panic!("engine with a forward proxy must start: {e}"));
    let proxy: SocketAddr = format!("127.0.0.1:{}", cfg.localPort).parse().unwrap();
    common::wait_port(proxy).await;
    Env {
        engine,
        proxy,
        ss_port: server.port(),
        origin,
    }
}

/// 经本地引擎发 SOCKS5 CONNECT，读完应答头；返回应答状态字节（`None` 表示对端直接断开）。
async fn connect_status(env: &Env) -> Option<u8> {
    let mut stream = TcpStream::connect(env.proxy).await.unwrap();
    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [0x05, 0x00]);
    let host = b"localhost";
    let mut request = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    request.extend_from_slice(host);
    request.extend_from_slice(&env.origin.port().to_be_bytes());
    stream.write_all(&request).await.unwrap();
    let mut head = [0u8; 4];
    match stream.read_exact(&mut head).await {
        Ok(_) => Some(head[1]),
        Err(_) => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_relay_travels_through_the_socks5_upstream() {
    let upstream = start_socks5_upstream(None).await;
    let mut env = start_env(proxy_to(upstream.addr, None)).await;

    let mut stream = common::socks5_connect(env.proxy, "localhost", env.origin.port()).await;
    stream.write_all(ECHO_TEXT).await.unwrap();
    let mut echoed = vec![0u8; ECHO_TEXT.len()];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, ECHO_TEXT);

    // 上游被要求连到的正是 ss 服务端
    let connects = upstream.connects.lock().unwrap().clone();
    assert!(
        connects.iter().any(|(_, port)| *port == env.ss_port),
        "the upstream must be asked to reach the ss server, saw {connects:?}"
    );
    env.engine.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upstream_credentials_are_sent() {
    let upstream = start_socks5_upstream(Some(("alice", "s3cret"))).await;
    let mut env = start_env(proxy_to(upstream.addr, Some(("alice", "s3cret")))).await;

    let mut stream = common::socks5_connect(env.proxy, "localhost", env.origin.port()).await;
    stream.write_all(ECHO_TEXT).await.unwrap();
    let mut echoed = vec![0u8; ECHO_TEXT.len()];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, ECHO_TEXT);
    assert_eq!(*upstream.rejected.lock().unwrap(), 0);
    env.engine.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_credentials_fail_instead_of_falling_back_to_direct() {
    let upstream = start_socks5_upstream(Some(("alice", "s3cret"))).await;
    let mut env = start_env(proxy_to(upstream.addr, Some(("alice", "wrong")))).await;

    // 上游拒绝认证 → 引擎到 ss 服务端的连接建不起来 → 客户端的 CONNECT 失败或被断开
    let status = connect_status(&env).await;
    assert!(
        status != Some(0x00),
        "the relay must fail, got status {status:?}"
    );
    assert_eq!(*upstream.rejected.lock().unwrap(), 1);
    env.engine.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreachable_upstream_blocks_the_relay() {
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    let mut env = start_env(proxy_to(
        SocketAddr::from((Ipv4Addr::LOCALHOST, closed_port)),
        None,
    ))
    .await;

    // 本机对回环空端口的拒绝要 ~2 秒才返回，留够时间
    let status = tokio::time::timeout(Duration::from_secs(20), connect_status(&env))
        .await
        .expect("the relay must fail rather than hang");
    assert_ne!(status, Some(0x00), "must not fall back to a direct connection");
    env.engine.stop().await;
}
