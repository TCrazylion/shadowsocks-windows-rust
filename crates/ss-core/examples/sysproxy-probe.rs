//! 在本机实测系统代理三态：全局 → PAC → 恢复。**会短暂修改系统代理设置**，
//! 结束时恢复为运行前的状态，并逐项校验恢复结果一致。
//!
//! 用法：`cargo run -p ss-core --example sysproxy-probe`
//!
//!   `... --example sysproxy-probe -- --pac-url <url>`
//!   只把系统代理切到给定的 PAC 地址后退出，不做三态探测（用于显式恢复到已知状态）。
//!
//! 校验两个层面：WinINET 每连接选项（浏览器等实际读取的接口）与注册表传统值
//! （其他工具可能直接读取的地方），二者都应同步变化并原样恢复。

use std::time::Duration;

use ss_core::sysproxy::{ConnSettings, SystemProxyManager, query_current};
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

const LOCAL_PORT: u16 = 1080;
const PAC_URL: &str = "http://127.0.0.1:8090/pac?hash=probe";

const PROXY_TYPE_PROXY: u32 = 2;
const PROXY_TYPE_AUTO_PROXY_URL: u32 = 4;

const ABSENT: &str = "<absent>";

/// 注册表 `Internet Settings` 下的传统值。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RegistryValues {
    enable: String,
    server: String,
    override_: String,
    auto_config_url: String,
}

fn registry_values() -> RegistryValues {
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .expect("open Internet Settings");
    let read = |name: &str| -> String {
        key.get_value::<String, _>(name).unwrap_or_else(|_| ABSENT.to_string())
    };
    RegistryValues {
        enable: key
            .get_value::<u32, _>("ProxyEnable")
            .map(|v| v.to_string())
            .unwrap_or_else(|_| ABSENT.to_string()),
        server: read("ProxyServer"),
        override_: read("ProxyOverride"),
        auto_config_url: read("AutoConfigURL"),
    }
}

fn show(label: &str, settings: &ConnSettings) {
    println!(
        "{label:<10} flags={:#x} server={:?} bypass={:?} pac={:?}",
        settings.flags, settings.proxy_server, settings.bypass, settings.autoconfig_url
    );
    let reg = registry_values();
    println!(
        "           registry: ProxyEnable={} ProxyServer={} ProxyOverride={}",
        reg.enable, reg.server, shorten(&reg.override_)
    );
    println!("           AutoConfigURL={}", shorten(&reg.auto_config_url));
}

fn shorten(text: &str) -> String {
    if text.len() > 60 {
        format!("{}…({} chars)", &text[..57], text.len())
    } else {
        text.to_string()
    }
}

/// 无论探测以何种方式结束（包括断言失败），都恢复系统代理。
struct Session {
    manager: SystemProxyManager,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self
            .manager
            .update(false, false, LOCAL_PORT, None, Some(PAC_URL));
    }
}

fn main() {
    let dir = std::env::temp_dir().join("ss-rust-sysproxy-probe");
    let _ = std::fs::remove_dir_all(&dir);

    let args: Vec<String> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--pac-url") {
        let url = args.get(index + 1).expect("--pac-url needs a URL");
        let mut manager = SystemProxyManager::new(&dir);
        manager
            .update(true, false, LOCAL_PORT, Some(url), None)
            .expect("set pac");
        show("pac-set", &query_current().expect("query system proxy"));
        return;
    }

    let before = query_current().expect("query system proxy");
    let registry_before = registry_values();
    show("before", &before);

    let result = probe(&dir);
    // 探测结束：恢复后的状态必须与开始前逐项一致
    let after = query_current().expect("query system proxy");
    show("restored", &after);
    let registry_after = registry_values();
    let restored = after == before && registry_after == registry_before;
    if !restored {
        eprintln!("FAILED: system proxy was not restored to the original state");
        eprintln!("  before: {before:?}");
        eprintln!("  after : {after:?}");
        eprintln!("  registry before: {registry_before:?}");
        eprintln!("  registry after : {registry_after:?}");
    }
    if let Err(message) = result {
        eprintln!("FAILED: {message}");
        std::process::exit(1);
    }
    if !restored {
        std::process::exit(1);
    }
    println!("OK: all three states applied; system proxy restored exactly");
}

fn probe(dir: &std::path::Path) -> Result<(), String> {
    let mut session = Session {
        manager: SystemProxyManager::new(dir),
    };

    // ---- 全局 ----
    session
        .manager
        .update(true, true, LOCAL_PORT, None, Some(PAC_URL))
        .map_err(|e| format!("set global: {e:#}"))?;
    let global = query_current().map_err(|e| format!("query: {e}"))?;
    show("global", &global);
    let registry = registry_values();
    let checks = [
        (global.flags & PROXY_TYPE_PROXY != 0, "global: PROXY flag"),
        (
            global.proxy_server.as_deref() == Some(format!("localhost:{LOCAL_PORT}").as_str()),
            "global: server is localhost:1080",
        ),
        (registry.enable == "1", "global: registry ProxyEnable=1"),
        (
            registry.server == format!("localhost:{LOCAL_PORT}"),
            "global: registry ProxyServer",
        ),
        (registry.auto_config_url == ABSENT, "global: AutoConfigURL cleared"),
    ];
    for (ok, what) in checks {
        if !ok {
            return Err(what.to_string());
        }
    }

    // ---- PAC ----
    std::thread::sleep(Duration::from_millis(200));
    session
        .manager
        .update(true, false, LOCAL_PORT, None, Some(PAC_URL))
        .map_err(|e| format!("set pac: {e:#}"))?;
    let pac = query_current().map_err(|e| format!("query: {e}"))?;
    show("pac", &pac);
    let registry = registry_values();
    let checks = [
        (pac.flags & PROXY_TYPE_AUTO_PROXY_URL != 0, "pac: PAC flag"),
        (pac.flags & PROXY_TYPE_PROXY == 0, "pac: PROXY flag cleared"),
        (
            pac.autoconfig_url.as_deref() == Some(PAC_URL),
            "pac: PAC URL via per-connection API",
        ),
        (registry.enable == "0", "pac: registry ProxyEnable=0"),
        (registry.auto_config_url == PAC_URL, "pac: registry AutoConfigURL"),
    ];
    for (ok, what) in checks {
        if !ok {
            return Err(what.to_string());
        }
    }

    // ---- 恢复 ----
    std::thread::sleep(Duration::from_millis(200));
    session
        .manager
        .update(false, false, LOCAL_PORT, None, Some(PAC_URL))
        .map_err(|e| format!("restore: {e:#}"))?;
    Ok(())
}
