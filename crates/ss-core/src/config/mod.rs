//! 配置模型：与 C# 客户端的 `gui-config.json` 字段级兼容。
//!
//! 字段名一律沿用 C# 序列化输出（JSON.NET 按字段名原样输出），
//! 因此 C# 版与本程序可互换读取对方落盘的配置文件。

// 字段名保持 C# 原样（JSON 兼容），不按 Rust 命名风格重命名
#![allow(non_snake_case)]

mod server;

pub use server::{Server, SERVER_DEFAULT_METHOD, SERVER_DEFAULT_PORT};

use serde::{Deserialize, Serialize};
use std::path::Path;

const CONFIG_FILE: &str = "gui-config.json";

// ---------------------------------------------------------------------------
// 宽松反序列化：C# 版用 JSON.NET，null / 数字 / 数字字符串都能读进对应字段。
// serde 默认遇到 `"localPort": "1080"` 或 `"remarks": null` 会让整份配置解析失败，
// 这里对齐 JSON.NET 的宽容度，保证旧配置能直接迁移。
// ---------------------------------------------------------------------------

/// 字符串字段：null / 数字 / 布尔一律当作文本。
pub(crate) fn deserialize_string_lenient<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Null => Ok(String::new()),
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Bool(b) => Ok(b.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "expected a string, got {other}"
        ))),
    }
}

/// 整数字段：数值或数值字符串（`"1080"`）均可；越界仍然报错。
macro_rules! lenient_number {
    ($name:ident, $ty:ty) => {
        pub(crate) fn $name<'de, D>(deserializer: D) -> Result<$ty, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            use serde::Deserialize;
            let value = serde_json::Value::deserialize(deserializer)?;
            let parsed = match &value {
                serde_json::Value::Number(n) => n
                    .as_u64()
                    .and_then(|v| <$ty>::try_from(v).ok())
                    .or_else(|| n.as_i64().and_then(|v| <$ty>::try_from(v).ok()))
                    // JSON 里整数值的浮点写法（`1080.0`）：as_u64/as_i64 都拿不到，
                    // 按 f64 兜底；非整数值（`1080.5`）与越界仍然报错
                    .or_else(|| {
                        n.as_f64()
                            .filter(|f| f.fract() == 0.0)
                            .and_then(|f| <$ty>::try_from(f as i128).ok())
                    }),
                serde_json::Value::String(s) => s.trim().parse::<$ty>().ok(),
                // 与 JSON.NET 一致：值类型遇到 null 保留默认值
                serde_json::Value::Null => Some(<$ty>::default()),
                _ => None,
            };
            parsed.ok_or_else(|| serde::de::Error::custom(format!("invalid number {value}")))
        }
    };
}

lenient_number!(deserialize_u8_lenient, u8);
lenient_number!(deserialize_u16_lenient, u16);
lenient_number!(deserialize_u32_lenient, u32);
lenient_number!(deserialize_i32_lenient, i32);

/// 服务器超时上限（秒），对应 `Server.MaxServerTimeoutSec`。
pub const MAX_SERVER_TIMEOUT_SEC: u32 = 20;
/// 转发代理超时上限（秒），对应 `ForwardProxyConfig.MaxProxyTimeoutSec`。
pub const MAX_PROXY_TIMEOUT_SEC: u32 = 10;

// ---------------------------------------------------------------------------
// 嵌套配置（对应 Model/ 下的小配置类）
// ---------------------------------------------------------------------------

/// 对应 `Model/HotkeyConfig.cs`。格式：`Ctrl+Shift+X`。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub SwitchSystemProxy: String,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub SwitchSystemProxyMode: String,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub SwitchAllowLan: String,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub ShowLogs: String,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub ServerMoveUp: String,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub ServerMoveDown: String,
    pub RegHotkeysAtStartup: bool,
}

/// 正向代理设置无效的原因（对应 C# `ForwardProxyViewModel` 的校验规则，文案由界面层翻译）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ForwardProxyError {
    #[error("proxy address is blank")]
    BlankAddress,
    #[error("proxy port is out of range (0, 65535]")]
    PortOutOfRange,
    #[error("username and password must be provided together")]
    IncompleteAuth,
}

/// 对应 `Model/ForwardProxyConfig.cs`。`proxyType`: 0 = SOCKS5, 1 = HTTP。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ForwardProxyConfig {
    pub useProxy: bool,
    #[serde(deserialize_with = "deserialize_u8_lenient")]
    pub proxyType: u8,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub proxyServer: String,
    #[serde(deserialize_with = "deserialize_u16_lenient")]
    pub proxyPort: u16,
    #[serde(deserialize_with = "deserialize_u32_lenient")]
    pub proxyTimeout: u32,
    pub useAuth: bool,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub authUser: String,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub authPwd: String,
}

impl ForwardProxyConfig {
    pub const PROXY_SOCKS5: u8 = 0;
    pub const PROXY_HTTP: u8 = 1;

    /// 对应 C# `CheckConfig()`：`proxyType` 越界时回到 SOCKS5。
    pub fn check_config(&mut self) {
        if self.proxyType > Self::PROXY_HTTP {
            self.proxyType = Self::PROXY_SOCKS5;
        }
    }

    /// 对应 C# `ForwardProxyViewModel` 的校验：启用时地址非空、端口在 (0, 65535]、
    /// 用户名与密码必须同时提供。`proxyTimeout` 不校验——引擎没有对应的旋钮，
    /// 这个字段只为配置兼容而保留（见 README 的已知限制）。
    pub fn validate(&self) -> Result<(), ForwardProxyError> {
        if !self.useProxy {
            return Ok(());
        }
        if self.proxyServer.trim().is_empty() {
            return Err(ForwardProxyError::BlankAddress);
        }
        if self.proxyPort == 0 {
            return Err(ForwardProxyError::PortOutOfRange);
        }
        if self.authUser.trim().is_empty() != self.authPwd.is_empty() {
            return Err(ForwardProxyError::IncompleteAuth);
        }
        Ok(())
    }

    /// 是否要带认证：用户名与密码都有才算。C# 的窗口从不设置 `useAuth`，这里不依赖它。
    pub fn has_auth(&self) -> bool {
        !self.authUser.trim().is_empty() && !self.authPwd.is_empty()
    }
}

impl Default for ForwardProxyConfig {
    fn default() -> Self {
        Self {
            useProxy: false,
            proxyType: 0,
            proxyServer: String::new(),
            proxyPort: 0,
            proxyTimeout: 3,
            useAuth: false,
            authUser: String::new(),
            authPwd: String::new(),
        }
    }
}

/// 对应 `Model/LogViewerConfig.cs`（仅保留布尔项与日志窗口几何；字体/颜色由
/// 本程序 GUI 自理，旧文件中的对应字段反序列化时忽略）。
///
/// 几何字段为本程序新增：`left`/`top`/`width`/`height`/`maximized`，默认
/// 0/0/0/0/false，宽或高为 0 表示从未保存过窗口位置。旧配置文件里残留的
/// `toolbarShown` 键会被反序列化忽略（未开 `deny_unknown_fields`），不影响加载。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LogViewerConfig {
    pub topMost: bool,
    pub wrapText: bool,
    pub left: i32,
    pub top: i32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

// ---------------------------------------------------------------------------
// 主配置
// ---------------------------------------------------------------------------

/// 对应 `Model/Configuration.cs`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiConfig {
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub version: String,
    pub configs: Vec<Server>,
    pub onlineConfigSource: Vec<String>,

    /// 设定了 strategy 时 index 被忽略
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub strategy: String,
    #[serde(deserialize_with = "deserialize_i32_lenient")]
    pub index: i32,
    pub global: bool,
    pub enabled: bool,
    pub shareOverLan: bool,
    pub firstRun: bool,
    #[serde(deserialize_with = "deserialize_u16_lenient")]
    pub localPort: u16,
    pub portableMode: bool,
    pub showPluginOutput: bool,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub pacUrl: String,

    pub useOnlinePac: bool,
    pub secureLocalPac: bool,
    pub regeneratePacOnUpdate: bool,
    pub autoCheckUpdate: bool,
    pub checkPreRelease: bool,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub skippedUpdateVersion: String,
    pub isVerboseLogging: bool,

    // ---- 隐藏选项（hidden options）----
    pub isIPv6Enabled: bool,
    pub generateLegacyUrl: bool,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub geositeUrl: String,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub geositeSha256sumUrl: String,
    pub geositeDirectGroups: Vec<String>,
    pub geositeProxiedGroups: Vec<String>,
    pub geositePreferDirect: bool,
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub userAgent: String,

    pub logViewer: LogViewerConfig,
    pub proxy: ForwardProxyConfig,
    pub hotkey: HotkeyConfig,

    // ---- 本程序新增（C# 版会忽略未知字段，双向迁移安全）----
    /// PAC HTTP 服务独立端口。C# 版在主端口复用嗅探分发；引擎的 SOCKS 端口
    /// 无法插入自定义路径，故 PAC 单独监听。
    #[serde(deserialize_with = "deserialize_u16_lenient")]
    pub pacPort: u16,
    /// 界面语言（如 `en`、`zh-CN`）。空 = 跟随系统 UI 语言。
    #[serde(deserialize_with = "deserialize_string_lenient")]
    pub language: String,
}

impl Default for GuiConfig {
    fn default() -> Self {
        Self {
            version: crate::CONFIG_VERSION.to_string(),
            configs: Vec::new(),
            onlineConfigSource: Vec::new(),
            strategy: String::new(),
            index: 0,
            global: false,
            enabled: false,
            shareOverLan: false,
            firstRun: true,
            localPort: 1080,
            portableMode: true,
            showPluginOutput: false,
            pacUrl: String::new(),
            useOnlinePac: false,
            secureLocalPac: true,
            regeneratePacOnUpdate: true,
            autoCheckUpdate: false,
            checkPreRelease: false,
            skippedUpdateVersion: String::new(),
            isVerboseLogging: false,
            isIPv6Enabled: false,
            generateLegacyUrl: false,
            geositeUrl: String::new(),
            geositeSha256sumUrl: String::new(),
            geositeDirectGroups: vec![
                "private".to_string(),
                "cn".to_string(),
                "geolocation-!cn@cn".to_string(),
            ],
            geositeProxiedGroups: vec!["geolocation-!cn".to_string()],
            geositePreferDirect: false,
            userAgent: "ShadowsocksWindows/$version".to_string(),
            logViewer: LogViewerConfig::default(),
            proxy: ForwardProxyConfig::default(),
            hotkey: HotkeyConfig::default(),
            pacPort: 8090,
            language: String::new(),
        }
    }
}

impl GuiConfig {
    pub fn current_server(&self) -> Option<&Server> {
        self.configs.get(self.index.max(0) as usize)
    }

    pub fn current_server_or_default(&self) -> Server {
        self.current_server().cloned().unwrap_or_default()
    }

    /// 启用在线 PAC 且填了地址时返回它：在线 PAC 优先于本地 PAC 服务
    /// （对应 C# `SystemProxy.Update` 里 `config.useOnlinePac ? config.pacUrl : null`）。
    pub fn online_pac_url(&self) -> Option<&str> {
        if self.useOnlinePac && !self.pacUrl.is_empty() {
            Some(self.pacUrl.as_str())
        } else {
            None
        }
    }

    /// 对应 C# 的 `config.userAgentString`：`userAgent` 里的 `$version` 换成配置里的
    /// `version`（如 `ShadowsocksWindows/0.2.0.0`）。`userAgent` 为空时用默认模板。
    pub fn user_agent_string(&self) -> String {
        let template = if self.userAgent.trim().is_empty() {
            "ShadowsocksWindows/$version"
        } else {
            &self.userAgent
        };
        template.replace("$version", &self.version)
    }

    /// 对应 `Configuration.Load()`：读取配置文件，失败则返回默认配置。
    /// 无论哪个分支，返回前都会经过 [`GuiConfig::process`]（C# 中由调用方紧跟调用）。
    ///
    /// 文件无法解析时先复制为 `gui-config.json.bak`，避免之后的保存把用户
    /// 原有的服务器列表覆盖掉。
    pub fn load(dir: &Path) -> GuiConfig {
        let path = dir.join(CONFIG_FILE);
        let mut cfg = match std::fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<GuiConfig>(&content) {
                Ok(cfg) => cfg,
                Err(e) => {
                    tracing::error!("failed to parse {}: {e}", path.display());
                    let backup = dir.join(format!("{CONFIG_FILE}.bak"));
                    match std::fs::copy(&path, &backup) {
                        Ok(_) => tracing::info!("unreadable config kept as {}", backup.display()),
                        Err(e) => tracing::warn!("failed to back up config: {e}"),
                    }
                    Self::default()
                }
            },
            // 文件不存在是正常的首次运行；其他读错误也只记日志
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!("failed to read {}: {e}", path.display());
                Self::default()
            }
            Err(_) => Self::default(),
        };
        cfg.process();
        cfg
    }

    /// 当前生效的负载策略；`strategy` 为空或未知时返回 `None`（单服模式）。
    pub fn active_strategy(&self) -> Option<crate::strategy::LoadStrategy> {
        crate::strategy::LoadStrategy::from_id(&self.strategy)
    }

    /// 至少有一台填了地址的服务器（对应 C# `Configuration.CheckServer` 前置判断）。
    pub fn has_configured_servers(&self) -> bool {
        self.configs.iter().any(|s| !s.is_unconfigured())
    }

    /// 对应 `Configuration.Process()`：加载后的规范化。
    pub fn process(&mut self) {
        self.version = crate::CONFIG_VERSION.to_string();
        if self.configs.is_empty() {
            self.configs.push(Server::default());
        }
        // 未知策略 ID 清空（回退单服语义；合法策略见 crate::strategy）
        if !self.strategy.is_empty() && crate::strategy::LoadStrategy::from_id(&self.strategy).is_none() {
            self.strategy.clear();
        }
        if self.index == -1 && self.strategy.is_empty() {
            self.index = 0;
        }
        if self.index >= self.configs.len() as i32 {
            self.index = self.configs.len() as i32 - 1;
        }
        // 策略模式下 index 语义为 -1（C# 语义），不能被钳回 0
        if self.strategy.is_empty() {
            if self.index < 0 {
                self.index = 0;
            }
        } else if self.index < -1 {
            self.index = -1;
        }
        // 对应 C# Process 里的 config.proxy.CheckConfig()
        self.proxy.check_config();
        // 端口缺失/损坏（null → 0）时回到默认值；PAC 端口不得与主端口相同
        if self.localPort == 0 {
            self.localPort = 1080;
        }
        if self.pacPort == 0 || self.pacPort == self.localPort {
            self.pacPort = if self.localPort == 8090 { 8091 } else { 8090 };
        }
    }

    /// 对应 `Configuration.Save()` 开头的 `SortByOnlineConfig`：无分组服务器排前
    /// （组内与组间均保持原相对顺序）。
    ///
    /// 同时重映射 `index`，保证排序后选中的仍是同一台服务器；否则内存中的下标
    /// 与落盘顺序不一致，重启后选中项会漂移。
    pub fn sort_servers(&mut self) {
        let selected = usize::try_from(self.index).ok();
        let mut indexed: Vec<(usize, Server)> = self.configs.drain(..).enumerate().collect();
        indexed.sort_by_key(|(_, server)| !server.group.is_empty());
        if let Some(old) = selected {
            if let Some(new) = indexed.iter().position(|(i, _)| *i == old) {
                self.index = new as i32;
            }
        }
        self.configs = indexed.into_iter().map(|(_, server)| server).collect();
    }

    /// 对应 `Configuration.Save()`。
    pub fn save(&mut self, dir: &Path) -> std::io::Result<()> {
        self.sort_servers();

        let path = dir.join(CONFIG_FILE);
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        // 先写临时文件再原子替换，避免崩溃损坏配置
        let tmp = dir.join(format!("{CONFIG_FILE}.tmp"));
        std::fs::write(&tmp, json.as_bytes())?;
        std::fs::rename(&tmp, &path)
    }
}

/// 读取磁盘上 `gui-config.json` 里的 `version` 字段（用于升级后首次启动的版本迁移）。
///
/// 宽容解析：字符串原样返回；数字转成字符串；文件不存在、解析失败或没有该字段返回 `None`。
pub fn saved_version_on_disk(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(CONFIG_FILE)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    match value.get("version")? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 校验（对应 Configuration.Check* 抛异常逻辑）
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("port out of range")]
    PortOutOfRange,
    #[error("port can't be 8123")]
    ReservedPort,
    #[error("password can not be blank")]
    BlankPassword,
    #[error("server IP can not be blank")]
    BlankServer,
    #[error("timeout is invalid, it should not exceed {0} seconds")]
    InvalidTimeout(u32),
}

pub fn check_port(port: u16) -> Result<(), ConfigError> {
    if port == 0 {
        return Err(ConfigError::PortOutOfRange);
    }
    Ok(())
}

pub fn check_local_port(port: u16) -> Result<(), ConfigError> {
    check_port(port)?;
    if port == 8123 {
        return Err(ConfigError::ReservedPort);
    }
    Ok(())
}

pub fn check_timeout(timeout: u32, max: u32) -> Result<(), ConfigError> {
    if timeout == 0 || timeout > max {
        return Err(ConfigError::InvalidTimeout(max));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_matches_csharp_defaults() {
        let c = GuiConfig::default();
        assert_eq!(c.localPort, 1080);
        assert!(c.portableMode);
        assert!(c.secureLocalPac);
        assert!(c.regeneratePacOnUpdate);
        assert!(c.firstRun);
        assert_eq!(c.geositeDirectGroups, ["private", "cn", "geolocation-!cn@cn"]);
        assert_eq!(c.geositeProxiedGroups, ["geolocation-!cn"]);
        assert_eq!(c.proxy.proxyTimeout, 3);
        assert_eq!(c.proxy.proxyType, 0);
    }

    /// C# 版落盘的真实 JSON 结构片段，验证兼容读取。
    #[test]
    fn parses_csharp_json() {
        let json = r#"{
          "version": "4.4.1.0",
          "configs": [
            {
              "server": "192.168.100.1",
              "server_port": 8888,
              "password": "test",
              "method": "aes-256-gcm",
              "plugin": "obfs-local",
              "plugin_opts": "obfs=http",
              "plugin_args": "",
              "remarks": " Remarks 测试 ",
              "group": "G",
              "timeout": 5,
              "warnLegacyUrl": false
            }
          ],
          "onlineConfigSource": [],
          "strategy": "",
          "index": 0,
          "global": false,
          "enabled": true,
          "shareOverLan": false,
          "firstRun": false,
          "localPort": 1080,
          "portableMode": true,
          "showPluginOutput": false,
          "pacUrl": "",
          "useOnlinePac": false,
          "secureLocalPac": true,
          "regeneratePacOnUpdate": true,
          "autoCheckUpdate": false,
          "checkPreRelease": false,
          "skippedUpdateVersion": "",
          "isVerboseLogging": false,
          "isIPv6Enabled": false,
          "generateLegacyUrl": false,
          "geositeUrl": "",
          "geositeSha256sumUrl": "",
          "geositeDirectGroups": ["private","cn","geolocation-!cn@cn"],
          "geositeProxiedGroups": ["geolocation-!cn"],
          "geositePreferDirect": false,
          "userAgent": "ShadowsocksWindows/4.4.1.0",
          "logViewer": {
            "topMost": true, "wrapText": false, "toolbarShown": false,
            "Font": {"Name": "Consolas"}, "BackgroundColor": "Black"
          },
          "proxy": {"useProxy": false, "proxyType": 0, "proxyServer": "", "proxyPort": 0,
                    "proxyTimeout": 3, "useAuth": false, "authUser": "", "authPwd": ""},
          "hotkey": {"SwitchSystemProxy": "", "SwitchSystemProxyMode": "", "SwitchAllowLan": "",
                     "ShowLogs": "", "ServerMoveUp": "", "ServerMoveDown": "",
                     "RegHotkeysAtStartup": false}
        }"#;
        let cfg: GuiConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.enabled);
        assert!(cfg.logViewer.topMost);
        // 旧文件含已删掉的 toolbarShown、不含几何字段：能加载且几何回到从未保存的默认值
        assert_eq!((cfg.logViewer.left, cfg.logViewer.width), (0, 0.0));
        let s = &cfg.configs[0];
        assert_eq!(s.server, "192.168.100.1");
        assert_eq!(s.server_port, 8888);
        assert_eq!(s.plugin, "obfs-local");
        assert_eq!(s.plugin_opts, "obfs=http");
        assert_eq!(s.timeout, 5);
        assert_eq!(cfg.current_server().unwrap().method, "aes-256-gcm");
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let json = r#"{"localPort": 8388, "futureField": [1,2,3]}"#;
        let cfg: GuiConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.localPort, 8388);
    }

    #[test]
    fn save_roundtrip_keeps_compatible_shape() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = GuiConfig::default();
        cfg.configs.push(Server::default());
        cfg.firstRun = false;
        cfg.save(dir.path()).unwrap();
        let reloaded: GuiConfig =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap())
                .unwrap();
        assert_eq!(reloaded.localPort, cfg.localPort);
        assert_eq!(reloaded.configs.len(), 1);
        assert!(!reloaded.firstRun);
    }

    #[test]
    fn sort_by_online_config_groups_last() {
        let mut cfg = GuiConfig::default();
        let s = |server: &str, group: &str| Server {
            server: server.into(),
            group: group.into(),
            ..Default::default()
        };
        cfg.configs = vec![s("a", "G1"), s("b", ""), s("c", "G2"), s("d", "")];
        let dir = tempfile::tempdir().unwrap();
        cfg.save(dir.path()).unwrap();
        let reloaded: GuiConfig =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap())
                .unwrap();
        let servers: Vec<&str> = reloaded.configs.iter().map(|s| s.server.as_str()).collect();
        assert_eq!(servers, ["b", "d", "a", "c"]);
    }

    /// 排序后选中的服务器不能变：否则重启后（从排序后的文件加载）选中项会漂移。
    #[test]
    fn save_keeps_selected_server_after_sorting() {
        let mut cfg = GuiConfig::default();
        let s = |server: &str, group: &str| Server {
            server: server.into(),
            group: group.into(),
            ..Default::default()
        };
        cfg.configs = vec![s("a", "G1"), s("b", ""), s("c", "G2"), s("d", "")];
        cfg.index = 2; // c
        let dir = tempfile::tempdir().unwrap();
        cfg.save(dir.path()).unwrap();
        assert_eq!(cfg.index, 3);
        let reloaded = GuiConfig::load(dir.path());
        assert_eq!(reloaded.current_server().unwrap().server, "c");
    }

    /// JSON.NET 对类型很宽容：数字字符串 / null 不能让整份配置解析失败。
    #[test]
    fn lenient_types_like_json_net() {
        let json = r#"{
          "version": 4, "strategy": null, "index": "0", "localPort": "1080", "pacPort": null,
          "pacUrl": null, "userAgent": 1,
          "configs": [{"server": "example.com", "server_port": "8388", "password": "p",
                       "method": "aes-256-gcm", "plugin": null, "plugin_args": 5, "timeout": "7"}],
          "proxy": {"proxyType": "1", "proxyPort": "8080", "proxyTimeout": 3}
        }"#;
        let mut cfg: GuiConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.version, "4");
        assert!(cfg.strategy.is_empty() && cfg.pacUrl.is_empty());
        assert_eq!(cfg.localPort, 1080);
        assert_eq!(cfg.userAgent, "1");
        let server = &cfg.configs[0];
        assert_eq!(server.server_port, 8388);
        assert_eq!(server.timeout, 7);
        assert_eq!(server.plugin_args, "5");
        assert!(server.plugin.is_empty());
        assert_eq!(cfg.proxy.proxyType, 1);
        assert_eq!(cfg.proxy.proxyPort, 8080);
        // null 的 pacPort 落到 0，由 process() 回到默认值
        cfg.process();
        assert_eq!(cfg.pacPort, 8090);
    }

    #[test]
    fn malformed_numbers_still_fail() {
        assert!(serde_json::from_str::<GuiConfig>(r#"{"localPort": 70000}"#).is_err());
        assert!(serde_json::from_str::<GuiConfig>(r#"{"localPort": "abc"}"#).is_err());
        assert!(serde_json::from_str::<GuiConfig>(r#"{"configs": [{"server_port": -1}]}"#).is_err());
    }

    #[test]
    fn integral_float_ports_parse_but_fractions_fail() {
        // JSON 里整数值的浮点写法（`1080.0`）不能让整份配置退回默认
        let cfg: GuiConfig = serde_json::from_str(r#"{"localPort": 1080.0}"#).unwrap();
        assert_eq!(cfg.localPort, 1080);
        assert!(serde_json::from_str::<GuiConfig>(r#"{"localPort": 1080.5}"#).is_err());
    }

    #[test]
    fn zero_or_conflicting_pac_port_is_healed() {
        let mut cfg: GuiConfig = serde_json::from_str(r#"{"localPort": 8090, "pacPort": 0}"#).unwrap();
        cfg.process();
        assert_eq!(cfg.localPort, 8090);
        assert_eq!(cfg.pacPort, 8091);

        let mut cfg: GuiConfig = serde_json::from_str(r#"{"pacPort": 1080}"#).unwrap();
        cfg.process();
        assert_eq!(cfg.pacPort, 8090);
    }

    /// 落盘的 `version` 必须是四段 0–65535 的整数：C# 版启动时用
    /// `new Version(config.version)` 解析它，两个客户端共用目录时不能让它崩。
    #[test]
    fn saved_version_is_a_four_part_number() {
        let dir = tempfile::tempdir().unwrap();
        GuiConfig::default().save(dir.path()).unwrap();
        let reloaded = GuiConfig::load(dir.path());
        let parts: Vec<&str> = reloaded.version.split('.').collect();
        assert_eq!(parts.len(), 4, "version = {}", reloaded.version);
        for part in parts {
            let parsed = part.parse::<u16>();
            assert!(parsed.is_ok(), "{part:?} in {} is not 0-65535", reloaded.version);
        }
        assert_eq!(reloaded.version, format!("{}.0", env!("CARGO_PKG_VERSION")));
        // 显示用的版本仍带程序名前缀
        assert_eq!(crate::APP_VERSION, format!("ss-rust/{}", env!("CARGO_PKG_VERSION")));
    }

    /// M1 落盘的 `ss-rust/0.1.0` 在加载时被改写成四段数字。
    #[test]
    fn legacy_prefixed_version_is_rewritten_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = GuiConfig {
            version: "ss-rust/0.1.0".to_string(),
            ..Default::default()
        };
        cfg.save(dir.path()).unwrap();
        let reloaded = GuiConfig::load(dir.path());
        assert_eq!(reloaded.version, crate::CONFIG_VERSION);
        assert!(!reloaded.version.contains('/'));
    }

    /// 正向代理：越界的 proxyType 回到 SOCKS5；启用时的校验规则同 C# 的窗口。
    #[test]
    fn forward_proxy_is_normalized_and_validated() {
        let mut cfg = GuiConfig {
            proxy: ForwardProxyConfig {
                useProxy: true,
                proxyType: 7,
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.process();
        assert_eq!(cfg.proxy.proxyType, ForwardProxyConfig::PROXY_SOCKS5);
        assert_eq!(cfg.proxy.validate(), Err(ForwardProxyError::BlankAddress));

        let valid = ForwardProxyConfig {
            useProxy: true,
            proxyType: ForwardProxyConfig::PROXY_HTTP,
            proxyServer: " 127.0.0.1 ".into(),
            proxyPort: 8080,
            ..Default::default()
        };
        assert_eq!(valid.validate(), Ok(()));
        assert!(!valid.has_auth());

        let no_port = ForwardProxyConfig {
            proxyServer: "p".into(),
            useProxy: true,
            ..Default::default()
        };
        assert_eq!(no_port.validate(), Err(ForwardProxyError::PortOutOfRange));

        for (user, pass) in [("u", ""), ("  ", "secret")] {
            let partial = ForwardProxyConfig {
                useProxy: true,
                proxyServer: "p".into(),
                proxyPort: 1,
                authUser: user.into(),
                authPwd: pass.into(),
                ..Default::default()
            };
            assert_eq!(partial.validate(), Err(ForwardProxyError::IncompleteAuth), "{user:?}/{pass:?}");
            assert!(!partial.has_auth());
        }
        let authed = ForwardProxyConfig {
            useProxy: true,
            proxyServer: "p".into(),
            proxyPort: 1,
            authUser: "u".into(),
            authPwd: "secret".into(),
            ..Default::default()
        };
        assert_eq!(authed.validate(), Ok(()));
        assert!(authed.has_auth());

        // 未启用：怎么填都不算错
        let off = ForwardProxyConfig::default();
        assert_eq!(off.validate(), Ok(()));
    }

    /// 在线 PAC 只在开关打开且地址非空时生效，否则回到本地 PAC。
    #[test]
    fn online_pac_takes_precedence_only_when_configured() {
        let cfg = GuiConfig {
            pacUrl: "https://example.com/pac".into(),
            ..Default::default()
        };
        assert_eq!(cfg.online_pac_url(), None, "switch off: local PAC");
        let cfg = GuiConfig {
            pacUrl: "https://example.com/pac".into(),
            useOnlinePac: true,
            ..Default::default()
        };
        assert_eq!(cfg.online_pac_url(), Some("https://example.com/pac"));
        let cfg = GuiConfig {
            pacUrl: String::new(),
            useOnlinePac: true,
            ..Default::default()
        };
        assert_eq!(cfg.online_pac_url(), None, "no URL: local PAC");
    }

    /// User-Agent 与 C# 一致：`$version` 换成配置里的四段版本号。
    #[test]
    fn user_agent_substitutes_the_config_version() {
        let mut cfg = GuiConfig::default();
        cfg.process();
        assert_eq!(cfg.user_agent_string(), format!("ShadowsocksWindows/{}", crate::CONFIG_VERSION));
        cfg.userAgent = "MyClient/$version (fork)".into();
        assert_eq!(cfg.user_agent_string(), format!("MyClient/{} (fork)", crate::CONFIG_VERSION));
        cfg.userAgent = "   ".into();
        assert_eq!(cfg.user_agent_string(), format!("ShadowsocksWindows/{}", crate::CONFIG_VERSION));
    }

    #[test]
    fn saved_version_on_disk_handles_string_number_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = saved_version_on_disk(dir.path());

        std::fs::write(dir.path().join(CONFIG_FILE), r#"{"version":"0.1.0.0"}"#).unwrap();
        let as_str = saved_version_on_disk(dir.path());

        std::fs::write(dir.path().join(CONFIG_FILE), r#"{"version":4}"#).unwrap();
        let as_num = saved_version_on_disk(dir.path());

        std::fs::write(dir.path().join(CONFIG_FILE), r#"{"localPort":1080}"#).unwrap();
        let no_field = saved_version_on_disk(dir.path());

        std::fs::write(dir.path().join(CONFIG_FILE), "{invalid").unwrap();
        let bad_json = saved_version_on_disk(dir.path());

        assert_eq!(
            (missing, as_str, as_num, no_field, bad_json),
            (None, Some("0.1.0.0".into()), Some("4".into()), None, None)
        );
    }

    /// 无法解析的配置先留底，避免之后的保存把用户原有服务器列表覆盖掉。
    #[test]
    fn unreadable_config_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CONFIG_FILE), "{ not json").unwrap();
        let cfg = GuiConfig::load(dir.path());
        assert_eq!(cfg.configs.len(), 1);
        assert!(dir.path().join(CONFIG_FILE).exists());
        assert!(dir.path().join(format!("{CONFIG_FILE}.bak")).exists());
    }

    /// 策略模式：合法策略保留 `index == -1`（B2）；未知策略清空并回退 `index == 0`。
    #[test]
    fn process_keeps_index_minus_one_in_strategy_mode() {
        let json = r#"{
          "strategy": "com.shadowsocks.strategy.ha", "index": -1,
          "configs": [
            {"server": "a.example.com", "server_port": 8388, "password": "p", "method": "aes-256-gcm"},
            {"server": "b.example.com", "server_port": 8389, "password": "p", "method": "aes-256-gcm"}
          ]
        }"#;
        let mut cfg: GuiConfig = serde_json::from_str(json).unwrap();
        cfg.process();
        assert_eq!(
            (
                cfg.strategy.as_str(),
                cfg.index,
                cfg.active_strategy(),
                cfg.has_configured_servers(),
            ),
            (
                "com.shadowsocks.strategy.ha",
                -1,
                Some(crate::strategy::LoadStrategy::HighAvailability),
                true,
            )
        );

        // 未知策略被清空：index == -1 失去策略语义，回退到第 0 台
        let mut cfg: GuiConfig =
            serde_json::from_str::<GuiConfig>(r#"{"strategy": "nope", "index": -1}"#).unwrap();
        cfg.process();
        assert_eq!(
            (cfg.strategy.as_str(), cfg.index, cfg.active_strategy(), cfg.has_configured_servers()),
            ("", 0, None, false)
        );
    }
}
