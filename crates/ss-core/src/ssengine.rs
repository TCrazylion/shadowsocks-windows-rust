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

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use shadowsocks::config::{Mode, ServerAddr, ServerConfig, ServerSource};
use shadowsocks::crypto::CipherKind;
use shadowsocks_service::config::{
    Config as SsConfig, ConfigType, LocalConfig, LocalInstanceConfig, OutboundProxy,
    OutboundProxyAuth, OutboundProxyProtocol, ProtocolType, ServerInstanceConfig,
};
use shadowsocks_service::local;
use shadowsocks_service::local::loadbalancing::PingBalancer;
use shadowsocks_service::net::FlowStat;

use crate::config::{ForwardProxyConfig, ForwardProxyError, GuiConfig};
use crate::strategy::{
    probe_server_http, BalancerTuning, LoadStrategy, ProbeTarget, WeightedBalancer,
};

/// 引擎实际支持的加密方法，按上游 shadowsocks-rust README「Supported Ciphers」的分组排列
/// （AEAD 2022、AEAD、Stream），供 GUI 下拉框按组分节；上游标为 Deprecated 的流加密不开启。
/// `plain` 与 `none` 是同一算法，只列 `plain`。
/// 与 C# 版的差异：引擎（shadowsocks-crypto）不支持 `aes-192-gcm`
/// （该算法从未进入 Shadowsocks 官方规范），此处不列出；C# 版支持的 `xchacha20-ietf-poly1305`
/// 上游 README 未列，按上游清单不提供。
pub const METHOD_GROUPS: [&[&str]; 3] = [
    &[
        "2022-blake3-aes-128-gcm",
        "2022-blake3-aes-256-gcm",
        "2022-blake3-chacha20-poly1305",
        "2022-blake3-chacha8-poly1305",
    ],
    &["aes-128-gcm", "aes-256-gcm", "chacha20-ietf-poly1305"],
    &["plain"],
];

pub fn is_supported_method(method: &str) -> bool {
    method.trim().parse::<CipherKind>().is_ok()
}

/// `none` 与 `plain` 是同一算法，下拉框里合并为同一项。
pub fn normalize_method(method: &str) -> &str {
    if method == "none" { "plain" } else { method }
}

/// 算法在下拉框里的显示文字（`plain` 与 `none` 合并显示）。
pub fn method_label(method: &str) -> &str {
    if method == "plain" { "plain/none" } else { method }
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

/// 策略模式下的一个候选服务器端点：GUI 配置里的服务器 + 它的 SIP003 插件本地端点
/// （配置了插件且插件进程已在运行时为 `Some`，引擎把流量发往该端点）。
#[derive(Debug, Clone)]
pub struct ServerEndpoint {
    pub server: crate::config::Server,
    pub plugin_endpoint: Option<SocketAddr>,
}

/// balancing 调度任务的参数。
#[derive(Debug, Clone)]
pub struct BalancingScheduleOptions {
    /// 每轮探测 + 选服的周期。
    pub interval: Duration,
    /// 单次 HTTP 探测超时。
    pub probe_timeout: Duration,
    /// 探测目标（经各候选服的隧道发 HTTP GET）。
    pub probe_target: ProbeTarget,
    /// 权重公式旋钮。
    pub tuning: BalancerTuning,
}

impl Default for BalancingScheduleOptions {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(10),
            probe_timeout: Duration::from_secs(3),
            probe_target: ProbeTarget::default(),
            tuning: BalancerTuning::default(),
        }
    }
}

/// P1 策略池与转发代理筛选：返回 `(保留的端点, 是否启用全局 outbound_proxy)`。
///
/// - 先剔除未配置的服务器；
/// - 未开转发代理：全部保留，不设上游；
/// - 开转发代理：全部无插件 → 全部保留并设上游；全部带插件 → 全部保留、不设上游
///   （同单服模式：插件直连，不经转发代理）；混合 → 跳过带插件的服务器（避免绕过
///   正向代理或把本地插件端点送进上游代理），仅保留无插件项并设上游。
pub fn filter_strategy_endpoints(
    endpoints: &[ServerEndpoint],
    use_forward_proxy: bool,
) -> (Vec<ServerEndpoint>, bool) {
    let configured: Vec<ServerEndpoint> = endpoints
        .iter()
        .filter(|e| !e.server.is_unconfigured())
        .cloned()
        .collect();
    if !use_forward_proxy {
        return (configured, false);
    }
    let has_plugin =
        |e: &ServerEndpoint| e.plugin_endpoint.is_some() || !e.server.plugin.trim().is_empty();
    let any_plugin = configured.iter().any(&has_plugin);
    let any_plain = configured.iter().any(|e| !has_plugin(e));
    if !any_plugin {
        (configured, true)
    } else if !any_plain {
        (configured, false)
    } else {
        tracing::warn!(
            "forward proxy is on with mixed plugin/plain servers; {} plugin server(s) are skipped",
            configured.iter().filter(|e| has_plugin(e)).count()
        );
        (
            configured.into_iter().filter(|e| !has_plugin(e)).collect(),
            true,
        )
    }
}

/// 运行中的引擎（SOCKS5/HTTP/UDP 本地服务）。
pub struct SsEngine {
    task: Option<tokio::task::JoinHandle<()>>,
    /// 回环形式的监听地址，用于探测端口是否已释放
    probe_addr: SocketAddr,
    /// 引擎累计流量统计句柄
    flow_stat: Arc<FlowStat>,
    /// 引擎内置均衡器（单服与 ha 模式都有；balancing 模式下恒只有 1 台值班服务器）
    balancer: Option<PingBalancer>,
    /// balancing 调度任务（客户端侧探测 + `reset_servers` 热切值班）
    scheduler_task: Option<tokio::task::JoinHandle<()>>,
}

impl SsEngine {
    /// 构建并启动引擎（单服兼容入口；内部委托 [`Self::start_with_endpoints`]）。
    /// `plugin_endpoint`：当前服务器配置了 SIP003 插件时，插件监听的本地端点。
    pub async fn start(
        cfg: &GuiConfig,
        plugin_endpoint: Option<SocketAddr>,
    ) -> Result<Self, EngineStartError> {
        let endpoint = ServerEndpoint {
            server: cfg.current_server_or_default(),
            plugin_endpoint,
        };
        Self::start_with_endpoints(cfg, vec![endpoint], BalancingScheduleOptions::default()).await
    }

    /// 统一启动入口：按 `cfg.active_strategy()` 选择单服 / `ha` / `balancing` 模式。
    pub async fn start_with_endpoints(
        cfg: &GuiConfig,
        endpoints: Vec<ServerEndpoint>,
        schedule: BalancingScheduleOptions,
    ) -> Result<Self, EngineStartError> {
        match cfg.active_strategy() {
            None => {
                let endpoint = endpoints.into_iter().next().ok_or(EngineStartError::EmptyServer)?;
                Self::launch(cfg, single_server_config(cfg, &endpoint)?, None).await
            }
            Some(LoadStrategy::HighAvailability) => {
                let (kept, enable_proxy) = filter_strategy_endpoints(&endpoints, cfg.proxy.useProxy);
                let mut config = empty_local_config(cfg);
                config.outbound_proxy = outbound_chain(cfg, enable_proxy)?;
                for ep in &kept {
                    config
                        .server
                        .push(ServerInstanceConfig::with_server_config(endpoint_server_config(ep)?));
                }
                if config.server.is_empty() {
                    return Err(EngineStartError::EmptyServer);
                }
                tracing::info!("ha strategy: handing {} server(s) to the engine balancer", kept.len());
                Self::launch(cfg, config, None).await
            }
            Some(LoadStrategy::Balancing) => {
                let (kept, enable_proxy) = filter_strategy_endpoints(&endpoints, cfg.proxy.useProxy);
                if kept.is_empty() {
                    return Err(EngineStartError::EmptyServer);
                }
                let mut candidates = Vec::with_capacity(kept.len());
                for ep in &kept {
                    candidates.push(endpoint_server_config(ep)?);
                }

                // 初始只放第 0 台值班：单服启动零探测阻塞；调度器随后热切
                let mut config = empty_local_config(cfg);
                config.outbound_proxy = outbound_chain(cfg, enable_proxy)?;
                config
                    .server
                    .push(ServerInstanceConfig::with_server_config(candidates[0].clone()));
                let mut engine = Self::launch(cfg, config, None).await?;

                // 单台候选：无调度必要（引擎对单服本就不探测）
                if candidates.len() >= 2 {
                    let balancer = engine
                        .balancer
                        .clone()
                        .expect("engine balancer present after launch");
                    let context = balancer.context();
                    let task = tokio::spawn(scheduler_task(
                        balancer.clone(),
                        context,
                        candidates,
                        schedule,
                    ));
                    engine.scheduler_task = Some(task);
                }
                Ok(engine)
            }
        }
    }

    /// 构建引擎配置并启动本地服务（端口被占时短暂重试）。
    async fn launch(
        cfg: &GuiConfig,
        config: SsConfig,
        scheduler: Option<tokio::task::JoinHandle<()>>,
    ) -> Result<Self, EngineStartError> {
        // 端口被占时的短暂重试：覆盖上一代引擎刚释放端口的窗口
        const ATTEMPTS: usize = 10;
        let mut last_err: Option<std::io::Error> = None;
        for attempt in 0..ATTEMPTS {
            match local::Server::new(config.clone()).await {
                Ok(server) => {
                    let balancer = server.server_balancer().clone();
                    let flow_stat = balancer.context().flow_stat();
                    let task = tokio::spawn(async move {
                        if let Err(e) = server.run().await {
                            tracing::error!("local server terminated with error: {e}");
                        }
                    });
                    tracing::info!(
                        "engine started on {} ({} server(s))",
                        bind_desc(&config),
                        config.server.len()
                    );
                    return Ok(Self {
                        task: Some(task),
                        // 任一模式下 IPv4 回环都在监听（[::] 双栈也能被 127.0.0.1 探到）
                        probe_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, cfg.localPort)),
                        flow_stat,
                        balancer: Some(balancer),
                        scheduler_task: scheduler,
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

    /// 引擎累计流量统计句柄（供 crate 内与集成测试读取）。
    pub fn flow_stat(&self) -> Arc<FlowStat> {
        Arc::clone(&self.flow_stat)
    }

    /// 引擎累计发送与接收字节数 `(tx, rx)`。
    pub fn flow_totals(&self) -> (u64, u64) {
        (self.flow_stat.tx(), self.flow_stat.rx())
    }

    /// 引擎内置均衡器（诊断与测试用；balancing 模式下恒只含当前值班服务器）。
    pub fn server_balancer(&self) -> Option<&PingBalancer> {
        self.balancer.as_ref()
    }

    /// 停止引擎（幂等）。返回时监听端口已经释放，可以在同一端口上立即重启。
    pub async fn stop(&mut self) {
        if let Some(task) = self.scheduler_task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.task.take() {
            task.abort();
            // 外层任务结束只代表级联 abort 已发出，监听子任务可能还在被丢弃的途中
            let _ = task.await;
            wait_port_released(self.probe_addr).await;
            tracing::info!("engine stopped on a released port");
        }
    }
}

impl Drop for SsEngine {
    fn drop(&mut self) {
        // launch 失败路径之外一般由 stop() 显式收尾；此处兜底防调度任务泄漏
        if let Some(task) = self.scheduler_task.take() {
            task.abort();
        }
    }
}

/// balancing 客户端调度任务：每 `schedule.interval` 并发探测全部候选服，
/// 更新 [`WeightedBalancer`] 后平滑加权轮询选出下一台值班服务器；
/// 值班变化时 `reset_servers(vec![值班单服])` 热切（约 0.1ms、零引擎探测）。
/// 首轮立即执行（不空等第一个周期），第 0 台一开始就挂时能立刻切走。
async fn scheduler_task(
    balancer: PingBalancer,
    context: Arc<shadowsocks_service::local::context::ServiceContext>,
    candidates: Vec<ServerConfig>,
    schedule: BalancingScheduleOptions,
) {
    let mut state = WeightedBalancer::new(candidates.len(), schedule.tuning);
    let mut duty = 0usize;
    loop {
        let probes = candidates.iter().map(|c| {
            probe_server_http(
                Arc::clone(&context),
                c,
                &schedule.probe_target,
                schedule.probe_timeout,
            )
        });
        let results = futures::future::join_all(probes).await;
        for (index, rtt) in results.into_iter().enumerate() {
            if let Some(elapsed) = rtt {
                tracing::debug!("probe candidate {index}: {} ms", elapsed.as_millis());
            }
            state.record_probe(index, rtt);
        }

        match state.pick_next() {
            Some(next) if next != duty => {
                tracing::info!(
                    "balancing: switching duty server {duty} -> {next} (weights {:?})",
                    state.effective_weights()
                );
                // 只有热切成功才更新 duty；失败时保持旧值，下一轮 pick_next 返回 next 时自然重试
                let instance = ServerInstanceConfig::with_server_config(candidates[next].clone());
                if let Err(e) = balancer
                    .reset_servers(vec![instance], &[ServerSource::Default])
                    .await
                {
                    tracing::error!("balancing: failed to reset duty server: {e}");
                } else {
                    duty = next;
                }
            }
            Some(_) => {}
            None => break,
        }

        tokio::time::sleep(schedule.interval).await;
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

fn bind_desc(config: &SsConfig) -> String {
    let addrs: Vec<String> = config
        .local
        .iter()
        .filter_map(|l| match l.config.addr {
            Some(ServerAddr::SocketAddr(addr)) => Some(addr.to_string()),
            _ => None,
        })
        .collect();
    addrs.join(", ")
}

/// 探测系统是否有可用的 IPv6（尝试绑定一次 `[::1]:0`）。结果进程内只探测一次。
pub fn system_ipv6_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| match std::net::TcpListener::bind("[::1]:0") {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!("IPv6 is not available on this system ({e}); falling back to IPv4-only listeners");
            false
        }
    })
}

/// IPv6 开关的实际生效值：配置开启且系统有可用 IPv6。
pub fn effective_ipv6(cfg: &GuiConfig) -> bool {
    cfg.isIPv6Enabled && system_ipv6_available()
}

/// 本地代理与 PAC 服务共用的监听地址列表（TCP 与 UDP 同一列表）：
/// - IPv6 关闭，或开启但系统无 IPv6：`127.0.0.1`（共享时 `0.0.0.0`），与旧版一致；
/// - IPv6 开启、共享：仅 `[::]`（引擎在 `ipv6_only = false` 下对通配 v6 是双栈）；
/// - IPv6 开启、未共享：`127.0.0.1` 与 `[::1]` 各一个监听（不重叠，无需双栈）。
pub fn listen_addresses(cfg: &GuiConfig, ipv6_available: bool) -> Vec<IpAddr> {
    let v4 = if cfg.shareOverLan {
        Ipv4Addr::UNSPECIFIED
    } else {
        Ipv4Addr::LOCALHOST
    };
    if !cfg.isIPv6Enabled || !ipv6_available {
        return vec![IpAddr::V4(v4)];
    }
    if cfg.shareOverLan {
        vec![IpAddr::V6(Ipv6Addr::UNSPECIFIED)]
    } else {
        vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ]
    }
}

/// 单服模式的引擎配置：仅传入的这一个端点。
fn single_server_config(
    cfg: &GuiConfig,
    endpoint: &ServerEndpoint,
) -> Result<SsConfig, EngineStartError> {
    if endpoint.server.server.trim().is_empty() {
        return Err(EngineStartError::EmptyServer);
    }
    let mut config = empty_local_config(cfg);
    config
        .server
        .push(ServerInstanceConfig::with_server_config(endpoint_server_config(endpoint)?));
    // 正向代理（对应 C# TCPRelay 里 useProxy 的分支）：当前服务器带插件时直连插件端点，不经上游
    if endpoint.plugin_endpoint.is_none() {
        config.outbound_proxy = forward_proxy_chain(&cfg.proxy)?;
    }
    Ok(config)
}

/// 策略模式的全局上游链：P1 判定启用转发代理时才挂（空链 = 直连）。
fn outbound_chain(
    cfg: &GuiConfig,
    enable_proxy: bool,
) -> Result<Vec<OutboundProxy>, EngineStartError> {
    if enable_proxy {
        Ok(forward_proxy_chain(&cfg.proxy)?)
    } else {
        Ok(Vec::new())
    }
}

/// 本地 SOCKS5/HTTP/UDP 监听部分（所有模式共用；IPv6 开启时可有多个监听地址）。
fn empty_local_config(cfg: &GuiConfig) -> SsConfig {
    let mut config = SsConfig::new(ConfigType::Local);
    let addrs = listen_addresses(cfg, effective_ipv6(cfg));
    let mut local = LocalConfig::new(ProtocolType::Socks);
    // LocalConfig 默认 TcpOnly：C# 版同时提供 UDP relay
    local.mode = Mode::TcpAndUdp;
    for ip in addrs {
        local.addr = Some(ServerAddr::from(SocketAddr::new(ip, cfg.localPort)));
        config
            .local
            .push(LocalInstanceConfig::with_local_config(local.clone()));
    }
    config
}

/// 一个候选端点 → 引擎 `ServerConfig`（地址指向插件本地端点或真实服务器）。
fn endpoint_server_config(endpoint: &ServerEndpoint) -> Result<ServerConfig, EngineStartError> {
    let server = &endpoint.server;
    let addr = match endpoint.plugin_endpoint {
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
    Ok(sc)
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

    fn endpoint(server: &str, plugin: &str) -> ServerEndpoint {
        ServerEndpoint {
            server: Server {
                server: server.into(),
                server_port: 8388,
                password: "pass".into(),
                method: "aes-256-gcm".into(),
                plugin: plugin.into(),
                ..Default::default()
            },
            plugin_endpoint: None,
        }
    }

    /// B3：filter_strategy_endpoints 严格遵守 P1 规则。
    #[test]
    fn strategy_endpoint_filter_follows_p1() {
        let plain = endpoint("a.example.com", "");
        let plugged = endpoint("b.example.com", "obfs-local");
        let unconfigured = endpoint("", "");

        // 未开转发代理：全部已配置项保留，不启用上游
        let (kept, proxy) = filter_strategy_endpoints(
            &[plugged.clone(), plain.clone(), unconfigured.clone()],
            false,
        );
        assert_eq!((kept.len(), proxy, unconfigured.server.is_unconfigured()), (2, false, true));

        // 全部无插件：保留全部并启用上游
        let (kept, proxy) =
            filter_strategy_endpoints(&[plain.clone(), plain.clone()], true);
        assert_eq!((kept.len(), proxy), (2, true));

        // 全部带插件：保留全部、不启用上游（插件直连，同单服模式）
        let (kept, proxy) = filter_strategy_endpoints(&[plugged.clone(), plugged.clone()], true);
        assert_eq!((kept.len(), proxy), (2, false));

        // 混合：跳过插件服务器，仅保留无插件项并启用上游
        let (kept, proxy) = filter_strategy_endpoints(&[plugged, plain], true);
        assert_eq!(
            (kept.len(), proxy, kept.iter().all(|e| e.server.plugin.is_empty())),
            (1, true, true)
        );

        // 剔除未配置项后为空：调用方据此返回 EmptyServer
        let (kept, _) = filter_strategy_endpoints(&[unconfigured], true);
        assert!(kept.is_empty());
    }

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

    fn build_config(
        cfg: &GuiConfig,
        plugin_endpoint: Option<SocketAddr>,
    ) -> Result<SsConfig, EngineStartError> {
        single_server_config(
            cfg,
            &ServerEndpoint {
                server: cfg.current_server_or_default(),
                plugin_endpoint,
            },
        )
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
    fn supported_methods_match_upstream_list() {
        for m in METHOD_GROUPS.iter().copied().flatten() {
            assert!(is_supported_method(m), "{m} should be supported");
        }
        assert!(!is_supported_method("rc4-md5"));
        assert!(!is_supported_method("bf-cfb"));
        assert!(is_supported_method("none"));
        assert!(!is_supported_method("xchacha20-ietf-poly1305"));
    }

    #[test]
    fn none_is_shown_as_plain() {
        assert_eq!(normalize_method("none"), "plain");
    }

    #[test]
    fn plain_is_labelled_with_both_names() {
        assert_eq!(method_label("plain"), "plain/none");
    }

    #[test]
    fn empty_server_rejected() {
        let cfg = GuiConfig::default();
        assert!(build_config(&cfg, None).is_err());
    }

    /// V1：listen_addresses 四种输入的地址列表（规格第 2 节）。
    #[test]
    fn listen_addresses_per_spec() {
        let loopback4 = IpAddr::from([127, 0, 0, 1]);
        let v6_loopback = IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1u16]);
        let wildcard4 = IpAddr::from([0, 0, 0, 0]);
        let wildcard6 = IpAddr::V6(Ipv6Addr::UNSPECIFIED);

        // IPv6 关闭：无论探测结果如何都是单个 IPv4 地址
        let off = GuiConfig {
            isIPv6Enabled: false,
            ..base_config()
        };
        assert_eq!(
            (listen_addresses(&off, true), listen_addresses(&off, false)),
            (vec![loopback4], vec![loopback4])
        );

        // IPv6 开启、未共享：127.0.0.1 与 ::1；系统无 IPv6 时退回仅 IPv4
        let mut on = off;
        on.isIPv6Enabled = true;
        assert_eq!(listen_addresses(&on, true), vec![loopback4, v6_loopback]);
        assert_eq!(listen_addresses(&on, false), vec![loopback4]);

        // IPv6 开启、共享：仅一个双栈通配 v6；系统无 IPv6 时退回 0.0.0.0
        let mut shared = on;
        shared.shareOverLan = true;
        assert_eq!(listen_addresses(&shared, true), vec![wildcard6]);
        assert_eq!(listen_addresses(&shared, false), vec![wildcard4]);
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
