//! `ss://` URL 协议关联（对应 C# `Controller/System/ProtocolHandler.cs`）。
//!
//! 写入 `HKCU\SOFTWARE\Classes\ss`，命令行用引号包裹可执行路径以支持含空格路径；
//! 取消关联时保守检查归属，仅当当前关联指向本程序时才删除注册表键，避免误删 C# 版或其他客户端。

use std::path::Path;

use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
use winreg::RegKey;

/// Windows 注册表 `HKCU` 下 `ss://` 协议关联子键路径。
pub const SS_PROTOCOL_SUBKEY: &str = r"SOFTWARE\Classes\ss";

/// 检查当前 `HKCU\SOFTWARE\Classes\ss` 是否关联到 `exe`。
pub fn is_associated(exe: &Path) -> bool {
    is_associated_at(SS_PROTOCOL_SUBKEY, exe)
}

/// 启用或保守取消 `HKCU\SOFTWARE\Classes\ss` 与 `exe` 的协议关联。
pub fn set_associated(exe: &Path, enable: bool) -> anyhow::Result<()> {
    set_associated_at(SS_PROTOCOL_SUBKEY, exe, enable)
}

/// 检查指定 `HKCU\<subkey>` 是否关联到 `exe`（供单测在临时子键下隔离验证）。
pub fn is_associated_at(subkey: &str, exe: &Path) -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(root) = hkcu.open_subkey_with_flags(subkey, KEY_READ) else {
        return false;
    };
    if root.get_raw_value("URL Protocol").is_err() {
        return false;
    }
    let Ok(cmd_key) = root.open_subkey_with_flags(r"shell\open\command", KEY_READ) else {
        return false;
    };
    let Ok(cmd) = cmd_key.get_value::<String, _>("") else {
        return false;
    };

    let Some((cmd_exe, rest)) = split_command(&cmd) else {
        return false;
    };
    if !has_open_url_arg(rest) {
        return false;
    }
    paths_match(cmd_exe, exe)
}

/// 在指定 `HKCU\<subkey>` 下写入或保守删除协议关联（供单测在临时子键下隔离验证）。
///
/// 当 `enable == false` 时，仅当当前关联明确指向 `exe` 才删除 `subkey`；
/// 若子键不存在或指向其他可执行文件，绝不删除并直接返回 `Ok(())`。
pub fn set_associated_at(subkey: &str, exe: &Path, enable: bool) -> anyhow::Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if enable {
        let (root, _) = hkcu.create_subkey(subkey)?;
        root.set_value("", &"URL:Shadowsocks")?;
        root.set_value("URL Protocol", &"")?;
        let (cmd_key, _) = root.create_subkey(r"shell\open\command")?;
        let cmd = format!("\"{}\" --open-url \"%1\"", exe.display());
        cmd_key.set_value("", &cmd)?;
    } else if is_associated_at(subkey, exe) {
        match hkcu.delete_subkey_all(subkey) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// 拆分命令行为 `(可执行文件路径, 剩余参数)`，兼容带引号与不带引号两种格式。
fn split_command(cmd: &str) -> Option<(&str, &str)> {
    let trimmed = cmd.trim();
    if let Some(after_open_quote) = trimmed.strip_prefix('"') {
        let end = after_open_quote.find('"')?;
        let exe_part = &after_open_quote[..end];
        let rest = after_open_quote[end + 1..].trim();
        Some((exe_part, rest))
    } else {
        let split_at = trimmed.find(char::is_whitespace)?;
        let exe_part = &trimmed[..split_at];
        let rest = trimmed[split_at..].trim();
        Some((exe_part, rest))
    }
}

fn has_open_url_arg(rest: &str) -> bool {
    rest.split_whitespace()
        .any(|tok| tok == "--open-url" || tok.starts_with("--open-url="))
}

fn paths_match(cmd_exe: &str, exe: &Path) -> bool {
    let cmd_clean = cmd_exe.trim().trim_matches('"').trim();
    if cmd_clean.is_empty() {
        return false;
    }

    if let (Ok(c1), Ok(c2)) = (
        std::fs::canonicalize(Path::new(cmd_clean)),
        std::fs::canonicalize(exe),
    ) {
        return normalize_path_str(&c1.to_string_lossy())
            == normalize_path_str(&c2.to_string_lossy());
    }

    normalize_path_str(cmd_clean) == normalize_path_str(&exe.to_string_lossy())
}

fn normalize_path_str(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"').trim();
    let unified = trimmed.replace('/', "\\");

    let (is_unc, rest) = if let Some(after_unc) = strip_prefix_ascii_ci(&unified, r"\\?\UNC\") {
        (true, after_unc)
    } else if let Some(after_ext) = unified.strip_prefix(r"\\?\") {
        (false, after_ext)
    } else if let Some(after_unc) = unified.strip_prefix(r"\\") {
        (true, after_unc)
    } else {
        (false, unified.as_str())
    };

    let mut out = String::with_capacity(unified.len());
    if is_unc {
        out.push_str(r"\\");
    }
    let mut prev_sep = is_unc;
    for ch in rest.chars() {
        if ch == '\\' {
            if !prev_sep {
                out.push('\\');
                prev_sep = true;
            }
        } else {
            out.push(ch);
            prev_sep = false;
        }
    }
    out.to_lowercase()
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 临时注册表子键守卫：确保单测绝不触碰真实 `SOFTWARE\Classes\ss`，
    /// 且即便断言失败也能在 `Drop` 时清理测试键。
    struct TempRegKeyGuard(String);

    impl TempRegKeyGuard {
        fn new(tag: &str) -> Self {
            let mut bytes = [0u8; 8];
            getrandom::fill(&mut bytes).expect("system RNG is available");
            let rand = u64::from_ne_bytes(bytes);
            let subkey = format!(
                r"SOFTWARE\Classes\ss-rust-test-{}-{}-{:016x}",
                std::process::id(),
                tag,
                rand
            );
            debug_assert_ne!(subkey, SS_PROTOCOL_SUBKEY);
            Self(subkey)
        }

        fn subkey(&self) -> &str {
            &self.0
        }
    }

    impl Drop for TempRegKeyGuard {
        fn drop(&mut self) {
            let hkcu = RegKey::predef(HKEY_CURRENT_USER);
            let _ = hkcu.delete_subkey_all(&self.0);
        }
    }

    #[test]
    fn write_check_and_conservative_remove() {
        let guard = TempRegKeyGuard::new("s1s3");
        let exe = Path::new(r"C:\My App\ss-rust.exe");

        set_associated_at(guard.subkey(), exe, true).unwrap();
        assert!(is_associated_at(guard.subkey(), exe));

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let cmd_key = hkcu
            .open_subkey_with_flags(format!(r"{}\shell\open\command", guard.subkey()), KEY_READ)
            .unwrap();
        let cmd: String = cmd_key.get_value("").unwrap();
        assert_eq!(cmd, r#""C:\My App\ss-rust.exe" --open-url "%1""#);

        set_associated_at(guard.subkey(), exe, false).unwrap();
        assert!(
            !is_associated_at(guard.subkey(), exe)
                && hkcu.open_subkey_with_flags(guard.subkey(), KEY_READ).is_err()
        );
    }

    #[test]
    fn tolerant_path_quote_and_case_matching() {
        let guard = TempRegKeyGuard::new("s2");
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (root, _) = hkcu.create_subkey(guard.subkey()).unwrap();
        root.set_value("", &"URL:Shadowsocks").unwrap();
        root.set_value("URL Protocol", &"").unwrap();
        let (cmd_key, _) = root.create_subkey(r"shell\open\command").unwrap();

        // 不带引号、大小写/斜杠/重复反斜杠不同
        cmd_key
            .set_value("", &"c:/app//SS-RUST.EXE --open-url %1")
            .unwrap();
        assert!(is_associated_at(
            guard.subkey(),
            Path::new(r"\\?\C:\App\ss-rust.exe")
        ));
        assert!(!is_associated_at(
            guard.subkey(),
            Path::new(r"C:\Other\ss-rust.exe")
        ));

        // 带引号且大小写/斜杠不同
        cmd_key
            .set_value("", &r#""C:\MY APP\SS-RUST.EXE" --open-url "%1""#)
            .unwrap();
        assert!(is_associated_at(
            guard.subkey(),
            Path::new(r"c:/my app/ss-rust.exe")
        ));
    }

    #[test]
    fn conservative_unassociate_preserves_other_program() {
        let guard = TempRegKeyGuard::new("s4");
        let other_exe = Path::new(r"C:\OtherClient\Shadowsocks.exe");
        let our_exe = Path::new(r"C:\OurClient\ss-rust.exe");

        set_associated_at(guard.subkey(), other_exe, true).unwrap();
        set_associated_at(guard.subkey(), our_exe, false).unwrap();
        assert!(is_associated_at(guard.subkey(), other_exe));
    }
}
