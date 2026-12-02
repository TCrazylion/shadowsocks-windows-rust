//! 系统代理三态切换（对应 `Controller/System/SystemProxy.cs` + `Util/SystemProxy/Sysproxy.cs`）。
//!
//! C# 版通过外部 `sysproxy.exe` 助手设置 WinINET；这里直接调用同一套 WinINET
//! 每连接选项 API（`InternetSetOption/InternetQueryOption` + `INTERNET_PER_CONN_*`），
//! 行为与 sysproxy.exe 的 `global` / `pac` / `query` / `set` 子命令逐项对应。
//!
//! 之所以不直接写注册表：WinINET 的"局域网设置"同时存在于 `Internet Settings` 下的
//! 传统值与 `Connections\DefaultConnectionSettings` 二进制块，现代系统实际读取后者；
//! 每连接选项 API 会同时更新两处，只写注册表值不会。
//!
//! 三态（由 `GuiConfig::{enabled, global}` 驱动）：
//! - 禁用：恢复用户原始设置
//! - PAC：`PROXY_TYPE_AUTO_PROXY_URL` + PAC URL（在线 PAC 或本地 PAC 服务）
//! - 全局：`PROXY_TYPE_PROXY` + `localhost:<localPort>`，
//!   bypass = 用户原 bypass + LAN 网段
//!
//! 用户原始设置快照持久化到 `ss_win_temp/user-wininet.json`
//! （与 C# `SysproxyConfig` / sysproxy.exe 的 `user-wininet.json` 字段级兼容）：
//! 程序崩溃后重启时，不会把自身残留的代理设置误当成用户原设置。

// 字段名保持 C# 原样（JSON 兼容），不按 Rust 命名风格重命名
#![allow(non_snake_case)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// C# `Sysproxy._lanIP`
const LAN_BYPASS: &[&str] = &[
    "<local>",
    "localhost",
    "127.*",
    "10.*",
    "172.16.*",
    "172.17.*",
    "172.18.*",
    "172.19.*",
    "172.20.*",
    "172.21.*",
    "172.22.*",
    "172.23.*",
    "172.24.*",
    "172.25.*",
    "172.26.*",
    "172.27.*",
    "172.28.*",
    "172.29.*",
    "172.30.*",
    "172.31.*",
    "192.168.*",
];

/// 备份文件名（对应 sysproxy.exe 的 `user-wininet.json`）。
pub const BACKUP_FILE: &str = "user-wininet.json";

/// 当前 WinINET 局域网连接的代理设置（诊断与测试用）。
pub fn query_current() -> std::io::Result<ConnSettings> {
    win::query()
}

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

/// 对应 C# `Model/SysproxyConfig.cs`：接管前记录的用户原始 WinINET 设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserProxyBackup {
    /// true 表示其余字段是接管前记录的用户原始设置，尚未恢复。
    pub UserSettingsRecorded: bool,
    /// `INTERNET_PER_CONN_FLAGS` 的十进制文本（与 sysproxy `query` 输出格式一致）。
    pub Flags: String,
    /// C# 中为可空字符串：sysproxy `query` 输出 `(null)` 时记为 null。
    pub ProxyServer: Option<String>,
    pub BypassList: Option<String>,
    pub PacUrl: Option<String>,
}

impl Default for UserProxyBackup {
    fn default() -> Self {
        Self {
            UserSettingsRecorded: false,
            Flags: "1".to_string(),
            ProxyServer: None,
            BypassList: None,
            PacUrl: None,
        }
    }
}

/// 一条待应用的每连接选项；值为 `None` 表示清除该项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnOption {
    Flags(u32),
    ProxyServer(Option<String>),
    Bypass(Option<String>),
    AutoConfigUrl(Option<String>),
}

/// 当前 WinINET 局域网连接的代理设置（每连接选项查询结果）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnSettings {
    pub flags: u32,
    pub proxy_server: Option<String>,
    pub bypass: Option<String>,
    pub autoconfig_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    Global,
    Pac,
}

/// 接管时如何得到用户原始设置（仅用于日志）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takeover {
    /// 首次接管：记录当前设置
    Recorded,
    /// 沿用上次异常退出前已落盘的记录
    Recovered,
    /// 当前设置是我们写入的，但找不到记录：剥掉我们的部分作为基线
    Reconstructed,
}

/// 系统代理管理器：记录快照、应用三态、退出恢复。
pub struct SystemProxyManager {
    /// `user-wininet.json` 所在目录
    dir: PathBuf,
    /// 接管前记录的用户原始设置（内存镜像，同时持久化）
    backup: Option<UserProxyBackup>,
    applied: Option<Applied>,
    /// 接管时的本地端口与本地 PAC URL，用于识别自己写入的残留值
    local_port: u16,
    local_pac_url: Option<String>,
    /// 最近一次应用设置时配置的在线 PAC 地址（被原样写入 AutoConfigURL，按整串识别）
    online_pac_url: Option<String>,
}

impl SystemProxyManager {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            backup: None,
            applied: None,
            local_port: 0,
            local_pac_url: None,
            online_pac_url: None,
        }
    }

    /// 对应 `SystemProxy.Update(config, forceDisable, pacSrv)`。
    ///
    /// `pac_url`：本地 PAC 服务的 URL（在线 PAC 配置优先于该值）。
    pub fn update(
        &mut self,
        enabled: bool,
        global: bool,
        local_port: u16,
        online_pac_url: Option<&str>,
        local_pac_url: Option<&str>,
    ) -> anyhow::Result<()> {
        self.local_port = local_port;
        self.local_pac_url = local_pac_url.map(str::to_string);
        self.online_pac_url = online_pac_url
            .filter(|url| !url.is_empty())
            .map(str::to_string);
        if !enabled {
            self.restore()?;
            self.recover_stale(local_pac_url)?;
            return Ok(());
        }

        // 首次接管前记录用户设置（此后 backup 非空，避免把自己的设置当作用户设置）
        if self.backup.is_none() {
            self.takeover(local_pac_url)?;
        }
        let backup = self.backup.clone().unwrap_or_default();

        if global {
            let server = format!("localhost:{local_port}");
            let bypass = build_bypass_list(backup.BypassList.as_deref());
            // 对应 sysproxy `global <server> <bypass>`
            win::apply(&[
                ConnOption::Flags(win::PROXY_TYPE_PROXY | win::PROXY_TYPE_DIRECT),
                ConnOption::ProxyServer(Some(server)),
                ConnOption::Bypass(Some(bypass)),
            ])?;
            self.applied = Some(Applied::Global);
            tracing::info!("system proxy set: global (localhost:{local_port})");
        } else {
            let pac_url = online_pac_url
                .filter(|u| !u.is_empty())
                .or(local_pac_url)
                .ok_or_else(|| anyhow::anyhow!("no PAC URL available"))?;
            // 对应 sysproxy `pac <url>`：不动 ProxyServer / Bypass
            win::apply(&[
                ConnOption::Flags(win::PROXY_TYPE_AUTO_PROXY_URL | win::PROXY_TYPE_DIRECT),
                ConnOption::AutoConfigUrl(Some(pac_url.to_string())),
            ])?;
            self.applied = Some(Applied::Pac);
            tracing::info!("system proxy set: PAC ({pac_url})");
        }
        Ok(())
    }

    /// 退出/禁用时恢复用户原始设置（对应 sysproxy `set <flags> <server> <bypass> <pac>`）。
    pub fn restore(&mut self) -> anyhow::Result<()> {
        if self.applied.is_none() {
            return Ok(());
        }
        self.applied = None;
        let backup = self.backup.take().unwrap_or_default();
        self.restore_backup(&backup)
    }

    /// 上次异常退出时若正处于接管状态，系统里会残留我们写入的设置；
    /// 此时（本次未启用）把它恢复掉。
    fn recover_stale(&mut self, local_pac_url: Option<&str>) -> anyhow::Result<()> {
        let stored = load_backup(&self.backup_path());
        let Some(stored) = stored.filter(|s| s.UserSettingsRecorded) else {
            return Ok(());
        };
        let current = win::query()?;
        if !is_stale_ours(
            &current,
            self.local_port,
            local_pac_url,
            self.online_pac_url.as_deref(),
        ) {
            // 用户此后已自行改过设置，记录作废
            let mut stale = stored;
            stale.UserSettingsRecorded = false;
            save_backup(&self.backup_path(), &stale)?;
            return Ok(());
        }
        tracing::info!("found stale system proxy settings from a previous run, restoring");
        self.restore_backup(&stored)
    }

    fn restore_backup(&mut self, backup: &UserProxyBackup) -> anyhow::Result<()> {
        let current = win::query().unwrap_or_default();
        let localhost = Some(format!("localhost:{}", self.local_port));
        let options = restore_options(
            backup,
            &current,
            localhost.as_deref(),
            self.local_pac_url.as_deref(),
            self.online_pac_url.as_deref(),
        );
        win::apply(&options)?;

        // 对应 C# 恢复后 `UserSettingsRecorded = false`：下次启用时重新记录
        let mut done = backup.clone();
        done.UserSettingsRecorded = false;
        save_backup(&self.backup_path(), &done)?;
        tracing::info!("system proxy restored to user settings");
        Ok(())
    }

    /// 首次接管：记录用户原始设置并落盘。
    fn takeover(&mut self, local_pac_url: Option<&str>) -> anyhow::Result<()> {
        let current = win::query()?;
        let stored = load_backup(&self.backup_path());
        let (backup, how) = decide_backup(
            stored,
            &current,
            self.local_port,
            local_pac_url,
            self.online_pac_url.as_deref(),
        );
        match how {
            Takeover::Recovered => {
                tracing::info!("resuming system proxy takeover recorded in a previous run")
            }
            Takeover::Reconstructed => {
                tracing::warn!(
                    "system proxy was left set by a previous run without a backup; \
                     using direct connection as the baseline"
                )
            }
            Takeover::Recorded => {}
        }
        save_backup(&self.backup_path(), &backup)?;
        self.backup = Some(backup);
        Ok(())
    }

    fn backup_path(&self) -> PathBuf {
        self.dir.join(BACKUP_FILE)
    }

    pub fn is_applied(&self) -> bool {
        self.applied.is_some()
    }
}

// ---------------------------------------------------------------------------
// 纯逻辑（可单测）
// ---------------------------------------------------------------------------

/// bypass = 用户原列表 + LAN 网段（去重，对应 C# `SetIEProxy`）。
fn build_bypass_list(user_bypass: Option<&str>) -> String {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut list = Vec::new();
    for item in user_bypass
        .map(|s| s.split(';'))
        .into_iter()
        .flatten()
        .chain(LAN_BYPASS.iter().copied())
    {
        let item = item.trim();
        if !item.is_empty() && seen.insert(item) {
            list.push(item);
        }
    }
    list.join(";")
}

fn parse_flags(s: &str) -> u32 {
    s.trim().parse::<u32>().unwrap_or(win::PROXY_TYPE_DIRECT)
}

/// 当前设置是否是我们自己写入的（崩溃恢复时用于识别残留）。
fn is_ours(current: &ConnSettings, local_port: u16, local_pac_url: Option<&str>) -> bool {
    let our_server = format!("localhost:{local_port}");
    let server_is_ours = current.proxy_server.as_deref() == Some(our_server.as_str());
    server_is_ours || pac_is_ours(current.autoconfig_url.as_deref(), local_pac_url)
}

/// PAC URL 是否是我们写入的：hash 随 pac.txt 内容变化，只比较到路径为止。
fn pac_is_ours(current: Option<&str>, ours: Option<&str>) -> bool {
    matches!((current, ours), (Some(cur), Some(ours)) if strip_query(cur) == strip_query(ours))
}

fn strip_query(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

/// 当前 PAC 地址是否正是我们写入的在线 PAC（整串相等）。
fn is_our_online_pac(current: Option<&str>, online_pac_url: Option<&str>) -> bool {
    matches!((current, online_pac_url), (Some(cur), Some(ours)) if cur == ours)
}

/// 崩溃后系统里留下的设置是不是我们的：本地代理、本地 PAC，或在线 PAC 模式下原样写入的在线 PAC。
/// 不认在线 PAC 的话，在线 PAC 模式下崩溃后残留的设置永远恢复不掉，备份也会被误判作废。
fn is_stale_ours(
    current: &ConnSettings,
    local_port: u16,
    local_pac_url: Option<&str>,
    online_pac_url: Option<&str>,
) -> bool {
    is_ours(current, local_port, local_pac_url)
        || is_our_online_pac(current.autoconfig_url.as_deref(), online_pac_url)
}

fn record(current: &ConnSettings) -> UserProxyBackup {
    UserProxyBackup {
        UserSettingsRecorded: true,
        Flags: current.flags.to_string(),
        ProxyServer: current.proxy_server.clone(),
        BypassList: current.bypass.clone(),
        PacUrl: current.autoconfig_url.clone(),
    }
}

/// 当前设置是我们的残留但没有记录：去掉代理/PAC 位与对应值作为基线，
/// 保留"自动检测"等用户偏好。
fn strip_ours(current: &ConnSettings) -> UserProxyBackup {
    let flags = current.flags & !(win::PROXY_TYPE_PROXY | win::PROXY_TYPE_AUTO_PROXY_URL);
    UserProxyBackup {
        Flags: flags.max(win::PROXY_TYPE_DIRECT).to_string(),
        ProxyServer: None,
        PacUrl: None,
        ..record(current)
    }
}

/// 决定接管时的用户原始设置。
///
/// 在线 PAC 与本地 PAC 不同：它的地址由用户配置，也可能正是用户自己在用的设置。只有上次接管
/// 留下的记录能证明当前的在线 PAC 是我们崩溃前写入的；没有记录时无从分辨，仍按用户原设置记录。
fn decide_backup(
    stored: Option<UserProxyBackup>,
    current: &ConnSettings,
    local_port: u16,
    local_pac_url: Option<&str>,
    online_pac_url: Option<&str>,
) -> (UserProxyBackup, Takeover) {
    let recorded = stored.filter(|s| s.UserSettingsRecorded);
    if is_ours(current, local_port, local_pac_url) {
        return match recorded {
            Some(stored) => (stored, Takeover::Recovered),
            None => (strip_ours(current), Takeover::Reconstructed),
        };
    }
    match recorded {
        // 在线 PAC 模式下的崩溃残留：有上次接管的记录为证
        Some(stored) if is_our_online_pac(current.autoconfig_url.as_deref(), online_pac_url) => {
            (stored, Takeover::Recovered)
        }
        _ => (record(current), Takeover::Recorded),
    }
}

/// 对应 sysproxy `set`：备份里有值就写回；没有值且当前值是我们的残留则清除；
/// 其余情况跳过（等价于 sysproxy 的 `-`）。
fn restore_options(
    backup: &UserProxyBackup,
    current: &ConnSettings,
    our_server: Option<&str>,
    our_pac_url: Option<&str>,
    our_online_pac_url: Option<&str>,
) -> Vec<ConnOption> {
    fn one(
        stored: &Option<String>,
        current: &Option<String>,
        residue: bool,
        make: fn(Option<String>) -> ConnOption,
    ) -> Option<ConnOption> {
        match stored {
            Some(_) => Some(make(stored.clone())),
            None if residue && current.is_some() => Some(make(None)),
            None => None,
        }
    }

    let mut options = vec![ConnOption::Flags(parse_flags(&backup.Flags))];
    options.extend(one(
        &backup.ProxyServer,
        &current.proxy_server,
        current.proxy_server.as_deref() == our_server,
        ConnOption::ProxyServer,
    ));
    // bypass 在全局模式下被我们改写过，用户原本没有列表时同样清掉
    options.extend(one(
        &backup.BypassList,
        &current.bypass,
        build_bypass_list(None) == current.bypass.as_deref().unwrap_or_default(),
        ConnOption::Bypass,
    ));
    // PAC 模式下写入过 AutoConfigURL（本地或在线）：用户原本有值就写回，没有则清掉我们的残留
    options.extend(one(
        &backup.PacUrl,
        &current.autoconfig_url,
        pac_is_ours(current.autoconfig_url.as_deref(), our_pac_url)
            || is_our_online_pac(current.autoconfig_url.as_deref(), our_online_pac_url),
        ConnOption::AutoConfigUrl,
    ));
    options
}

fn load_backup(path: &Path) -> Option<UserProxyBackup> {
    let content = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<UserProxyBackup>(&content) {
        // C# 默认值用空串表示"无"
        Ok(mut b) => {
            if b.ProxyServer.as_deref() == Some("") {
                b.ProxyServer = None;
            }
            if b.BypassList.as_deref() == Some("") {
                b.BypassList = None;
            }
            if b.PacUrl.as_deref() == Some("") {
                b.PacUrl = None;
            }
            Some(b)
        }
        Err(e) => {
            tracing::warn!("failed to parse {}: {e}", path.display());
            None
        }
    }
}

fn save_backup(path: &Path, backup: &UserProxyBackup) -> anyhow::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let json = serde_json::to_string_pretty(backup)?;
    std::fs::write(path, json)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// WinINET 每连接选项（对应 sysproxy.exe 的 apply / query）
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use std::io;

    use windows_sys::core::PWSTR;
    use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL};
    use windows_sys::Win32::Networking::WinInet::{
        InternetQueryOptionW, InternetSetOptionW, INTERNET_PER_CONN_AUTOCONFIG_URL,
        INTERNET_PER_CONN_FLAGS, INTERNET_PER_CONN_FLAGS_UI, INTERNET_PER_CONN_OPTION_LISTW,
        INTERNET_PER_CONN_OPTIONW, INTERNET_PER_CONN_OPTIONW_0, INTERNET_PER_CONN_PROXY_BYPASS,
        INTERNET_PER_CONN_PROXY_SERVER, INTERNET_OPTION_PER_CONNECTION_OPTION,
        INTERNET_OPTION_PROXY_SETTINGS_CHANGED, INTERNET_OPTION_REFRESH,
    };

    use super::{ConnOption, ConnSettings};

    pub const PROXY_TYPE_DIRECT: u32 = 1;
    pub const PROXY_TYPE_PROXY: u32 = 2;
    pub const PROXY_TYPE_AUTO_PROXY_URL: u32 = 4;

    fn option_id(option: &ConnOption) -> u32 {
        match option {
            ConnOption::Flags(_) => INTERNET_PER_CONN_FLAGS,
            ConnOption::ProxyServer(_) => INTERNET_PER_CONN_PROXY_SERVER,
            ConnOption::Bypass(_) => INTERNET_PER_CONN_PROXY_BYPASS,
            ConnOption::AutoConfigUrl(_) => INTERNET_PER_CONN_AUTOCONFIG_URL,
        }
    }

    /// 应用到局域网连接并通知系统刷新。
    pub fn apply(options: &[ConnOption]) -> io::Result<()> {
        // 字符串缓冲区须在调用期间保持存活
        let mut wide: Vec<Vec<u16>> = Vec::new();
        let mut raw: Vec<INTERNET_PER_CONN_OPTIONW> = options
            .iter()
            .map(|option| {
                let mut item = INTERNET_PER_CONN_OPTIONW {
                    dwOption: option_id(option),
                    Value: INTERNET_PER_CONN_OPTIONW_0 { dwValue: 0 },
                };
                match option {
                    ConnOption::Flags(v) => item.Value.dwValue = *v,
                    ConnOption::ProxyServer(v)
                    | ConnOption::Bypass(v)
                    | ConnOption::AutoConfigUrl(v) => {
                        if let Some(text) = v {
                            let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
                            wide.push(units);
                            item.Value.pszValue = wide.last().unwrap().as_ptr() as PWSTR;
                        }
                        // None：空指针即清除该项
                    }
                }
                item
            })
            .collect();

        let mut list = INTERNET_PER_CONN_OPTION_LISTW {
            dwSize: std::mem::size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
            // 局域网连接（对应 sysproxy.exe 的 apply_connect(options, NULL)）
            pszConnection: std::ptr::null_mut(),
            dwOptionCount: raw.len() as u32,
            dwOptionError: 0,
            pOptions: raw.as_mut_ptr(),
        };
        let size = std::mem::size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32;
        // SAFETY: list/raw/wide 在调用期间均有效，布局与 WinINET 约定一致。
        if unsafe {
            InternetSetOptionW(
                std::ptr::null(),
                INTERNET_OPTION_PER_CONNECTION_OPTION,
                &mut list as *mut _ as *const core::ffi::c_void,
                size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        for notify in [INTERNET_OPTION_PROXY_SETTINGS_CHANGED, INTERNET_OPTION_REFRESH] {
            // SAFETY: 两个通知选项均不使用缓冲区。
            if unsafe { InternetSetOptionW(std::ptr::null(), notify, std::ptr::null(), 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// 读取局域网连接的当前设置（对应 sysproxy.exe 的 `query`）。
    pub fn query() -> io::Result<ConnSettings> {
        // Win7+ 推荐用 FLAGS_UI；失败时回退到 FLAGS 以兼容旧系统
        let ids = [
            INTERNET_PER_CONN_FLAGS_UI,
            INTERNET_PER_CONN_PROXY_SERVER,
            INTERNET_PER_CONN_PROXY_BYPASS,
            INTERNET_PER_CONN_AUTOCONFIG_URL,
        ];
        let mut last_err = None;
        for flags_id in [INTERNET_PER_CONN_FLAGS_UI, INTERNET_PER_CONN_FLAGS] {
            let mut options: Vec<INTERNET_PER_CONN_OPTIONW> = ids
                .iter()
                .map(|&id| {
                    INTERNET_PER_CONN_OPTIONW {
                        dwOption: if id == INTERNET_PER_CONN_FLAGS_UI { flags_id } else { id },
                        Value: INTERNET_PER_CONN_OPTIONW_0 { dwValue: 0 },
                    }
                })
                .collect();
            let mut list = INTERNET_PER_CONN_OPTION_LISTW {
                dwSize: std::mem::size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
                pszConnection: std::ptr::null_mut(),
                dwOptionCount: options.len() as u32,
                dwOptionError: 0,
                pOptions: options.as_mut_ptr(),
            };
            let mut size = std::mem::size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32;
            // SAFETY: list/options 在调用期间有效；字符串由 WinINET 分配，下方释放。
            let ok = unsafe {
                InternetQueryOptionW(
                    std::ptr::null(),
                    INTERNET_OPTION_PER_CONNECTION_OPTION,
                    &mut list as *mut _ as *mut core::ffi::c_void,
                    &mut size,
                )
            };
            if ok == 0 {
                last_err = Some(io::Error::last_os_error());
                continue;
            }
            let settings = ConnSettings {
                flags: unsafe { options[0].Value.dwValue },
                proxy_server: take_string(unsafe { options[1].Value.pszValue }),
                bypass: take_string(unsafe { options[2].Value.pszValue }),
                autoconfig_url: take_string(unsafe { options[3].Value.pszValue }),
            };
            return Ok(settings);
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("InternetQueryOptionW failed")))
    }

    /// 读取 WinINET 分配的字符串并释放（对应 sysproxy.exe 的 GlobalFree）。
    ///
    /// `ptr` 必须来自刚完成的 `InternetQueryOptionW`：为 NULL，或指向 WinINET 以
    /// GlobalAlloc 分配的 NUL 结尾 UTF-16 字符串。
    fn take_string(ptr: PWSTR) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: 见函数注释；读取到 NUL 为止后按约定用 GlobalFree 归还。
        unsafe {
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let units = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(units).trim().to_string();
            GlobalFree(ptr as HGLOBAL);
            (!text.is_empty()).then_some(text)
        }
    }
}

#[cfg(not(windows))]
mod win {
    pub const PROXY_TYPE_DIRECT: u32 = 1;
    pub const PROXY_TYPE_PROXY: u32 = 2;
    pub const PROXY_TYPE_AUTO_PROXY_URL: u32 = 4;

    pub fn apply(_: &[super::ConnOption]) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    pub fn query() -> std::io::Result<super::ConnSettings> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(flags: u32, server: &str, pac: &str) -> ConnSettings {
        ConnSettings {
            flags,
            proxy_server: (!server.is_empty()).then(|| server.to_string()),
            bypass: Some("10.*".to_string()),
            autoconfig_url: (!pac.is_empty()).then(|| pac.to_string()),
        }
    }

    #[test]
    fn bypass_list_user_first_dedup() {
        let b = build_bypass_list(Some("localhost;example.com;;<local>"));
        assert!(b.starts_with("localhost;example.com;<local>;127.*"), "{b}");
        // 去重：用户已含 localhost，LAN 列表中的 localhost 不重复出现
        assert_eq!(b.matches("localhost").count(), 1);
        assert!(b.ends_with("192.168.*"));
    }

    #[test]
    fn bypass_list_no_user() {
        let b = build_bypass_list(None);
        assert!(b.starts_with("<local>;localhost;127.*"));
    }

    #[test]
    fn bypass_list_empty_user_entries_skipped() {
        let b = build_bypass_list(Some(";;"));
        assert!(!b.starts_with(';'));
    }

    /// C# 版落盘的 user-wininet.json 结构。
    #[test]
    fn backup_roundtrip_csharp_format() {
        let json = r#"{
  "UserSettingsRecorded": true,
  "Flags": "9",
  "ProxyServer": null,
  "BypassList": "localhost",
  "PacUrl": null
}"#;
        let b: UserProxyBackup = serde_json::from_str(json).unwrap();
        assert!(b.UserSettingsRecorded);
        assert_eq!(b.Flags, "9");
        assert_eq!(b.BypassList.as_deref(), Some("localhost"));
        assert!(b.ProxyServer.is_none() && b.PacUrl.is_none());
        let out = serde_json::to_string(&b).unwrap();
        let again: UserProxyBackup = serde_json::from_str(&out).unwrap();
        assert_eq!(b, again);
    }

    #[test]
    fn takeover_records_user_settings() {
        let cur = conn(3, "corp:8080", "");
        let (backup, how) = decide_backup(None, &cur, 1080, Some("http://127.0.0.1:8090/pac?hash=x"), None);
        assert_eq!(how, Takeover::Recorded);
        assert_eq!(backup.Flags, "3");
        assert_eq!(backup.ProxyServer.as_deref(), Some("corp:8080"));
        assert!(backup.UserSettingsRecorded);
    }

    /// 崩溃后重启：当前设置是我们的，沿用已落盘的记录。
    #[test]
    fn takeover_recovers_recorded_backup() {
        let cur = conn(5, "", "http://127.0.0.1:8090/pac?hash=abc&secret=s");
        let stored = UserProxyBackup {
            UserSettingsRecorded: true,
            Flags: "9".into(),
            ProxyServer: Some("corp:8080".into()),
            ..Default::default()
        };
        let (backup, how) = decide_backup(Some(stored.clone()), &cur, 1080, Some("http://127.0.0.1:8090/pac?hash=z"), None);
        assert_eq!(how, Takeover::Recovered);
        assert_eq!(backup, stored);
    }

    /// 崩溃后重启且无记录：不得把自己的残留当成用户设置。
    #[test]
    fn takeover_reconstructs_without_record() {
        let cur = conn(5, "", "http://127.0.0.1:8090/pac?hash=abc");
        let (backup, how) = decide_backup(None, &cur, 1080, Some("http://127.0.0.1:8090/pac?hash=z"), None);
        assert_eq!(how, Takeover::Reconstructed);
        assert_eq!(backup.Flags, "1");
        assert!(backup.PacUrl.is_none());

        let cur_global = conn(3, "localhost:1080", "");
        let (backup, _) = decide_backup(None, &cur_global, 1080, None, None);
        assert_eq!(backup.Flags, "1");
        assert!(backup.ProxyServer.is_none());
    }

    /// 用户在崩溃后自行改过设置：以当前设置为准，旧记录作废。
    #[test]
    fn takeover_ignores_record_when_user_changed_settings() {
        let cur = conn(3, "new:1", "");
        let stored = UserProxyBackup {
            UserSettingsRecorded: true,
            Flags: "9".into(),
            ..Default::default()
        };
        let (backup, how) = decide_backup(Some(stored), &cur, 1080, Some("http://127.0.0.1:8090/pac"), None);
        assert_eq!(how, Takeover::Recorded);
        assert_eq!(backup.ProxyServer.as_deref(), Some("new:1"));
    }

    #[test]
    fn detects_own_settings() {
        let pac = Some("http://127.0.0.1:8090/pac?hash=1");
        assert!(is_ours(&conn(5, "", "http://127.0.0.1:8090/pac?hash=2&secret=s"), 1080, pac));
        assert!(is_ours(&conn(3, "localhost:1080", ""), 1080, pac));
        assert!(!is_ours(&conn(3, "localhost:10800", ""), 1080, pac));
        assert!(!is_ours(&conn(5, "", "http://127.0.0.1:8090/other"), 1080, pac));
        assert!(!is_ours(&conn(3, "corp:8080", ""), 1080, pac));
    }

    /// 恢复：有记录值写回；我们的残留清除；其余跳过。
    #[test]
    fn restore_writes_back_and_clears_residue() {
        let backup = UserProxyBackup {
            UserSettingsRecorded: true,
            Flags: "9".into(),
            ProxyServer: None,
            BypassList: Some("corp.local".into()),
            PacUrl: Some("http://corp/pac".into()),
        };
        let current = conn(3, "localhost:1080", "");
        let options = restore_options(&backup, &current, Some("localhost:1080"), Some(PAC), None);
        assert_eq!(
            options,
            vec![
                ConnOption::Flags(9),
                ConnOption::ProxyServer(None), // 我们的残留 → 清除
                ConnOption::Bypass(Some("corp.local".into())),
                // 用户原本的 PAC 地址写回（PAC 模式下被我们覆盖过）
                ConnOption::AutoConfigUrl(Some("http://corp/pac".into())),
            ]
        );
    }

    const PAC: &str = "http://127.0.0.1:8090/pac?hash=now";

    /// 用户原本没有 PAC 地址：我们写入的残留要清掉，不能留下指向已停程序的地址。
    #[test]
    fn restore_clears_our_pac_url_when_user_had_none() {
        let backup = UserProxyBackup {
            UserSettingsRecorded: true,
            Flags: "1".into(),
            ..Default::default()
        };
        // hash 不同也算我们的：只比较到路径
        let current = conn(5, "", "http://127.0.0.1:8090/pac?hash=old&secret=s");
        let options = restore_options(&backup, &current, Some("localhost:1080"), Some(PAC), None);
        assert_eq!(
            options,
            vec![ConnOption::Flags(1), ConnOption::AutoConfigUrl(None)]
        );
    }

    #[test]
    fn restore_skips_foreign_values() {
        let backup = UserProxyBackup {
            UserSettingsRecorded: true,
            Flags: "1".into(),
            ..Default::default()
        };
        let current = conn(1, "localhost:10800", "http://127.0.0.1:10800/pac");
        let options = restore_options(&backup, &current, Some("localhost:1080"), Some(PAC), None);
        assert_eq!(options, vec![ConnOption::Flags(1)]);
    }

    /// 端到端的选项流：PAC 接管 → 恢复，原 PAC 地址出现在恢复选项里。
    #[test]
    fn pac_state_is_fully_reversible() {
        let original = conn(5, "localhost:10800", "http://127.0.0.1:10800/pac?hash=abc&secret=s");
        let backup = record(&original);
        // PAC 模式只改 flags 与 AutoConfigURL
        let applied = ConnSettings {
            flags: win::PROXY_TYPE_AUTO_PROXY_URL | win::PROXY_TYPE_DIRECT,
            autoconfig_url: Some(PAC.to_string()),
            ..original.clone()
        };
        let options = restore_options(&backup, &applied, Some("localhost:1080"), Some(PAC), None);
        assert_eq!(
            options,
            vec![
                ConnOption::Flags(original.flags),
                ConnOption::ProxyServer(original.proxy_server.clone()),
                ConnOption::Bypass(original.bypass.clone()),
                ConnOption::AutoConfigUrl(original.autoconfig_url.clone()),
            ]
        );
    }

    #[test]
    fn save_and_load_backup_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ss_win_temp").join(BACKUP_FILE);
        let backup = UserProxyBackup {
            UserSettingsRecorded: true,
            Flags: "3".into(),
            ProxyServer: Some("corp:8080".into()),
            BypassList: Some(String::new()), // C# 默认值：空串表示"无"
            PacUrl: None,
        };
        save_backup(&path, &backup).unwrap();
        let loaded = load_backup(&path).unwrap();
        assert_eq!(loaded.Flags, "3");
        assert!(loaded.BypassList.is_none());
    }

    /// 在线 PAC 模式下崩溃后重启：当前 PAC 正是配置的在线 PAC，且有上次接管的记录 → 沿用记录。
    #[test]
    fn takeover_recovers_the_recorded_backup_for_online_pac() {
        let online = "https://example.com/pac?token=1";
        let cur = conn(win::PROXY_TYPE_AUTO_PROXY_URL | win::PROXY_TYPE_DIRECT, "", online);
        let stored = UserProxyBackup {
            UserSettingsRecorded: true,
            Flags: "1".into(),
            ..Default::default()
        };
        assert_eq!(
            decide_backup(Some(stored.clone()), &cur, 1080, Some(PAC), Some(online)),
            (stored, Takeover::Recovered)
        );
    }

    /// 没有上次接管的记录：在线 PAC 可能正是用户自己的设置，照常记为用户原设置。
    #[test]
    fn takeover_records_an_online_pac_without_a_record() {
        let online = "https://example.com/pac";
        let cur = conn(5, "", online);
        let (backup, how) = decide_backup(None, &cur, 1080, Some(PAC), Some(online));
        assert_eq!(
            (how, backup.PacUrl.as_deref()),
            (Takeover::Recorded, Some(online))
        );
    }

    /// 崩溃后以未启用状态重启：在线 PAC 残留也算我们的，会被恢复掉。
    #[test]
    fn stale_online_pac_is_recognized_as_ours() {
        let cur = conn(5, "", "https://example.com/pac");
        assert!(is_stale_ours(&cur, 1080, Some(PAC), Some("https://example.com/pac")));
    }

    /// 关闭代理：用户原本没有 PAC 时，我们写入的在线 PAC 地址要被清掉。
    #[test]
    fn restore_clears_our_online_pac_url_when_user_had_none() {
        let backup = UserProxyBackup {
            UserSettingsRecorded: true,
            Flags: "1".into(),
            ..Default::default()
        };
        let online = "https://example.com/pac";
        let current = conn(5, "", online);
        assert_eq!(
            restore_options(&backup, &current, Some("localhost:1080"), Some(PAC), Some(online)),
            vec![ConnOption::Flags(1), ConnOption::AutoConfigUrl(None)]
        );
    }
}
