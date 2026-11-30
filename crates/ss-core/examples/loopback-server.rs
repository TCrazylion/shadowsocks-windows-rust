//! 手工联调用的回环环境：在本机起一个 shadowsocks 服务端和回声源站，
//! 供真实的 ss-rust.exe 做端到端验证（自动化版本见 `tests/loopback.rs`）。
//!
//! 用法：`cargo run -p ss-core --example loopback-server`
//! - shadowsocks 服务端：127.0.0.1:8388，密码 `ss-rust-loopback`，加密 `aes-256-gcm`
//! - 源站 TCP（回显 / 最小 HTTP）：127.0.0.1:18080
//! - 源站 UDP（回显）：127.0.0.1:18081
//!
//! 进程运行到被杀为止。

#[path = "../tests/common/mod.rs"]
mod common;

#[tokio::main]
async fn main() {
    let (tcp_origin, udp_origin) = common::start_origin_on(18080, 18081).await;
    let server = common::start_ss_server_on(8388, common::DEFAULT_METHOD).await;
    println!("ss server   : {} ({} / {})", server, common::PASSWORD, common::DEFAULT_METHOD);
    println!("tcp origin  : {tcp_origin}");
    println!("udp origin  : {udp_origin}");
    std::future::pending::<()>().await;
}
