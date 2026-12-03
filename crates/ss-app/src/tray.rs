//! 系统托盘（对应 C# `View/MenuViewController.cs` 的托盘与菜单部分）。
//!
//! 运行在独立线程：tray-icon 的隐藏窗口需要一个 Win32 消息泵，菜单事件也在泵内处理。
//! `TrayIcon::set_*` 内部是 `SendMessageW`，只能在托盘线程调用。
//!
//! 跨线程通知（配置变化、菜单/托盘事件、退出）一律投递到本线程的一个 message-only
//! "信号窗口"，而不是 `PostThreadMessage`：线程消息会被弹出菜单的模态循环取走并丢弃，
//! 菜单打开期间到达的信号就会丢失；投递到窗口的消息照常分发到窗口过程。
//!
//! 流量箭头（ss32In / ss32Out 叠加）通过 1 秒定时器轮询 `AppHandle::flow_totals()`
//! 计算差值驱动，图标按系统托盘小图标真实 DPI 缩放并预生成缓存。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rust_i18n::t;
use ss_core::config::{GuiConfig, HotkeyConfig, Server};
use ss_core::controller::{AppHandle, Command};
use ss_core::hotkey::HotkeyAction;
use tray_icon::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::bridge::UiCommand;
use crate::hotkey::{ApplyReport, SlotApplyResult};
use crate::i18n::server_label;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowW, GetSystemMetrics,
    GetWindowThreadProcessId, HWND_MESSAGE, KillTimer, PostMessageW, PostQuitMessage,
    RegisterClassW, SM_CXSMICON, SetTimer, WM_HOTKEY, WM_TIMER, WNDCLASSW,
};

// 图标资源（与 C# 版相同的素材）
const FILL_PNG: &[u8] = include_bytes!("../../../assets/ss32Fill.png");
const OUTLINE_PNG: &[u8] = include_bytes!("../../../assets/ss32Outline.png");
const IN_PNG: &[u8] = include_bytes!("../../../assets/ss32In.png");
const OUT_PNG: &[u8] = include_bytes!("../../../assets/ss32Out.png");

// C# MenuViewController 的 colorMask*（RGBA）
const MASK_BLUE: [u8; 4] = [25, 125, 191, 255];
const MASK_DARK_SILVER: [u8; 4] = [192, 192, 192, 128];
// Color.FromArgb(192, 192, 192) 是 RGB=192、不透明
const MASK_LIGHT_SILVER: [u8; 4] = [192, 192, 192, 255];
const MASK_ECLIPSE: [u8; 4] = [64, 64, 64, 192];
const MASK_WHITE: [u8; 4] = [255, 255, 255, 255];

/// 服务器子菜单直接列出的上限，超出部分折叠（对应 C# 的 maxCount）
const MAX_SERVER_ITEMS: usize = 20;

// ---------------------------------------------------------------------------
// 菜单项 id
// ---------------------------------------------------------------------------

const ID_PROXY_DISABLE: &str = "proxy_disable";
const ID_PROXY_PAC: &str = "proxy_pac";
const ID_PROXY_GLOBAL: &str = "proxy_global";
const ID_EDIT_SERVERS: &str = "edit_servers";
const ID_SHARE_SERVERS: &str = "share_servers";
const ID_SCAN_QRCODE: &str = "scan_qrcode";
const ID_IMPORT_CLIPBOARD: &str = "import_clipboard";
const ID_MORE_SERVERS: &str = "more_servers";
const ID_PAC_LOCAL: &str = "pac_local";
const ID_PAC_ONLINE: &str = "pac_online";
const ID_COPY_PAC_URL: &str = "copy_pac_url";
const ID_SECURE_PAC: &str = "secure_pac";
const ID_EDIT_PAC_FILE: &str = "edit_pac_file";
const ID_EDIT_USER_RULE: &str = "edit_user_rule";
const ID_EDIT_ONLINE_PAC: &str = "edit_online_pac";
const ID_REGEN_PAC_ON_UPDATE: &str = "regen_pac_on_update";
const ID_FORWARD_PROXY: &str = "forward_proxy";
const ID_ONLINE_CONFIG: &str = "online_config";
const ID_SHARE_LAN: &str = "share_lan";
const ID_AUTO_START: &str = "auto_start";
const ID_PROTOCOL_ASSOC: &str = "protocol_assoc";
const ID_EDIT_HOTKEYS: &str = "edit_hotkeys";
const ID_SHOW_LOGS: &str = "show_logs";
const ID_VERBOSE_LOG: &str = "verbose_log";
const ID_PLUGIN_OUTPUT: &str = "plugin_output";
const ID_CHECK_UPDATE: &str = "check_update";
const ID_AUTO_CHECK_UPDATE: &str = "auto_check_update";
const ID_CHECK_PRERELEASE: &str = "check_prerelease";
const ID_ABOUT: &str = "about";
const ID_QUIT: &str = "quit";
/// 服务器条目 id 前缀："srv-<index>"
const ID_SERVER_PREFIX: &str = "srv-";
/// 策略条目 id 前缀："strategy-<策略 ID>"（如 strategy-com.shadowsocks.strategy.balancing）
const ID_STRATEGY_PREFIX: &str = "strategy-";

// ---------------------------------------------------------------------------
// 跨线程通知
// ---------------------------------------------------------------------------

/// 投递到信号窗口的消息：刷新 / 处理事件信号 / 退出 / 热键同步
const WM_APP_REFRESH: u32 = 0x8000;
const WM_APP_SIGNAL: u32 = 0x8001;
const WM_APP_QUIT: u32 = 0x8002;
const WM_APP_HOTKEY: u32 = 0x8003;
/// 兜底定时器：即便某个信号消息丢失，事件最多延迟这么久也会被处理
const SIGNAL_TIMER_ID: usize = 1;
const SIGNAL_TIMER_MS: u32 = 250;
/// 流量箭头轮询定时器：每秒取一次累计字节差值
const TRAFFIC_TIMER_ID: usize = 2;
const TRAFFIC_TIMER_MS: u32 = 1000;

const SIGNAL_WINDOW_CLASS: &str = "ss-rust-tray-signal\0";
/// 弹出菜单的窗口类名
const POPUP_MENU_CLASS: &str = "#32768\0";

/// 信号窗口句柄；为 0 表示托盘线程尚未就绪或已结束。
static SIGNAL_HWND: AtomicIsize = AtomicIsize::new(0);

/// 由任意线程调用：通知托盘线程配置已变化。
pub fn poke() {
    post(WM_APP_REFRESH);
}

/// GPUI 主循环退出后调用：让托盘线程拆掉图标并结束消息泵。
pub fn quit(thread: JoinHandle<()>) {
    post(WM_APP_QUIT);
    if thread.join().is_err() {
        tracing::warn!("tray thread panicked");
    }
}

fn post(message: u32) {
    let hwnd = SIGNAL_HWND.load(Ordering::Acquire);
    if hwnd != 0 {
        // SAFETY: 句柄有效期间向本进程的窗口投递消息；窗口已销毁时调用只会失败，不会有副作用。
        unsafe { PostMessageW(hwnd as HWND, message, 0, 0) };
    }
}

type HotkeyRequest = (
    HotkeyConfig,
    bool,
    std::sync::mpsc::SyncSender<ApplyReport>,
);

static HOTKEY_REQUESTS: Mutex<VecDeque<HotkeyRequest>> = Mutex::new(VecDeque::new());

fn unavailable_hotkey_report(cfg: &HotkeyConfig) -> ApplyReport {
    std::array::from_fn(|idx| {
        let action = HotkeyAction::ALL[idx];
        let result = if action.get(cfg).trim().is_empty() {
            SlotApplyResult::Empty
        } else {
            SlotApplyResult::RegisterFailed
        };
        (action, result)
    })
}

/// 跨线程同步请求托盘线程应用热键配置；托盘未启动或超时时安全返回失败报告。
pub(crate) fn apply_hotkeys_sync(cfg: &HotkeyConfig, rollback_on_failure: bool) -> ApplyReport {
    // 启动窗口期：托盘线程刚 spawn，SIGNAL_HWND 可能需要几毫秒就绪
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut hwnd = SIGNAL_HWND.load(Ordering::Acquire);
    while hwnd == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        hwnd = SIGNAL_HWND.load(Ordering::Acquire);
    }
    if hwnd == 0 {
        return unavailable_hotkey_report(cfg);
    }

    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    {
        let mut queue = HOTKEY_REQUESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.push_back((cfg.clone(), rollback_on_failure, tx));
    }
    // SAFETY: `hwnd` 为本进程托盘信号窗口句柄；窗口已销毁时投递只会返回 0。
    let posted = unsafe { PostMessageW(hwnd as HWND, WM_APP_HOTKEY, 0, 0) };
    if posted == 0 {
        return unavailable_hotkey_report(cfg);
    }
    rx.recv_timeout(Duration::from_secs(2))
        .unwrap_or_else(|_| unavailable_hotkey_report(cfg))
}

fn drain_hotkey_requests(hwnd: HWND) {
    let requests: Vec<HotkeyRequest> = {
        let mut queue = HOTKEY_REQUESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.drain(..).collect()
    };
    for (cfg, rollback_on_failure, reply_tx) in requests {
        let report = crate::hotkey::apply_hotkeys_on_hwnd(hwnd, &cfg, rollback_on_failure);
        let _ = reply_tx.send(report);
    }
}

// ---------------------------------------------------------------------------
// 事件信号
// ---------------------------------------------------------------------------

/// tray-icon / muda 的事件回调要求 `Send + Sync`，而托盘状态里是 `Rc`，回调里碰不到它。
/// 回调只把信号放进这个队列并唤醒托盘线程，由托盘线程取出后处理。
enum TraySignal {
    Menu(String),
    Click,
    LeftDoubleClick,
    MiddleClick,
}

static SIGNALS: Mutex<Vec<TraySignal>> = Mutex::new(Vec::new());

fn push_signal(signal: TraySignal) {
    if let Ok(mut queue) = SIGNALS.lock() {
        queue.push(signal);
    }
    post(WM_APP_SIGNAL);
}

fn take_signals() -> Vec<TraySignal> {
    // 即便某个回调 panic 过，队列里的数据仍然可用
    let mut queue = SIGNALS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::take(&mut *queue)
}

// ---------------------------------------------------------------------------
// 图标生成（对应 C# UpdateIconSet / SelectColorMask / ChangeBitmapColor）
// ---------------------------------------------------------------------------

fn load_png(bytes: &[u8]) -> image::RgbaImage {
    image::load_from_memory(bytes)
        .expect("embedded icon png is valid")
        .to_rgba8()
}

/// 染色（对应 `ChangeBitmapColor`）：素材是近白色，逐通道乘以 mask 等价于替换颜色；
/// 保留抗锯齿 alpha，并与 mask alpha 相乘。
fn tint(mut img: image::RgbaImage, mask: [u8; 4]) -> image::RgbaImage {
    for pixel in img.pixels_mut() {
        if pixel[3] > 0 {
            let alpha = pixel[3] as u16 * mask[3] as u16 / 255;
            *pixel = image::Rgba([mask[0], mask[1], mask[2], alpha as u8]);
        }
    }
    img
}

/// alpha 合成叠加（对应 `AddBitmapOverlay`）：outline 画在 fill 上方，
/// 直通 alpha 的 source-over。
fn overlay(bottom: &image::RgbaImage, top: &image::RgbaImage) -> image::RgbaImage {
    let (width, height) = bottom.dimensions();
    let mut out = bottom.clone();
    for y in 0..height {
        for x in 0..width {
            let b = bottom.get_pixel(x, y);
            let t = top.get_pixel(x, y);
            let (sa, da) = (t[3] as u32, b[3] as u32);
            if sa == 0 {
                continue;
            }
            let out_alpha = sa + da * (255 - sa) / 255;
            let blend = |bottom: u8, top: u8| -> u8 {
                ((top as u32 * sa + bottom as u32 * da * (255 - sa) / 255) / out_alpha) as u8
            };
            *out.get_pixel_mut(x, y) = image::Rgba([
                blend(b[0], t[0]),
                blend(b[1], t[1]),
                blend(b[2], t[2]),
                out_alpha as u8,
            ]);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrafficActivity {
    Idle,
    In,
    Out,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProxyIconMode {
    Disabled,
    Pac,
    Global,
}

impl ProxyIconMode {
    fn from_config(cfg: &GuiConfig) -> Self {
        if !cfg.enabled {
            Self::Disabled
        } else if cfg.global {
            Self::Global
        } else {
            Self::Pac
        }
    }
}

/// 纯逻辑流量差值追踪器：将引擎累计 `(tx, rx)` 转为四态活动指示。
#[derive(Debug, Default)]
struct TrafficTracker {
    prev: Option<(u64, u64)>,
}

impl TrafficTracker {
    fn sample(&mut self, totals: Option<(u64, u64)>) -> TrafficActivity {
        let Some((tx, rx)) = totals else {
            self.prev = None;
            return TrafficActivity::Idle;
        };
        let Some((prev_tx, prev_rx)) = self.prev else {
            self.prev = Some((tx, rx));
            return TrafficActivity::Idle;
        };
        self.prev = Some((tx, rx));
        // 引擎重启后计数归零或回退：重设基准，严禁无符号下溢或误闪
        if tx < prev_tx || rx < prev_rx {
            return TrafficActivity::Idle;
        }
        match (rx > prev_rx, tx > prev_tx) {
            (false, false) => TrafficActivity::Idle,
            (true, false) => TrafficActivity::In,
            (false, true) => TrafficActivity::Out,
            (true, true) => TrafficActivity::Both,
        }
    }
}

/// 按系统真实 DPI 计算托盘小图标目标尺寸（像素），限制在 `16..=64`。
fn tray_icon_size() -> u32 {
    // SAFETY: 均为只读查询系统 DPI 与小图标度量的 Win32 API。
    let raw = unsafe {
        let dpi = match GetDpiForSystem() {
            0 => 96,
            d => d,
        };
        let mut size = GetSystemMetricsForDpi(SM_CXSMICON, dpi);
        if size <= 0 {
            size = GetSystemMetrics(SM_CXSMICON);
        }
        if size <= 0 {
            16
        } else {
            size
        }
    };
    (raw as u32).clamp(16, 64)
}

/// 合成单态托盘图标的 RGBA 像素：底色填充 + 描边 + 按 `activity` 叠加箭头，再按目标尺寸缩放。
///
/// 修正 C# `MenuViewController.cs:239` `icon_out` 误叠 `ss32In` 的笔误：
/// `In` 叠 `ss32In.png`，`Out` 叠 `ss32Out.png`，`Both` 依次叠 `ss32In.png` 与 `ss32Out.png`。
fn compose_icon_rgba(mask: [u8; 4], activity: TrafficActivity, target_size: u32) -> Vec<u8> {
    let fill = tint(load_png(FILL_PNG), mask);
    let outline = load_png(OUTLINE_PNG);
    let base = overlay(&fill, &outline);
    let combined = match activity {
        TrafficActivity::Idle => base,
        TrafficActivity::In => overlay(&base, &load_png(IN_PNG)),
        TrafficActivity::Out => overlay(&base, &load_png(OUT_PNG)),
        TrafficActivity::Both => {
            let with_in = overlay(&base, &load_png(IN_PNG));
            overlay(&with_in, &load_png(OUT_PNG))
        }
    };
    let final_img = if target_size != 32 {
        image::imageops::resize(
            &combined,
            target_size,
            target_size,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        combined
    };
    final_img.into_raw()
}

fn build_icon(mask: [u8; 4], activity: TrafficActivity, target_size: u32) -> tray_icon::Icon {
    let rgba = compose_icon_rgba(mask, activity, target_size);
    tray_icon::Icon::from_rgba(rgba, target_size, target_size).expect("rgba icon")
}

/// 对应 C# `Utils.GetWindows10SystemThemeSetting`：托盘在任务栏上，跟随**系统**主题；
/// 读不到时按深色处理。
fn is_light_theme() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|key| key.get_value::<u32, _>("SystemUsesLightTheme"))
        .map(|value| value == 1)
        .unwrap_or(false)
}

/// 影响托盘图标外观的系统环境快照：浅色主题与否 + 按 DPI 派生的小图标尺寸。
/// 系统切换深浅主题或 DPI 后值会变，据此重建图标缓存。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IconEnv {
    light: bool,
    size: u32,
}

/// 取当前的图标环境（读一次系统主题与一次 DPI 尺量，不做图像合成）。
fn current_icon_env() -> IconEnv {
    IconEnv {
        light: is_light_theme(),
        size: tray_icon_size(),
    }
}

// ---------------------------------------------------------------------------
// 菜单与状态
// ---------------------------------------------------------------------------

struct UpdateMenuHandles {
    auto_check_update: CheckMenuItem,
    check_prerelease: CheckMenuItem,
}

struct TrayMenuHandles {
    proxy_disable: CheckMenuItem,
    proxy_pac: CheckMenuItem,
    proxy_global: CheckMenuItem,
    servers: Submenu,
    pac_local: CheckMenuItem,
    pac_online: CheckMenuItem,
    edit_online_pac: MenuItem,
    secure_pac: CheckMenuItem,
    regen_pac_on_update: CheckMenuItem,
    share_lan: CheckMenuItem,
    auto_start: CheckMenuItem,
    protocol_assoc: CheckMenuItem,
    verbose_log: CheckMenuItem,
    plugin_output: CheckMenuItem,
    update: Option<UpdateMenuHandles>,
}

struct IconVariants {
    idle: tray_icon::Icon,
    in_: tray_icon::Icon,
    out: tray_icon::Icon,
    both: tray_icon::Icon,
}

impl IconVariants {
    fn build(mask: [u8; 4], target_size: u32) -> Self {
        Self {
            idle: build_icon(mask, TrafficActivity::Idle, target_size),
            in_: build_icon(mask, TrafficActivity::In, target_size),
            out: build_icon(mask, TrafficActivity::Out, target_size),
            both: build_icon(mask, TrafficActivity::Both, target_size),
        }
    }

    fn get(&self, activity: TrafficActivity) -> &tray_icon::Icon {
        match activity {
            TrafficActivity::Idle => &self.idle,
            TrafficActivity::In => &self.in_,
            TrafficActivity::Out => &self.out,
            TrafficActivity::Both => &self.both,
        }
    }
}

struct Icons {
    global: IconVariants,
    pac: IconVariants,
    disabled: IconVariants,
}

impl Icons {
    /// 对应 `SelectColorMask`：
    /// 启用+全局=蓝；启用+PAC=浅色主题用深灰、否则白；未启用=浅色主题半透明灰、否则浅灰。
    /// 预生成 `3 × 4 = 12` 态（各含空闲 / 入站 / 出站 / 双向）并按 `env.size`（DPI 派生）缩放缓存。
    fn build(env: IconEnv) -> Self {
        let IconEnv { light, size } = env;
        Self {
            global: IconVariants::build(MASK_BLUE, size),
            pac: IconVariants::build(if light { MASK_ECLIPSE } else { MASK_WHITE }, size),
            disabled: IconVariants::build(
                if light {
                    MASK_DARK_SILVER
                } else {
                    MASK_LIGHT_SILVER
                },
                size,
            ),
        }
    }

    fn get(&self, mode: ProxyIconMode, activity: TrafficActivity) -> &tray_icon::Icon {
        match mode {
            ProxyIconMode::Disabled => self.disabled.get(activity),
            ProxyIconMode::Pac => self.pac.get(activity),
            ProxyIconMode::Global => self.global.get(activity),
        }
    }
}

struct TrayState {
    app: AppHandle,
    tray: TrayIcon,
    menu: TrayMenuHandles,
    /// PAC 子菜单里随"本地 / 在线"切换可用状态的条目
    edit_pac_file: MenuItem,
    edit_user_rule: MenuItem,
    /// 服务器子菜单里不随配置变化的条目（重建子菜单时一并装回）
    edit_servers: MenuItem,
    share_servers: MenuItem,
    scan_qrcode: MenuItem,
    import_clipboard: MenuItem,
    /// 服务器子菜单里的策略项（重建子菜单时一并装回并同步勾选）
    strategy_balancing: CheckMenuItem,
    strategy_ha: CheckMenuItem,
    icons: Icons,
    /// 当前 `icons` 缓存对应的系统环境（主题 + DPI）；变化时整批重建
    icon_env: IconEnv,
    /// 服务器子菜单展示时所用的服务器列表；点击按身份回当前列表里重新定位
    menu_servers: Vec<Server>,
    traffic: TrafficTracker,
    last_activity: TrafficActivity,
    last_icon: (ProxyIconMode, TrafficActivity),
}

/// 仅在托盘线程内访问，无需跨线程共享。
type SharedTray = Rc<Mutex<Option<TrayState>>>;

/// 对应 `UpdateTrayIconAndNotifyText`：版本 / 代理状态 / 当前服务器。
fn tooltip_text(cfg: &GuiConfig) -> String {
    let status = if !cfg.enabled {
        // 这条反馈很重要：用户需要知道 Shadowsocks 正在运行
        t!("tray.tooltip_running", port = cfg.localPort).to_string()
    } else if cfg.global {
        t!("tray.tooltip_global").to_string()
    } else {
        t!("tray.tooltip_pac").to_string()
    };
    // 第三行：策略模式显示策略名（对应 C# GetCurrentStrategy().Name），否则显示当前服务器
    let server = match cfg.active_strategy() {
        Some(strategy) => crate::i18n::strategy_label(strategy),
        None => cfg
            .current_server()
            .map(server_label)
            .unwrap_or_default(),
    };
    format!("Shadowsocks {}\n{status}\n{server}", ss_core::APP_VERSION)
}

/// 截断到 Windows 托盘 tooltip 上限（szTip 为 128 个 UTF-16 单元，含结尾 NUL）。
fn truncate_tooltip(text: String) -> String {
    const LIMIT: usize = 124;
    let mut units: Vec<u16> = text.encode_utf16().take(LIMIT).collect();
    if units.len() == LIMIT {
        units.extend_from_slice(&[b'.' as u16, b'.' as u16, b'.' as u16]);
    }
    String::from_utf16_lossy(&units)
}

/// 启动托盘线程。返回的句柄交给 [`quit`]，在 GPUI 主循环退出后收尾。
pub fn spawn(app: AppHandle) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("ss-tray".into())
        .spawn(move || run_tray(app))
        .expect("spawn tray thread")
}

fn run_tray(app: AppHandle) {
    let icon_env = current_icon_env();
    let icons = Icons::build(icon_env);
    let cfg = app.snapshot();
    let exe = std::env::current_exe().unwrap_or_default();

    // ---- 系统代理 ----
    let proxy_disable = CheckMenuItem::with_id(ID_PROXY_DISABLE, t!("tray.disable"), true, !cfg.enabled, None);
    let proxy_pac = CheckMenuItem::with_id(
        ID_PROXY_PAC,
        t!("tray.pac"),
        true,
        cfg.enabled && !cfg.global,
        None,
    );
    let proxy_global = CheckMenuItem::with_id(
        ID_PROXY_GLOBAL,
        t!("tray.global"),
        true,
        cfg.enabled && cfg.global,
        None,
    );
    let proxy_menu = Submenu::with_id("proxy", t!("tray.system_proxy"), true);
    let _ = proxy_menu.append_items(&[&proxy_disable, &proxy_pac, &proxy_global]);

    // ---- 服务器（一层：服务器条目 / 编辑服务器 / 分享 / 扫屏 / 从剪贴板导入）----
    let servers = Submenu::with_id("servers", t!("tray.servers"), true);
    let servers_top = servers.clone();
    let edit_servers = MenuItem::with_id(ID_EDIT_SERVERS, t!("tray.edit_servers"), true, None);
    let share_servers = MenuItem::with_id(ID_SHARE_SERVERS, t!("tray.share_servers"), true, None);
    let scan_qrcode = MenuItem::with_id(ID_SCAN_QRCODE, t!("tray.scan_qrcode"), true, None);
    let import_clipboard =
        MenuItem::with_id(ID_IMPORT_CLIPBOARD, t!("tray.import_clipboard"), true, None);

    // ---- 负载策略（顺序同 C# StrategyManager；条目始终显示，勾选随配置刷新）----
    let strategy_balancing = CheckMenuItem::with_id(
        format!("{ID_STRATEGY_PREFIX}{}", ss_core::strategy::STRATEGY_BALANCING_ID),
        crate::i18n::strategy_label(ss_core::strategy::LoadStrategy::Balancing),
        true,
        cfg.strategy == ss_core::strategy::STRATEGY_BALANCING_ID,
        None,
    );
    let strategy_ha = CheckMenuItem::with_id(
        format!("{ID_STRATEGY_PREFIX}{}", ss_core::strategy::STRATEGY_HA_ID),
        crate::i18n::strategy_label(ss_core::strategy::LoadStrategy::HighAvailability),
        true,
        cfg.strategy == ss_core::strategy::STRATEGY_HA_ID,
        None,
    );

    // ---- PAC（顺序同 C#：本地 / 在线二选一，然后是各自相关的操作）----
    let pac_local = CheckMenuItem::with_id(ID_PAC_LOCAL, t!("tray.local_pac"), true, !cfg.useOnlinePac, None);
    let pac_online =
        CheckMenuItem::with_id(ID_PAC_ONLINE, t!("tray.online_pac"), true, cfg.useOnlinePac, None);
    let edit_pac_file = MenuItem::with_id(ID_EDIT_PAC_FILE, t!("tray.edit_local_pac_file"), true, None);
    let edit_user_rule =
        MenuItem::with_id(ID_EDIT_USER_RULE, t!("tray.edit_user_rule_file"), true, None);
    let secure_pac = CheckMenuItem::with_id(
        ID_SECURE_PAC,
        t!("tray.secure_local_pac"),
        true,
        cfg.secureLocalPac,
        None,
    );
    let copy_pac_url = MenuItem::with_id(ID_COPY_PAC_URL, t!("tray.copy_local_pac_url"), true, None);
    let edit_online_pac =
        MenuItem::with_id(ID_EDIT_ONLINE_PAC, t!("tray.edit_online_pac_url"), true, None);
    let regen_pac_on_update = CheckMenuItem::with_id(
        ID_REGEN_PAC_ON_UPDATE,
        t!("tray.regen_pac_on_update"),
        true,
        cfg.regeneratePacOnUpdate,
        None,
    );
    let pac_menu = Submenu::with_id("pac", t!("tray.pac_menu"), true);
    let _ = pac_menu.append(&pac_local);
    let _ = pac_menu.append(&pac_online);
    let _ = pac_menu.append(&PredefinedMenuItem::separator());
    let _ = pac_menu.append(&edit_pac_file);
    let _ = pac_menu.append(&edit_user_rule);
    let _ = pac_menu.append(&secure_pac);
    let _ = pac_menu.append(&copy_pac_url);
    let _ = pac_menu.append(&edit_online_pac);
    let _ = pac_menu.append(&regen_pac_on_update);

    // ---- 正向代理设置（位置同 C#：PAC 之后、在线配置之前）----
    let forward_proxy = MenuItem::with_id(ID_FORWARD_PROXY, t!("tray.forward_proxy"), true, None);

    // ---- 在线配置 ----
    let online_config = MenuItem::with_id(ID_ONLINE_CONFIG, t!("tray.online_config"), true, None);

    // ---- 其余开关 ----
    let share_lan = CheckMenuItem::with_id(
        ID_SHARE_LAN,
        t!("tray.allow_lan"),
        true,
        cfg.shareOverLan,
        None,
    );
    let auto_start = CheckMenuItem::with_id(
        ID_AUTO_START,
        t!("tray.auto_start"),
        true,
        ss_core::startup::is_auto_start(&exe),
        None,
    );
    let protocol_assoc = CheckMenuItem::with_id(
        ID_PROTOCOL_ASSOC,
        t!("tray.associate_ss_links"),
        true,
        ss_core::protocol::is_associated(&exe),
        None,
    );
    let edit_hotkeys = MenuItem::with_id(ID_EDIT_HOTKEYS, t!("tray.edit_hotkeys"), true, None);
    let show_logs = MenuItem::with_id(ID_SHOW_LOGS, t!("tray.show_logs"), true, None);
    let verbose_log =
        CheckMenuItem::with_id(ID_VERBOSE_LOG, t!("tray.verbose_logging"), true, cfg.isVerboseLogging, None);
    let plugin_output = CheckMenuItem::with_id(
        ID_PLUGIN_OUTPUT,
        t!("tray.show_plugin_output"),
        true,
        cfg.showPluginOutput,
        None,
    );
    let about_item = MenuItem::with_id(ID_ABOUT, t!("tray.about"), true, None);
    let quit_item = MenuItem::with_id(ID_QUIT, t!("tray.quit"), true, None);

    // ---- 帮助（顺序同 C# MenuViewController：日志 / 插件输出 / 更新 / 关于）----
    let help_menu = Submenu::with_id("help", t!("tray.help"), true);
    let _ = help_menu.append(&show_logs);
    let _ = help_menu.append(&verbose_log);
    let _ = help_menu.append(&plugin_output);
    let update_handles = if ss_core::update::update_check_enabled() {
        let check_update = MenuItem::with_id(ID_CHECK_UPDATE, t!("tray.check_update"), true, None);
        let auto_check_update = CheckMenuItem::with_id(
            ID_AUTO_CHECK_UPDATE,
            t!("tray.auto_check_update"),
            true,
            cfg.autoCheckUpdate,
            None,
        );
        let check_prerelease = CheckMenuItem::with_id(
            ID_CHECK_PRERELEASE,
            t!("tray.check_prerelease"),
            true,
            cfg.checkPreRelease,
            None,
        );
        let update_menu = Submenu::with_id("update", t!("tray.updates_menu"), true);
        let _ = update_menu.append(&check_update);
        let _ = update_menu.append(&PredefinedMenuItem::separator());
        let _ = update_menu.append(&auto_check_update);
        let _ = update_menu.append(&check_prerelease);
        let _ = help_menu.append(&update_menu);
        Some(UpdateMenuHandles {
            auto_check_update,
            check_prerelease,
        })
    } else {
        None
    };
    let _ = help_menu.append(&about_item);

    // 顶层菜单顺序与分区横线对齐 C# MenuViewController.LoadMenu
    let menu = Menu::new();
    let _ = menu.append(&proxy_menu);
    let _ = menu.append(&servers_top);
    let _ = menu.append(&pac_menu);
    let _ = menu.append(&forward_proxy);
    let _ = menu.append(&online_config);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&auto_start);
    let _ = menu.append(&protocol_assoc);
    let _ = menu.append(&share_lan);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&edit_hotkeys);
    let _ = menu.append(&help_menu);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit_item);

    // ---- 托盘 ----
    let initial_mode = ProxyIconMode::from_config(&cfg);
    let initial_activity = TrafficActivity::Idle;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(truncate_tooltip(tooltip_text(&cfg)))
        .with_icon(icons.get(initial_mode, initial_activity).clone())
        .build()
        .expect("build tray icon");

    let state = Rc::new(Mutex::new(Some(TrayState {
        app: app.clone(),
        tray,
        menu: TrayMenuHandles {
            proxy_disable,
            proxy_pac,
            proxy_global,
            servers,
            pac_local,
            pac_online,
            edit_online_pac,
            secure_pac,
            regen_pac_on_update,
            share_lan,
            auto_start,
            protocol_assoc,
            verbose_log,
            plugin_output,
            update: update_handles,
        },
        edit_pac_file,
        edit_user_rule,
        edit_servers,
        share_servers,
        scan_qrcode,
        import_clipboard,
        strategy_balancing,
        strategy_ha,
        icons,
        icon_env,
        menu_servers: Vec::new(),
        traffic: TrafficTracker::default(),
        last_activity: initial_activity,
        last_icon: (initial_mode, initial_activity),
    })));
    {
        let mut guard = state.lock().expect("tray lock");
        if let Some(tray) = guard.as_mut() {
            rebuild_servers_menu(tray, &cfg);
        }
    }

    // ---- 事件回调：只入队信号，处理在托盘线程的信号窗口里做 ----
    tray_icon::menu::MenuEvent::set_event_handler(Some(Arc::new(
        |event: tray_icon::menu::MenuEvent| {
            push_signal(TraySignal::Menu(event.id().0.as_str().to_string()));
        },
    )));
    TrayIconEvent::set_event_handler(Some(|event| match event {
        TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => push_signal(TraySignal::LeftDoubleClick),
        TrayIconEvent::Click {
            button: MouseButton::Middle,
            ..
        } => push_signal(TraySignal::MiddleClick),
        // 对应 notifyIcon1_Click：单击刷新 tooltip
        TrayIconEvent::Click { .. } => push_signal(TraySignal::Click),
        _ => {}
    }));

    pump(state);
    tracing::info!("tray thread stopped");
}

/// 重建服务器子菜单（策略在前 + 分隔线 + 服务器，最多 20 项 + 越界时补当前选中项，
/// 对应 C# UpdateServersMenu）。
/// 展示时的 `cfg.configs` 整体记入 `menu_servers`：菜单项 id 只按下标编码，
/// 配置随后可能变化，点击时按这份快照里的服务器身份回当前列表重新定位。
fn rebuild_servers_menu(tray: &mut TrayState, cfg: &GuiConfig) {
    let menu = &tray.menu.servers;
    while menu.remove_at(0).is_some() {}
    tray.menu_servers = cfg.configs.clone();

    // 策略项始终显示（与 C# 一致）；重建时装回句柄并同步勾选，刷新服务器列表后不消失
    tray.strategy_balancing
        .set_checked(cfg.strategy == ss_core::strategy::STRATEGY_BALANCING_ID);
    tray.strategy_ha
        .set_checked(cfg.strategy == ss_core::strategy::STRATEGY_HA_ID);
    let _ = menu.append(&tray.strategy_balancing);
    let _ = menu.append(&tray.strategy_ha);
    let _ = menu.append(&PredefinedMenuItem::separator());

    let current = cfg.index.max(0) as usize;
    let mut shown = 0usize;
    for (index, server) in cfg.configs.iter().enumerate() {
        if shown >= MAX_SERVER_ITEMS && index != current {
            continue;
        }
        // 圆点只标单服模式的当前服务器；策略模式（index == -1）下不标任何服务器
        let marker = if cfg.strategy.is_empty() && index == current { "● " } else { "" };
        let item = MenuItem::with_id(
            format!("{ID_SERVER_PREFIX}{index}"),
            format!("{marker}{}", server_label(server)),
            true,
            None,
        );
        let _ = menu.append(&item);
        shown += 1;
    }
    if cfg.configs.len() > MAX_SERVER_ITEMS {
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&MenuItem::with_id(
            ID_MORE_SERVERS,
            t!(
                "tray.more_servers",
                max = MAX_SERVER_ITEMS,
                total = cfg.configs.len()
            ),
            true,
            None,
        ));
    }
    // 固定条目：编辑服务器 / 分享 / 扫屏 / 从剪贴板导入
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&tray.edit_servers);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&tray.share_servers);
    let _ = menu.append(&tray.scan_qrcode);
    let _ = menu.append(&tray.import_clipboard);
}

/// 把菜单展示时的第 `index` 项定位到 `current` 列表里：
/// 先找与 `shown[index]` 完全相等的下标；找不到再按「server 地址 + server_port + group」
/// 都相同取第一个；`index` 越界或都没有时返回 `None`。
/// 纯函数：菜单打开期间配置可能已变（如订阅更新完成），据此避免按死下标选错服务器。
fn locate_menu_server(shown: &[Server], index: usize, current: &[Server]) -> Option<usize> {
    shown.get(index)?.locate_in(current)
}

/// 刷新菜单勾选/图标/tooltip/服务器子菜单（须在托盘线程调用）。
fn refresh(state: &SharedTray) {
    let mut guard = state.lock().expect("tray lock");
    let Some(tray) = guard.as_mut() else {
        return;
    };
    let cfg = tray.app.snapshot();
    let menu = &tray.menu;
    menu.proxy_disable.set_checked(!cfg.enabled);
    menu.proxy_pac.set_checked(cfg.enabled && !cfg.global);
    menu.proxy_global.set_checked(cfg.enabled && cfg.global);
    // 本地 / 在线 PAC 二选一；用哪一个，就只有与它相关的操作可用（对应 C# UpdatePACItemsEnabledStatus）
    menu.pac_local.set_checked(!cfg.useOnlinePac);
    menu.pac_online.set_checked(cfg.useOnlinePac);
    let local_only = !cfg.useOnlinePac;
    tray.edit_pac_file.set_enabled(local_only);
    tray.edit_user_rule.set_enabled(local_only);
    menu.secure_pac.set_enabled(local_only);
    menu.edit_online_pac.set_enabled(cfg.useOnlinePac);
    menu.secure_pac.set_checked(cfg.secureLocalPac);
    menu.regen_pac_on_update.set_checked(cfg.regeneratePacOnUpdate);
    menu.share_lan.set_checked(cfg.shareOverLan);
    menu.verbose_log.set_checked(cfg.isVerboseLogging);
    menu.plugin_output.set_checked(cfg.showPluginOutput);
    if let Some(update) = &menu.update {
        update.auto_check_update.set_checked(cfg.autoCheckUpdate);
        update.check_prerelease.set_checked(cfg.checkPreRelease);
    }
    let exe = std::env::current_exe().unwrap_or_default();
    menu.auto_start.set_checked(ss_core::startup::is_auto_start(&exe));
    menu.protocol_assoc
        .set_checked(ss_core::protocol::is_associated(&exe));
    let _ = tray.tray.set_tooltip(Some(truncate_tooltip(tooltip_text(&cfg))));
    let mode = ProxyIconMode::from_config(&cfg);
    let next_icon = (mode, tray.last_activity);
    if next_icon != tray.last_icon {
        let _ = tray
            .tray
            .set_icon(Some(tray.icons.get(mode, tray.last_activity).clone()));
        tray.last_icon = next_icon;
    }
    rebuild_servers_menu(tray, &cfg);
    tracing::debug!("tray menu refreshed");
}

/// 采样引擎累计字节数并按需切换托盘流量箭头图标（须在托盘线程调用）。
fn poll_traffic(state: &SharedTray) {
    let mut guard = state.lock().expect("tray lock");
    let Some(tray) = guard.as_mut() else {
        return;
    };
    let activity = tray.traffic.sample(tray.app.flow_totals());
    tray.last_activity = activity;
    let mode = ProxyIconMode::from_config(&tray.app.snapshot());
    let next_icon = (mode, activity);
    if next_icon != tray.last_icon {
        let _ = tray
            .tray
            .set_icon(Some(tray.icons.get(mode, activity).clone()));
        tray.last_icon = next_icon;
    }
    // 系统切换深浅主题或 DPI 后环境变了：整批重建图标缓存，并立刻按当前
    // 代理模式与流量状态重设一次托盘图标（每秒探测只读环境，不做图像合成）
    let env = current_icon_env();
    if env != tray.icon_env {
        tray.icons = Icons::build(env);
        tray.icon_env = env;
        let _ = tray
            .tray
            .set_icon(Some(tray.icons.get(mode, activity).clone()));
        tray.last_icon = (mode, activity);
    }
}

fn handle_menu_event(state: &SharedTray, id: &str) {
    let app = {
        let guard = state.lock().expect("tray lock");
        let Some(tray) = guard.as_ref() else {
            return;
        };
        tray.app.clone()
    };

    match id {
        // 对应 EnableItem_Click：只关开关，保留上次模式
        ID_PROXY_DISABLE => app.send(Command::ToggleEnable(false)),
        ID_PROXY_PAC => app.send(Command::SetProxyMode {
            enabled: true,
            global: false,
        }),
        ID_PROXY_GLOBAL => app.send(Command::SetProxyMode {
            enabled: true,
            global: true,
        }),
        ID_EDIT_SERVERS | ID_MORE_SERVERS => {
            crate::bridge::send(UiCommand::OpenConfigWindow);
        }
        ID_SHARE_SERVERS => crate::bridge::send(UiCommand::OpenShareWindow),
        ID_SCAN_QRCODE => crate::bridge::send(UiCommand::ScanQrCodeFromScreen),
        ID_IMPORT_CLIPBOARD => crate::bridge::send(UiCommand::ImportFromClipboard),
        // 对应 LocalPACItem_Click / OnlinePACItem_Click：切到在线 PAC 时地址为空就先弹输入框
        ID_PAC_LOCAL => {
            if app.snapshot().useOnlinePac {
                app.send(Command::SetUseOnlinePac(false));
            }
        }
        ID_PAC_ONLINE => {
            if !app.snapshot().useOnlinePac {
                if app.snapshot().pacUrl.is_empty() {
                    crate::bridge::send(UiCommand::EditOnlinePacUrl { enable_after: true });
                } else {
                    app.send(Command::SetUseOnlinePac(true));
                }
            }
        }
        ID_EDIT_ONLINE_PAC => {
            crate::bridge::send(UiCommand::EditOnlinePacUrl { enable_after: false });
        }
        ID_COPY_PAC_URL => crate::bridge::send(UiCommand::CopyPacUrl),
        ID_ONLINE_CONFIG => crate::bridge::send(UiCommand::OpenOnlineConfigWindow),
        ID_FORWARD_PROXY => crate::bridge::send(UiCommand::OpenForwardProxyWindow),
        ID_SECURE_PAC => {
            let secure = !app.snapshot().secureLocalPac;
            app.send(Command::SetSecureLocalPac(secure));
        }
        ID_REGEN_PAC_ON_UPDATE => {
            let regen = !app.snapshot().regeneratePacOnUpdate;
            app.send(Command::SetRegeneratePacOnUpdate(regen));
        }
        ID_EDIT_PAC_FILE => {
            // 对应 TouchPACFile + FileReadyToOpen：文件不存在先生成
            let dir = ss_core::working_dir();
            let _ = ss_core::pac::touch_pac_files(&dir);
            crate::bridge::reveal_in_explorer(&dir.join(ss_core::pac::PAC_FILE));
        }
        ID_EDIT_USER_RULE => {
            let dir = ss_core::working_dir();
            let _ = ss_core::pac::touch_pac_files(&dir);
            crate::bridge::reveal_in_explorer(&dir.join(ss_core::pac::USER_RULE_FILE));
        }
        ID_SHARE_LAN => {
            let enabled = !app.snapshot().shareOverLan;
            app.send(Command::SetShareOverLan(enabled));
        }
        ID_AUTO_START => {
            let exe = std::env::current_exe().unwrap_or_default();
            let enable = !ss_core::startup::is_auto_start(&exe);
            if let Err(e) = ss_core::startup::set_auto_start(&exe, enable) {
                tracing::error!("failed to update autostart: {e:#}");
            }
        }
        ID_PROTOCOL_ASSOC => {
            let exe = std::env::current_exe().unwrap_or_default();
            let target = !ss_core::protocol::is_associated(&exe);
            if let Err(e) = ss_core::protocol::set_associated(&exe, target) {
                tracing::warn!("failed to update ss:// protocol association: {e:#}");
                crate::bridge::send(UiCommand::ShowError(
                    t!("error.registry_update_failed").to_string(),
                ));
            }
            if let Some(tray) = state.lock().expect("tray lock").as_ref() {
                tray.menu
                    .protocol_assoc
                    .set_checked(ss_core::protocol::is_associated(&exe));
            }
        }
        ID_EDIT_HOTKEYS => crate::bridge::send(UiCommand::OpenHotkeyWindow),
        ID_SHOW_LOGS => crate::bridge::send(UiCommand::OpenLogWindow),
        ID_VERBOSE_LOG => {
            let verbose = !app.snapshot().isVerboseLogging;
            app.send(Command::SetVerboseLogging(verbose));
        }
        ID_PLUGIN_OUTPUT => {
            let show = !app.snapshot().showPluginOutput;
            app.send(Command::SetShowPluginOutput(show));
        }
        ID_CHECK_UPDATE => app.send(Command::CheckUpdate { quiet: false }),
        ID_AUTO_CHECK_UPDATE => {
            let enabled = !app.snapshot().autoCheckUpdate;
            app.send(Command::SetAutoCheckUpdate(enabled));
        }
        ID_CHECK_PRERELEASE => {
            let enabled = !app.snapshot().checkPreRelease;
            app.send(Command::SetCheckPreRelease(enabled));
        }
        ID_ABOUT => crate::bridge::send(UiCommand::OpenAboutWindow),
        ID_QUIT => app.send(Command::Quit),
        _ => {
            if let Some(index) = id.strip_prefix(ID_SERVER_PREFIX) {
                if let Ok(index) = index.parse::<usize>() {
                    // 菜单打开期间配置可能已变（如订阅更新完成）：以菜单展示时的服务器
                    // 为准，回当前列表按身份重新定位；定位不到只记日志，不发命令
                    let shown = {
                        let guard = state.lock().expect("tray lock");
                        guard
                            .as_ref()
                            .and_then(|tray| tray.menu_servers.get(index).cloned())
                    };
                    let located = shown.and_then(|target| {
                        locate_menu_server(
                            std::slice::from_ref(&target),
                            0,
                            &app.snapshot().configs,
                        )
                    });
                    match located {
                        Some(i) => app.send(Command::SelectServer(i)),
                        None => tracing::info!(
                            "tray server menu item {index} no longer matches current servers; ignored"
                        ),
                    }
                }
            } else if let Some(strategy) = id.strip_prefix(ID_STRATEGY_PREFIX) {
                // 对应 AStrategyItem_Click：选中策略即放弃具体服务器（index == -1）
                app.send(Command::SelectStrategy(strategy.to_string()));
            }
        }
    }

    // 本地状态（自启）可能已变化；其余项等 controller 的 ConfigChanged 再刷新
    refresh(state);
}

// ---------------------------------------------------------------------------
// 信号窗口与消息泵
// ---------------------------------------------------------------------------

/// 托盘线程的可变状态；只在托盘线程（窗口过程与消息泵）上访问。
#[derive(Default)]
struct TrayThread {
    state: Option<SharedTray>,
    /// 弹出菜单打开期间不做刷新（改菜单项会动到正在显示的菜单），关掉后补做
    refresh_pending: bool,
}

thread_local! {
    static TRAY: RefCell<TrayThread> = RefCell::new(TrayThread::default());
}

/// 本线程是否有弹出菜单正在显示。
fn popup_menu_is_open() -> bool {
    let class: Vec<u16> = POPUP_MENU_CLASS.encode_utf16().collect();
    // SAFETY: 类名以 NUL 结尾；两个调用都只读取系统状态。
    unsafe {
        let popup = FindWindowW(class.as_ptr(), std::ptr::null());
        !popup.is_null() && GetWindowThreadProcessId(popup, std::ptr::null_mut()) == GetCurrentThreadId()
    }
}

/// 处理已入队的事件信号（须在托盘线程调用）。
fn drain_signals() {
    let signals = take_signals();
    if !signals.is_empty() {
        tracing::debug!("handling {} tray signal(s)", signals.len());
    }
    for signal in signals {
        let Some(state) = TRAY.with(|tray| tray.borrow().state.clone()) else {
            return;
        };
        match signal {
            TraySignal::Menu(id) => handle_menu_event(&state, &id),
            TraySignal::LeftDoubleClick => {
                crate::bridge::send(UiCommand::OpenConfigWindow);
            }
            TraySignal::MiddleClick => crate::bridge::send(UiCommand::OpenLogWindow),
            TraySignal::Click => refresh(&state),
        }
    }
}

unsafe extern "system" fn signal_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP_REFRESH => TRAY.with(|tray| {
            let mut tray = tray.borrow_mut();
            tray.refresh_pending = true;
        }),
        WM_APP_SIGNAL => drain_signals(),
        WM_APP_HOTKEY => drain_hotkey_requests(hwnd),
        WM_HOTKEY => {
            if let Some(action) = HotkeyAction::from_id(wparam as i32) {
                let app = TRAY.with(|tray| {
                    tray.borrow().state.as_ref().and_then(|state| {
                        state
                            .lock()
                            .ok()
                            .and_then(|guard| guard.as_ref().map(|t| t.app.clone()))
                    })
                });
                if let Some(app) = app {
                    crate::hotkey::dispatch_hotkey_action(action, &app);
                }
            }
        }
        WM_APP_QUIT => {
            // SAFETY: 仅在本线程消息队列里登记退出。
            unsafe { PostQuitMessage(0) };
        }
        WM_TIMER => match wparam {
            SIGNAL_TIMER_ID => {
                // 兜底：定时器也会被模态循环正常分发
                drain_signals();
            }
            TRAFFIC_TIMER_ID => {
                if let Some(state) = TRAY.with(|tray| tray.borrow().state.clone()) {
                    poll_traffic(&state);
                }
            }
            _ => {}
        },
        _ => {
            // SAFETY: 其余消息交还系统默认处理。
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
    }
    // 刷新统一在这里做：弹出菜单打开时只挂起，关掉后由下一拍定时器补上
    TRAY.with(|tray| {
        let mut tray = tray.borrow_mut();
        let pending = std::mem::take(&mut tray.refresh_pending);
        if pending && !popup_menu_is_open() {
            if let Some(state) = tray.state.clone() {
                refresh(&state);
            }
        } else if pending {
            tray.refresh_pending = true;
        }
    });
    0
}

/// 创建接收信号的 message-only 窗口并挂上兜底定时器。
///
/// 创建失败即 panic：跨线程通知与定时器都落在这个窗口上，没有它托盘就收不到任何事件。
fn create_signal_window() -> HWND {
    let class_name: Vec<u16> = SIGNAL_WINDOW_CLASS.encode_utf16().collect();
    // SAFETY: 结构体各字段均为有效值；类名以 NUL 结尾。
    let class = unsafe {
        WNDCLASSW {
            lpfnWndProc: Some(signal_wnd_proc),
            hInstance: GetModuleHandleW(std::ptr::null()),
            lpszClassName: class_name.as_ptr(),
            ..std::mem::zeroed()
        }
    };
    // SAFETY: 类名以 NUL 结尾。重复注册同名类只会返回 0，不影响已注册的类。
    unsafe {
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            class.hInstance,
            std::ptr::null_mut(),
        );
        if hwnd.is_null() {
            panic!("failed to create tray signal window: {}", std::io::Error::last_os_error());
        }
        SetTimer(hwnd, SIGNAL_TIMER_ID, SIGNAL_TIMER_MS, None);
        SetTimer(hwnd, TRAFFIC_TIMER_ID, TRAFFIC_TIMER_MS, None);
        hwnd
    }
}

/// Win32 消息泵：分发 tray-icon / muda / 信号窗口的消息，直到收到 WM_QUIT。
fn pump(state: SharedTray) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, TranslateMessage,
    };

    let signal_hwnd = create_signal_window();
    SIGNAL_HWND.store(signal_hwnd as isize, Ordering::Release);
    TRAY.with(|tray| tray.borrow_mut().state = Some(state.clone()));

    // 消息结构体清零即可；句柄参数传空表示取当前线程的全部消息。
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // GetMessageW 的返回值：-1 出错，0 收到 WM_QUIT，>0 正常。
    // SAFETY: msg 有效；窗口过程里抛出的 panic 会沿 DispatchMessageW 向上传播。
    unsafe {
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    // 收尾顺序：先停止接收通知，再注销全局热键与拆窗口，最后销毁托盘图标
    SIGNAL_HWND.store(0, Ordering::Release);
    crate::hotkey::unregister_all_on_hwnd(signal_hwnd);
    // SAFETY: 窗口与本定时器都由本线程创建。
    unsafe {
        KillTimer(signal_hwnd, SIGNAL_TIMER_ID);
        KillTimer(signal_hwnd, TRAFFIC_TIMER_ID);
        let _ = DestroyWindow(signal_hwnd);
    }
    drop(TRAY.with(|tray| tray.borrow_mut().state.take()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_tracker_transitions() {
        let mut tracker = TrafficTracker::default();
        assert_eq!(tracker.sample(Some((100, 200))), TrafficActivity::Idle);
        assert_eq!(tracker.sample(Some((100, 350))), TrafficActivity::In);
        assert_eq!(tracker.sample(Some((250, 350))), TrafficActivity::Out);
        assert_eq!(tracker.sample(Some((400, 500))), TrafficActivity::Both);
        assert_eq!(tracker.sample(Some((400, 500))), TrafficActivity::Idle);
        // 引擎重启计数回退：重设基准，不发生下溢或误闪
        assert_eq!(tracker.sample(Some((10, 50))), TrafficActivity::Idle);
        // 引擎停机：回落空闲并清空基准
        assert_eq!(tracker.sample(None), TrafficActivity::Idle);
    }

    #[test]
    fn compose_icon_rgba_sizes_and_arrow_variants() {
        let sizes = [16u32, 20, 24, 32];
        let actual_lens: Vec<usize> = sizes
            .iter()
            .map(|&s| compose_icon_rgba(MASK_BLUE, TrafficActivity::Both, s).len())
            .collect();
        let expected_lens: Vec<usize> = sizes.iter().map(|&s| (s * s * 4) as usize).collect();
        assert_eq!(actual_lens, expected_lens);

        let idle_px = compose_icon_rgba(MASK_BLUE, TrafficActivity::Idle, 32);
        let in_px = compose_icon_rgba(MASK_BLUE, TrafficActivity::In, 32);
        let out_px = compose_icon_rgba(MASK_BLUE, TrafficActivity::Out, 32);
        let both_px = compose_icon_rgba(MASK_BLUE, TrafficActivity::Both, 32);

        assert_ne!(in_px, idle_px);
        assert_ne!(out_px, idle_px);
        assert_ne!(in_px, out_px);
        assert!(both_px != in_px && both_px != out_px);
    }

    /// 策略模式下 tooltip 第三行是策略名（对应 C# GetCurrentStrategy().Name）。
    #[test]
    fn tooltip_shows_the_strategy_name_in_strategy_mode() {
        let cfg = GuiConfig {
            strategy: ss_core::strategy::STRATEGY_BALANCING_ID.to_string(),
            index: -1,
            ..GuiConfig::default()
        };
        let text = tooltip_text(&cfg);
        let third = text.lines().nth(2).expect("tooltip has a third line");
        assert_eq!(
            third,
            crate::i18n::strategy_label(ss_core::strategy::LoadStrategy::Balancing)
        );
    }

    /// 单服模式下 tooltip 第三行仍是当前服务器名。
    #[test]
    fn tooltip_shows_the_server_name_in_single_server_mode() {
        let cfg = GuiConfig {
            index: 0,
            configs: vec![ss_core::config::Server {
                server: "192.168.1.1".into(),
                password: "secret".into(),
                ..Default::default()
            }],
            ..GuiConfig::default()
        };
        let text = tooltip_text(&cfg);
        let third = text.lines().nth(2).expect("tooltip has a third line");
        assert_eq!(third, server_label(&cfg.configs[0]));
    }

    /// 服务器菜单按身份定位：列表被重排后返回目标的新下标；目标被移除后返回 None。
    #[test]
    fn locate_menu_server_finds_reordered_and_reports_missing() {
        let a = Server {
            server: "a.example.com".into(),
            server_port: 8388,
            ..Default::default()
        };
        let b = Server {
            server: "b.example.com".into(),
            server_port: 8389,
            ..Default::default()
        };
        let shown = vec![a.clone(), b.clone()];
        // 列表被重排（如订阅更新完成）：按身份找到目标的新下标
        assert_eq!(locate_menu_server(&shown, 1, &[b.clone(), a.clone()]), Some(0));
        // 目标已从列表移除：返回 None，不选别的服务器
        assert_eq!(locate_menu_server(&shown, 1, std::slice::from_ref(&a)), None);
    }
}
