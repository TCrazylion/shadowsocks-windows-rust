//! 回环端到端测试：进程内起 shadowsocks-service 的 server 端与回声源站，
//! 经 [`SsEngine`] 的本地 SOCKS5 端口验证 TCP / HTTP 明文 / HTTP CONNECT / UDP 链路。
//!
//! 这替代了"Cargo install ssserver + curl"的手工验证，可直接 `cargo test` 重复运行。

mod common;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use common::PASSWORD;
use shadowsocks::crypto::CipherKind;
use ss_core::config::{GuiConfig, Server};
use ss_core::ssengine::{EngineStartError, METHOD_GROUPS, SsEngine, system_ipv6_available};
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

/// AEAD-2022 算法要求密码是与密钥等长的标准 Base64（带 `=` 填充），
/// 其余算法沿用 [`PASSWORD`]。
fn password_for_method(method: &str) -> String {
    if !method.starts_with("2022-") {
        return PASSWORD.to_string();
    }
    let key_len = method.parse::<CipherKind>().unwrap().key_len();
    let key = vec![0xA5u8; key_len];
    STANDARD.encode(key)
}

async fn start_loopback(method: &str) -> Loopback {
    let password = password_for_method(method);
    let (tcp_origin, udp_origin) = common::start_origin().await;
    let server = common::start_ss_server_with_password(method, &password).await;
    let local_port = free_port().await;
    let mut cfg = client_config(server, method, local_port);
    cfg.configs[0].password = password;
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

/// 同 [`start_loopback`]，但 `isIPv6Enabled: true`、代理地址取 `[::1]`。
async fn start_loopback_v6(method: &str) -> Loopback {
    let password = password_for_method(method);
    let (tcp_origin, udp_origin) = common::start_origin().await;
    let server = common::start_ss_server_with_password(method, &password).await;
    let local_port = free_port().await;
    let mut cfg = client_config(server, method, local_port);
    cfg.configs[0].password = password;
    cfg.isIPv6Enabled = true;
    let engine = SsEngine::start(&cfg, None).await.unwrap();
    let proxy: SocketAddr = format!("[::1]:{local_port}").parse().unwrap();
    common::wait_port(proxy).await;
    Loopback {
        tcp_origin,
        udp_origin,
        server,
        proxy,
        engine,
    }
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
    for method in METHOD_GROUPS.iter().copied().flatten().filter(|m| **m != "plain") {
        let mut env = start_loopback(method).await;
        let mut stream = common::socks5_connect(env.proxy, "localhost", env.tcp_origin.port()).await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_stat_increases_after_proxied_transfer() {
    let mut env = start_loopback("aes-256-gcm").await;
    let (tx0, rx0) = env.engine.flow_totals();

    let mut stream = common::socks5_connect(env.proxy, "localhost", env.tcp_origin.port()).await;
    stream.write_all(ECHO_TEXT).await.unwrap();
    let mut echoed = vec![0u8; ECHO_TEXT.len()];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, ECHO_TEXT);

    let (tx1, rx1) = env.engine.flow_totals();
    let payload_len = ECHO_TEXT.len() as u64;
    assert!(tx1 >= tx0 + payload_len, "tx did not grow: {tx0} -> {tx1}");
    assert!(rx1 >= rx0 + payload_len, "rx did not grow: {rx0} -> {rx1}");

    env.engine.stop().await;
}

/// 解析 SOCKS5 应答的绑定地址。未指定地址（0.0.0.0 / ::）换成对应回环；
/// v4-mapped 换回 IPv4（测试客户端不持有双栈套接字）。
async fn read_bound_addr(stream: &mut TcpStream, atyp: u8) -> SocketAddr {
    match atyp {
        0x01 => {
            let mut octets = [0u8; 4];
            let mut port = [0u8; 2];
            stream.read_exact(&mut octets).await.unwrap();
            stream.read_exact(&mut port).await.unwrap();
            let ip = Ipv4Addr::from(octets);
            let ip = if ip.is_unspecified() { Ipv4Addr::LOCALHOST } else { ip };
            SocketAddr::from((ip, u16::from_be_bytes(port)))
        }
        0x04 => {
            let mut octets = [0u8; 16];
            let mut port = [0u8; 2];
            stream.read_exact(&mut octets).await.unwrap();
            stream.read_exact(&mut port).await.unwrap();
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_be_bytes(port);
            if let Some(v4) = ip.to_ipv4_mapped() {
                SocketAddr::from((v4, port))
            } else if ip.is_unspecified() {
                SocketAddr::from((Ipv6Addr::LOCALHOST, port))
            } else {
                SocketAddr::from((ip, port))
            }
        }
        other => panic!("unexpected bound address type {other}"),
    }
}

/// V2：IPv6 开启、未共享 —— 经 `[::1]` 的 SOCKS5 完成 TCP 回声，
/// 同一配置下经 `127.0.0.1` 仍能完成（自动化不绑通配地址，共享模式不在其中）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ipv6_enabled_tcp_relay_reaches_loopback_v6_and_v4() {
    if !system_ipv6_available() {
        println!("SKIP: no usable IPv6 on this system");
        return;
    }
    let mut env = start_loopback_v6("aes-256-gcm").await;

    let mut stream = common::socks5_connect(env.proxy, "localhost", env.tcp_origin.port()).await;
    stream.write_all(ECHO_TEXT).await.unwrap();
    let mut echoed = vec![0u8; ECHO_TEXT.len()];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, ECHO_TEXT, "tcp echo via [::1]");

    let proxy_v4: SocketAddr = format!("127.0.0.1:{}", env.proxy.port()).parse().unwrap();
    let mut stream = common::socks5_connect(proxy_v4, "localhost", env.tcp_origin.port()).await;
    stream.write_all(ECHO_TEXT).await.unwrap();
    let mut echoed = vec![0u8; ECHO_TEXT.len()];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, ECHO_TEXT, "tcp echo via 127.0.0.1");

    env.engine.stop().await;
}

/// V3：IPv6 开启、未共享 —— UDP ASSOCIATE 控制连接走 `[::1]`，UDP 回声经 `[::1]` 完成。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ipv6_enabled_udp_relay_via_loopback_v6() {
    if !system_ipv6_available() {
        println!("SKIP: no usable IPv6 on this system");
        return;
    }
    let mut env = start_loopback_v6("chacha20-ietf-poly1305").await;
    let IpAddr::V4(origin_v4) = env.udp_origin.ip() else {
        panic!("origin should listen on IPv4");
    };

    // 控制连接经 [::1]
    let mut control = TcpStream::connect(env.proxy).await.unwrap();
    control.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut reply = [0u8; 2];
    control.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [0x05, 0x00]);

    // UDP ASSOCIATE：DST.ADDR 用与控制连接同族的未指定地址（ATYP=IPv6）
    let mut associate = vec![0x05, 0x03, 0x00, 0x04];
    associate.extend_from_slice(&[0u8; 18]);
    control.write_all(&associate).await.unwrap();
    let mut head = [0u8; 4];
    control.read_exact(&mut head).await.unwrap();
    assert_eq!(head[1], 0x00, "socks5 UDP ASSOCIATE reply {}", head[1]);
    let relay = read_bound_addr(&mut control, head[3]).await;

    // 客户端 UDP 套接字的族跟随中继地址
    let client = if relay.is_ipv6() {
        UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap()
    } else {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
    };
    // SOCKS5 UDP 头：RSV(2) FRAG(1) ATYP(1)=IPv4 ADDR(4) PORT(2) + 载荷
    let mut packet = vec![0x00, 0x00, 0x00, 0x01];
    packet.extend_from_slice(&origin_v4.octets());
    packet.extend_from_slice(&env.udp_origin.port().to_be_bytes());
    packet.extend_from_slice(UDP_TEXT);
    client.send_to(&packet, relay).await.unwrap();

    let mut buf = vec![0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buf))
        .await
        .expect("udp echo via [::1] timed out")
        .unwrap();
    assert_eq!(&buf[n - UDP_TEXT.len()..n], UDP_TEXT, "udp payload via [::1]");

    env.engine.stop().await;
}
