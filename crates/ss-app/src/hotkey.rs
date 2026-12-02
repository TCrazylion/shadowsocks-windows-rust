//! Win32 全局热键宿主（对应 C# `Controller/System/Hotkeys/HotKeys.cs` 的系统注册与派发部分）。
//!
//! 所有 `RegisterHotKey` / `UnregisterHotKey` 调用都在托盘线程的信号窗口上执行，
//! 这样 `WM_HOTKEY` 直接落到托盘线程的 `signal_wnd_proc`，无需额外消息泵。

use std::sync::Arc;

use ss_core::config::HotkeyConfig;
use ss_core::controller::{AppHandle, Command};
use ss_core::hotkey::{HotkeyAction, HotkeySlotStatus, validate_hotkey_config};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};

/// 单个热键槽位的应用结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotApplyResult {
    Empty,
    Registered,
    ParseError,
    Duplicate,
    RegisterFailed,
}

/// 全部 6 个槽位的应用结果（顺序同 [`HotkeyAction::ALL`]）。
pub type ApplyReport = [(HotkeyAction, SlotApplyResult); 6];

/// 窗口注入的注册器回调类型（生产走托盘线程 Win32 注册，无头测试注入 stub）。
pub type HotkeyApplyFn = Arc<dyn Fn(&HotkeyConfig) -> ApplyReport + Send + Sync>;

/// 6 项全为 `Empty` 或 `Registered` 时返回 `true`。
pub fn report_all_ok(report: &ApplyReport) -> bool {
    report
        .iter()
        .all(|(_, status)| matches!(status, SlotApplyResult::Empty | SlotApplyResult::Registered))
}

/// 注销当前窗口上本应用全部 6 个热键槽位（须在托盘线程调用）。
pub(crate) fn unregister_all_on_hwnd(hwnd: HWND) {
    for action in HotkeyAction::ALL {
        // SAFETY: `hwnd` 为当前托盘线程持有的有效信号窗口句柄，重复注销返回 0 无副作用。
        unsafe {
            let _ = UnregisterHotKey(hwnd, action.id());
        }
    }
}

/// 在托盘信号窗口上应用热键配置（须在托盘线程调用）。
///
/// 先注销旧注册避免与本进程冲突；若 `rollback_on_failure` 为 `true` 且存在任意失败项，
/// 则注销本次已注册的全部热键（用于启动全有或全无语义）。
pub(crate) fn apply_hotkeys_on_hwnd(
    hwnd: HWND,
    cfg: &HotkeyConfig,
    rollback_on_failure: bool,
) -> ApplyReport {
    unregister_all_on_hwnd(hwnd);

    let validated = validate_hotkey_config(cfg);
    let mut results = [SlotApplyResult::Empty; 6];

    for (idx, (action, status)) in validated.into_iter().enumerate() {
        results[idx] = match status {
            HotkeySlotStatus::Empty => SlotApplyResult::Empty,
            HotkeySlotStatus::Invalid(_) => SlotApplyResult::ParseError,
            HotkeySlotStatus::Duplicate { .. } => SlotApplyResult::Duplicate,
            HotkeySlotStatus::Valid(hk) => {
                // SAFETY: `hwnd` 为托盘线程有效窗口句柄；修饰键位与虚拟键码来自 `ss_core::hotkey`。
                let ok = unsafe {
                    RegisterHotKey(
                        hwnd,
                        action.id(),
                        hk.modifiers.bits() | MOD_NOREPEAT,
                        hk.vk,
                    )
                };
                if ok != 0 {
                    SlotApplyResult::Registered
                } else {
                    SlotApplyResult::RegisterFailed
                }
            }
        };
    }

    let report: ApplyReport = std::array::from_fn(|idx| (HotkeyAction::ALL[idx], results[idx]));
    if rollback_on_failure && !report_all_ok(&report) {
        unregister_all_on_hwnd(hwnd);
    }
    report
}

/// 将 `WM_HOTKEY` 触发的动作派发给控制器或 UI 桥。
pub(crate) fn dispatch_hotkey_action(action: HotkeyAction, app: &AppHandle) {
    match action {
        HotkeyAction::SwitchSystemProxy => {
            app.send(Command::ToggleEnable(!app.snapshot().enabled));
        }
        HotkeyAction::SwitchSystemProxyMode => {
            app.send(Command::ToggleProxyMode);
        }
        HotkeyAction::SwitchAllowLan => {
            app.send(Command::SetShareOverLan(!app.snapshot().shareOverLan));
        }
        HotkeyAction::ShowLogs => {
            crate::bridge::send(crate::bridge::UiCommand::OpenLogWindow);
        }
        HotkeyAction::ServerMoveUp => {
            app.send(Command::SelectRelativeServer(-1));
        }
        HotkeyAction::ServerMoveDown => {
            app.send(Command::SelectRelativeServer(1));
        }
    }
}

/// 跨线程同步请求托盘线程应用热键配置并返回 6 项结果。
pub fn apply_hotkeys(cfg: &HotkeyConfig, rollback_on_failure: bool) -> ApplyReport {
    crate::tray::apply_hotkeys_sync(cfg, rollback_on_failure)
}
