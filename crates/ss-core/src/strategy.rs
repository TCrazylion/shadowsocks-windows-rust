//! 负载策略（对应 C# `Controller/Strategy/*.cs` + `Model/IStrategy.cs`）。
//!
//! 纯调度逻辑：策略 ID、EMA 质量评估 + 平滑加权轮询（方案 A2）、
//! 经 shadowsocks 隧道的轻量 HTTP 探测。引擎交互（`reset_servers` 热切值班）
//! 见 [`crate::ssengine`]。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use shadowsocks::config::ServerConfig;
use shadowsocks::relay::tcprelay::ProxyClientStream;
use shadowsocks::relay::Address;
use shadowsocks_service::local::context::ServiceContext;

/// C# `com.shadowsocks.strategy.balancing`。
pub const STRATEGY_BALANCING_ID: &str = "com.shadowsocks.strategy.balancing";
/// C# `com.shadowsocks.strategy.ha`。
pub const STRATEGY_HA_ID: &str = "com.shadowsocks.strategy.ha";

/// 负载策略（顺序与 C# `StrategyManager` 的策略列表一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoadStrategy {
    Balancing,
    HighAvailability,
}

impl LoadStrategy {
    pub const ALL: [LoadStrategy; 2] = [LoadStrategy::Balancing, LoadStrategy::HighAvailability];

    pub fn id(self) -> &'static str {
        match self {
            LoadStrategy::Balancing => STRATEGY_BALANCING_ID,
            LoadStrategy::HighAvailability => STRATEGY_HA_ID,
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|s| s.id() == id)
    }
}

/// 调度器旋钮（方案 A2 的权重公式参数）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BalancerTuning {
    /// EMA 平滑系数（新窗口值的占比）。
    pub ema_alpha: f64,
    /// 抖动权重 k1：分母 = 延迟 + k1 × 抖动 + k2。
    pub k1_jitter: f64,
    /// 基础分母 k2（毫秒）：避免近零延迟把权重推到无穷大。
    pub k2_base_ms: f64,
    /// EMA 失败率达到该值的服务器权重归 0（跳过）。
    pub max_fail_rate: f64,
    /// 每台服务器保留的最近探测样本数。
    pub window_size: usize,
}

impl Default for BalancerTuning {
    fn default() -> Self {
        Self {
            ema_alpha: 0.3,
            k1_jitter: 1.0,
            k2_base_ms: 10.0,
            max_fail_rate: 0.5,
            window_size: 8,
        }
    }
}

/// 单台服务器的最近探测样本与 EMA 状态。
#[derive(Debug, Clone, Default)]
struct ServerQuality {
    /// 最近 `window_size` 次样本：`Some(rtt_ms)` 成功，`None` 失败。
    samples: VecDeque<Option<f64>>,
    ema_latency_ms: Option<f64>,
    ema_jitter_ms: Option<f64>,
    ema_fail_rate: Option<f64>,
}

impl ServerQuality {
    /// 窗口统计：(有效 RTT 中位数, MAD 抖动, 失败率)。
    fn window_stats(&self) -> (Option<f64>, Option<f64>, f64) {
        let total = self.samples.len();
        let mut valid: Vec<f64> = self.samples.iter().filter_map(|s| *s).collect();
        let fail_rate = if total == 0 {
            0.0
        } else {
            (total - valid.len()) as f64 / total as f64
        };
        if valid.is_empty() {
            return (None, None, fail_rate);
        }
        valid.sort_by(|a, b| a.partial_cmp(b).expect("finite rtt"));
        let median = median_of(&valid);
        let mut dev: Vec<f64> = valid.iter().map(|v| (v - median).abs()).collect();
        dev.sort_by(|a, b| a.partial_cmp(b).expect("finite deviation"));
        (Some(median), Some(median_of(&dev)), fail_rate)
    }
}

/// 已排序切片的中位数（偶数个取中间两值平均）。
fn median_of(sorted: &[f64]) -> f64 {
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    }
}

/// EMA 质量评估 + 平滑加权轮询调度器（balancing 方案 A2 核心）。
///
/// 权重公式：`w = (1 − fail_rate) / (latency + k1 × jitter + k2)`；
/// 尚无样本给中性权重 1.0；EMA 失败率 ≥ `max_fail_rate` 时权重 0；
/// 全部为 0 时回退等权 `1/n`，避免全挂时卡死。
#[derive(Debug)]
pub struct WeightedBalancer {
    tuning: BalancerTuning,
    servers: Vec<ServerQuality>,
    /// 平滑加权轮询的游标状态。
    current: Vec<f64>,
}

impl WeightedBalancer {
    pub fn new(server_count: usize, tuning: BalancerTuning) -> Self {
        Self {
            tuning,
            servers: vec![ServerQuality::default(); server_count],
            current: vec![0.0; server_count],
        }
    }

    /// 记录一次探测结果（下标越界时忽略）。
    pub fn record_probe(&mut self, index: usize, rtt: Option<Duration>) {
        let Some(q) = self.servers.get_mut(index) else {
            return;
        };
        let rtt_ms = rtt.map(|d| d.as_secs_f64() * 1000.0);
        q.samples.push_back(rtt_ms);
        let window = self.tuning.window_size.max(1);
        while q.samples.len() > window {
            q.samples.pop_front();
        }

        let (median, mad, fail_rate) = q.window_stats();
        let alpha = self.tuning.ema_alpha;
        let smooth = |prev: Option<f64>, cur: f64| match prev {
            None => cur,
            Some(p) => alpha * cur + (1.0 - alpha) * p,
        };
        // 窗口内没有任何成功样本时，延迟/抖动维持上一轮 EMA（本轮无观测值）
        if let Some(m) = median {
            q.ema_latency_ms = Some(smooth(q.ema_latency_ms, m));
        }
        if let Some(j) = mad {
            q.ema_jitter_ms = Some(smooth(q.ema_jitter_ms, j));
        }
        q.ema_fail_rate = Some(smooth(q.ema_fail_rate, fail_rate));
    }

    /// 各服务器当前的有效权重（已归一化；供单测与诊断读取）。
    pub fn effective_weights(&self) -> Vec<f64> {
        let n = self.servers.len();
        let mut weights = Vec::with_capacity(n);
        for q in &self.servers {
            weights.push(if q.samples.is_empty() {
                // 尚无任何探测样本：中性初值
                1.0
            } else {
                let fail = q.ema_fail_rate.unwrap_or(0.0);
                if fail >= self.tuning.max_fail_rate {
                    0.0
                } else {
                    let latency = q.ema_latency_ms.unwrap_or(self.tuning.k2_base_ms);
                    let jitter = q.ema_jitter_ms.unwrap_or(0.0);
                    let denom =
                        latency + self.tuning.k1_jitter * jitter + self.tuning.k2_base_ms;
                    let denom = denom.max(f64::MIN_POSITIVE);
                    (1.0 - fail) / denom
                }
            });
        }
        let total: f64 = weights.iter().sum();
        if total <= 0.0 {
            // 全员权重为 0（全挂）：回退等权，避免卡死
            let equal = 1.0 / n.max(1) as f64;
            return vec![equal; n];
        }
        weights.iter().map(|w| w / total).collect()
    }

    /// 平滑加权轮询选出台下一值班服务器；无服务器时返回 `None`。
    pub fn pick_next(&mut self) -> Option<usize> {
        let n = self.servers.len();
        if n == 0 {
            return None;
        }
        let weights = self.effective_weights();
        let total: f64 = weights.iter().sum();
        let mut best = 0usize;
        for i in 0..n {
            self.current[i] += weights[i];
            if self.current[i] > self.current[best] {
                best = i;
            }
        }
        self.current[best] -= total;
        Some(best)
    }
}

/// 探测目标（测试可注入本地回环地址，使生产与测试走同一段探测逻辑）。
#[derive(Debug, Clone)]
pub struct ProbeTarget {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Default for ProbeTarget {
    fn default() -> Self {
        Self {
            host: "detectportal.firefox.com".to_string(),
            port: 80,
            path: "/success.txt".to_string(),
        }
    }
}

/// 经 `server_cfg` 的 shadowsocks 隧道向 `target` 发一个 HTTP GET，
/// 响应首行是 `HTTP/1.x` 且状态码为 2xx/3xx 时返回往返耗时；任何错误或超时返回 `None`。
///
/// 引擎的 `AutoProxyClientStream::connect_with_opts` 只接受均衡器的 `ServerIdent`，
/// 这里按裸 `ServerConfig` 走 `shadowsocks::relay::tcprelay::ProxyClientStream`（同一条隧道协议）。
pub async fn probe_server_http(
    context: Arc<ServiceContext>,
    server_cfg: &ServerConfig,
    target: &ProbeTarget,
    timeout: Duration,
) -> Option<Duration> {
    let fut = probe_once(context, server_cfg, target);
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(elapsed)) => Some(elapsed),
        Ok(Err(e)) => {
            tracing::debug!("probe {}:{} failed: {e}", target.host, target.port);
            None
        }
        Err(_) => {
            tracing::debug!("probe {}:{} timed out after {timeout:?}", target.host, target.port);
            None
        }
    }
}

async fn probe_once(
    context: Arc<ServiceContext>,
    server_cfg: &ServerConfig,
    target: &ProbeTarget,
) -> std::io::Result<Duration> {
    let start = Instant::now();
    let addr = Address::DomainNameAddress(target.host.clone(), target.port);
    let mut stream = ProxyClientStream::connect(context.context(), server_cfg, addr).await?;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        target.path, target.host
    );
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.write_all(request.as_bytes()).await?;

    let mut line = Vec::with_capacity(32);
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\n") && line.len() < 64 {
        stream.read_exact(&mut byte).await?;
        line.push(byte[0]);
    }
    let line = std::str::from_utf8(&line).map_err(|_| invalid_probe("non-utf8 status line"))?;
    if !line.starts_with("HTTP/1.") {
        return Err(invalid_probe("not an http/1.x response"));
    }
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| invalid_probe("malformed status line"))?;
    if !(200..400).contains(&status) {
        return Err(invalid_probe("unexpected http status"));
    }
    Ok(start.elapsed())
}

fn invalid_probe(reason: &str) -> std::io::Error {
    std::io::Error::other(format!("probe: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn strategy_ids_match_csharp_and_roundtrip() {
        assert_eq!(
            (
                LoadStrategy::from_id(STRATEGY_BALANCING_ID),
                LoadStrategy::from_id(STRATEGY_HA_ID),
                LoadStrategy::from_id("bogus"),
                LoadStrategy::Balancing.id(),
                LoadStrategy::HighAvailability.id(),
                LoadStrategy::ALL,
            ),
            (
                Some(LoadStrategy::Balancing),
                Some(LoadStrategy::HighAvailability),
                None,
                STRATEGY_BALANCING_ID,
                STRATEGY_HA_ID,
                [LoadStrategy::Balancing, LoadStrategy::HighAvailability],
            )
        );
    }

    /// 低延迟服权重更高，平滑轮询按权重比例分配值班。
    #[test]
    fn low_latency_server_gets_more_shifts() {
        let mut balancer = WeightedBalancer::new(2, BalancerTuning::default());
        for _ in 0..4 {
            balancer.record_probe(0, Some(ms(10)));
            balancer.record_probe(1, Some(ms(100)));
        }
        let w = balancer.effective_weights();
        assert!(w[0] > w[1], "fast weight {w:?} should exceed slow");

        let mut picked = [0usize; 2];
        for _ in 0..10 {
            picked[balancer.pick_next().expect("two servers")] += 1;
        }
        assert!(picked[0] > picked[1], "distribution {picked:?}");
        assert!(picked[1] >= 1, "slow server still gets shifts: {picked:?}");
    }

    /// EMA 失败率 ≥ 50% 的服务器权重归 0，绝不值班。
    #[test]
    fn high_failure_server_is_strictly_skipped() {
        let mut balancer = WeightedBalancer::new(2, BalancerTuning::default());
        for _ in 0..4 {
            balancer.record_probe(0, Some(ms(20)));
            balancer.record_probe(1, None);
        }
        let w = balancer.effective_weights();
        assert_eq!(w[1], 0.0, "failed server weight {w:?}");
        for _ in 0..10 {
            assert_eq!(balancer.pick_next(), Some(0), "dead server must not be picked");
        }
    }

    /// 全员失败：回退等权，轮询仍然轮换（不卡死）。
    #[test]
    fn all_servers_failed_falls_back_to_equal_weights() {
        let mut balancer = WeightedBalancer::new(2, BalancerTuning::default());
        for _ in 0..4 {
            balancer.record_probe(0, None);
            balancer.record_probe(1, None);
        }
        assert_eq!(balancer.effective_weights(), [0.5, 0.5]);
        let mut picked = [0usize; 2];
        for _ in 0..4 {
            picked[balancer.pick_next().expect("two servers")] += 1;
        }
        assert_eq!(picked, [2, 2], "equal weights alternate evenly");
    }
}
