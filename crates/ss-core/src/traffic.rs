//! 流量采样、快照、纵轴刻度以及字节/速率格式化（对应 C# `LogForm.cs` 与 `Util/Util.cs` 的流量统计部分）。

use std::collections::VecDeque;
use std::sync::Mutex;

/// 60 秒窗口
pub const TRAFFIC_WINDOW: usize = 60;
/// 纵轴最小刻度（字节/秒），对应 C# 的 minScale
pub const MIN_AXIS_MAX: f64 = 50.;

const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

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

/// 字节数 → 人可读的近似值（如 `1.2 GB`）。
pub fn format_bytes(bytes: u64) -> String {
    let (value, unit) = scale_bytes(bytes as f64);
    if unit == "B" {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {unit}")
    }
}

/// 速率（字节/秒）→ 人可读的近似值（如 `12.34 KB/s`）。
pub fn format_rate(bytes_per_sec: u64) -> String {
    let (value, unit) = scale_bytes(bytes_per_sec as f64);
    if unit == "B" {
        format!("{bytes_per_sec} B/s")
    } else {
        format!("{value:.2} {unit}/s")
    }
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

    #[test]
    fn format_bytes_preserves_existing_output() {
        assert_eq!(
            [
                format_bytes(0),
                format_bytes(1023),
                format_bytes(1024),
                format_bytes(329_898_119),
                format_bytes(1u64 << 40),
            ],
            ["0 B", "1023 B", "1.0 KB", "314.6 MB", "1.0 TB"]
        );
    }

    #[test]
    fn format_rate_formats_units_with_two_decimals() {
        assert_eq!(
            [
                format_rate(0),
                format_rate(512),
                format_rate(12_636),
                format_rate(1_572_864),
            ],
            ["0 B/s", "512 B/s", "12.34 KB/s", "1.50 MB/s"]
        );
    }
}
