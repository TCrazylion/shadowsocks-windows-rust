//! WP10 双服务器回环集成测试：balancing 加权轮换 / ha 故障切换。
//!
//! 全部本地回环：进程内 ssserver + 本地计数代理 + 本地探测源站，
//! 探测目标注入 `BalancingScheduleOptions.probe_target`，生产与测试走同一段探测逻辑。
//!
//! ha 测试的前置条件（引擎内部机制，已在 shadowsocks-service 1.25.0 源码核实，
//! 见 ping_balancer.rs）：
//! - `best_tcp_idx` 只在三处更新：均衡器构造时的 `init_score()` → `check_once(true)`、
//!   checker 任务每 `DEFAULT_CHECK_INTERVAL_SEC`（10 秒）一次的 `check_once`、
//!   以及 `reset_servers` 重建均衡器上下文；
//! - 客户端连接失败只调 `report_failure()` 抬高该服务器分数，**不会**触发重选；
//! - 引擎内置探测目标硬编码为 `detectportal.firefox.com:80`（经各服务器隧道），
//!   好服要拿到更低分数必须该目标可达（本机可达，PLAN-M2 前置验证实测）；
//!   完全离线的机器上两台探测全部失败、分数打平，ha 无法区分好坏服——
//!   这是引擎已知局限，不是本测试能绕过的。

mod common;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ss_core::config::{GuiConfig, Server};
use ss_core::ssengine::{BalancingScheduleOptions, ServerEndpoint, SsEngine};
use ss_core::strategy::{BalancerTuning, ProbeTarget, STRATEGY_BALANCING_ID, STRATEGY_HA_ID};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const ECHO_TEXT: &[u8] = b"wp10-strategy-echo";

/// 计数代理：引擎连 `front`，转发到真实的进程内 ssserver（可加人工连接延迟），
/// `counter` 记录引擎→该服务器的连接数（探测与数据连接都计数）。
struct CountingServer {
    counter: Arc<AtomicUsize>,
    front: SocketAddr,
}

async fn start_counting_server(delay_ms: Option<u64>) -> CountingServer {
    let ss = common::start_ss_server(common::DEFAULT_METHOD).await;
    let front = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let front_addr = front.local_addr().unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    let counted = counter.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut inbound, _)) = front.accept().await else {
                break;
            };
            counted.fetch_add(1, Ordering::Relaxed);
            let delay = delay_ms;
            tokio::spawn(async move {
                if let Some(ms) = delay {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                let Ok(mut outbound) = TcpStream::connect(ss).await else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            });
        }
    });
    CountingServer {
        counter,
        front: front_addr,
    }
}

impl CountingServer {
    fn endpoint(&self) -> ServerEndpoint {
        ServerEndpoint {
            server: Server {
                server: self.front.ip().to_string(),
                server_port: self.front.port(),
                password: common::PASSWORD.to_string(),
                method: common::DEFAULT_METHOD.to_string(),
                ..Default::default()
            },
            plugin_endpoint: None,
        }
    }

    fn connections(&self) -> usize {
        self.counter.load(Ordering::Relaxed)
    }
}

/// 端口拒连的"死服务器"端点（绑定后立刻释放 → TCP RST）。
async fn dead_endpoint() -> ServerEndpoint {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    ServerEndpoint {
        server: Server {
            server: addr.ip().to_string(),
            server_port: addr.port(),
            password: common::PASSWORD.to_string(),
            method: common::DEFAULT_METHOD.to_string(),
            ..Default::default()
        },
        plugin_endpoint: None,
    }
}

async fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn engine_config(strategy: &str, local_port: u16) -> GuiConfig {
    GuiConfig {
        strategy: strategy.to_string(),
        index: -1,
        localPort: local_port,
        ..Default::default()
    }
}

/// 宽容版 SOCKS5 echo：任何一步失败都返回 Err（不 panic），供切换收敛轮询使用。
async fn try_echo(proxy: SocketAddr, target: SocketAddr) -> std::io::Result<()> {
    let mut stream = TcpStream::connect(proxy).await?;
    stream.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await?;
    if reply != [0x05, 0x00] {
        return Err(std::io::Error::other("socks5 greeting rejected"));
    }
    let ip = match target.ip() {
        IpAddr::V4(v4) => v4,
        _ => return Err(std::io::Error::other("only ipv4 targets in this test")),
    };
    let mut request = vec![0x05, 0x01, 0x00, 0x01];
    request.extend_from_slice(&ip.octets());
    request.extend_from_slice(&target.port().to_be_bytes());
    stream.write_all(&request).await?;
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[1] != 0x00 {
        return Err(std::io::Error::other(format!("socks5 reply code {}", head[1])));
    }
    let skip = match head[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            len[0] as usize + 2
        }
        other => return Err(std::io::Error::other(format!("address type {other}"))),
    };
    let mut bound = vec![0u8; skip];
    stream.read_exact(&mut bound).await?;

    stream.write_all(ECHO_TEXT).await?;
    let mut echoed = vec![0u8; ECHO_TEXT.len()];
    stream.read_exact(&mut echoed).await?;
    if echoed == ECHO_TEXT {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("echo payload mismatch: {echoed:?}")))
    }
}

/// 轮询直到一次 echo 成功（balancing 切走坏服需要一个收敛窗口）。
async fn wait_until_echo_works(proxy: SocketAddr, target: SocketAddr, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    let mut last_error = String::from("no attempt");
    while Instant::now() < deadline {
        let attempt = tokio::time::timeout(Duration::from_millis(800), try_echo(proxy, target)).await;
        match attempt {
            Ok(Ok(())) => return true,
            Ok(Err(e)) => last_error = e.to_string(),
            Err(_) => last_error = "attempt timed out".to_string(),
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    eprintln!("echo never worked, last error: {last_error}");
    false
}

fn schedule_options(probe_origin: SocketAddr) -> BalancingScheduleOptions {
    BalancingScheduleOptions {
        interval: Duration::from_millis(120),
        probe_timeout: Duration::from_millis(700),
        probe_target: ProbeTarget {
            host: probe_origin.ip().to_string(),
            port: probe_origin.port(),
            path: "/success.txt".to_string(),
        },
        tuning: BalancerTuning::default(),
    }
}

/// 场景 A：1 好 1 坏，坏服探测失败率 100% → 权重 0 被严格跳过，
/// 收敛后数据连接 100% 走好服（任何一条走坏服都会 echo 失败）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn strategy_balancing_skips_dead_server_and_relays_via_good_one() {
    let (origin, _) = common::start_origin().await;
    let good = start_counting_server(None).await;
    let dead = dead_endpoint().await;
    let local_port = free_port().await;

    let cfg = engine_config(STRATEGY_BALANCING_ID, local_port);
    let proxy: SocketAddr = format!("127.0.0.1:{local_port}").parse().unwrap();
    let mut engine = SsEngine::start_with_endpoints(
        &cfg,
        vec![dead, good.endpoint()],
        schedule_options(origin),
    )
    .await
    .expect("balancing engine starts");
    common::wait_port(proxy).await;

    // 值班初始为下标 0（坏服），首轮探测后应立即切到好服
    assert!(
        wait_until_echo_works(proxy, origin, Duration::from_secs(5)).await,
        "balancing never converged onto the good server"
    );
    let good_before = good.connections();

    // 收敛后连续 5 条连接全部成功：坏服权重 0，绝不再被选中
    let mut echoes_ok = true;
    for _ in 0..5 {
        let attempt = tokio::time::timeout(Duration::from_secs(3), try_echo(proxy, origin)).await;
        if !matches!(attempt, Ok(Ok(()))) {
            echoes_ok = false;
        }
    }
    assert!(echoes_ok, "post-convergence echoes must all use the good server");
    assert!(good.connections() > good_before, "good server relayed the traffic");

    engine.stop().await;
}

/// 场景 B：两台都好、一台前置 120ms 人工延迟：两台均有流量（时间片），
/// 低延迟服命中的时间片明显更多（按权重轮换，非均匀轮询）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn strategy_balancing_rotates_by_weight_more_shifts_for_the_fast_server() {
    let (origin, _) = common::start_origin().await;
    let fast = start_counting_server(None).await;
    let slow = start_counting_server(Some(120)).await;
    let local_port = free_port().await;

    let cfg = engine_config(STRATEGY_BALANCING_ID, local_port);
    let proxy: SocketAddr = format!("127.0.0.1:{local_port}").parse().unwrap();
    let mut engine = SsEngine::start_with_endpoints(
        &cfg,
        vec![fast.endpoint(), slow.endpoint()],
        schedule_options(origin),
    )
    .await
    .expect("balancing engine starts");
    common::wait_port(proxy).await;

    assert!(
        wait_until_echo_works(proxy, origin, Duration::from_secs(5)).await,
        "balancing engine never started relaying"
    );

    // 采样值班服务器分布（balancing 模式下均衡器恒只有当前值班一台）
    let balancer = engine.server_balancer().expect("balancer present").clone();
    let mut samples: HashMap<String, usize> = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        // ServerAddr 的 SocketAddr/DomainName 变体展示形式一致（host:port）
        let addr = balancer.best_tcp_server().server_config().addr().to_string();
        *samples.entry(addr).or_insert(0) += 1;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let fast_samples = samples.get(&fast.front.to_string()).copied().unwrap_or(0);
    let slow_samples = samples.get(&slow.front.to_string()).copied().unwrap_or(0);
    assert!(fast_samples > 0 && slow_samples > 0, "both servers got shifts: {samples:?}");
    assert!(
        fast_samples > slow_samples * 2,
        "fast server should dominate the shifts: {samples:?}"
    );

    engine.stop().await;
}

/// ha：坏服放 下标 0、好服放 下标 1，引擎均衡器选到可用那台完成 echo。
/// 前置条件见文件头注释（best_tcp_idx 触发点与探测目标可达性）：
/// 引擎内置探测目标 `detectportal.firefox.com:80` 必须可达——完全离线时两台服务器
/// 探测全失败、分数打平，ha 无法区分好坏服（引擎已知局限）；此时跳过本测试。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn strategy_ha_selects_the_reachable_server() {
    // 离线守卫：探测目标连不上就没有区分好坏服的依据（见文件头注释），直接跳过
    let probe_reachable = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect(("detectportal.firefox.com", 80)),
    )
    .await;
    if !matches!(probe_reachable, Ok(Ok(_))) {
        eprintln!("SKIP: ha test needs detectportal.firefox.com:80 reachable (engine probe target)");
        return;
    }

    let (origin, _) = common::start_origin().await;
    let good = start_counting_server(None).await;
    let dead = dead_endpoint().await;
    let local_port = free_port().await;

    let cfg = engine_config(STRATEGY_HA_ID, local_port);
    let proxy: SocketAddr = format!("127.0.0.1:{local_port}").parse().unwrap();
    let mut engine =
        SsEngine::start_with_endpoints(&cfg, vec![dead, good.endpoint()], schedule_options(origin))
            .await
            .expect("ha engine starts");
    common::wait_port(proxy).await;

    // 构造时的 check_once 已完成（Server::new 阻塞到首轮探测结束）；
    // 极端情况下等下一轮 10 秒周期兜底。
    let balancer = engine.server_balancer().expect("balancer present").clone();
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut picked_good = false;
    while Instant::now() < deadline {
        // ServerAddr 的 SocketAddr/DomainName 变体展示形式一致（host:port）
        picked_good = balancer.best_tcp_server().server_config().addr().to_string()
            == good.front.to_string();
        if picked_good {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(picked_good, "ha balancer never picked the reachable server");

    // 数据连接走好服：echo 端到端成功
    let mut stream = common::socks5_connect(proxy, "127.0.0.1", origin.port()).await;
    stream.write_all(ECHO_TEXT).await.unwrap();
    let mut buf = vec![0u8; ECHO_TEXT.len()];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(buf, ECHO_TEXT);

    engine.stop().await;
}
