//! 引擎桥：把 `GuiConfig` 映射为 `shadowsocks-service` 的本地服务配置并托管其生命周期。
//!
//! 对应 C# 版的 `Listener` + `TCPRelay` + `UDPRelay`（由引擎 crate 一并承担：
//! SOCKS4/5 与 HTTP 在同一端口自动检测，UDP relay 同端口），以及 Privoxy 的
//! HTTP 代理职能（引擎原生支持，无需子进程）。
//!
//! reload 语义：abort 承载 `Server::run()` 的 tokio 任务。run() future 被 drop 时，
//! 内部 `ServerHandle` 级联 abort 各监听子任务。子任务真正被丢弃（监听套接字关闭）
//! 是异步完成的，所以 [`SsEngine::stop`] 在外层任务结束后还会等到端口确实不可连接。
//! 已经建立的连接不会被切断，它们自然结束（与 C# `Listener.Stop()` 一致）。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use shadowsocks::config::{Mode, ServerAddr, ServerConfig};
use shadowsocks::crypto::CipherKind;
use shadowsocks_service::config::{
    Config as SsConfig, ConfigType, LocalConfig, LocalInstanceConfig, OutboundProxy,
    OutboundProxyAuth, OutboundProxyProtocol, ProtocolType, ServerInstanceConfig,
};
use shadowsocks_service::local;
use shadowsocks_service::net::FlowStat;

use crate::config::{ForwardProxyConfig, ForwardProxyError, GuiConfig};

/// 引擎实际支持的加密方法列表（供 GUI 下拉框与校验使用）。
/// 与 C# 版的差异：引擎（shadowsocks-crypto）不支持 `aes-192-gcm`
/// （该算法从未进入 Shadowsocks 官方规范），此处不列出。
pub const SUPPORTED_METHODS: &[&str] = &[
    "aes-128-gcm",
    "aes-256-gcm",
    "chacha20-ietf-poly1305",
    "xchacha20-ietf-poly1305",
    "plain",
];

pub fn is_supported_method(method: &str) -> bool {
    method.trim().parse::<CipherKind>().is_ok()
}

/// 引擎启动失败原因（对应 C# `Reload()` catch 块里对 SocketException 的翻译）。
/// 文案由界面层按语言生成；这里的 Display 只用于日志，保持英文。
#[derive(Debug, Clone, thiserror::Error)]
pub enum EngineStartError {
    #[error("server address is empty")]
    EmptyServer,
    #[error("port {0} already in use")]
    PortInUse(u16),
    #[error("port {0} is reserved by system")]
    PortReserved(u16),
    #[error("unsupported encryption method {method:?}")]
    UnsupportedMethod { method: String },
    #[error("invalid forward proxy: {0}")]
    InvalidForwardProxy(#[from] ForwardProxyError),
    #[error("local server failed to start: {0}")]
    Other(String),
}

/// 运行中的引擎（SOCKS5/HTTP/UDP 本地服务）。
pub struct SsEngine {
    task: Option<tokio::task::JoinHandle<()>>,
    /// 回环形式的监听地址，用于探测端口是否已释放
    probe_addr: SocketAddr,
    /// 引擎累计流量统计句柄
    flow_stat: Arc<FlowStat>,
}

impl SsEngine {
    /// 构建并启动引擎。`plugin_endpoint`：当前服务器配置了 SIP003 插件时，
    /// 插件监听的本地端点（引擎把流量发往此处，由插件转发到真实服务器）。
    pub async fn start(
        cfg: &GuiConfig,
        plugin_endpoint: Option<SocketAddr>,
    ) -> Result<Self, EngineStartError> {
        let config = build_config(cfg, plugin_endpoint)?;

        // 端口被占时的短暂重试：覆盖上一代引擎刚释放端口的窗口
        const ATTEMPTS: usize = 10;
        let mut last_err: Option<std::io::Error> = None;
        for attempt in 0..ATTEMPTS {
            match local::Server::new(config.clone()).await {
                Ok(server) => {
                    let flow_stat = server.server_balancer().context().flow_stat();
                    let task = tokio::spawn(async move {
                        if let Err(e) = server.run().await {
                            tracing::error!("local server terminated with error: {e}");
                        }
                    });
                    tracing::info!(
                        "engine started on {} ({} server(s))",
                        bind_desc(cfg),
                        config.server.len()
                    );
                    return Ok(Self {
                        task: Some(task),
                        // 监听只可能是 127.0.0.1 或 0.0.0.0，回环地址都能探到
                        probe_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, cfg.localPort)),
                        flow_stat,
                    });
                }
                Err(e) => {
                    let retryable = e.kind() == std::io::ErrorKind::AddrInUse;
                    tracing::warn!("engine start attempt {} failed: {e}", attempt + 1);
                    let stop = !retryable;
                    last_err = Some(e);
                    if stop {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
        let last_err = last_err.unwrap_or_else(|| std::io::Error::other("unknown error"));
        Err(match last_err.kind() {
            std::io::ErrorKind::AddrInUse => EngineStartError::PortInUse(cfg.localPort),
            std::io::ErrorKind::PermissionDenied => EngineStartError::PortReserved(cfg.localPort),
            _ => EngineStartError::Other(last_err.to_string()),
        })
    }

    pub fn is_running(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// 引擎累计流量统计句柄（供 crate 内与集成测试读取）。
    pub fn flow_stat(&self) -> Arc<FlowStat> {
        Arc::clone(&self.flow_stat)
    }

    /// 引擎累计发送与接收字节数 `(tx, rx)`。
    pub fn flow_totals(&self) -> (u64, u64) {
        (self.flow_stat.tx(), self.flow_stat.rx())
    }

    /// 停止引擎（幂等）。返回时监听端口已经释放，可以在同一端口上立即重启。
    pub async fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            // 外层任务结束只代表级联 abort 已发出，监听子任务可能还在被丢弃的途中
            let _ = task.await;
            wait_port_released(self.probe_addr).await;
            tracing::info!("engine stopped on a released port");
        }
    }
}

/// 轮询直到 `addr` 拒绝连接（即不再有监听），最多等 [`RELEASE_TIMEOUT`]。
async fn wait_port_released(addr: SocketAddr) {
    const RELEASE_TIMEOUT: Duration = Duration::from_secs(2);
    let deadline = tokio::time::Instant::now() + RELEASE_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), tokio::net::TcpStream::connect(addr)).await {
            // 连得上：还有监听在，稍后再看
            Ok(Ok(_stream)) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // 拒绝连接 = 端口已释放；其他错误（超时等）也没有继续等的意义
            _ => return,
        }
    }
    tracing::warn!("local port {} is still accepting connections after stop", addr.port());
}

fn bind_desc(cfg: &GuiConfig) -> String {
    let host = if cfg.shareOverLan { "0.0.0.0" } else { "127.0.0.1" };
    format!("{host}:{}", cfg.localPort)
}

/// `GuiConfig` → 引擎 `Config`（仅当前选中的服务器；策略/负载均衡在 M2 接入）。
pub fn build_config(
    cfg: &GuiConfig,
    plugin_endpoint: Option<SocketAddr>,
) -> Result<SsConfig, EngineStartError> {
    let server = cfg.current_server_or_default();
    if server.server.trim().is_empty() {
        return Err(EngineStartError::EmptyServer);
    }

    let mut config = SsConfig::new(ConfigType::Local);

    // ---- 本地 SOCKS5/HTTP/UDP 端口 ----
    let bind_ip: IpAddr = if cfg.shareOverLan { "0.0.0.0" } else { "127.0.0.1" }
        .parse()
        .expect("static bind ip");
    let mut local = LocalConfig::new(ProtocolType::Socks);
    local.addr = Some(ServerAddr::from(SocketAddr::new(bind_ip, cfg.localPort)));
    // LocalConfig 默认 TcpOnly：C# 版同时提供 UDP relay
    local.mode = Mode::TcpAndUdp;
    config.local.push(LocalInstanceConfig::with_local_config(local));

    // ---- 当前服务器 ----
    let addr = match plugin_endpoint {
        Some(ep) => ServerAddr::from(ep),
        None => ServerAddr::from((server.server.trim().to_string(), server.server_port)),
    };
    let method: CipherKind = server.method.trim().parse().map_err(|_| {
        EngineStartError::UnsupportedMethod {
            method: server.method.clone(),
        }
    })?;
    let mut sc = ServerConfig::new(addr, server.password.clone(), method)
        .map_err(|e| EngineStartError::Other(format!("invalid server config: {e}")))?;
    // 到服务器的 TCP 握手超时（对应 C# Server.timeout）
    sc.set_timeout(Duration::from_secs(server.timeout.max(1) as u64));
    config.server.push(ServerInstanceConfig::with_server_config(sc));

    // 正向代理（对应 C# TCPRelay 里 useProxy 的分支）：当前服务器带插件时直连插件端点，不经上游
    if plugin_endpoint.is_none() {
        config.outbound_proxy = forward_proxy_chain(&cfg.proxy)?;
    }

    Ok(config)
}

/// `ForwardProxyConfig` → 引擎的全局上游链（单跳）。未启用时为空链（直连）。
fn forward_proxy_chain(proxy: &ForwardProxyConfig) -> Result<Vec<OutboundProxy>, ForwardProxyError> {
    if !proxy.useProxy {
        return Ok(Vec::new());
    }
    proxy.validate()?;
    let protocol = match proxy.proxyType {
        ForwardProxyConfig::PROXY_HTTP => OutboundProxyProtocol::Http,
        _ => OutboundProxyProtocol::Socks5,
    };
    let auth = proxy.has_auth().then(|| OutboundProxyAuth {
        username: proxy.authUser.trim().to_string(),
        password: proxy.authPwd.clone(),
    });
    Ok(vec![OutboundProxy {
        protocol,
        host: proxy.proxyServer.trim().to_string(),
        port: proxy.proxyPort,
        auth,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Server;

    fn base_config() -> GuiConfig {
        GuiConfig {
            configs: vec![Server {
                server: "example.com".into(),
                server_port: 8388,
                password: "pass".into(),
                method: "chacha20-ietf-poly1305".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn builds_config_with_selected_server() {
        let cfg = base_config();
        let config = build_config(&cfg, None).unwrap();
        assert_eq!(config.local.len(), 1);
        assert_eq!(config.server.len(), 1);
        assert_eq!(
            config.server[0].config.addr(),
            &ServerAddr::from(("example.com".to_string(), 8388u16))
        );
    }

    #[test]
    fn plugin_server_points_at_plugin_endpoint() {
        let mut cfg = base_config();
        cfg.configs[0].plugin = "obfs-local".into();
        let endpoint = SocketAddr::from(([127, 0, 0, 1], 54321u16));
        let config = build_config(&cfg, Some(endpoint)).unwrap();
        assert_eq!(
            config.server[0].config.addr(),
            &ServerAddr::from(endpoint)
        );
    }

    #[test]
    fn rejects_unsupported_method() {
        let mut cfg = base_config();
        cfg.configs[0].method = "rc4-md5".into();
        assert!(build_config(&cfg, None).is_err());
    }

    #[test]
    fn supported_methods_match_csharp_set() {
        for m in SUPPORTED_METHODS {
            assert!(is_supported_method(m), "{m} should be supported");
        }
        assert!(!is_supported_method("rc4-md5"));
        assert!(!is_supported_method("bf-cfb"));
    }

    #[test]
    fn empty_server_rejected() {
        let cfg = GuiConfig::default();
        assert!(build_config(&cfg, None).is_err());
    }

    fn proxy_cfg(proxy: ForwardProxyConfig) -> GuiConfig {
        GuiConfig {
            proxy,
            ..base_config()
        }
    }

    #[test]
    fn forward_proxy_maps_to_the_engine_chain() {
        // 未启用：空链
        let config = build_config(&proxy_cfg(ForwardProxyConfig::default()), None).unwrap();
        assert!(config.outbound_proxy.is_empty());

        // SOCKS5，不带认证
        let socks = ForwardProxyConfig {
            useProxy: true,
            proxyType: 0,
            proxyServer: " 127.0.0.1 ".into(),
            proxyPort: 1081,
            ..Default::default()
        };
        let config = build_config(&proxy_cfg(socks.clone()), None).unwrap();
        assert_eq!(
            config.outbound_proxy,
            vec![OutboundProxy {
                protocol: OutboundProxyProtocol::Socks5,
                host: "127.0.0.1".into(),
                port: 1081,
                auth: None,
            }]
        );

        // HTTP，带认证（C# 的 useAuth 从不被窗口设置，以用户名 + 密码都非空为准）
        let http = ForwardProxyConfig {
            useProxy: true,
            proxyType: 1,
            proxyServer: "corp".into(),
            proxyPort: 3128,
            useAuth: false,
            authUser: " alice ".into(),
            authPwd: "pw".into(),
            ..Default::default()
        };
        let config = build_config(&proxy_cfg(http), None).unwrap();
        assert_eq!(
            config.outbound_proxy,
            vec![OutboundProxy {
                protocol: OutboundProxyProtocol::Http,
                host: "corp".into(),
                port: 3128,
                auth: Some(OutboundProxyAuth {
                    username: "alice".into(),
                    password: "pw".into(),
                }),
            }]
        );

        // 只填了用户名：拒绝启动，而不是带一个残缺的认证去连
        let broken = ForwardProxyConfig {
            useProxy: true,
            proxyServer: "corp".into(),
            proxyPort: 3128,
            authUser: "alice".into(),
            ..Default::default()
        };
        assert!(matches!(
            build_config(&proxy_cfg(broken), None),
            Err(EngineStartError::InvalidForwardProxy(
                ForwardProxyError::IncompleteAuth
            ))
        ));

        // 当前服务器带插件：直连插件端点，不设上游
        let endpoint = SocketAddr::from(([127, 0, 0, 1], 54321u16));
        let mut with_plugin = proxy_cfg(socks);
        with_plugin.configs[0].plugin = "obfs-local".into();
        let config = build_config(&with_plugin, Some(endpoint)).unwrap();
        assert!(config.outbound_proxy.is_empty());
    }
}
