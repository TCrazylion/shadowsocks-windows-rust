//! 日志窗口（对应 C# `View/LogForm.cs`）。
//!
//! 黑底白字、等宽字体；工具栏：清空日志 / 自动换行 / 置顶 / 在资源管理器中打开。
//! 窗口外壳只做布局：标题栏累计流量（`TrafficTitle`）、日志正文（`LogBody`）、
//! 速率图表（`TrafficChart`）是三个独立实体，各自 200ms 轮询、只在自身数据变化时
//! `notify`，并以 `.cached(..)` 包裹——流量刷新只重绘标题与图表，日志正文不跟着重建。
//! 正文内容来自 ss-core 的内存环形缓冲，由轮询增量拉取（对应 C# 每 100ms 读日志文件）。
//! 窗口停留在底部时自动跟随新日志；用户向上滚动后停止跟随，滚回底部即恢复。

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
#[cfg(test)]
use std::cell::Cell;

use gpui_kit::base::v_virtual_list;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Sizable, TitleBar, VirtualListScrollHandle};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;
use tracing::Level;

use ss_core::controller::{AppHandle, Command};
use ss_core::logging::{LogBuffer, LogEntry};

use crate::windows::traffic_chart::{TrafficChart, TrafficTitle};

/// 等宽字体下每行固定高度，虚拟列表按此预设计算
const LINE_HEIGHT: Pixels = px(20.);
const FONT: &str = "Consolas";
/// 与环形缓冲上限一致
const MAX_LINES: usize = 5000;

pub struct LogWindow {
    app: AppHandle,
    top_most: bool,
    /// 标题栏累计流量、日志正文、速率图表：三个独立实体（渲染时以 `.cached(..)` 包裹）
    title: Entity<TrafficTitle>,
    body: Entity<LogBody>,
    chart: Entity<TrafficChart>,
    /// 正文的滚动句柄克隆：测试从外壳读取滚动状态用（与正文共享同一份内部状态）
    #[cfg(test)]
    scroll: VirtualListScrollHandle,
    /// 正文与图表渲染计数的克隆：测试读取用（与正文/图表共享同一份计数）
    #[cfg(test)]
    render_counts: (Rc<Cell<u32>>, Rc<Cell<u32>>),
}

impl LogWindow {
    pub fn new(app: AppHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // 偏好随开关即时持久化，无需在关闭时保存
        let prefs = app.snapshot().logViewer;

        let title = cx.new(|cx| TrafficTitle::new(&app, cx));
        let chart = cx.new(|cx| TrafficChart::new(&app, cx));
        let body = cx.new(|cx| LogBody::new(&app, window, cx));

        #[cfg(test)]
        let scroll = body.read(cx).scroll.clone();
        #[cfg(test)]
        let render_counts = (
            body.read(cx).render_count.clone(),
            chart.read(cx).render_count.clone(),
        );
        let this = Self {
            app,
            top_most: prefs.topMost,
            title,
            body,
            chart,
            #[cfg(test)]
            scroll,
            #[cfg(test)]
            render_counts,
        };
        this.apply_top_most(window);
        this
    }

    /// 测试观测：正文与图表的渲染计数（渲染计数字段只在测试编译里存在）。
    #[cfg(test)]
    pub(crate) fn test_render_counts(&self) -> (u32, u32) {
        (
            self.render_counts.0.get(),
            self.render_counts.1.get(),
        )
    }

    #[cfg(test)]
    pub(crate) fn scroll_state(&self) -> (Pixels, Pixels) {
        let base = self.scroll.base_handle();
        (base.offset().y, base.max_offset().y)
    }

    fn save_prefs(&self, cx: &mut Context<Self>) {
        // 先取当前配置，再只改两个开关字段：整体重建会把后来加进配置的
        // 窗口几何字段清零（勾「置顶」「自动换行」不应丢失已保存的位置大小）
        let mut prefs = self.app.snapshot().logViewer;
        prefs.topMost = self.top_most;
        prefs.wrapText = self.body.read(cx).wrap;
        self.app.send(Command::SaveLogViewerConfig(prefs));
        cx.notify();
    }

    #[cfg(windows)]
    fn apply_top_most(&self, window: &Window) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };

        // Window 自带一个同名方法（返回 GPUI 句柄），这里要用的是 raw-window-handle 的 trait 方法
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return;
        };
        let insert_after = if self.top_most { HWND_TOPMOST } else { HWND_NOTOPMOST };
        // SAFETY: SetWindowPos 的参数均为有效的枚举/标志组合。
        unsafe {
            SetWindowPos(
                win32.hwnd.get() as usize as *mut core::ffi::c_void,
                insert_after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    #[cfg(not(windows))]
    fn apply_top_most(&self, _window: &Window) {}

    fn open_log_location(&self) {
        let path = ss_core::working_dir()
            .join("ss_win_temp")
            .join("shadowsocks.log");
        crate::bridge::reveal_in_explorer(&path);
    }
}

/// 日志正文：不换行（虚拟列表）与换行（普通滚动容器）两种渲染、增量拉取与滚动跟随，
/// 自己 200ms 轮询日志缓冲、只在有新日志时 `notify`。
struct LogBody {
    buffer: Arc<LogBuffer>,
    lines: Vec<LogEntry>,
    /// 已拉取到的环形缓冲世代号
    seen: u64,
    wrap: bool,
    scroll: VirtualListScrollHandle,
    /// 是否自动跟随底部：只有用户手动滚离底部才置 false，尺寸变化不打断跟随
    follow: bool,
    /// 上一次观测到的滚动偏移，用来区分手动滚动与容器尺寸变化
    last_offset: Pixels,
    /// 程序主动滚到底后，需要在下一帧布局完成后同步 last_offset
    sync_offset_after_frame: bool,
    _poll: Task<()>,
    #[cfg(test)]
    render_count: Rc<Cell<u32>>,
}

impl LogBody {
    fn new(app: &AppHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let buffer = app.log_buffer.clone();
        let (lines, seen) = buffer.lines_since(0);
        let wrap = app.snapshot().logViewer.wrapText;

        // 轮询增量（对应 LogForm 的 Timer）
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

        let this = Self {
            buffer,
            lines,
            seen,
            wrap,
            scroll: VirtualListScrollHandle::new(),
            follow: true,
            last_offset: px(0.),
            sync_offset_after_frame: false,
            _poll: poll,
            #[cfg(test)]
            render_count: Default::default(),
        };
        // 首帧布局完成后停到底部
        cx.defer_in(window, |this, _, cx| {
            this.scroll_to_end();
            cx.notify();
        });
        this
    }

    /// 区分手动滚动与容器尺寸变化：停在底部则开启跟随；离开底部且偏移变化才视为手动滚动并暂停跟随；
    /// 仅因面板或窗口尺寸变化导致暂时不在底部时，保持原跟随状态不变。
    fn sync_follow(&mut self) {
        let offset = self.scroll.base_handle().offset().y;
        if self.at_bottom() {
            self.follow = true;
        } else if offset != self.last_offset {
            self.follow = false;
        }
        self.last_offset = offset;
    }

    /// 增量拉取新日志。处于跟随状态时新日志自动滚到底。
    fn poll(&mut self, cx: &mut Context<Self>) {
        self.sync_follow();

        let (fresh, seen) = self.buffer.lines_since(self.seen);
        self.seen = seen;
        if fresh.is_empty() {
            return;
        }
        self.lines.extend(fresh);
        let excess = self.lines.len().saturating_sub(MAX_LINES);
        self.lines.drain(..excess);
        if self.follow {
            self.scroll_to_end();
        }
        cx.notify();
    }

    /// 分隔条拖动改变面板高度后：区分手动滚动与容器尺寸变化；停在底部则跟随新底部。
    fn after_resize(&mut self, cx: &mut Context<Self>) {
        self.sync_follow();
        if self.follow {
            self.scroll_to_end();
            cx.notify();
        }
    }

    /// 切换换行模式：重渲染正文，并在下一帧布局完成后停到底部。
    fn set_wrap(&mut self, wrap: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.wrap = wrap;
        cx.notify();
        cx.defer_in(window, |this, _, cx| {
            this.scroll_to_end();
            cx.notify();
        });
    }

    /// 两种模式各用各的滚动句柄：虚拟列表只消费自己的延迟滚动请求，
    /// 换行模式的普通容器则跟踪底层句柄。
    fn scroll_to_end(&mut self) {
        self.sync_offset_after_frame = true;
        if self.wrap {
            self.scroll.base_handle().scroll_to_bottom();
        } else if let Some(last) = self.lines.len().checked_sub(1) {
            // VirtualListScrollHandle::scroll_to_bottom 读的是上一帧缓存的旧 items_count，
            // 新行尚未布局时会少滚；这里直接指向最新的最后一行。
            self.scroll.scroll_to_item(last, ScrollStrategy::Bottom);
        }
    }

    fn at_bottom(&self) -> bool {
        let base = self.scroll.base_handle();
        let max = base.max_offset().y;
        // 尚未布局时 max 为 0，视为在底部；GPUI 向下滚动时 offset.y 为负，底部在 -max
        max <= px(0.) || base.offset().y <= -max + px(2.)
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.buffer.clear();
        self.lines.clear();
        self.seen = self.buffer.generation();
        self.follow = true;
        self.last_offset = px(0.);
        cx.notify();
    }
}

impl Render for LogBody {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.render_count.set(self.render_count.get() + 1);
        if self.sync_offset_after_frame {
            self.sync_offset_after_frame = false;
            cx.defer_in(window, |this, _, _| {
                this.last_offset = this.scroll.base_handle().offset().y;
            });
        }

        // 不换行：每行定高，用虚拟列表只构建可视区域
        if !self.wrap {
            let sizes = Rc::new(vec![size(px(1.), LINE_HEIGHT); self.lines.len()]);
            div()
                .id("log-body")
                .test_support()
                .relative()
                .size_full()
                .min_h_0()
                .child(
                    v_virtual_list(
                        cx.entity(),
                        "log-lines",
                        sizes,
                        |this, range, _, _| {
                            let start = range.start;
                            this.lines[range]
                                .iter()
                                .enumerate()
                                .map(|(offset, entry)| render_line(start + offset, entry))
                                .collect()
                        },
                    )
                    .track_scroll(&self.scroll),
                )
                .vertical_scrollbar(&self.scroll)
                .into_any_element()
        } else {
            // 换行：行高不定，退回普通滚动容器，并与不换行模式共用同一个滚动句柄和滚动条挂法
            div()
                .id("log-wrapped")
                .test_support()
                .relative()
                .size_full()
                .min_h_0()
                .child(
                    div()
                        .id("log-wrapped-scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(self.scroll.as_ref())
                        .child(
                            v_flex().w_full().children(self.lines.iter().enumerate().map(
                                |(index, entry)| {
                                    div()
                                        .id(("log-line", index))
                                        .px_2()
                                        .py(px(2.))
                                        .font_family(FONT)
                                        .text_size(px(12.))
                                        .text_color(level_color(entry.level))
                                        .child(format!("{} {}", entry.time, entry.message))
                                },
                            )),
                        ),
                )
                .vertical_scrollbar(&self.scroll)
                .into_any_element()
        }
    }
}

fn level_color(level: Level) -> Hsla {
    match level {
        Level::ERROR => rgb(0xff6b60),
        Level::WARN => rgb(0xffd66b),
        Level::INFO => rgb(0xe8e8e8),
        Level::DEBUG => rgb(0x7fd1ff),
        Level::TRACE => rgb(0x8a8a8a),
    }
    .into()
}

fn render_line(index: usize, entry: &LogEntry) -> impl IntoElement {
    div()
        .id(("log-line", index))
        .h(LINE_HEIGHT)
        .pl_2()
        .font_family(FONT)
        .text_size(px(12.))
        .text_color(level_color(entry.level))
        .whitespace_nowrap()
        .child(format!("{} {}", entry.time, entry.message))
}

impl Render for LogWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = self.body.clone();

        v_flex()
            .size_full()
            .bg(rgb(0x000000))
            .child(TitleBar::new().child(
                self.title
                    .clone()
                    .cached(StyleRefinement::default().flex_1().h_full()),
            ))
            .child(self.render_toolbar(cx))
            .child(
                div().flex_1().min_h_0().w_full().child(
                    v_resizable("log-split")
                        .on_resize(move |_, _, cx| {
                            body.update(cx, |body, cx| body.after_resize(cx));
                        })
                        .child(
                            resizable_panel()
                                .size(px(225.))
                                .size_range(px(100.)..Pixels::MAX)
                                .child(
                                    self.body
                                        .clone()
                                        .cached(StyleRefinement::default().size_full()),
                                ),
                        )
                        .child(
                            resizable_panel()
                                .size(px(340.))
                                .size_range(px(120.)..Pixels::MAX)
                                .child(
                                    self.chart
                                        .clone()
                                        .cached(StyleRefinement::default().size_full()),
                                ),
                        ),
                ),
            )
    }
}

impl LogWindow {
    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (wrap, line_count) = {
            let body = self.body.read(cx);
            (body.wrap, body.lines.len())
        };
        h_flex()
            .w_full()
            .items_center()
            .gap_4()
            .px_3()
            .py_2()
            .bg(theme.background)
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("clear-logs")
                    .label(t!("log.clear").to_string())
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.body.update(cx, |body, cx| body.clear(cx));
                    })),
            )
            .child(
                Checkbox::new("log-wrap").label(t!("log.wrap_text").to_string()).checked(wrap).on_change(
                    cx.listener(|this, checked: &bool, window, cx| {
                        this.body.update(cx, |body, cx| body.set_wrap(*checked, window, cx));
                        this.save_prefs(cx);
                    }),
                ),
            )
            .child(
                Checkbox::new("log-top-most").label(t!("log.top_most").to_string()).checked(self.top_most).on_change(
                    cx.listener(|this, checked: &bool, window, cx| {
                        this.top_most = *checked;
                        this.apply_top_most(window);
                        this.save_prefs(cx);
                    }),
                ),
            )
            .child(
                Button::new("open-log-location")
                    .label(t!("log.open_location").to_string())
                    .small()
                    .ghost()
                    .on_click(cx.listener(|this, _, _, _| this.open_log_location())),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(t!("log.line_count", count = line_count)),
            )
    }
}

#[cfg(test)]
mod tests {
    // 不能 `use super::*`：会把本文件顶部的 `gpui_kit::*` 一并带进来，
    // 其 GPUI 版 `#[test]` 宏与内置 `#[test]` 相互展开直至递归上限（见 ui_tests.rs 顶部说明）。
    use gpui_kit::prelude::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::TestAppContext;
    use std::net::{Ipv4Addr, TcpListener};
    use std::path::Path;
    use std::time::Duration;

    use crate::windows::log_window::LogWindow;
    use ss_core::controller::AppHandle;

    fn free_port() -> u16 {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// 起一个真实的控制器（同 ui_tests 的做法；服务器为空，引擎启动失败属预期）。
    fn start_controller(dir: &Path) -> (tokio::runtime::Runtime, AppHandle) {
        let cfg = ss_core::config::GuiConfig {
            firstRun: false,
            localPort: free_port(),
            pacPort: free_port(),
            ..Default::default()
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let buffer = ss_core::logging::init(dir, false);
        let (app, _startup_error) = runtime
            .block_on(ss_core::controller::CoreController::start(
                dir.to_path_buf(),
                cfg,
                buffer,
            ));
        (runtime, app)
    }

    /// 流量刷新只重绘自己：只喂流量采样时正文 render 计数不变、图表增加；
    /// 写入新日志并推进后正文计数增加（渲染计数字段只在测试编译里存在）。
    #[gpui_kit::test]
    fn traffic_tick_does_not_rerender_log_body(cx: &mut TestAppContext) {
        let _serial = crate::ui_tests::serial();
        let dir = tempfile::tempdir().unwrap();
        let (_runtime, app) = start_controller(dir.path());
        cx.update(gpui_kit::init);

        let (handle, view) = cx.update(|cx| {
            let app = app.clone();
            gpui_kit::open_window(
                crate::bridge::log_window_options(&ss_core::config::LogViewerConfig::default(), &[]),
                cx,
                |window, cx| cx.new(|cx| LogWindow::new(app.clone(), window, cx)),
            )
            .expect("open log window")
        });

        // 渲染到稳定：首帧整帧渲染 + 跑完挂起的滚动任务
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
        // 清掉控制器启动期的残留日志行（同 ui_tests 的做法），再空跑一拍轮询，
        // 让可能迟到的启动残留在基线之前消化掉
        cx.update_window(handle, |_, window, cx| window.click("clear-logs", cx))
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        let (body_before, chart_before) = cx.update(|cx| view.read(cx).test_render_counts());

        // 一拍流量采样 + 推进 200ms 轮询时钟：正文不重绘，图表重绘
        app.traffic.sample(Some((329_898_119, 1_572_864)));
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        let (body_after_tick, chart_after_tick) =
            cx.update(|cx| view.read(cx).test_render_counts());
        assert_eq!(
            body_after_tick, body_before,
            "traffic tick must not rerender the log body"
        );
        assert!(
            chart_after_tick > chart_before,
            "traffic tick must rerender the chart"
        );

        // 写入新日志并推进轮询时钟：正文重绘
        tracing::info!("TRAFFIC_RERENDER_PROBE_LINE");
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        let (body_after_log, _) = cx.update(|cx| view.read(cx).test_render_counts());
        assert!(
            body_after_log > body_after_tick,
            "a new log line must rerender the log body"
        );
    }
}
