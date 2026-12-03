//! ss-core: 非 GUI 的核心逻辑（对应 C# 客户端的 `Controller` / `Model` / 部分非窗口服务）。
//!
//! 模块划分参考自 shadowsocks-csharp：
//! - [`config`]     ← Model/Configuration.cs + Model/Server.cs
//! - [`ssengine`]   ← Controller/Service/{TCPRelay,UDPRelay,Listener}.cs（由 shadowsocks-service crate 承担）
//! - [`plugin`]     ← Controller/Service/Sip003Plugin.cs
//! - [`pac`]        ← Controller/Service/{PACServer,PACDaemon}.cs
//! - [`sysproxy`]   ← Controller/System/SystemProxy.cs + Util/SystemProxy/Sysproxy.cs
//! - [`controller`] ← Controller/ShadowsocksController.cs
//! - [`startup`]    ← Controller/System/AutoStartup.cs + Program.cs 单实例互斥
//! - [`protocol`]   ← Controller/System/ProtocolHandler.cs（ss:// 协议关联）
//! - [`ipc`]        ← Controller/Service/IPCService.cs（本机实例间命名管道转发）
//! - [`logging`]    ← NLog 相关（改为 tracing）
//! - [`net`]        ← ShadowsocksController.GetHttpClient()（订阅 / 更新检查共用的下载器）
//! - [`subscription`] ← Controller/Service/OnlineConfigResolver.cs（SIP008 订阅）
//! - [`hotkey`]     ← Controller/System/Hotkeys/HotKeys.cs（全局热键解析/格式化/重复校验）

pub mod config;
pub mod controller;
pub mod hotkey;
pub mod ipc;
pub mod logging;
pub mod net;
pub mod pac;
pub mod plugin;
pub mod protocol;
pub mod qrcode;
pub mod ssengine;
pub mod startup;
pub mod strategy;
pub mod subscription;
pub mod sysproxy;
pub mod traffic;
pub mod update;

pub const APP_NAME: &str = "Shadowsocks Rust";
/// 项目仓库地址（与 `Cargo.toml` 的 `[workspace.package].repository` 保持一致）。
pub const REPO_URL: &str = env!("CARGO_PKG_REPOSITORY");
/// 显示用版本（托盘提示、日志）。
pub const APP_VERSION: &str = concat!("ss-rust/", env!("CARGO_PKG_VERSION"));
/// 写入 `gui-config.json` 的 `version`：四段纯数字（如 `0.2.0.0`）。
///
/// C# 版的 `Configuration.Process` 用 `new Version(config.version)` 解析它，
/// `ss-rust/0.2.0` 这种形式会让两个客户端共用目录时 C# 版启动即崩。
pub const CONFIG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR"),
    ".",
    env!("CARGO_PKG_VERSION_PATCH"),
    ".0"
);

/// 程序所在目录（便携式，gui-config.json / pac.txt 均存于此，与 C# 版一致）。
pub fn working_dir() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}
