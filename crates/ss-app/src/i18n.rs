//! 界面语言：文案表在 `locales/{en,zh-CN}.yml`，由 `main.rs` 里的 `rust_i18n::i18n!`
//! 在编译期嵌入本 crate。
//!
//! - 取文案一律用 `t!("group.key")`（带变量：`t!("key", name = value)`）。新文案两种语言都要加，
//!   键集合的一致性由测试保证。
//! - 语言在配置加载后、托盘菜单构建前确定一次（[`init`]），之后各线程读全局 locale。
//!   托盘线程与 GPUI 主线程都只用 `t!`，不缓存文案。
//! - ss-core 不产生用户文案：它的结构化错误在这里翻译（[`error_message`]），服务器显示名由
//!   [`server_label`] 生成。
//!
//! `rust_i18n::set_locale` 是进程全局的，gpui-component 自己的文案（下拉框的"无数据"之类）
//! 也会随之切换——两者各有一套后端，互不覆盖。

use rust_i18n::t;

use ss_core::config::{ForwardProxyError, Server};
use ss_core::controller::{AppError, OnlineConfigError, UpdateDownloadError};
use ss_core::net::FetchError;
use ss_core::plugin::PluginError;
use ss_core::ssengine::EngineStartError;
use ss_core::subscription::ParseError;
use ss_core::update::UpdateCheckError;

/// 内置语言。
pub const LOCALES: &[&str] = &["en", "zh-CN"];
/// 找不到可用语言时的兜底。
const DEFAULT_LOCALE: &str = "en";

/// 语言选择结果（供调用方在日志系统就绪后再记录）。
#[derive(Debug, Clone)]
pub struct Language {
    /// 实际采用的语言
    pub locale: &'static str,
    /// 配置里填写的值（空 = 未指定）
    pub configured: String,
    /// 系统 UI 语言
    pub system: Option<&'static str>,
}

impl Language {
    /// 记录选择过程。须在日志系统初始化之后调用——`init` 运行时日志还不可用。
    pub fn log(&self) {
        tracing::info!(
            "current language is: {} (configured {:?}, system UI language {:?})",
            self.locale,
            self.configured,
            self.system
        );
        if !self.configured.is_empty() && !self.locale.eq_ignore_ascii_case(&self.configured) {
            tracing::warn!(
                "language {:?} is not available, using {}",
                self.configured,
                self.locale
            );
        }
    }
}

/// 配置加载后、构建托盘菜单前调用一次。
pub fn init(configured_language: &str) -> Language {
    let configured = configured_language.trim();
    let system = system_language();
    let locale = resolve_language(configured, system, LOCALES);
    rust_i18n::set_locale(locale);
    Language {
        locale,
        configured: configured.to_string(),
        system,
    }
}

/// 决定采用哪个语言标签：
/// 1. 配置里指定了 `language` 就用它，否则用系统 UI 语言；
/// 2. 先精确匹配，再按主语言匹配（`zh-Hant` → `zh-CN`、`en-GB` → `en`，对应 C# I18N 的
///    "Fallback to same language with different region"）；
/// 3. 都不匹配退回 `en`。
pub fn resolve_language<'a>(configured: &str, system: Option<&str>, available: &[&'a str]) -> &'a str {
    let configured = configured.trim();
    let candidate = if configured.is_empty() {
        system.unwrap_or("")
    } else {
        configured
    };
    available
        .iter()
        .copied()
        .find(|locale| locale.eq_ignore_ascii_case(candidate))
        .or_else(|| {
            available
                .iter()
                .copied()
                .find(|locale| {
                    primary(locale).eq_ignore_ascii_case(primary(candidate))
                })
        })
        .unwrap_or(DEFAULT_LOCALE)
}

/// 语言标签的主语言部分：`zh-Hant` → `zh`，`en-GB` → `en`。
fn primary(tag: &str) -> &str {
    tag.split('-').next().unwrap_or(tag)
}

/// 系统 UI 语言（BCP 47 标签）。只需区分文案表涉及的主语言，其余返回 `None` 由调用方兜底。
pub fn system_language() -> Option<&'static str> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
        // SAFETY: 无参数，只返回当前用户的 UI 语言 LANGID。
        let langid = unsafe { GetUserDefaultUILanguage() };
        langid_to_tag(langid)
    }
    #[cfg(not(windows))]
    None
}

/// LANGID → 语言标签：主语言在低 10 位，次语言在高 6 位。
/// 中文（0x04）按次语言分繁体（SUBLANG 1 台湾 / 3 香港 / 5 澳门）与简体（2 中国 / 4 新加坡）；
/// 英文（0x09）不细分。
fn langid_to_tag(langid: u16) -> Option<&'static str> {
    let primary = langid & 0x3FF;
    let sub = langid >> 10;
    match primary {
        0x04 => Some(match sub {
            1 | 3 | 5 => "zh-Hant",
            _ => "zh-Hans",
        }),
        0x09 => Some("en"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// ss-core 结构化错误 → 文案
// ---------------------------------------------------------------------------

/// 把控制器的错误翻译成当前语言（多个错误按行合并）。
pub fn error_message(error: &AppError) -> String {
    error_message_in(error, &rust_i18n::locale())
}

/// 同 [`error_message`]，显式指定语言（测试用）。
pub fn error_message_in(error: &AppError, locale: &str) -> String {
    match error {
        AppError::Multiple(errors) => errors
            .iter()
            .map(|e| error_message_in(e, locale))
            .collect::<Vec<_>>()
            .join("\n"),
        AppError::Engine(e) => match e {
            EngineStartError::EmptyServer => t!("error.empty_server", locale = locale).to_string(),
            EngineStartError::PortInUse(port) => {
                t!("error.port_in_use", locale = locale, port = port).to_string()
            }
            EngineStartError::PortReserved(port) => {
                t!("error.port_reserved", locale = locale, port = port).to_string()
            }
            EngineStartError::UnsupportedMethod { method } => {
                t!("error.unsupported_method", locale = locale, method = method).to_string()
            }
            EngineStartError::Other(message) => {
                t!("error.engine_other", locale = locale, message = message).to_string()
            }
            EngineStartError::InvalidForwardProxy(error) => {
                forward_proxy_error_message(error, locale)
            }
        },
        AppError::Pac(message) => {
            t!("error.pac_start_failed", locale = locale, message = message).to_string()
        }
        AppError::Plugin { plugin, source } => match source {
            PluginError::NotFound { .. } => {
                t!("error.plugin_not_found", locale = locale, plugin = plugin).to_string()
            }
            PluginError::EmptyServerAddress => t!("error.plugin_address_empty", locale = locale).to_string(),
            PluginError::Spawn { message, .. } | PluginError::Running { message, .. } => {
                t!("error.plugin_start_failed", locale = locale, plugin = plugin, message = message)
                    .to_string()
            }
        },
        AppError::Sysproxy(message) => {
            t!("error.sysproxy_failed", locale = locale, message = message).to_string()
        }
        AppError::Save(message) => {
            t!("error.save_failed", locale = locale, message = message).to_string()
        }
    }
}

/// 把下载器（订阅、更新检查）的错误翻译成指定语言的文案。
pub fn fetch_error_message_in(error: &FetchError, locale: &str) -> String {
    match error {
        FetchError::InvalidUrl(url, _) => {
            t!("error.fetch_invalid_url", locale = locale, url = url).to_string()
        }
        FetchError::Status(status) => {
            t!("error.fetch_status", locale = locale, status = status).to_string()
        }
        FetchError::Timeout => t!("error.fetch_timeout", locale = locale).to_string(),
        FetchError::TooLarge { limit } => {
            t!("error.fetch_too_large", locale = locale, limit = limit).to_string()
        }
        FetchError::Connect(message) => {
            t!("error.fetch_connect", locale = locale, message = message).to_string()
        }
        FetchError::TooManyRedirects => t!("error.fetch_redirects", locale = locale).to_string(),
        FetchError::Other(message) => {
            t!("error.fetch_other", locale = locale, message = message).to_string()
        }
    }
}

/// 正向代理设置不合法的原因（窗口校验与引擎启动错误共用）。
pub fn forward_proxy_error_message(error: &ForwardProxyError, locale: &str) -> String {
    match error {
        ForwardProxyError::BlankAddress => t!("forward.address_required", locale = locale).to_string(),
        ForwardProxyError::PortOutOfRange => t!("forward.port_range", locale = locale).to_string(),
        ForwardProxyError::IncompleteAuth => t!("forward.auth_pair", locale = locale).to_string(),
    }
}

/// 订阅更新失败的原因（下载或解析），显式指定语言。
pub fn online_config_error_message(error: &OnlineConfigError, locale: &str) -> String {
    match error {
        OnlineConfigError::Fetch(error) => fetch_error_message_in(error, locale),
        OnlineConfigError::Parse(error) => match error {
            ParseError::NotJson(_) => t!("error.sub_not_json", locale = locale).to_string(),
            ParseError::InvalidServer(message) => {
                t!("error.sub_invalid_server", locale = locale, message = message).to_string()
            }
            ParseError::Empty => t!("error.sub_empty", locale = locale).to_string(),
        },
    }
}

/// 更新检查失败的原因（当前语言）。
pub fn update_check_error_message(error: &UpdateCheckError) -> String {
    update_check_error_message_in(error, &rust_i18n::locale())
}

/// 更新检查失败的原因，显式指定语言（测试用）。
pub fn update_check_error_message_in(error: &UpdateCheckError, locale: &str) -> String {
    match error {
        UpdateCheckError::Disabled => t!("error.update_disabled", locale = locale).to_string(),
        UpdateCheckError::Fetch(err) => fetch_error_message_in(err, locale),
        UpdateCheckError::BadFeed(message) => {
            t!("error.update_bad_feed", locale = locale, message = message).to_string()
        }
    }
}

/// 更新附件下载失败的原因（当前语言）。
pub fn update_download_error_message(error: &UpdateDownloadError) -> String {
    update_download_error_message_in(error, &rust_i18n::locale())
}

/// 更新附件下载失败的原因，显式指定语言（测试用）。
pub fn update_download_error_message_in(error: &UpdateDownloadError, locale: &str) -> String {
    match error {
        UpdateDownloadError::NoZipAsset => {
            t!("error.update_no_zip_asset", locale = locale).to_string()
        }
        UpdateDownloadError::Failed(message) => {
            t!("error.update_download_failed", locale = locale, message = message).to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// 服务器显示名
// ---------------------------------------------------------------------------

/// 服务器在托盘与配置窗口里的显示名（对应 C# `Server.ToString()`）：
/// 未配置 → "新服务器"文案；否则 `host:port`，有备注时为 `备注 (host:port)`。
pub fn server_label(server: &Server) -> String {
    server_label_in(server, &rust_i18n::locale())
}

/// 负载策略的显示名（对应 C# `Strategy.Name`）：托盘服务器子菜单的策略项与 tooltip 第三行。
pub fn strategy_label(strategy: ss_core::strategy::LoadStrategy) -> String {
    strategy_label_in(strategy, &rust_i18n::locale())
}

/// 同 [`strategy_label`]，显式指定语言（测试用）。
pub fn strategy_label_in(strategy: ss_core::strategy::LoadStrategy, locale: &str) -> String {
    match strategy {
        ss_core::strategy::LoadStrategy::Balancing => {
            t!("tray.strategy_balancing", locale = locale).to_string()
        }
        ss_core::strategy::LoadStrategy::HighAvailability => {
            t!("tray.strategy_ha", locale = locale).to_string()
        }
    }
}

/// 同 [`server_label`]，显式指定语言（测试用）。
pub fn server_label_in(server: &Server, locale: &str) -> String {
    if server.is_unconfigured() {
        return t!("config.new_server", locale = locale).to_string();
    }
    let host_port = format!("{}:{}", server.formal_host_name(), server.server_port);
    if server.remarks.is_empty() {
        host_port
    } else {
        format!("{} ({host_port})", server.remarks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AVAILABLE: &[&str] = LOCALES;

    #[test]
    fn configured_language_wins_over_the_system_one() {
        assert_eq!(resolve_language("zh-CN", Some("en-US"), AVAILABLE), "zh-CN");
        assert_eq!(resolve_language("en", Some("zh-Hans"), AVAILABLE), "en");
        assert_eq!(resolve_language("  en  ", None, AVAILABLE), "en");
        // 配置了但没有的语言：退回默认，而不是跟着系统
        assert_eq!(resolve_language("fr", Some("zh-Hans"), AVAILABLE), "en");
    }

    #[test]
    fn blank_language_follows_the_system_ui_language() {
        assert_eq!(resolve_language("", Some("zh-Hans"), AVAILABLE), "zh-CN");
        assert_eq!(resolve_language("", Some("zh-Hant"), AVAILABLE), "zh-CN");
        assert_eq!(resolve_language("", Some("en-GB"), AVAILABLE), "en");
        assert_eq!(resolve_language("", Some("ja-JP"), AVAILABLE), "en");
        assert_eq!(resolve_language("", None, AVAILABLE), "en");
    }

    #[test]
    fn matching_ignores_case_but_never_crosses_primary_languages() {
        assert_eq!(resolve_language("ZH-cn", None, AVAILABLE), "zh-CN");
        assert_eq!(resolve_language("zh-TW", None, AVAILABLE), "zh-CN");
        assert_eq!(resolve_language("zhx", None, AVAILABLE), "en");
    }

    #[test]
    fn langid_maps_chinese_sublanguages_and_english() {
        assert_eq!(langid_to_tag(0x0804), Some("zh-Hans")); // 中文（简体，中国）
        assert_eq!(langid_to_tag(0x1004), Some("zh-Hans")); // 中文（简体，新加坡）
        assert_eq!(langid_to_tag(0x7C04), Some("zh-Hans")); // 中文（简体，旧式别名）
        assert_eq!(langid_to_tag(0x0404), Some("zh-Hant")); // 中文（台湾）
        assert_eq!(langid_to_tag(0x0C04), Some("zh-Hant")); // 中文（香港）
        assert_eq!(langid_to_tag(0x1404), Some("zh-Hant")); // 中文（澳门）
        assert_eq!(langid_to_tag(0x0409), Some("en")); // 英语（美国）
        assert_eq!(langid_to_tag(0x0809), Some("en")); // 英语（英国）
        assert_eq!(langid_to_tag(0x0411), None); // 日语
    }

    #[test]
    fn system_language_is_resolved_end_to_end() {
        let locale = resolve_language("", system_language(), AVAILABLE);
        assert!(AVAILABLE.contains(&locale));
    }

    #[test]
    fn server_label_matches_csharp_tostring() {
        let mut server = Server {
            server: "192.168.100.1".into(),
            server_port: 8888,
            remarks: " Remarks 测试 ".into(),
            ..Default::default()
        };
        assert_eq!(server_label_in(&server, "en"), " Remarks 测试  (192.168.100.1:8888)");
        server.remarks.clear();
        assert_eq!(server_label_in(&server, "zh-CN"), "192.168.100.1:8888");
        // IPv6 加方括号
        server.server = "::1".into();
        assert_eq!(server_label_in(&server, "en"), "[::1]:8888");
        // 未配置：按语言取占位名
        server.server = "  ".into();
        assert_eq!(server_label_in(&server, "en"), "New server");
        assert_eq!(server_label_in(&server, "zh-CN"), "未配置的服务器");
    }

    #[test]
    fn structured_errors_are_translated_per_language() {
        let cases: Vec<AppError> = vec![
            AppError::Engine(EngineStartError::PortInUse(1080)),
            AppError::Engine(EngineStartError::PortReserved(1080)),
            AppError::Engine(EngineStartError::EmptyServer),
            AppError::Engine(EngineStartError::UnsupportedMethod {
                method: "rc4-md5".into(),
            }),
            AppError::Engine(EngineStartError::Other("boom".into())),
            AppError::Pac("addr in use".into()),
            AppError::Plugin {
                plugin: "obfs-local".into(),
                source: PluginError::NotFound {
                    plugin: "obfs-local".into(),
                },
            },
            AppError::Plugin {
                plugin: "obfs-local".into(),
                source: PluginError::Spawn {
                    plugin: "obfs-local".into(),
                    message: "access denied".into(),
                },
            },
            AppError::Plugin {
                plugin: "obfs-local".into(),
                source: PluginError::EmptyServerAddress,
            },
            AppError::Sysproxy("denied".into()),
            AppError::Save("disk full".into()),
        ];
        let en: Vec<String> = cases.iter().map(|e| error_message_in(e, "en")).collect();
        let zh: Vec<String> = cases.iter().map(|e| error_message_in(e, "zh-CN")).collect();
        // 每条文案都带着变量，且两种语言各不相同
        for (a, b) in en.iter().zip(zh.iter()) {
            assert_ne!(a, b, "untranslated: {a}");
            assert!(!a.contains("%{"), "unreplaced placeholder in {a}");
            assert!(!b.contains("%{"), "unreplaced placeholder in {b}");
        }
        assert_eq!(en[0], "Port 1080 already in use");
        assert_eq!(zh[0], "端口 1080 已被占用");
        assert_eq!(en[3], "Unsupported encryption method \"rc4-md5\"");
        assert_eq!(zh[3], "不支持的加密方法 \"rc4-md5\"");
        assert_eq!(en[6], "Cannot find the plugin program file \"obfs-local\"");
        assert_eq!(zh[7], "插件 \"obfs-local\" 启动失败: access denied");

        // 多个错误按行合并
        let multiple = AppError::Multiple(vec![cases[0].clone(), cases[10].clone()]);
        assert_eq!(
            error_message_in(&multiple, "zh-CN"),
            "端口 1080 已被占用\n保存配置失败: disk full"
        );
    }

    #[test]
    fn fetch_errors_are_translated_per_language() {
        let cases = [
            FetchError::InvalidUrl("ftp://x".into(), "only http and https are allowed"),
            FetchError::Status(503),
            FetchError::Timeout,
            FetchError::TooLarge { limit: 1024 },
            FetchError::Connect("refused".into()),
            FetchError::TooManyRedirects,
            FetchError::Other("boom".into()),
        ];
        let en: Vec<String> = cases.iter().map(|e| fetch_error_message_in(e, "en")).collect();
        let zh: Vec<String> = cases.iter().map(|e| fetch_error_message_in(e, "zh-CN")).collect();
        for ((a, b), case) in en.iter().zip(zh.iter()).zip(&cases) {
            assert_ne!(a, b, "untranslated: {a}");
            assert!(!a.contains("%{") && !b.contains("%{"), "unreplaced placeholder in {case:?}");
        }
        assert_eq!(en[0], "Invalid URL: ftp://x");
        assert_eq!(zh[1], "服务器返回 HTTP 503");
        assert_eq!(en[3], "The response exceeds the 1024-byte limit");
    }

    #[test]
    fn strategy_labels_are_translated_per_language() {
        use ss_core::strategy::LoadStrategy;
        assert_eq!(strategy_label_in(LoadStrategy::Balancing, "en"), "Load Balance");
        assert_eq!(strategy_label_in(LoadStrategy::HighAvailability, "en"), "High Availability");
        assert_eq!(strategy_label_in(LoadStrategy::Balancing, "zh-CN"), "负载均衡");
        assert_eq!(strategy_label_in(LoadStrategy::HighAvailability, "zh-CN"), "高可用");
    }

    /// 文案表自检：两种语言的键集合必须一致，占位符也必须一致。
    #[test]
    fn locale_files_have_identical_keys_and_placeholders() {
        let locales = rust_i18n_support::load_locales("./locales", |_| false);
        let mut names: Vec<&String> = locales.keys().collect();
        names.sort();
        assert_eq!(names, LOCALES, "every built-in locale needs a file");

        // `_version` 是文件格式版本号（v1：每种语言一个文件），不是文案键
        let is_text_key = |key: &&String| key.as_str() != "_version";
        let en = &locales["en"];
        let zh = &locales["zh-CN"];
        let en_keys: std::collections::BTreeSet<&String> = en.keys().filter(is_text_key).collect();
        let zh_keys: std::collections::BTreeSet<&String> = zh.keys().filter(is_text_key).collect();
        assert_eq!(en_keys, zh_keys, "key sets differ between en and zh-CN");
        assert!(!en_keys.is_empty());

        let placeholders = |value: &str| -> std::collections::BTreeSet<String> {
            value
                .split("%{")
                .skip(1)
                .filter_map(|rest| rest.split('}').next())
                .map(str::to_string)
                .collect()
        };
        for (key, en_value) in en.iter().filter(|(key, _)| is_text_key(key)) {
            let zh_value = &zh[key];
            assert!(!en_value.trim().is_empty(), "empty en text for {key}");
            assert!(!zh_value.trim().is_empty(), "empty zh-CN text for {key}");
            assert_eq!(
                placeholders(en_value),
                placeholders(zh_value),
                "placeholders differ for {key}"
            );
            // 分组前缀：tray / config / log / dialog / error 是 WP1 定下的，
            // online 是在线配置窗口（WP4），forward 是正向代理设置窗口（WP5）
            let group = key.split('.').next().unwrap_or_default();
            assert!(
                [
                    "tray", "config", "log", "dialog", "error", "online", "forward", "hotkey",
                    "share", "update", "about",
                ]
                .contains(&group),
                "{key} is not under tray/config/log/dialog/error/online/forward/hotkey/share/update/about"
            );
        }
    }

    #[test]
    fn update_errors_are_translated_per_language() {
        let check_cases = [
            UpdateCheckError::Disabled,
            UpdateCheckError::Fetch(FetchError::Timeout),
            UpdateCheckError::BadFeed("invalid json".into()),
        ];
        for err in &check_cases {
            let en = update_check_error_message_in(err, "en");
            let zh = update_check_error_message_in(err, "zh-CN");
            assert!(!en.trim().is_empty() && !zh.trim().is_empty() && en != zh);
        }
        let dl_cases = [
            UpdateDownloadError::NoZipAsset,
            UpdateDownloadError::Failed("disk full".into()),
        ];
        for err in &dl_cases {
            let en = update_download_error_message_in(err, "en");
            let zh = update_download_error_message_in(err, "zh-CN");
            assert!(!en.trim().is_empty() && !zh.trim().is_empty() && en != zh);
        }
    }
}
