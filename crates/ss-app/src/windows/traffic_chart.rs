//! 日志窗口的流量标题与实时速率图表（对应 C# `LogForm` 的标题与 `trafficChart`）。
//!
//! 两个各自独立的实体：`TrafficTitle` 渲染标题栏里的累计收发字节，`TrafficChart`
//! 展示最近 60 秒的入站（橙）与出站（淡蓝紫）平滑曲线，绘图区内侧右缘显示当前速率，
//! 左侧显示自适应纵轴刻度，右侧一列以普通元素垂直居中叠放图例。
//! 各自 200ms 轮询流量快照、只在自身数据变化时 `notify`，日志窗口外壳不因流量重绘。

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::label::Label;
use gpui_kit::component::{ActiveTheme, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, Context, FontWeight, Hsla, PathBuilder, Pixels, Point, SharedString, Task,
    TestSupportExt, TextAlign, TextRun, Window, canvas, div, hsla, point, px, rgb,
};
use rust_i18n::t;

use ss_core::controller::AppHandle;
use ss_core::traffic::{
    MIN_AXIS_MAX, TRAFFIC_WINDOW, Traffic, TrafficMeter, TrafficView, format_bytes, format_rate,
    scale_bytes,
};

const MIN_CHART_HEIGHT: f32 = 120.;
const LEFT_GUTTER: f32 = 64.;
const RIGHT_GUTTER: f32 = 80.;
const RATE_RIGHT_INSET: f32 = 4.;
const LABEL_GAP: f32 = 2.;
const TOP_PAD: f32 = 4.;
const BOTTOM_PAD: f32 = 4.;
const FONT_SIZE: f32 = 11.;
/// 11px 字号对应的单行占位高度（用于末端数字避碰与纵轴文字居中）
const LABEL_LINE_HEIGHT: f32 = 13.;

const INBOUND_RGB: u32 = 0xff8000;
const OUTBOUND_RGB: u32 = 0x8080ff;

/// 计算入站与出站末端数字的顶部纵坐标（绘图区局部坐标，范围 `0..=(height - line_h)`）。
///
/// 各自优先放在曲线末端点上方一行（留 2px 间距），上方放不下时改放末端点下方一行，
/// 并夹在绘图区内；若两段纵向区间相交（间距小于一行），优先把靠上的那段上移一行，
/// 若上移会超出顶部则改为把靠下的那段下移一行并夹到底部内。
pub(crate) fn label_tops(y_in: f32, y_out: f32, line_h: f32, height: f32) -> (f32, f32) {
    let max_top = (height - line_h).max(0.);
    let anchor = |y: f32| {
        let above = y - line_h - LABEL_GAP;
        if above >= 0. {
            above.min(max_top)
        } else {
            (y + LABEL_GAP).clamp(0., max_top)
        }
    };
    let mut top_in = anchor(y_in);
    let mut top_out = anchor(y_out);

    if (top_in - top_out).abs() < line_h {
        if top_in <= top_out {
            let shifted_up = top_out - line_h;
            if shifted_up >= 0. {
                top_in = shifted_up;
            } else {
                top_out = (top_in + line_h).min(max_top);
            }
        } else {
            let shifted_up = top_in - line_h;
            if shifted_up >= 0. {
                top_out = shifted_up;
            } else {
                top_in = (top_out + line_h).min(max_top);
            }
        }
    }

    (top_in, top_out)
}

fn format_trim_2(value: f64) -> String {
    let s = format!("{value:.2}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 纵轴刻度取整（单位域）：格距目标约 26px，步长取 1 / 2 / 2.5 / 5 × 10ⁿ 中
/// 能使 `步长 × 最大格数 ≥ 峰值` 的最小者；格数 = `ceil(峰值 / 步长)`，
/// 顶端值 = 步长 × 格数（不低于峰值）。
fn nice_axis(peak: f64, plot_height: f32) -> (f64, usize) {
    let max_ticks = ((plot_height / 26.).floor() as usize).max(2);
    let mut exp = 0i32;
    loop {
        for m in [1.0, 2.0, 2.5, 5.0] {
            let step = m * 10f64.powi(exp);
            if step * max_ticks as f64 >= peak {
                let tick_count = ((peak / step).ceil() as usize).max(1);
                return (step, tick_count);
            }
        }
        exp += 1;
    }
}

/// 由原始 `axis_max` 计算整条纵轴的刻度：峰值先夹到下限 50，再用 `scale_bytes`
/// 选定单位（整条轴固定用这个单位），在单位域里取整步长。
/// 返回 `(单位域步长, 格数, 单位名, 单位对应的字节数)`；顶端原始字节值 = 步长 × 格数 × 字节数。
fn axis_ticks(axis_max: f64, plot_height: f32) -> (f64, usize, &'static str, f64) {
    let peak = axis_max.max(MIN_AXIS_MAX);
    let (scaled, unit) = scale_bytes(peak);
    let (step, tick_count) = nice_axis(scaled, plot_height);
    let top = step * tick_count as f64;
    (step, tick_count, unit, top * (peak / scaled))
}

fn aligned_window(rates: &[Traffic]) -> [Traffic; TRAFFIC_WINDOW] {
    let mut slots = [Traffic::default(); TRAFFIC_WINDOW];
    if rates.len() >= TRAFFIC_WINDOW {
        slots.copy_from_slice(&rates[rates.len() - TRAFFIC_WINDOW..]);
    } else {
        let offset = TRAFFIC_WINDOW - rates.len();
        slots[offset..].copy_from_slice(rates);
    }
    slots
}

fn midpoint(a: Point<Pixels>, b: Point<Pixels>) -> Point<Pixels> {
    point((a.x + b.x) / 2., (a.y + b.y) / 2.)
}

fn paint_smooth_line(pts: &[Point<Pixels>], color: Hsla, window: &mut Window) {
    if pts.len() < 2 {
        return;
    }
    let mut builder = PathBuilder::stroke(px(2.));
    builder.move_to(pts[0]);
    if pts.len() == 2 {
        builder.line_to(pts[1]);
    } else {
        builder.line_to(midpoint(pts[0], pts[1]));
        for i in 1..pts.len() - 1 {
            builder.curve_to(midpoint(pts[i], pts[i + 1]), pts[i]);
        }
        builder.line_to(pts[pts.len() - 1]);
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn paint_grid(
    plot_left: Pixels,
    plot_top: Pixels,
    plot_w: f32,
    plot_h: f32,
    tick_count: usize,
    window: &mut Window,
) {
    let mut builder = PathBuilder::stroke(px(1.));
    // 横向：每条刻度一条（含顶与底）
    for k in 0..=tick_count {
        let y = plot_top + px(plot_h * (k as f32 / tick_count as f32));
        builder.move_to(point(plot_left, y));
        builder.line_to(point(plot_left + px(plot_w), y));
    }
    // 纵向每 15 秒一条（60 秒窗口共 5 条）
    for i in 0..=4 {
        let x = plot_left + px(plot_w * (i as f32 / 4.));
        builder.move_to(point(x, plot_top));
        builder.line_to(point(x, plot_top + px(plot_h)));
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, hsla(0., 0., 0.5, 0.35));
    }
}

fn paint_text(
    text: String,
    origin: Point<Pixels>,
    align: TextAlign,
    color: Hsla,
    window: &mut Window,
    cx: &mut App,
) {
    let shared: SharedString = text.into();
    let mut font = window.text_style().font();
    font.weight = FontWeight::NORMAL;
    let run = TextRun {
        len: shared.len(),
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let font_size = px(FONT_SIZE);
    let line = window
        .text_system()
        .shape_line(shared, font_size, &[run], None);
    let draw_origin = match align {
        TextAlign::Left => origin,
        TextAlign::Right => origin - point(line.width(), px(0.)),
        TextAlign::Center => origin - point(line.width() / 2., px(0.)),
    };
    let _ = line.paint(draw_origin, font_size, align, None, window, cx);
}

/// 标题栏里的累计收发字节：自己 200ms 轮询流量快照，只在累计值变化时 `notify`。
pub struct TrafficTitle {
    meter: Arc<TrafficMeter>,
    totals: Traffic,
    _poll: Task<()>,
}

impl TrafficTitle {
    pub fn new(app: &AppHandle, cx: &mut Context<Self>) -> Self {
        let meter = app.traffic.clone();
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                if let Some(this) = this.upgrade() {
                    this.update(cx, |this, cx| this.poll(cx));
                } else {
                    break;
                }
            }
        });
        Self {
            meter,
            totals: Traffic::default(),
            _poll: poll,
        }
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        let totals = self.meter.view(MIN_AXIS_MAX).totals;
        if totals != self.totals {
            self.totals = totals;
            cx.notify();
        }
    }
}

impl Render for TrafficTitle {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let title = format!(
            "{} [in: {}, out: {}]",
            t!("log.title"),
            format_bytes(self.totals.inbound),
            format_bytes(self.totals.outbound)
        );
        Label::new(title)
            .id("log-title")
            .text_color(theme.foreground)
            .font_weight(FontWeight::SEMIBOLD)
    }
}

/// 最近 60 秒上下行流量速率图表：持有自己的流量计与纵轴衰减状态，
/// 200ms 轮询快照、只在快照变化时 `notify`，日志窗口外壳不因流量重绘。
pub struct TrafficChart {
    meter: Arc<TrafficMeter>,
    view: TrafficView,
    _poll: Task<()>,
    #[cfg(test)]
    pub(crate) render_count: std::rc::Rc<std::cell::Cell<u32>>,
}

impl TrafficChart {
    pub fn new(app: &AppHandle, cx: &mut Context<Self>) -> Self {
        let meter = app.traffic.clone();
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                if let Some(this) = this.upgrade() {
                    this.update(cx, |this, cx| this.poll(cx));
                } else {
                    break;
                }
            }
        });
        Self {
            meter,
            view: TrafficView::default(),
            _poll: poll,
            #[cfg(test)]
            render_count: Default::default(),
        }
    }

    /// 只在测试里构造：不轮询（无定时任务），直接给定快照。
    #[cfg(test)]
    fn with_parts(meter: Arc<TrafficMeter>, view: TrafficView) -> Self {
        Self {
            meter,
            view,
            _poll: Task::ready(()),
            render_count: Default::default(),
        }
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        let fresh = self.meter.view(self.view.axis_max);
        if fresh != self.view {
            self.view = fresh;
            cx.notify();
        }
    }
}

impl Render for TrafficChart {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.render_count.set(self.render_count.get() + 1);
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let inbound_color: Hsla = rgb(INBOUND_RGB).into();
        let outbound_color: Hsla = rgb(OUTBOUND_RGB).into();

        let slots = aligned_window(&self.view.rates);
        let axis_max = self.view.axis_max;
        let latest = slots[TRAFFIC_WINDOW - 1];
        let in_rate_text = format_rate(latest.inbound);
        let out_rate_text = format_rate(latest.outbound);

        let plot_canvas = canvas(
            |_, _, _| {},
            move |bounds, _, window, cx| {
                let plot_left = bounds.origin.x + px(LEFT_GUTTER);
                let plot_top = bounds.origin.y + px(TOP_PAD);
                let plot_w = (bounds.size.width.as_f32() - LEFT_GUTTER - RIGHT_GUTTER).max(1.);
                let plot_h = (bounds.size.height.as_f32() - TOP_PAD - BOTTOM_PAD).max(1.);

                // 刻度按绘图区实际高度取整：格距目标约 26px
                let (step, tick_count, unit, top_raw) = axis_ticks(axis_max, plot_h);

                paint_grid(plot_left, plot_top, plot_w, plot_h, tick_count, window);

                let y_local = |v: u64| -> f32 {
                    let ratio = (v as f64 / top_raw).clamp(0., 1.) as f32;
                    plot_h * (1. - ratio)
                };

                let mut in_pts = Vec::with_capacity(TRAFFIC_WINDOW);
                let mut out_pts = Vec::with_capacity(TRAFFIC_WINDOW);
                for (i, sample) in slots.iter().enumerate() {
                    let x = plot_left + px(plot_w * (i as f32 / (TRAFFIC_WINDOW - 1) as f32));
                    in_pts.push(point(x, plot_top + px(y_local(sample.inbound))));
                    out_pts.push(point(x, plot_top + px(y_local(sample.outbound))));
                }

                paint_smooth_line(&in_pts, inbound_color, window);
                paint_smooth_line(&out_pts, outbound_color, window);

                // 左侧纵轴刻度（右对齐，距绘图区 8px），自顶向下为 step×tick_count … 0
                let tick_right = bounds.origin.x + px(LEFT_GUTTER - 8.);
                let min_y = bounds.origin.y.as_f32();
                let max_y = (bounds.origin.y.as_f32() + bounds.size.height.as_f32() - LABEL_LINE_HEIGHT)
                    .max(min_y);
                for j in 0..=tick_count {
                    let label = format!("{} {unit}", format_trim_2(step * (tick_count - j) as f64));
                    let grid_y = plot_top.as_f32() + plot_h * (j as f32 / tick_count as f32);
                    let top = (grid_y - LABEL_LINE_HEIGHT / 2.).clamp(min_y, max_y);
                    paint_text(
                        label,
                        point(tick_right, px(top)),
                        TextAlign::Right,
                        muted,
                        window,
                        cx,
                    );
                }

                // 绘图区内侧右缘的末端当前速率（右对齐到右缘往左 4px，锚定末端点并在相交时错开）
                let (top_in, top_out) = label_tops(
                    y_local(latest.inbound),
                    y_local(latest.outbound),
                    LABEL_LINE_HEIGHT,
                    plot_h,
                );
                let rate_right = plot_left + px((plot_w - RATE_RIGHT_INSET).max(0.));
                paint_text(
                    in_rate_text.clone(),
                    point(rate_right, plot_top + px(top_in)),
                    TextAlign::Right,
                    inbound_color,
                    window,
                    cx,
                );
                paint_text(
                    out_rate_text.clone(),
                    point(rate_right, plot_top + px(top_out)),
                    TextAlign::Right,
                    outbound_color,
                    window,
                    cx,
                );
            },
        )
        .size_full();

        let legend = v_flex()
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(px(RIGHT_GUTTER))
            .justify_center()
            .gap_2()
            .pl_2()
            .text_size(px(FONT_SIZE))
            .text_color(muted)
            .whitespace_nowrap()
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(div().flex_none().w(px(16.)).h(px(2.)).bg(inbound_color))
                    .child(
                        Label::new(t!("log.inbound").to_string())
                            .text_size(px(FONT_SIZE))
                            .text_color(muted),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(div().flex_none().w(px(16.)).h(px(2.)).bg(outbound_color))
                    .child(
                        Label::new(t!("log.outbound").to_string())
                            .text_size(px(FONT_SIZE))
                            .text_color(muted),
                    ),
            );

        div()
            .id("traffic-chart")
            .test_support()
            .relative()
            .size_full()
            .min_h(px(MIN_CHART_HEIGHT))
            .bg(theme.background)
            .border_t_1()
            .border_color(theme.border)
            .child(plot_canvas)
            .child(legend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{Context, Render, TestAppContext, WindowOptions, size};


    #[test]
    fn label_tops_places_above_and_shifts_upper_up_when_overlapping() {
        let (top_in, top_out) = label_tops(80., 40., 12., 112.);
        assert_eq!(top_in, 80. - 12. - LABEL_GAP);
        assert_eq!(top_out, 40. - 12. - LABEL_GAP);

        let (top_in, top_out) = label_tops(60., 64., 12., 112.);
        assert!(
            top_in <= top_out - 12. && top_in >= 0. && top_out + 12. <= 64.,
            "expected upper shifted up without overlap above endpoints: ({top_in}, {top_out})"
        );
    }

    #[test]
    fn label_tops_places_below_near_top_and_separates() {
        let (top_in, top_out) = label_tops(2., 4., 12., 112.);
        assert!(
            top_in >= 2. + LABEL_GAP && top_out >= top_in + 12. && top_out <= 100.,
            "expected labels placed below near-top endpoints without overlap: ({top_in}, {top_out})"
        );
    }

    struct ChartHost {
        chart: gpui_kit::Entity<TrafficChart>,
    }

    impl Render for ChartHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(self.chart.clone().cached(gpui_kit::StyleRefinement::default().size_full()))
        }
    }

    /// peak = 25 KB、高 112：格距约 26px → 最大 4 格，步长取整到 10 KB、3 格、顶端 30 KB。
    #[test]
    fn nice_axis_picks_nice_step_and_count() {
        assert_eq!(nice_axis(25., 112.), (10., 3));
        // 单位名随 ss-core 的 scale_bytes 走（不硬编码，另一处正在改单位拼写）
        assert_eq!(axis_ticks(25_600., 112.), (10., 3, scale_bytes(25_600.).1, 30_720.));
    }

    /// peak 不足 50 时先夹到 50：同一高度下 30 与 50 得到相同的刻度（步长 20、3 格、顶端 60）。
    #[test]
    fn nice_axis_clamps_small_peaks_at_the_floor() {
        assert_eq!(axis_ticks(30., 112.), axis_ticks(50., 112.));
        assert_eq!(axis_ticks(50., 112.), (20., 3, scale_bytes(50.).1, 60.));
    }

    /// 图表更高时格数变多：高 600 → 最大 23 格，步长 2 KB、13 格、顶端 26 KB。
    #[test]
    fn nice_axis_gives_more_ticks_when_taller() {
        assert_eq!(axis_ticks(25_600., 600.), (2., 13, scale_bytes(25_600.).1, 26_624.));
    }

    /// 刻度值只会是整数或以 .5 结尾（步长是 1/2/2.5/5 × 10ⁿ）。
    #[test]
    fn tick_values_are_integers_or_half_steps() {
        for &(peak, height) in &[(25., 112.), (50., 112.), (25., 600.), (0.7, 200.), (1_234_567., 333.)] {
            let (step, tick_count) = nice_axis(peak, height);
            for k in 0..=tick_count {
                let value = step * k as f64;
                assert_eq!(
                    value * 2.,
                    (value * 2.).round(),
                    "tick {value} of step {step} at peak {peak}"
                );
            }
        }
    }

    #[gpui_kit::test]
    fn traffic_chart_renders_container_and_nice_ticks(cx: &mut TestAppContext) {
        let _serial = crate::ui_tests::serial();
        cx.update(gpui_kit::init);
        let view = TrafficView {
            rates: vec![Traffic {
                inbound: 12_636,
                outbound: 2_048,
            }],
            totals: Traffic {
                inbound: 12_636,
                outbound: 2_048,
            },
            axis_max: 25_600.0,
        };
        let options = WindowOptions {
            window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(
                point(px(0.), px(0.)),
                size(px(500.), px(300.)),
            ))),
            ..Default::default()
        };
        let (handle, _) = cx.update(|cx| {
            gpui_kit::open_window(options, cx, |_, cx| {
                cx.new(|cx| {
                    ChartHost {
                        chart: cx.new(|_| TrafficChart::with_parts(Arc::default(), view)),
                    }
                })
            })
            .expect("open chart test window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("traffic-chart").bounds().size.height, px(300.));
            let texts = gpui_kit::base::test_support::texts(window);
            // 绘图区高 292 → 最大 11 格，步长 2.5 KB、顶端恰好 25 KB；不再出现 18.75 这类刻度
            let (step, tick_count, unit, top_raw) = axis_ticks(25_600., 292.);
            assert_eq!((step, tick_count), (2.5, 10));
            assert_eq!(top_raw, 25_600.);
            // 刻度文字经 canvas 直接绘制，不在 texts() 观测里；数值由上面纯函数断言钉住
            let _ = (unit, &texts);
            assert!(
                texts.iter().any(|t| t.text() == "Inbound"),
                "expected Inbound legend text; texts = {texts:?}"
            );
            assert!(
                texts.iter().any(|t| t.text() == "Outbound"),
                "expected Outbound legend text; texts = {texts:?}"
            );
        })
        .unwrap();
    }
}
