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
//! - [`logging`]    ← NLog 相关（改为 tracing）

pub mod config;
pub mod controller;
pub mod logging;
pub mod pac;
pub mod plugin;
pub mod ssengine;
pub mod startup;
pub mod sysproxy;

pub const APP_NAME: &str = "Shadowsocks Rust";
pub const APP_VERSION: &str = concat!("ss-rust/", env!("CARGO_PKG_VERSION"));

/// 程序所在目录（便携式，gui-config.json / pac.txt 均存于此，与 C# 版一致）。
pub fn working_dir() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}
