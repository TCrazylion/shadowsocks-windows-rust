//! 开机自启与单实例（对应 `Controller/System/AutoStartup.cs` 与 `Program.cs` 的互斥锁）。

use std::path::Path;

use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
use winreg::RegKey;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// 对应 C# `AutoStartup.Set`：写 `HKCU\...\Run`，值名带 exe 路径哈希
/// （允许多目录多副本各自独立开关）。
pub fn set_auto_start(exe_path: &Path, enable: bool) -> anyhow::Result<()> {
    let name = run_value_name(exe_path);
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu.create_subkey(RUN_KEY)?;
    if enable {
        let exe = exe_path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("exe path is not valid unicode"))?;
        key.set_value(&name, &run_command(exe))?;
    } else {
        match key.delete_value(&name) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// 对应 C# `AutoStartup.Check`。
pub fn is_auto_start(exe_path: &Path) -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = hkcu.open_subkey_with_flags(RUN_KEY, KEY_READ) else {
        return false;
    };
    key.get_value::<String, _>(run_value_name(exe_path)).is_ok()
}

/// Run 键写入的命令行：路径用双引号包起来，含空格的路径不会有歧义。
fn run_command(exe: &str) -> String {
    format!("\"{exe}\"")
}

fn run_value_name(exe_path: &Path) -> String {
    format!("ShadowsocksRust_0x{:016x}", stable_exe_hash(exe_path))
}

/// 可执行文件路径的稳定哈希（不依赖 std HashMap 的随机种子）：FNV-1a。
///
/// 供开机自启值名、单实例互斥量与本机 IPC 命名管道共用，保证三者使用同一套哈希。
pub fn stable_exe_hash(exe: &Path) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in exe.to_string_lossy().as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash
}

/// 单实例互斥（对应 `Program.cs` 的 named Mutex）。
///
/// - `Ok(Some(guard))`：本进程是首个实例。守卫必须存活到进程结束——它一被 drop
///   互斥就随之释放，第二个实例即可启动。
/// - `Ok(None)`：已有实例在运行。
/// - `Err`：检测失败，由调用方决定是否放行。
pub fn acquire_single_instance(
    exe_path: &Path,
) -> anyhow::Result<Option<single_instance::SingleInstance>> {
    let name = format!("ShadowsocksRust_SingleInstance_{}", stable_exe_hash(exe_path));
    match single_instance::SingleInstance::new(&name) {
        Ok(instance) if instance.is_single() => Ok(Some(instance)),
        Ok(_) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("single instance check failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_stable_and_path_sensitive() {
        let a = stable_exe_hash(Path::new("C:/a/ss.exe"));
        assert_eq!(a, stable_exe_hash(Path::new("C:/a/ss.exe")));
        assert_ne!(a, stable_exe_hash(Path::new("C:/b/ss.exe")));
    }

    #[test]
    fn run_value_name_contains_hash() {
        let n = run_value_name(Path::new("C:/a/ss.exe"));
        assert!(n.starts_with("ShadowsocksRust_0x"));
        assert_ne!(n, run_value_name(Path::new("C:/b/ss.exe")));
    }

    #[test]
    fn run_command_quotes_the_path() {
        assert_eq!(
            run_command(r"C:\My App\ss-rust.exe"),
            "\"C:\\My App\\ss-rust.exe\""
        );
    }

    /// 守卫必须活到进程结束：它一被 drop，互斥就随之释放，第二个实例即可启动。
    #[cfg(windows)]
    #[test]
    fn single_instance_holds_the_mutex_only_while_the_guard_is_alive() {
        let name = format!("ss-rust-test-{}", stable_exe_hash(Path::new("x")));
        let guard = single_instance::SingleInstance::new(&name).unwrap();
        assert!(guard.is_single());
        assert!(!single_instance::SingleInstance::new(&name).unwrap().is_single());
        drop(guard);
        assert!(single_instance::SingleInstance::new(&name).unwrap().is_single());
    }
}
