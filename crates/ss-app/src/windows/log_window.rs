//! 日志窗口（对应 C# `View/LogForm.cs`）。
//!
//! 黑底白字、等宽字体；工具栏：清空日志 / 自动换行 / 置顶 / 在资源管理器中打开。
//! 标题栏显示累计收发字节，日志正文下方附最近 60 秒上下行速率图表。
//! 内容来自 ss-core 的内存环形缓冲，由轮询增量拉取（对应 C# 每 100ms 读日志文件）。
//! 窗口停留在底部时自动跟随新日志；用户向上滚动后停止跟随，滚回底部即恢复。

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::base::v_virtual_list;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::label::Label;
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Sizable, TitleBar, VirtualListScrollHandle};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;
use tracing::Level;

use ss_core::config::LogViewerConfig;
use ss_core::controller::{AppHandle, Command};
use ss_core::logging::{LogBuffer, LogEntry};
use ss_core::traffic::{TrafficView, format_bytes};

use crate::windows::traffic_chart::traffic_chart;

/// 等宽字体下每行固定高度，虚拟列表按此预设计算
const LINE_HEIGHT: Pixels = px(20.);
const FONT: &str = "Consolas";
/// 与环形缓冲上限一致
const MAX_LINES: usize = 5000;

pub struct LogWindow {
    app: AppHandle,
    buffer: Arc<LogBuffer>,
    lines: Vec<LogEntry>,
    /// 已拉取到的环形缓冲世代号
    seen: u64,
    wrap: bool,
    top_most: bool,
    scroll: VirtualListScrollHandle,
    /// 是否自动跟随底部：只有用户手动滚离底部才置 false，尺寸变化不打断跟随
    follow: bool,
    /// 上一次观测到的滚动偏移，用来区分手动滚动与容器尺寸变化
    last_offset: Pixels,
    /// 程序主动滚到底后，需要在下一帧布局完成后同步 last_offset
    sync_offset_after_frame: bool,
    traffic: TrafficView,
    _poll: Task<()>,
}

impl LogWindow {
    pub fn new(app: AppHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let buffer = app.log_buffer.clone();
        let (lines, seen) = buffer.lines_since(0);

        // 偏好随开关即时持久化，无需在关闭时保存
        let prefs = app.snapshot().logViewer;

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
            app,
            buffer,
            lines,
            seen,
            wrap: prefs.wrapText,
            top_most: prefs.topMost,
            scroll: VirtualListScrollHandle::new(),
            follow: true,
            last_offset: px(0.),
            sync_offset_after_frame: false,
            traffic: TrafficView::default(),
            _poll: poll,
        };
        this.apply_top_most(window);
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

    /// 刷新流量快照并增量拉取新日志。处于跟随状态时新日志自动滚到底。
    fn poll(&mut self, cx: &mut Context<Self>) {
        self.sync_follow();

        let fresh_traffic = self.app.traffic.view(self.traffic.axis_max);
        if fresh_traffic != self.traffic {
            self.traffic = fresh_traffic;
            cx.notify();
        }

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

    #[cfg(test)]
    pub(crate) fn scroll_state(&self) -> (Pixels, Pixels) {
        let base = self.scroll.base_handle();
        (base.offset().y, base.max_offset().y)
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.buffer.clear();
        self.lines.clear();
        self.seen = self.buffer.generation();
        self.follow = true;
        self.last_offset = px(0.);
        cx.notify();
    }

    fn save_prefs(&self, cx: &mut Context<Self>) {
        let prefs = LogViewerConfig {
            topMost: self.top_most,
            wrapText: self.wrap,
            toolbarShown: true,
        };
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.sync_offset_after_frame {
            self.sync_offset_after_frame = false;
            cx.defer_in(window, |this, _, _| {
                this.last_offset = this.scroll.base_handle().offset().y;
            });
        }

        let theme = cx.theme().clone();
        let view = cx.entity();

        // 不换行：每行定高，用虚拟列表只构建可视区域
        let body: AnyElement = if !self.wrap {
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
        };

        let totals = self.traffic.totals;
        let title = format!(
            "{} [in: {}, out: {}]",
            t!("log.title"),
            format_bytes(totals.inbound),
            format_bytes(totals.outbound)
        );

        v_flex()
            .size_full()
            .bg(rgb(0x000000))
            .child(
                TitleBar::new().child(
                    Label::new(title)
                        .id("log-title")
                        .text_color(theme.foreground)
                        .font_weight(FontWeight::SEMIBOLD),
                ),
            )
            .child(self.render_toolbar(cx))
            .child(
                div().flex_1().min_h_0().w_full().child(
                    v_resizable("log-split")
                        .on_resize(move |_, _, cx| {
                            view.update(cx, |this, cx| {
                                this.sync_follow();
                                if this.follow {
                                    this.scroll_to_end();
                                    cx.notify();
                                }
                            });
                        })
                        .child(
                            resizable_panel()
                                .size(px(225.))
                                .size_range(px(100.)..Pixels::MAX)
                                .child(body),
                        )
                        .child(
                            resizable_panel()
                                .size(px(340.))
                                .size_range(px(120.)..Pixels::MAX)
                                .child(traffic_chart(&self.traffic, cx)),
                        ),
                ),
            )
    }
}

impl LogWindow {
    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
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
                    .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
            )
            .child(
                Checkbox::new("log-wrap").label(t!("log.wrap_text").to_string()).checked(self.wrap).on_change(
                    cx.listener(|this, checked: &bool, window, cx| {
                        this.wrap = *checked;
                        this.save_prefs(cx);
                        cx.defer_in(window, |this, _, cx| {
                            this.scroll_to_end();
                            cx.notify();
                        });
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
                    .child(t!("log.line_count", count = self.lines.len())),
            )
    }
}
