//! HTTP 下载器（对应 C# `ShadowsocksController.GetHttpClient()`），供 SIP008 订阅与更新检查共用。
//!
//! - 同步 `ureq`，在 `tokio::task::spawn_blocking` 里调用（[`Fetcher::fetch`]）。
//! - 路由：引擎在运行（已配置服务器）时经 `socks5h://127.0.0.1:<localPort>` 访问，由代理端
//!   解析域名；否则直连。"引擎是否在运行"由控制器告诉它。
//! - TLS 与引擎共用同一个 rustls（显式指定 aws-lc-rs provider），根证书为 ureq 内置的 Mozilla 集合。
//! - User-Agent 取配置 `userAgent`，`$version` 替换为配置 `version`（与 C# 一致）。
//! - 连接超时 10 秒、总时长 60 秒；跟随重定向最多 10 次；体积上限由调用方指定。

use std::sync::Arc;
use std::time::Duration;

use url::Url;

use crate::config::GuiConfig;

/// 建立连接（含代理握手与 TLS）的上限。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 一次请求（含重定向与读 body）的总时长上限。C# 版没有超时，这里补上以免卡住控制器。
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
/// 跟随重定向的最大次数。
pub const MAX_REDIRECTS: u32 = 10;
/// 订阅内容的体积上限。
pub const SUBSCRIPTION_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// 更新包的体积上限。
pub const UPDATE_MAX_BYTES: u64 = 200 * 1024 * 1024;

/// 下载失败原因。文案由界面层翻译，这里的 Display 只用于日志。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    #[error("invalid url {0:?}: {1}")]
    InvalidUrl(String, &'static str),
    #[error("HTTP status {0}")]
    Status(u16),
    #[error("timed out")]
    Timeout,
    #[error("body exceeds the {limit} byte limit")]
    TooLarge { limit: u64 },
    #[error("connection failed: {0}")]
    Connect(String),
    #[error("too many redirects")]
    TooManyRedirects,
    #[error("{0}")]
    Other(String),
}

/// HTTP 客户端：按配置构造一次，可重复使用（内部带连接池）。
#[derive(Debug, Clone)]
pub struct Fetcher {
    agent: Arc<ureq::Agent>,
    user_agent: String,
    proxy_port: Option<u16>,
}

impl Fetcher {
    /// 按配置构造。`engine_port`：引擎（本地 SOCKS5）的端口，`None` 表示引擎没在运行、直连。
    pub fn new(cfg: &GuiConfig, engine_port: Option<u16>) -> Self {
        let user_agent = cfg.user_agent_string();
        Self {
            agent: Arc::new(build_agent(
                engine_port,
                &user_agent,
                CONNECT_TIMEOUT,
                TOTAL_TIMEOUT,
            )),
            user_agent,
            proxy_port: engine_port,
        }
    }

    /// 覆盖超时（测试用；生产用默认值）。
    pub fn with_timeouts(mut self, connect: Duration, total: Duration) -> Self {
        self.agent = Arc::new(build_agent(
            self.proxy_port,
            &self.user_agent,
            connect,
            total,
        ));
        self
    }

    /// 请求是否经引擎转发。
    pub fn proxies_through_engine(&self) -> bool {
        self.proxy_port.is_some()
    }

    /// 实际发出的 User-Agent。
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// 发 GET，跟随重定向，返回最终响应体。阻塞，放到 `spawn_blocking` 里执行。
    pub async fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, FetchError> {
        let this = self.clone();
        let url = url.to_string();
        tokio::task::spawn_blocking(move || this.fetch_sync(&url, max_bytes))
            .await
            .map_err(|e| FetchError::Other(format!("download task failed: {e}")))?
    }

    /// [`Fetcher::fetch`] 的同步版本。
    pub fn fetch_sync(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, FetchError> {
        validate_http_url(url)?;
        let mut response = self.agent.get(url).call().map_err(map_error)?;
        response
            .body_mut()
            .with_config()
            .limit(max_bytes)
            .read_to_vec()
            .map_err(map_error)
    }
}

/// 只保留协议与主机（含显式端口），丢弃 userinfo、path、query、fragment，用于日志脱敏。
/// 解析失败或无主机名时返回 `<invalid url>`，不回显原始字符串。
pub fn redact_url(raw: &str) -> String {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return "<invalid url>".to_string();
    };
    let Some(host) = parsed.host_str() else {
        return "<invalid url>".to_string();
    };
    match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    }
}

/// 只接受 http(s) 地址，返回去掉首尾空白后的地址；订阅、在线 PAC 与更新检查共用。
pub fn validate_http_url(input: &str) -> Result<String, FetchError> {
    let trimmed = input.trim();
    let invalid = |reason| FetchError::InvalidUrl(input.to_string(), reason);
    if trimmed.is_empty() {
        return Err(invalid("empty"));
    }
    let parsed = Url::parse(trimmed).map_err(|_| invalid("unparseable"))?;
    match parsed.scheme() {
        "http" | "https" => Ok(trimmed.to_string()),
        _ => Err(invalid("only http and https are allowed")),
    }
}

fn build_agent(
    proxy_port: Option<u16>,
    user_agent: &str,
    connect_timeout: Duration,
    total_timeout: Duration,
) -> ureq::Agent {
    let mut config = ureq::Agent::config_builder()
        .user_agent(user_agent)
        .timeout_connect(Some(connect_timeout))
        .timeout_global(Some(total_timeout))
        .max_redirects(MAX_REDIRECTS)
        .tls_config(tls_config());
    if let Some(port) = proxy_port {
        // 必须是 socks5h：ureq 里 socks5 是本地解析域名、socks5h 才交给代理解析——
        // 走代理就是为了不在本地解析（防 DNS 污染），也让只监听一个地址族的站点可达
        let proxy = ureq::Proxy::new(&format!("socks5h://127.0.0.1:{port}"))
            .expect("socks5h://127.0.0.1:<port> is a valid proxy url");
        config = config.proxy(Some(proxy));
    }
    config.build().new_agent()
}

/// 与引擎相同的 aws-lc-rs provider。不依赖进程级默认 provider——它要到引擎首次建 TLS
/// 连接时才被安装，下载器可能先于它运行。
fn tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .build()
}

fn map_error(error: ureq::Error) -> FetchError {
    match error {
        ureq::Error::StatusCode(status) => FetchError::Status(status),
        ureq::Error::Timeout(_) => FetchError::Timeout,
        ureq::Error::BodyExceedsLimit(limit) => FetchError::TooLarge { limit },
        ureq::Error::HostNotFound => FetchError::Connect("host not found".into()),
        ureq::Error::ConnectionFailed => FetchError::Connect("connection failed".into()),
        ureq::Error::Io(inner) => {
            if inner.kind() == std::io::ErrorKind::TimedOut {
                FetchError::Timeout
            } else {
                FetchError::Connect(inner.to_string())
            }
        }
        ureq::Error::RedirectFailed => FetchError::TooManyRedirects,
        ureq::Error::TooManyRedirects => FetchError::TooManyRedirects,
        other => FetchError::Other(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_and_https_urls_are_accepted() {
        assert_eq!(
            validate_http_url("https://example.com/sub?x=1"),
            Ok("https://example.com/sub?x=1".into())
        );
        assert_eq!(
            validate_http_url("  http://127.0.0.1:8080/list "),
            Ok("http://127.0.0.1:8080/list".into())
        );
        assert_eq!(
            validate_http_url(" https://example.com/pac?x=1 "),
            Ok("https://example.com/pac?x=1".into())
        );
        assert_eq!(
            validate_http_url(""),
            Err(FetchError::InvalidUrl(String::new(), "empty"))
        );
        assert!(matches!(
            validate_http_url("ftp://example.com"),
            Err(FetchError::InvalidUrl(_, "only http and https are allowed"))
        ));
        assert!(matches!(
            validate_http_url("file:///C:/x"),
            Err(FetchError::InvalidUrl(_, "only http and https are allowed"))
        ));
        assert!(matches!(
            validate_http_url("not a url"),
            Err(FetchError::InvalidUrl(_, "unparseable"))
        ));
        for bad in [
            "ftp://example.com/pac",
            "example.com/pac",
            "/pac",
            "http://",
            "ss://x@h:1",
            "http://[::1",
        ] {
            assert!(validate_http_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn routes_through_the_engine_only_when_it_is_running() {
        let cfg = GuiConfig::default();
        assert!(!Fetcher::new(&cfg, None).proxies_through_engine());
        assert!(Fetcher::new(&cfg, Some(1080)).proxies_through_engine());
        assert_eq!(
            Fetcher::new(&cfg, None).user_agent(),
            format!("ShadowsocksWindows/{}", crate::CONFIG_VERSION)
        );
    }

    #[test]
    fn redact_url_keeps_only_scheme_and_host() {
        assert_eq!(
            redact_url("https://user:pass@sub.example.com/api/v1?token=secret#frag"),
            "https://sub.example.com"
        );
        assert_eq!(
            redact_url("http://127.0.0.1:8080/sub?k=1"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            redact_url("http://[::1]:8080/sub?k=1"),
            "http://[::1]:8080"
        );
        assert_eq!(redact_url("not a url with secret=123"), "<invalid url>");
    }

    // User-Agent 实际发出的值、重定向、超时与体积上限：见 tests/fetcher.rs 的回环测试
}
