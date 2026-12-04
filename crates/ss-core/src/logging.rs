//! 日志：对应 C# 版的 NLog 配置（文件 + 日志窗口）。
//!
//! 自定义 tracing Layer 同时写入：
//! - `ss_win_temp/shadowsocks.log`（对应 NLog file target）
//! - 内存环形缓冲（供 GUI 日志窗口轮询）
//!
//! 引擎（shadowsocks crate）使用 `log` 门面，通过 `tracing-log` 桥接进来。

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, Registry};

/// 日志窗口单行。
#[derive(Debug, Clone)]
pub struct LogEntry {
    /// 本地日期（`YYYY-MM-DD`，取自 [`local_now`]；非 Windows 平台为空串）
    pub date: String,
    pub time: String,
    pub level: Level,
    pub target: String,
    pub message: String,
}

/// 内存环形缓冲（有界），带世代计数供 UI 增量拉取。
/// 清空日志文件的能力挂在这里：`init` 时把文件 writer 登记上来，
/// 日志窗口经 [`LogBuffer::clear_log_file`] 截断文件、删备份。
pub struct LogBuffer {
    inner: Mutex<VecDeque<LogEntry>>,
    generation: AtomicU64,
    max: usize,
    /// `init` 时登记的日志文件 writer；手工构造的缓冲（含测试）默认未登记
    log_writer: std::sync::OnceLock<Arc<LogWriter>>,
}

impl LogBuffer {
    fn new(max: usize) -> Self {
        Self {
            inner: Mutex::new(VecDeque::with_capacity(1024)),
            generation: AtomicU64::new(0),
            max,
            log_writer: std::sync::OnceLock::new(),
        }
    }

    fn push(&self, entry: LogEntry) {
        let mut q = self.inner.lock().expect("log buffer lock");
        if q.len() >= self.max {
            q.pop_front();
        }
        q.push_back(entry);
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// 当前世代号。
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// 清空缓冲（日志窗口的"清空日志"）。世代号不回退，增量拉取方不会重收旧行。
    pub fn clear(&self) {
        self.inner.lock().expect("log buffer lock").clear();
    }

    /// 清空已登记的日志文件（日志窗口的"清空日志"连文件一起清）：
    /// 当前文件截断为 0 字节并删除轮转备份。缓冲未登记 writer（尚未 `init`
    /// 或手工构造）时返回 `Err`。
    pub fn clear_log_file(&self) -> std::io::Result<()> {
        let writer = self
            .log_writer
            .get()
            .ok_or_else(|| std::io::Error::other("log file writer not registered"))?;
        writer.clear()
    }

    /// 自 `since_generation` 以来新增的行（全量回放时传 0）。返回 (行, 新世代号)。
    pub fn lines_since(&self, since_generation: u64) -> (Vec<LogEntry>, u64) {
        let q = self.inner.lock().expect("log buffer lock");
        let current = self.generation();
        // 世代号 = 累计写入条数；增量 = current - since（缓冲溢出时截断到现有长度）
        let take = current
            .saturating_sub(since_generation)
            .min(q.len() as u64) as usize;
        (
            q.iter().skip(q.len() - take).cloned().collect(),
            current,
        )
    }
}

/// 单个日志文件大小上限（50 MB），超过后轮转为 `shadowsocks.log.1`。
const MAX_LOG_FILE_BYTES: u64 = 50 * 1024 * 1024;

struct LogFile {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    max_bytes: u64,
}

impl LogFile {
    fn write_line(&mut self, line: &str) {
        if self.file.is_none() {
            return;
        }
        let delta = (line.len() + 1) as u64;
        if self.max_bytes > 0
            && self.written > 0
            && self.written.saturating_add(delta) > self.max_bytes
        {
            self.rotate();
        }
        if let Some(f) = self.file.as_mut() {
            if writeln!(f, "{line}").is_ok() {
                self.written = self.written.saturating_add(delta);
            }
        }
    }

    fn rotate(&mut self) {
        // Windows 上必须先关闭当前句柄再重命名
        self.file.take();
        let backup = backup_path(&self.path);
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::rename(&self.path, &backup);
        self.file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)
            .ok();
        self.written = 0;
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(".1");
    PathBuf::from(os)
}

/// 追加写入文件的 writer（超过上限时自动轮转，只保留一份 `.1` 备份）。
struct LogWriter {
    inner: Mutex<LogFile>,
}

impl LogWriter {
    fn open(path: PathBuf, max_bytes: u64) -> Self {
        let file = OpenOptions::new().create(true).append(true).open(&path).ok();
        let written = file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map(|m| m.len())
            .unwrap_or(0);
        Self {
            inner: Mutex::new(LogFile {
                path,
                file,
                written,
                max_bytes,
            }),
        }
    }

    fn is_open(&self) -> bool {
        self.inner
            .lock()
            .map(|guard| guard.file.is_some())
            .unwrap_or(false)
    }

    fn write_line(&self, line: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.write_line(line);
        }
    }

    /// 清空：当前文件截断为 0 字节，删除轮转备份（不存在视为成功）。
    ///
    /// Windows 上 append 句柄没有截断权限（`set_len` 需要写数据访问权），
    /// 与 [`LogFile::rotate`] 一致：先关闭句柄，再对同一路径以 write+truncate
    /// 重开——文件原地清零、新句柄写位置从头开始，路径不变，后续日志继续
    /// 写进同一个文件且从文件头落笔，不会出现前导空字节。重开失败时按
    /// rotate 的既有降级方式置 `file = None` 并把错误返回给调用方。
    fn clear(&self) -> std::io::Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| std::io::Error::other("log writer lock poisoned"))?;
        if guard.file.is_none() {
            return Err(std::io::Error::other("log file is not open"));
        }
        guard.file.take();
        let reopened = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&guard.path);
        guard.file = Some(reopened.map_err(|e| {
            std::io::Error::new(e.kind(), format!("failed to reopen log file: {e}"))
        })?);
        guard.written = 0;
        let backup = backup_path(&guard.path);
        match std::fs::remove_file(&backup) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

struct MemoryLayer {
    buffer: Arc<LogBuffer>,
    writer: Arc<LogWriter>,
}

struct FieldCollector {
    message: String,
    log_target: Option<String>,
    extra: Vec<String>,
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message = value.to_string(),
            "log.target" => self.log_target = Some(value.to_string()),
            "log.module_path" | "log.file" | "log.line" => {}
            name => self.extra.push(format!("{name}={value}")),
        }
    }
}

/// 当前本地时间：(`YYYY-MM-DD`, `HH:MM:SS.mmm`)。
/// 对应 NLog 的 `${longdate}`；日志文件跨天追加，文件行必须带日期。
#[cfg(windows)]
fn local_now() -> (String, String) {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;

    // SAFETY: GetLocalTime 只向调用方提供的 SYSTEMTIME 写入。
    let now: SYSTEMTIME = unsafe {
        let mut now = std::mem::zeroed();
        GetLocalTime(&mut now);
        now
    };
    (
        format!("{:04}-{:02}-{:02}", now.wYear, now.wMonth, now.wDay),
        format_time_parts(
            now.wHour.into(),
            now.wMinute.into(),
            now.wSecond.into(),
            now.wMilliseconds.into(),
        ),
    )
}

/// 本项目仅面向 Windows；其他平台仅保证可编译，退回 UTC 且不带日期。
#[cfg(not(windows))]
fn local_now() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let day_secs = secs.as_secs() % 86_400;
    (
        String::new(),
        format_time_parts(
            (day_secs / 3600) as u32,
            ((day_secs % 3600) / 60) as u32,
            (day_secs % 60) as u32,
            secs.subsec_millis(),
        ),
    )
}

fn format_time_parts(hour: u32, minute: u32, second: u32, millis: u32) -> String {
    format!("{hour:02}:{minute:02}:{second:02}.{millis:03}")
}

/// 当前日志级别开关（`logging::init` 之后可用）。
static FILTER: std::sync::OnceLock<FilterHandle> = std::sync::OnceLock::new();

type FilterHandle = tracing_subscriber::reload::Handle<tracing_subscriber::EnvFilter, Registry>;

/// 开启"详细日志"时的默认过滤指令（`RUST_LOG` 未设置时生效）：
/// - `info`：兜底级别，界面框架（gpui）、渲染器、HTTP 客户端等其他库保持 info
/// - `ss_core=debug`：本程序核心库调试日志
/// - `ss_rust=debug`：ss-app 是 bin crate（`[[bin]] name = "ss-rust"`，没有 lib 目标），
///   所以它的日志 target 是 `ss_rust::…`
/// - `shadowsocks=debug`：shadowsocks 引擎相关的 crate 都是这个前缀（前缀匹配，同时覆盖 `shadowsocks_service`）
/// - `shadowsocks::relay::tcprelay::proxy_stream::client=trace`：定向放开该模块唯一一条 trace，
///   记录每条 TCP 代理连接实际连往哪台服务器（不放开整个 `shadowsocks::relay`）
const VERBOSE_FILTER: &str = concat!(
    "info,",
    "ss_core=debug,",
    "ss_rust=debug,",
    "shadowsocks=debug,",
    "shadowsocks::relay::tcprelay::proxy_stream::client=trace",
);

fn default_filter(verbose: bool) -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::new(if verbose { VERBOSE_FILTER } else { "info" })
}

/// `RUST_LOG` 优先；否则按"详细日志"开关取定向 verbose 规则或全局 info。
fn build_filter(verbose: bool) -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| default_filter(verbose))
}

/// 运行时切换"详细日志"（对应 C# `ToggleVerboseLogging` → `NLogConfig.LoadConfiguration()`）。
pub fn set_verbose(verbose: bool) {
    match FILTER.get() {
        Some(handle) => {
            if let Err(e) = handle.reload(build_filter(verbose)) {
                tracing::warn!("failed to change log level: {e}");
            }
        }
        None => tracing::warn!("logging not initialized, verbose setting deferred to restart"),
    }
}

impl<S> Layer<S> for MemoryLayer
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut collector = FieldCollector {
            message: String::new(),
            log_target: None,
            extra: Vec::new(),
        };
        event.record(&mut collector);
        let mut message = collector.message;
        if !collector.extra.is_empty() {
            if !message.is_empty() {
                message.push(' ');
            }
            message.push_str(&collector.extra.join(" "));
        }

        let target = collector
            .log_target
            .unwrap_or_else(|| event.metadata().target().to_string());
        let level = *event.metadata().level();
        let (date, time) = local_now();
        let line = format!("{date} {time}|{level}|{target}|{message}");

        self.buffer.push(LogEntry {
            date,
            time,
            level,
            target,
            message,
        });
        self.writer.write_line(&line);
    }
}

/// 初始化全局日志，返回共享缓冲供 GUI 使用。
///
/// 幂等且并发安全：`OnceLock::get_or_init` 保证构建与安装只发生一次。
/// 若进程里已装有别的全局 subscriber（例如嵌入方先装了），保留它，不再重复安装。
pub fn init(dir: &Path, verbose: bool) -> Arc<LogBuffer> {
    static INIT: std::sync::OnceLock<Arc<LogBuffer>> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let buffer = Arc::new(LogBuffer::new(5000));

        // ss_win_temp/shadowsocks.log
        let log_dir = dir.join("ss_win_temp");
        let _ = std::fs::create_dir_all(&log_dir);
        let writer = Arc::new(LogWriter::open(
            log_dir.join("shadowsocks.log"),
            MAX_LOG_FILE_BYTES,
        ));
        // 把清空文件的能力登记到这份缓冲上（LogBuffer::clear_log_file 用）
        let _ = buffer.log_writer.set(writer.clone());
        if !writer.is_open() {
            // 目录不可用时仅保留内存缓冲；这条提示本身也只能进缓冲
            buffer.push(LogEntry {
                date: String::new(),
                time: String::new(),
                level: Level::WARN,
                target: "ss_core::logging".to_string(),
                message: format!("cannot open log file under {}", log_dir.display()),
            });
        }

        let layer = MemoryLayer {
            buffer: buffer.clone(),
            writer,
        };

        // 过滤器放在 reload 层里，运行时可切换级别
        let (filter, filter_handle) =
            tracing_subscriber::reload::Layer::new(build_filter(verbose));
        let _ = FILTER.set(filter_handle);

        // SAFETY 无关：try_init 只在尚未安装全局 subscriber 时生效。
        if Registry::default().with(filter).with(layer).try_init().is_err() {
            // 进程里已装有别的全局 subscriber：保留它，日志只进应用内缓冲
            buffer.push(LogEntry {
                date: String::new(),
                time: String::new(),
                level: Level::WARN,
                target: "ss_core::logging".to_string(),
                message: "a global log subscriber is already set; logs stay in the in-app buffer"
                    .to_string(),
            });
        }

        // 桥接使用 `log` 门面的依赖（引擎 crate）
        let _ = tracing_log::LogTracer::init();

    buffer
})
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_generation_tracking() {
        let buf = LogBuffer::new(4);
        for i in 0..6 {
            buf.push(LogEntry {
                date: String::new(),
                time: String::new(),
                level: Level::INFO,
                target: "t".into(),
                message: format!("m{i}"),
            });
        }
        // 容量 4：只剩最后 4 行
        let (lines, gen) = buf.lines_since(0);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].message, "m2");
        assert_eq!(gen, 6);

        // 增量：gen 6 之后无新增
        let (lines, gen2) = buf.lines_since(gen);
        assert!(lines.is_empty());
        assert_eq!(gen2, gen);

        // 再来 2 行，增量返回这 2 行
        buf.push(LogEntry {
            date: String::new(),
            time: String::new(),
            level: Level::INFO,
            target: "t".into(),
            message: "m6".into(),
        });
        buf.push(LogEntry {
            date: String::new(),
            time: String::new(),
            level: Level::INFO,
            target: "t".into(),
            message: "m7".into(),
        });
        let (lines, _) = buf.lines_since(gen);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].message, "m6");
    }

    #[test]
    fn time_format() {
        let (date, time) = local_now();
        assert!(time.contains('.'), "{time}");
        #[cfg(windows)]
        assert_eq!(date.len(), 10, "{date}");
    }

    /// 写入一条日志，缓冲条目的 `date` 是 `YYYY-MM-DD` 形式（非 Windows 平台允许为空串）。
    #[test]
    fn logged_entry_carries_iso_date() {
        let (entries, _) = capture_with_filter(false, || {
            tracing::info!(target: "ss_core::logging::test", "date-probe");
        });
        let date = &entries[0].date;
        #[cfg(windows)]
        {
            assert_eq!(date.len(), 10, "{date}");
            let digits: Vec<char> = date
                .chars()
                .enumerate()
                .filter(|(i, _)| *i != 4 && *i != 7)
                .map(|(_, c)| c)
                .collect();
            assert!(digits.iter().all(|c| c.is_ascii_digit()), "{date}");
            assert_eq!(&date[4..5], "-", "{date}");
            assert_eq!(&date[7..8], "-", "{date}");
        }
        #[cfg(not(windows))]
        let _ = date;
    }

    /// 未初始化时切换级别不应 panic（由调用方记录提示）。
    #[test]
    fn set_verbose_without_init_is_harmless() {
        set_verbose(true);
    }

    /// 清空：当前文件长度归零、备份被删；之后再写一行，内容恰好是那一行
    /// （从文件头写起，没有前导空字节）。
    /// 直接构造 `LogWriter` 测 `clear()`、不经过全局句柄：同进程的 lib 测试
    /// （controller 的测试 fixture 会 `logging::init`）会把 `LOG_WRITER` 抢先
    /// 登记走，走公开入口会随测试执行顺序时好时坏。
    #[test]
    fn clear_log_writer_truncates_current_and_removes_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("shadowsocks.log");
        let backup = dir.path().join("shadowsocks.log.1");
        let writer = LogWriter::open(log_path.clone(), MAX_LOG_FILE_BYTES);

        std::fs::write(&backup, b"stale rotation backup").expect("seed backup");
        writer.write_line("line-01");
        writer.write_line("line-02");

        writer.clear().expect("clear");

        assert_eq!(std::fs::metadata(&log_path).expect("meta").len(), 0);
        assert!(!backup.exists(), "backup should be removed");

        writer.write_line("fresh-line");
        let content = std::fs::read_to_string(&log_path).expect("read after clear");
        assert_eq!(content, "fresh-line\n");
    }

    /// `LogBuffer::clear_log_file` 接线上可测的一段：writer 登记到 buffer 后，
    /// 清空把当前文件截断为 0 字节并删除备份（未登记的缓冲返回 Err）。
    #[test]
    fn buffer_clear_log_file_truncates_registered_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("shadowsocks.log");
        let backup = dir.path().join("shadowsocks.log.1");
        let buffer = LogBuffer::new(16);
        // 未登记时返回 Err
        assert!(buffer.clear_log_file().is_err());

        let writer = Arc::new(LogWriter::open(log_path.clone(), MAX_LOG_FILE_BYTES));
        let _ = buffer.log_writer.set(writer.clone());
        writer.write_line("line-01");
        writer.write_line("line-02");
        std::fs::write(&backup, b"stale rotation backup").expect("seed backup");

        buffer.clear_log_file().expect("clear");

        assert_eq!(std::fs::metadata(&log_path).expect("meta").len(), 0);
        assert!(!backup.exists(), "backup should be removed");
    }

    #[test]
    fn log_writer_rotates_and_keeps_single_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("shadowsocks.log");
        let backup = dir.path().join("shadowsocks.log.1");
        let writer = LogWriter::open(log_path.clone(), 48);

        // 每行 20 字节（含换行 21 字节）：前两行共 42 字节，第三行触发第一次轮转
        writer.write_line("line-01-aaaaaaaaaaaa");
        writer.write_line("line-02-bbbbbbbbbbbb");
        writer.write_line("line-03-cccccccccccc");

        assert!(backup.exists());
        let bak1 = std::fs::read_to_string(&backup).expect("read backup 1");
        let cur1 = std::fs::read_to_string(&log_path).expect("read current 1");
        assert!(bak1.contains("line-01-aaaaaaaaaaaa"));
        assert!(cur1.contains("line-03-cccccccccccc"));

        // 再写两行触发第二次轮转，旧备份被覆盖且不产生 .2
        writer.write_line("line-04-dddddddddddd");
        writer.write_line("line-05-eeeeeeeeeeee");

        let bak2 = std::fs::read_to_string(&backup).expect("read backup 2");
        assert!(!bak2.contains("line-01-aaaaaaaaaaaa"));
        assert!(bak2.contains("line-03-cccccccccccc"));

        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["shadowsocks.log", "shadowsocks.log.1"]);
    }

    fn capture_with_filter(verbose: bool, emit: impl FnOnce()) -> (Vec<LogEntry>, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("shadowsocks.log");
        let buffer = Arc::new(LogBuffer::new(64));
        let writer = Arc::new(LogWriter::open(log_path.clone(), MAX_LOG_FILE_BYTES));
        let subscriber = Registry::default()
            .with(default_filter(verbose))
            .with(MemoryLayer {
                buffer: buffer.clone(),
                writer,
            });
        tracing::subscriber::with_default(subscriber, emit);
        let (entries, _) = buffer.lines_since(0);
        let file_text = std::fs::read_to_string(&log_path).expect("read log file");
        (entries, file_text)
    }

    #[test]
    fn verbose_filter_rules() {
        let (entries, _) = capture_with_filter(true, || {
            tracing::debug!(target: "gpui::window", "gpui-debug");
            tracing::info!(target: "gpui::window", "gpui-info");
            tracing::debug!(target: "ss_core::controller", "core-debug");
            tracing::debug!(target: "ss_rust::tray", "app-debug");
            tracing::debug!(
                target: "shadowsocks_service::local::socks::server::socks5::tcprelay",
                "svc-debug"
            );
            tracing::trace!(
                target: "shadowsocks::relay::tcprelay::proxy_stream::client",
                "client-trace"
            );
            tracing::trace!(target: "shadowsocks::relay::tcprelay::aead", "aead-trace");
        });
        let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        assert!(!msgs.contains(&"gpui-debug"));
        assert!(msgs.contains(&"gpui-info"));
        assert!(msgs.contains(&"core-debug"));
        assert!(msgs.contains(&"app-debug"));
        assert!(msgs.contains(&"svc-debug"));
        assert!(msgs.contains(&"client-trace"));
        assert!(!msgs.contains(&"aead-trace"));
    }

    #[test]
    fn non_verbose_filter_rules() {
        let (entries, _) = capture_with_filter(false, || {
            tracing::debug!(target: "ss_core::controller", "core-debug");
            tracing::info!(target: "ss_core::controller", "core-info");
        });
        let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        assert!(!msgs.contains(&"core-debug"));
        assert!(msgs.contains(&"core-info"));
    }

    #[test]
    fn log_bridged_and_extra_fields_formatting() {
        let (entries, file_text) = capture_with_filter(true, || {
            let record = log::Record::builder()
                .args(format_args!("connected tcp remote 1.2.3.4:8388"))
                .level(log::Level::Trace)
                .target("shadowsocks::relay::tcprelay::proxy_stream::client")
                .module_path(Some("shadowsocks::relay::tcprelay::proxy_stream::client"))
                .file(Some("client.rs"))
                .line(Some(134))
                .build();
            tracing_log::format_trace(&record).expect("format_trace");
            tracing::info!(target: "ss_core::controller", port = 1080u16, "listening");
        });

        let first_line = file_text.lines().next().unwrap_or_default();
        assert_eq!(
            (entries[0].target.as_str(), entries[0].message.as_str()),
            (
                "shadowsocks::relay::tcprelay::proxy_stream::client",
                "connected tcp remote 1.2.3.4:8388",
            )
        );
        assert!(first_line.ends_with(
            "|TRACE|shadowsocks::relay::tcprelay::proxy_stream::client|connected tcp remote 1.2.3.4:8388"
        ));
        assert_eq!(entries[1].message, "listening port=1080");
    }
}
