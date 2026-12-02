//! 全局热键解析、格式化与重复校验（对应 C# `Controller/System/Hotkeys/HotKeys.cs`）。
//!
//! 本模块保持零自然语言文案：所有错误均为结构化枚举，用户提示由界面层按当前语言翻译。

use std::collections::HashMap;

use crate::config::HotkeyConfig;

/// 动作槽位（顺序固定，ID = 1..=6，对应 Win32 `RegisterHotKey` 的 `id`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    SwitchSystemProxy = 1,
    SwitchSystemProxyMode = 2,
    SwitchAllowLan = 3,
    ShowLogs = 4,
    ServerMoveUp = 5,
    ServerMoveDown = 6,
}

impl HotkeyAction {
    pub const ALL: [HotkeyAction; 6] = [
        HotkeyAction::SwitchSystemProxy,
        HotkeyAction::SwitchSystemProxyMode,
        HotkeyAction::SwitchAllowLan,
        HotkeyAction::ShowLogs,
        HotkeyAction::ServerMoveUp,
        HotkeyAction::ServerMoveDown,
    ];

    pub fn id(self) -> i32 {
        self as i32
    }

    pub fn from_id(id: i32) -> Option<Self> {
        match id {
            1 => Some(Self::SwitchSystemProxy),
            2 => Some(Self::SwitchSystemProxyMode),
            3 => Some(Self::SwitchAllowLan),
            4 => Some(Self::ShowLogs),
            5 => Some(Self::ServerMoveUp),
            6 => Some(Self::ServerMoveDown),
            _ => None,
        }
    }

    pub fn get(self, cfg: &HotkeyConfig) -> &str {
        match self {
            Self::SwitchSystemProxy => &cfg.SwitchSystemProxy,
            Self::SwitchSystemProxyMode => &cfg.SwitchSystemProxyMode,
            Self::SwitchAllowLan => &cfg.SwitchAllowLan,
            Self::ShowLogs => &cfg.ShowLogs,
            Self::ServerMoveUp => &cfg.ServerMoveUp,
            Self::ServerMoveDown => &cfg.ServerMoveDown,
        }
    }

    pub fn set(self, cfg: &mut HotkeyConfig, value: String) {
        match self {
            Self::SwitchSystemProxy => cfg.SwitchSystemProxy = value,
            Self::SwitchSystemProxyMode => cfg.SwitchSystemProxyMode = value,
            Self::SwitchAllowLan => cfg.SwitchAllowLan = value,
            Self::ShowLogs => cfg.ShowLogs = value,
            Self::ServerMoveUp => cfg.ServerMoveUp = value,
            Self::ServerMoveDown => cfg.ServerMoveDown = value,
        }
    }
}

/// 修饰键位掩码（与 Win32 `MOD_*` 数值一致，便于应用层直接 `| MOD_NOREPEAT`）。
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeyModifiers(u32);

impl HotkeyModifiers {
    pub const fn from_parts(ctrl: bool, alt: bool, shift: bool, win: bool) -> Self {
        let mut bits = 0u32;
        if ctrl {
            bits |= MOD_CONTROL;
        }
        if alt {
            bits |= MOD_ALT;
        }
        if shift {
            bits |= MOD_SHIFT;
        }
        if win {
            bits |= MOD_WIN;
        }
        Self(bits)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn ctrl(self) -> bool {
        (self.0 & MOD_CONTROL) != 0
    }

    pub const fn alt(self) -> bool {
        (self.0 & MOD_ALT) != 0
    }

    pub const fn shift(self) -> bool {
        (self.0 & MOD_SHIFT) != 0
    }

    pub const fn win(self) -> bool {
        (self.0 & MOD_WIN) != 0
    }
}

/// 解析后的全局热键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub modifiers: HotkeyModifiers,
    pub vk: u32,
    /// 规范 WPF `Key` 名称，如 `"A"`、`"D2"`、`"NumPad7"`、`"F6"`。
    pub key_name: &'static str,
}

impl Hotkey {
    /// 规范化字符串表示（修饰键顺序固定为 `Ctrl` → `Alt` → `Shift` → `Win`）。
    pub fn canonical_string(&self) -> String {
        format_hotkey(self.modifiers, self.key_name)
    }
}

/// 热键解析失败的结构化原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyParseError {
    Empty,
    MissingModifier,
    InvalidModifier,
    InvalidKey,
}

/// 按 WPF 风格解析热键字符串（对齐 C# `HotKeys.Str2HotKey`）。
pub fn parse_hotkey(input: &str) -> Result<Hotkey, HotkeyParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(HotkeyParseError::Empty);
    }

    let Some(pos) = trimmed.rfind('+') else {
        return Err(HotkeyParseError::MissingModifier);
    };
    if pos == 0 {
        return Err(HotkeyParseError::MissingModifier);
    }

    let mods_part = trimmed[..pos].trim();
    let key_part = trimmed[pos + 1..].trim();
    if mods_part.is_empty() {
        return Err(HotkeyParseError::MissingModifier);
    }

    let mut bits = 0u32;
    for raw_mod in mods_part.split('+') {
        let token = raw_mod.trim();
        if token.is_empty() {
            return Err(HotkeyParseError::InvalidModifier);
        }
        let flag = if token.eq_ignore_ascii_case("ctrl") || token.eq_ignore_ascii_case("control") {
            MOD_CONTROL
        } else if token.eq_ignore_ascii_case("alt") {
            MOD_ALT
        } else if token.eq_ignore_ascii_case("shift") {
            MOD_SHIFT
        } else if token.eq_ignore_ascii_case("win") || token.eq_ignore_ascii_case("windows") {
            MOD_WIN
        } else {
            return Err(HotkeyParseError::InvalidModifier);
        };
        bits |= flag;
    }

    let modifiers = HotkeyModifiers(bits);
    if modifiers.is_empty() {
        return Err(HotkeyParseError::MissingModifier);
    }

    let (vk, key_name) = parse_key_name(key_part).ok_or(HotkeyParseError::InvalidKey)?;
    Ok(Hotkey {
        modifiers,
        vk,
        key_name,
    })
}

/// 按 C# `UnitTest.cs` 约定的固定顺序格式化热键：`Ctrl` → `Alt` → `Shift` → `Win` → `<key_name>`。
pub fn format_hotkey(modifiers: HotkeyModifiers, key_name: &str) -> String {
    let mut parts = Vec::with_capacity(5);
    if modifiers.ctrl() {
        parts.push("Ctrl");
    }
    if modifiers.alt() {
        parts.push("Alt");
    }
    if modifiers.shift() {
        parts.push("Shift");
    }
    if modifiers.win() {
        parts.push("Win");
    }
    if !key_name.is_empty() {
        parts.push(key_name);
    }
    parts.join("+")
}

/// 将 GPUI `Keystroke.key` 名称映射为规范 WPF `Key` 名称；单按修饰键或未知键返回 `None`。
pub fn key_name_from_gpui_key(key: &str) -> Option<&'static str> {
    if key == " " {
        return Some("Space");
    }
    let trimmed = key.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "`" | "~" => Some("Oem3"),
        "-" | "_" => Some("OemMinus"),
        "=" | "+" => Some("OemPlus"),
        "[" | "{" => Some("OemOpenBrackets"),
        "]" | "}" => Some("Oem6"),
        "\\" | "|" => Some("Oem5"),
        ";" | ":" => Some("Oem1"),
        "'" | "\"" => Some("OemQuotes"),
        "," | "<" => Some("OemComma"),
        "." | ">" => Some("OemPeriod"),
        "/" | "?" => Some("OemQuestion"),
        "*" | "numpadmultiply" => Some("Multiply"),
        "numpadadd" => Some("Add"),
        "numpadsubtract" => Some("Subtract"),
        "numpaddecimal" => Some("Decimal"),
        "numpaddivide" => Some("Divide"),
        "scrolllock" => Some("Scroll"),
        other => parse_key_name(other).map(|(_, canonical)| canonical),
    }
}

/// 单个热键槽位的校验状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeySlotStatus {
    Empty,
    Valid(Hotkey),
    Invalid(HotkeyParseError),
    Duplicate {
        hotkey: Hotkey,
        conflicts_with: HotkeyAction,
    },
}

/// 按 [`HotkeyAction::ALL`] 顺序校验全部 6 个热键槽位。
///
/// 冲突按规范化 `(modifiers.bits(), vk)` 判定，冲突双方均标记为 [`HotkeySlotStatus::Duplicate`]。
pub fn validate_hotkey_config(cfg: &HotkeyConfig) -> [(HotkeyAction, HotkeySlotStatus); 6] {
    let mut parsed: [HotkeySlotStatus; 6] = std::array::from_fn(|idx| {
        let action = HotkeyAction::ALL[idx];
        match parse_hotkey(action.get(cfg)) {
            Ok(hotkey) => HotkeySlotStatus::Valid(hotkey),
            Err(HotkeyParseError::Empty) => HotkeySlotStatus::Empty,
            Err(err) => HotkeySlotStatus::Invalid(err),
        }
    });

    // 记录同一规范热键在 ALL 中出现的所有槽位下标
    let mut occurrences: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
    for (idx, status) in parsed.iter().enumerate() {
        if let HotkeySlotStatus::Valid(hk) = *status {
            occurrences
                .entry((hk.modifiers.bits(), hk.vk))
                .or_default()
                .push(idx);
        }
    }

    for indices in occurrences.values() {
        if indices.len() < 2 {
            continue;
        }
        let first_idx = indices[0];
        let second_idx = indices[1];
        for &idx in indices {
            if let HotkeySlotStatus::Valid(hotkey) = parsed[idx] {
                let other_idx = if idx == first_idx {
                    second_idx
                } else {
                    first_idx
                };
                parsed[idx] = HotkeySlotStatus::Duplicate {
                    hotkey,
                    conflicts_with: HotkeyAction::ALL[other_idx],
                };
            }
        }
    }

    let mut iter = parsed.into_iter();
    std::array::from_fn(|idx| (HotkeyAction::ALL[idx], iter.next().expect("six slots")))
}

fn parse_key_name(key: &str) -> Option<(u32, &'static str)> {
    if key.is_empty() || !key.is_ascii() {
        return None;
    }
    let lower = key.to_ascii_lowercase();
    match lower.as_str() {
        // A..=Z (0x41..=0x5A)
        "a" => Some((0x41, "A")),
        "b" => Some((0x42, "B")),
        "c" => Some((0x43, "C")),
        "d" => Some((0x44, "D")),
        "e" => Some((0x45, "E")),
        "f" => Some((0x46, "F")),
        "g" => Some((0x47, "G")),
        "h" => Some((0x48, "H")),
        "i" => Some((0x49, "I")),
        "j" => Some((0x4A, "J")),
        "k" => Some((0x4B, "K")),
        "l" => Some((0x4C, "L")),
        "m" => Some((0x4D, "M")),
        "n" => Some((0x4E, "N")),
        "o" => Some((0x4F, "O")),
        "p" => Some((0x50, "P")),
        "q" => Some((0x51, "Q")),
        "r" => Some((0x52, "R")),
        "s" => Some((0x53, "S")),
        "t" => Some((0x54, "T")),
        "u" => Some((0x55, "U")),
        "v" => Some((0x56, "V")),
        "w" => Some((0x57, "W")),
        "x" => Some((0x58, "X")),
        "y" => Some((0x59, "Y")),
        "z" => Some((0x5A, "Z")),

        // D0..=D9 (0x30..=0x39), 兼容手写 0..=9
        "d0" | "0" => Some((0x30, "D0")),
        "d1" | "1" => Some((0x31, "D1")),
        "d2" | "2" => Some((0x32, "D2")),
        "d3" | "3" => Some((0x33, "D3")),
        "d4" | "4" => Some((0x34, "D4")),
        "d5" | "5" => Some((0x35, "D5")),
        "d6" | "6" => Some((0x36, "D6")),
        "d7" | "7" => Some((0x37, "D7")),
        "d8" | "8" => Some((0x38, "D8")),
        "d9" | "9" => Some((0x39, "D9")),

        // NumPad0..=NumPad9 (0x60..=0x69)
        "numpad0" => Some((0x60, "NumPad0")),
        "numpad1" => Some((0x61, "NumPad1")),
        "numpad2" => Some((0x62, "NumPad2")),
        "numpad3" => Some((0x63, "NumPad3")),
        "numpad4" => Some((0x64, "NumPad4")),
        "numpad5" => Some((0x65, "NumPad5")),
        "numpad6" => Some((0x66, "NumPad6")),
        "numpad7" => Some((0x67, "NumPad7")),
        "numpad8" => Some((0x68, "NumPad8")),
        "numpad9" => Some((0x69, "NumPad9")),

        // F1..=F24 (0x70..=0x87)
        "f1" => Some((0x70, "F1")),
        "f2" => Some((0x71, "F2")),
        "f3" => Some((0x72, "F3")),
        "f4" => Some((0x73, "F4")),
        "f5" => Some((0x74, "F5")),
        "f6" => Some((0x75, "F6")),
        "f7" => Some((0x76, "F7")),
        "f8" => Some((0x77, "F8")),
        "f9" => Some((0x78, "F9")),
        "f10" => Some((0x79, "F10")),
        "f11" => Some((0x7A, "F11")),
        "f12" => Some((0x7B, "F12")),
        "f13" => Some((0x7C, "F13")),
        "f14" => Some((0x7D, "F14")),
        "f15" => Some((0x7E, "F15")),
        "f16" => Some((0x7F, "F16")),
        "f17" => Some((0x80, "F17")),
        "f18" => Some((0x81, "F18")),
        "f19" => Some((0x82, "F19")),
        "f20" => Some((0x83, "F20")),
        "f21" => Some((0x84, "F21")),
        "f22" => Some((0x85, "F22")),
        "f23" => Some((0x86, "F23")),
        "f24" => Some((0x87, "F24")),

        // 导航 / 编辑 / 功能键
        "space" => Some((0x20, "Space")),
        "tab" => Some((0x09, "Tab")),
        "return" | "enter" => Some((0x0D, "Return")),
        "escape" | "esc" => Some((0x1B, "Escape")),
        "back" | "backspace" => Some((0x08, "Back")),
        "insert" => Some((0x2D, "Insert")),
        "delete" => Some((0x2E, "Delete")),
        "home" => Some((0x24, "Home")),
        "end" => Some((0x23, "End")),
        "pageup" | "prior" => Some((0x21, "PageUp")),
        "pagedown" | "next" => Some((0x22, "PageDown")),
        "up" => Some((0x26, "Up")),
        "down" => Some((0x28, "Down")),
        "left" => Some((0x25, "Left")),
        "right" => Some((0x27, "Right")),
        "pause" => Some((0x13, "Pause")),
        "snapshot" | "printscreen" => Some((0x2C, "Snapshot")),
        "scroll" => Some((0x91, "Scroll")),

        // 小键盘运算符
        "multiply" => Some((0x6A, "Multiply")),
        "add" => Some((0x6B, "Add")),
        "subtract" => Some((0x6D, "Subtract")),
        "decimal" => Some((0x6E, "Decimal")),
        "divide" => Some((0x6F, "Divide")),

        // OEM 标点键（兼容 WPF 名称）
        "oem3" | "oemtilde" => Some((0xC0, "Oem3")),
        "oemminus" => Some((0xBD, "OemMinus")),
        "oemplus" => Some((0xBB, "OemPlus")),
        "oemopenbrackets" | "oem4" => Some((0xDB, "OemOpenBrackets")),
        "oem6" | "oemclosebrackets" => Some((0xDD, "Oem6")),
        "oem5" | "oempipe" => Some((0xDC, "Oem5")),
        "oem1" | "oemsemicolon" => Some((0xBA, "Oem1")),
        "oemquotes" | "oem7" => Some((0xDE, "OemQuotes")),
        "oemcomma" => Some((0xBC, "OemComma")),
        "oemperiod" => Some((0xBE, "OemPeriod")),
        "oemquestion" | "oem2" => Some((0xBF, "OemQuestion")),

        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// H1 + J2：对齐 C# `UnitTest.cs:18-41` 全部解析与格式化向量。
    #[test]
    fn matches_csharp_unit_test_vectors() {
        let parse_cases = [
            ("Ctrl+A", MOD_CONTROL, 0x41, "A", "Ctrl+A"),
            ("Ctrl+Alt+A", MOD_CONTROL | MOD_ALT, 0x41, "A", "Ctrl+Alt+A"),
            (
                "Ctrl+Shift+A",
                MOD_CONTROL | MOD_SHIFT,
                0x41,
                "A",
                "Ctrl+Shift+A",
            ),
            (
                "Ctrl+Alt+Shift+A",
                MOD_CONTROL | MOD_ALT | MOD_SHIFT,
                0x41,
                "A",
                "Ctrl+Alt+Shift+A",
            ),
            (
                "Ctrl+Alt+Shift+F2",
                MOD_CONTROL | MOD_ALT | MOD_SHIFT,
                0x71,
                "F2",
                "Ctrl+Alt+Shift+F2",
            ),
            (
                "Ctrl+Shift+Alt+D7",
                MOD_CONTROL | MOD_ALT | MOD_SHIFT,
                0x37,
                "D7",
                "Ctrl+Alt+Shift+D7",
            ),
            (
                "Ctrl+Shift+Alt+NumPad7",
                MOD_CONTROL | MOD_ALT | MOD_SHIFT,
                0x67,
                "NumPad7",
                "Ctrl+Alt+Shift+NumPad7",
            ),
        ];
        for (input, mod_bits, vk, key_name, canonical) in parse_cases {
            let hk = parse_hotkey(input).unwrap();
            assert_eq!(
                (hk.modifiers.bits(), hk.vk, hk.key_name, hk.canonical_string()),
                (mod_bits, vk, key_name, canonical.to_string()),
                "input={input:?}"
            );
        }

        let format_cases = [
            (HotkeyModifiers::from_parts(true, false, false, false), "A", "Ctrl+A"),
            (HotkeyModifiers::from_parts(true, true, false, false), "D2", "Ctrl+Alt+D2"),
            (
                HotkeyModifiers::from_parts(true, true, true, false),
                "NumPad7",
                "Ctrl+Alt+Shift+NumPad7",
            ),
            (
                HotkeyModifiers::from_parts(true, true, true, false),
                "F6",
                "Ctrl+Alt+Shift+F6",
            ),
        ];
        for (mods, key, expected) in format_cases {
            assert_eq!(format_hotkey(mods, key), expected);
        }
        assert_ne!(
            format_hotkey(HotkeyModifiers::from_parts(true, true, true, false), "F6"),
            "Ctrl+Shift+Alt+F6"
        );
    }

    /// H2：非法热键返回对应结构化错误且不 panic。
    #[test]
    fn rejects_invalid_hotkeys() {
        let cases = [
            ("", HotkeyParseError::Empty),
            ("   ", HotkeyParseError::Empty),
            ("A", HotkeyParseError::MissingModifier),
            ("+A", HotkeyParseError::MissingModifier),
            (" + A", HotkeyParseError::MissingModifier),
            ("Meta+A", HotkeyParseError::InvalidModifier),
            ("Ctrl++A", HotkeyParseError::InvalidModifier),
            ("Ctrl+UnknownKey", HotkeyParseError::InvalidKey),
            ("Ctrl+", HotkeyParseError::InvalidKey),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_hotkey(input), Err(expected), "input={input:?}");
        }
    }

    /// H3 + J3：重复热键（含不同书写顺序与大小写）将冲突双方均标为 Duplicate。
    #[test]
    fn detects_duplicates_across_modifier_order_and_case() {
        let mut cfg = HotkeyConfig::default();
        HotkeyAction::SwitchSystemProxy.set(&mut cfg, "Ctrl+Shift+A".into());
        HotkeyAction::SwitchSystemProxyMode.set(&mut cfg, "Ctrl+Alt+F2".into());
        HotkeyAction::SwitchAllowLan.set(&mut cfg, "shift+ctrl+a".into());
        HotkeyAction::ShowLogs.set(&mut cfg, "BadKey".into());

        let hk_a = parse_hotkey("Ctrl+Shift+A").unwrap();
        let hk_f2 = parse_hotkey("Ctrl+Alt+F2").unwrap();
        assert_eq!(
            validate_hotkey_config(&cfg),
            [
                (
                    HotkeyAction::SwitchSystemProxy,
                    HotkeySlotStatus::Duplicate {
                        hotkey: hk_a,
                        conflicts_with: HotkeyAction::SwitchAllowLan,
                    },
                ),
                (
                    HotkeyAction::SwitchSystemProxyMode,
                    HotkeySlotStatus::Valid(hk_f2),
                ),
                (
                    HotkeyAction::SwitchAllowLan,
                    HotkeySlotStatus::Duplicate {
                        hotkey: hk_a,
                        conflicts_with: HotkeyAction::SwitchSystemProxy,
                    },
                ),
                (
                    HotkeyAction::ShowLogs,
                    HotkeySlotStatus::Invalid(HotkeyParseError::MissingModifier),
                ),
                (HotkeyAction::ServerMoveUp, HotkeySlotStatus::Empty),
                (HotkeyAction::ServerMoveDown, HotkeySlotStatus::Empty),
            ]
        );
    }

    /// GPUI 键名映射与槽位 ID/读写往返。
    #[test]
    fn maps_gpui_keys_and_action_slots() {
        let gpui_cases = [
            ("a", Some("A")),
            ("0", Some("D0")),
            ("f6", Some("F6")),
            ("space", Some("Space")),
            (" ", Some("Space")),
            ("enter", Some("Return")),
            ("backspace", Some("Back")),
            ("pageup", Some("PageUp")),
            ("`", Some("Oem3")),
            ("/", Some("OemQuestion")),
            ("numpad7", Some("NumPad7")),
            ("control", None),
        ];
        for (key, expected) in gpui_cases {
            assert_eq!(key_name_from_gpui_key(key), expected, "key={key:?}");
        }

        let mut cfg = HotkeyConfig::default();
        for action in HotkeyAction::ALL {
            let val = format!("Ctrl+F{}", action.id());
            action.set(&mut cfg, val.clone());
            assert_eq!(
                (HotkeyAction::from_id(action.id()), action.get(&cfg)),
                (Some(action), val.as_str())
            );
        }
    }
}
