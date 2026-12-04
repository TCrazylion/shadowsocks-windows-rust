//! 流量采样、快照、纵轴刻度以及字节/速率格式化（对应 C# `LogForm.cs` 与 `Util/Util.cs` 的流量统计部分）。

use std::collections::VecDeque;
use std::sync::Mutex;

/// 60 秒窗口
pub const TRAFFIC_WINDOW: usize = 60;
/// 纵轴最小刻度（字节/秒），对应 C# 的 minScale
pub const MIN_AXIS_MAX: f64 = 50.;

/// 1024 进制单位名（与 C# `Util.FormatBytes` 的单位一致，KiB/MiB/… 名实相符）
const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];

/// inbound = 下载（rx），outbound = 上传（tx）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Traffic {
    pub inbound: u64,
    pub outbound: u64,
}

#[derive(Debug, Default)]
struct MeterState {
    prev: Option<Traffic>,
    totals: Traffic,
    rates: VecDeque<Traffic>,
}

/// 流量采样器：由托盘每秒采样一次，供托盘箭头与日志窗口图表共用。
#[derive(Debug, Default)]
pub struct TrafficMeter {
    inner: Mutex<MeterState>,
}

/// 给界面的快照。Default = 空 rates、totals 为 0、axis_max 为 MIN_AXIS_MAX
#[derive(Debug, Clone, PartialEq)]
pub struct TrafficView {
    pub rates: Vec<Traffic>,
    pub totals: Traffic,
    pub axis_max: f64,
}

impl Default for TrafficView {
    fn default() -> Self {
        Self {
            rates: Vec::new(),
            totals: Traffic::default(),
            axis_max: MIN_AXIS_MAX,
        }
    }
}

impl TrafficMeter {
    /// 每秒采样一次，入参直接传 `AppHandle::flow_totals()` 返回的 `Option<(tx, rx)>`。
    pub fn sample(&self, totals: Option<(u64, u64)>) -> Traffic {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let delta = match totals {
            None => {
                state.prev = None;
                state.totals = Traffic::default();
                Traffic::default()
            }
            Some((tx, rx)) => {
                let current = Traffic {
                    inbound: rx,
                    outbound: tx,
                };
                let delta = match state.prev {
                    None => Traffic::default(),
                    Some(prev) => {
                        // 引擎重启导致计数回退：重设基准，严禁无符号下溢
                        if current.inbound < prev.inbound || current.outbound < prev.outbound {
                            Traffic::default()
                        } else {
                            Traffic {
                                inbound: current.inbound - prev.inbound,
                                outbound: current.outbound - prev.outbound,
                            }
                        }
                    }
                };
                state.prev = Some(current);
                state.totals = current;
                delta
            }
        };

        state.rates.push_back(delta);
        if state.rates.len() > TRAFFIC_WINDOW {
            state.rates.pop_front();
        }
        delta
    }

    /// 最近 60 拍（时间先后，最右是最新一拍）+ 累计值 + 新的纵轴刻度。
    pub fn view(&self, last_axis_max: f64) -> TrafficView {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let rates: Vec<Traffic> = state.rates.iter().copied().collect();
        let axis = axis_max(&rates, last_axis_max);
        TrafficView {
            rates,
            totals: state.totals,
            axis_max: axis,
        }
    }
}

/// 计算纵轴最大刻度（字节/秒），对应 C# `LogForm.UpdateTrafficChart`。
pub fn axis_max(rates: &[Traffic], last: f64) -> f64 {
    let peak = rates
        .iter()
        .map(|t| t.inbound.max(t.outbound))
        .max()
        .unwrap_or(0);
    if peak == 0 {
        MIN_AXIS_MAX
    } else {
        let decayed = last * (31.0 / 32.0);
        MIN_AXIS_MAX.max(peak as f64).max(decayed)
    }
}

/// 1024 进制单位换算，返回 `(换算后的数值, 单位名)`。
pub fn scale_bytes(bytes: f64) -> (f64, &'static str) {
    let mut value = bytes;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    (value, UNITS[unit])
}

/// 字节数 → 人可读值，档位与小数位逐分支照搬 C# `Util.FormatBytes`
/// （1024 进制，数值与单位之间不留空格，如 `115.5KiB`、`1.166MiB`）。
pub fn format_bytes(bytes: u64) -> String {
    const K: u64 = 1024;
    const M: u64 = K * 1024;
    const G: u64 = M * 1024;
    const T: u64 = G * 1024;
    const P: u64 = T * 1024;
    const E: u64 = P * 1024;

    // (数值, 小数位数, 单位名)：与 C# FormatBytes 各分支一一对应
    let (value, digits, unit) = if bytes >= P * 990 {
        (bytes as f64 / E as f64, 5, "EiB")
    } else if bytes >= T * 990 {
        (bytes as f64 / P as f64, 5, "PiB")
    } else if bytes >= G * 990 {
        (bytes as f64 / T as f64, 5, "TiB")
    } else if bytes >= M * 990 {
        (bytes as f64 / G as f64, 4, "GiB")
    } else if bytes >= M * 100 {
        (bytes as f64 / M as f64, 1, "MiB")
    } else if bytes >= M * 10 {
        (bytes as f64 / M as f64, 2, "MiB")
    } else if bytes >= K * 990 {
        (bytes as f64 / M as f64, 3, "MiB")
    } else if bytes > K * 2 {
        (bytes as f64 / K as f64, 1, "KiB")
    } else {
        return format!("{bytes}B");
    };
    format!("{value:.digits$}{unit}")
}

/// 速率（字节/秒）→ 人可读值（如 `12.34KiB/s`、`512B/s`）：
/// 数值最多两位小数并去掉尾零（同 C# `FormatBandwidth` 的 `0.##` 格式），不留空格。
pub fn format_rate(bytes_per_sec: u64) -> String {
    let (value, unit) = scale_bytes(bytes_per_sec as f64);
    if unit == "B" {
        return format!("{bytes_per_sec}{unit}/s");
    }
    // 最多两位小数，去掉尾零与小数点：1.50 → 1.5，2.00 → 2
    let mut text = format!("{value:.2}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    format!("{text}{unit}/s")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_sample_is_zero_and_records_totals() {
        let meter = TrafficMeter::default();
        let delta = meter.sample(Some((100, 200)));
        assert_eq!(
            (delta, meter.view(MIN_AXIS_MAX).totals),
            (
                Traffic::default(),
                Traffic {
                    inbound: 200,
                    outbound: 100
                }
            )
        );
    }

    #[test]
    fn delta_direction_matches_tx_outbound_and_rx_inbound() {
        let meter = TrafficMeter::default();
        meter.sample(Some((100, 200)));
        let delta = meter.sample(Some((130, 280)));
        assert_eq!(
            delta,
            Traffic {
                inbound: 80,
                outbound: 30
            }
        );
    }

    #[test]
    fn rollback_records_zero_without_underflow() {
        let meter = TrafficMeter::default();
        meter.sample(Some((500, 800)));
        let rollback = meter.sample(Some((10, 20)));
        let next = meter.sample(Some((25, 60)));
        assert_eq!(
            (rollback, next),
            (
                Traffic::default(),
                Traffic {
                    inbound: 40,
                    outbound: 15
                }
            )
        );
    }

    #[test]
    fn none_resets_totals_and_baseline() {
        let meter = TrafficMeter::default();
        meter.sample(Some((100, 200)));
        let off = meter.sample(None);
        let totals_after_none = meter.view(MIN_AXIS_MAX).totals;
        let resumed = meter.sample(Some((500, 600)));
        assert_eq!(
            (off, totals_after_none, resumed),
            (Traffic::default(), Traffic::default(), Traffic::default())
        );
    }

    #[test]
    fn window_retains_latest_sixty_samples() {
        let meter = TrafficMeter::default();
        let mut acc = 0u64;
        for step in 1..=65u64 {
            acc += step;
            meter.sample(Some((0, acc)));
        }
        let view = meter.view(MIN_AXIS_MAX);
        assert_eq!(
            (
                view.rates.len(),
                view.rates.first().unwrap().inbound,
                view.rates.last().unwrap().inbound
            ),
            (TRAFFIC_WINDOW, 6, 65)
        );
    }

    #[test]
    fn axis_max_is_min_when_all_zero() {
        let rates = vec![Traffic::default(); 5];
        assert_eq!(axis_max(&rates, 5000.0), MIN_AXIS_MAX);
    }

    #[test]
    fn axis_max_decays_after_peak_leaves_and_floors_at_min() {
        let small = [Traffic {
            inbound: 10,
            outbound: 0,
        }];
        let mut cur = 1024.0;
        let step1 = axis_max(&small, cur);
        cur = step1;
        for _ in 0..200 {
            cur = axis_max(&small, cur);
        }
        assert_eq!((step1, cur), (1024.0 * 31.0 / 32.0, MIN_AXIS_MAX));
    }

    /// 档位与小数位逐分支对照 C# `Util.FormatBytes`（含每个档位的边界值）。
    #[test]
    fn format_bytes_matches_csharp_tiers() {
        const K: u64 = 1024;
        const M: u64 = K * 1024;
        const G: u64 = M * 1024;
        const T: u64 = G * 1024;
        const P: u64 = T * 1024;
        const E: u64 = P * 1024;
        // 990/1024 = 0.966796875（各高档位边界共用这个换算值）
        assert_eq!(
            [
                format_bytes(0),
                format_bytes(K * 2),      // = K*2：C# 是严格大于，仍归 B
                format_bytes(K * 2 + 1),  // KiB 下界，F1
                format_bytes(118_272),    // 115.5KiB
                format_bytes(K * 990),    // MiB 下界，F3：0.967
                format_bytes(M * 10),     // F2 下界：10.00
                format_bytes(M * 100),    // F1 下界：100.0
                format_bytes(M * 990),    // GiB 下界，F4：0.9668
                format_bytes(G * 990),    // TiB 下界，F5：0.96680
                format_bytes(T * 990),    // PiB 下界，F5：0.96680
                format_bytes(P * 990),    // EiB 下界，F5：0.96680
                format_bytes(E),          // 恰好 1 EiB
            ],
            [
                "0B",
                "2048B",
                "2.0KiB",
                "115.5KiB",
                "0.967MiB",
                "10.00MiB",
                "100.0MiB",
                "0.9668GiB",
                "0.96680TiB",
                "0.96680PiB",
                "0.96680EiB",
                "1.00000EiB",
            ]
        );
    }

    /// 速率单位用新表，最多两位小数并去掉尾零（同 C# `FormatBandwidth` 的 `0.##`）。
    #[test]
    fn format_rate_matches_csharp_style() {
        assert_eq!(
            [
                format_rate(0),
                format_rate(512),
                format_rate(12_636),
                format_rate(1_572_864),
                format_rate(1_572_864 * 100),
            ],
            ["0B/s", "512B/s", "12.34KiB/s", "1.5MiB/s", "150MiB/s"]
        );
    }
}
