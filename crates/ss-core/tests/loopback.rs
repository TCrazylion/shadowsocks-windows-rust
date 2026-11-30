//! 回环端到端测试：进程内起 shadowsocks-service 的 server 端与回声源站，
//! 经 [`SsEngine`] 的本地 SOCKS5 端口验证 TCP / HTTP 明文 / HTTP CONNECT / UDP 链路。
//!
//! 这替代了"Cargo install ssserver + curl"的手工验证，可直接 `cargo test` 重复运行。

mod common;

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use common::PASSWORD;
use ss_core::config::{GuiConfig, Server};
use ss_core::ssengine::{EngineStartError, SsEngine, SUPPORTED_METHODS};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

const ECHO_TEXT: &[u8] = b"hello over shadowsocks";
const UDP_TEXT: &[u8] = b"udp over shadowsocks";

/// 一套回环环境：回声源站 + shadowsocks 服务端 + 本地引擎。
struct Loopback {
    /// 源站 TCP（回显 / 最小 HTTP）
    tcp_origin: SocketAddr,
    /// 源站 UDP（回显）
    udp_origin: SocketAddr,
    server: SocketAddr,
    /// 本地 SOCKS5/HTTP/UDP 代理端口
    proxy: SocketAddr,
    engine: SsEngine,
}

async fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn client_config(server: SocketAddr, method: &str, local_port: u16) -> GuiConfig {
    GuiConfig {
        localPort: local_port,
        configs: vec![Server {
            server: server.ip().to_string(),
            server_port: server.port(),
            password: PASSWORD.to_string(),
            method: method.to_string(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

async fn start_loopback(method: &str) -> Loopback {
    let (tcp_origin, udp_origin) = common::start_origin().await;
    let server = common::start_ss_server(method).await;
    let local_port = free_port().await;
    let cfg = client_config(server, method, local_port);
    let engine = SsEngine::start(&cfg, None).await.unwrap();
    let proxy: SocketAddr = format!("127.0.0.1:{local_port}").parse().unwrap();
    common::wait_port(proxy).await;
    Loopback {
        tcp_origin,
        udp_origin,
        server,
        proxy,
        engine,
    }
}

/// 读到 SOCKS5 应答的绑定地址末尾。
async fn skip_bound_address(stream: &mut TcpStream, kind: u8) {
    let skip = match kind {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await.unwrap();
            len[0] as usize + 2
        }
        other => panic!("unknown address type {other}"),
    };
    let mut rest = vec![0u8; skip];
    stream.read_exact(&mut rest).await.unwrap();
}

/// 建立一条经本地 SOCKS5 到 `host:port` 的 TCP 连接（地址以域名类型送出，由远端解析）。
async fn socks5_connect(proxy: SocketAddr, host: &str, port: u16) -> TcpStream {
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [0x05, 0x00], "socks5 greeting");

    let host = host.as_bytes();
    let mut request = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    request.extend_from_slice(host);
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await.unwrap();
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await.unwrap();
    assert_eq!(head[1], 0x00, "socks5 CONNECT reply {}", head[1]);
    skip_bound_address(&mut stream, head[3]).await;
    stream
}

async fn read_http_head(stream: &mut TcpStream) -> Vec<u8> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    head
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_relay_roundtrip_for_every_aead_method() {
    for method in SUPPORTED_METHODS.iter().filter(|m| **m != "plain") {
        let mut env = start_loopback(method).await;
        let mut stream = socks5_connect(env.proxy, "localhost", env.tcp_origin.port()).await;
        stream.write_all(ECHO_TEXT).await.unwrap();
        let mut echoed = vec![0u8; ECHO_TEXT.len()];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, ECHO_TEXT, "method {method}");
        env.engine.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_proxy_plain_and_connect_share_the_socks_port() {
    let mut env = start_loopback("aes-256-gcm").await;
    let origin = env.tcp_origin.port();

    // 明文 HTTP 代理请求（绝对形式），由引擎内置的 HTTP 处理器转发
    let mut stream = TcpStream::connect(env.proxy).await.unwrap();
    let request = format!(
        "GET http://127.0.0.1:{origin}/index.html HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(response.ends_with(common::HTTP_BODY), "{response}");

    // HTTP CONNECT：先拿到 200，随后同一条连接变成裸 TCP（此处直接打到回显源站）
    let mut stream = TcpStream::connect(env.proxy).await.unwrap();
    let request = format!("CONNECT localhost:{origin} HTTP/1.1\r\nHost: localhost:{origin}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let head = read_http_head(&mut stream).await;
    assert!(head.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&head));
    stream.write_all(ECHO_TEXT).await.unwrap();
    let mut echoed = vec![0u8; ECHO_TEXT.len()];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, ECHO_TEXT);

    env.engine.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn udp_relay_roundtrip() {
    let mut env = start_loopback("chacha20-ietf-poly1305").await;
    let std::net::IpAddr::V4(origin_v4) = env.udp_origin.ip() else {
        panic!("origin should listen on IPv4");
    };

    // 控制连接：UDP ASSOCIATE
    let mut control = TcpStream::connect(env.proxy).await.unwrap();
    control.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut reply = [0u8; 2];
    control.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [0x05, 0x00]);
    control
        .write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .unwrap();
    let mut head = [0u8; 4];
    control.read_exact(&mut head).await.unwrap();
    assert_eq!(head[1], 0x00, "socks5 UDP ASSOCIATE reply {}", head[1]);
    let mut bound = [0u8; 6];
    control.read_exact(&mut bound).await.unwrap();
    // 应答地址可能未指定（0.0.0.0），中继端口在本机
    let relay = SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        u16::from_be_bytes([bound[4], bound[5]]),
    ));

    // 客户端 UDP 套接字：向中继发送带 SOCKS5 UDP 头的数据报
    // RSV(2) FRAG(1) ATYP(1)=IPv4 ADDR(4) PORT(2) + 载荷
    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut packet = vec![0x00, 0x00, 0x00, 0x01];
    packet.extend_from_slice(&origin_v4.octets());
    packet.extend_from_slice(&env.udp_origin.port().to_be_bytes());
    packet.extend_from_slice(UDP_TEXT);
    client.send_to(&packet, relay).await.unwrap();

    let mut buf = vec![0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buf))
        .await
        .expect("udp echo timed out")
        .unwrap();
    assert_eq!(&buf[3..4], &[0x01], "address type");
    assert_eq!(&buf[n - UDP_TEXT.len()..n], UDP_TEXT, "udp payload");

    env.engine.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_restarts_on_the_same_port_and_reports_port_in_use() {
    let mut env = start_loopback("aes-128-gcm").await;
    let proxy = env.proxy;

    // stop() 返回时端口必须已经释放，随后同端口重启
    env.engine.stop().await;
    let cfg = client_config(env.server, "aes-128-gcm", proxy.port());
    let mut engine = SsEngine::start(&cfg, None).await.unwrap();
    common::wait_port(proxy).await;
    engine.stop().await;

    // 端口被别的程序占用：返回可读的错误而不是 panic
    let hogger = TcpListener::bind(proxy).await.unwrap();
    let error = SsEngine::start(&cfg, None).await.err().expect("should fail");
    assert!(
        matches!(error, EngineStartError::PortInUse(port) if port == proxy.port()),
        "{error}"
    );
    drop(hogger);
}
