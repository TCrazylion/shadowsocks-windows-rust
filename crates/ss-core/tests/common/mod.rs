//! 回环测试环境（集成测试与 `loopback-server` 示例共用）：
//! 回声源站 + 进程内的 shadowsocks 服务端。
#![allow(dead_code)]

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use shadowsocks::config::ServerConfig;
use shadowsocks_service::config::{Config as SsConfig, ConfigType, ServerInstanceConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

pub const PASSWORD: &str = "ss-rust-loopback";
pub const DEFAULT_METHOD: &str = "aes-256-gcm";
/// 源站最小 HTTP 响应体
pub const HTTP_BODY: &str = "loopback-http-ok";

/// 源站：TCP 上"以 GET 开头的当作 HTTP 请求，其余原样回显"；UDP 原样回显。
/// 端口传 0 表示任选空闲端口。
pub async fn start_origin_on(tcp_port: u16, udp_port: u16) -> (SocketAddr, SocketAddr) {
    let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, tcp_port)).await.unwrap();
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, udp_port)).await.unwrap();
    let tcp_addr = tcp.local_addr().unwrap();
    let udp_addr = udp.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = tcp.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 2048];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if buf.starts_with(b"GET ") {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{HTTP_BODY}",
                        HTTP_BODY.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                } else {
                    let _ = stream.write_all(&buf[..n]).await;
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        loop {
            let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                break;
            };
            let _ = udp.send_to(&buf[..n], peer).await;
        }
    });
    (tcp_addr, udp_addr)
}

pub async fn start_origin() -> (SocketAddr, SocketAddr) {
    start_origin_on(0, 0).await
}

/// 进程内的 shadowsocks 服务端。端口传 0 表示任选空闲端口。
pub async fn start_ss_server_on(port: u16, method: &str) -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let server = ServerConfig::new(addr, PASSWORD, method.parse().unwrap()).unwrap();
    let mut config = SsConfig::new(ConfigType::Server);
    config.server.push(ServerInstanceConfig::with_server_config(server));
    tokio::spawn(async move {
        if let Err(e) = shadowsocks_service::server::run(config).await {
            eprintln!("ss server exited: {e}");
        }
    });
    wait_port(addr).await;
    addr
}

pub async fn start_ss_server(method: &str) -> SocketAddr {
    start_ss_server_on(0, method).await
}

/// 轮询直到端口可连（服务端异步启动）。
pub async fn wait_port(addr: SocketAddr) {
    for _ in 0..200 {
        if TcpStream::connect(addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} did not become reachable", addr);
}
