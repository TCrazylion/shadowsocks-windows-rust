//! PAC 文件与 PAC HTTP 服务（对应 `Controller/Service/{PACDaemon,PACServer}.cs`）。
//!
//! 与 C# 版的差异：PAC 不再与 SOCKS5 共用主端口（引擎的 socks 端口无法插入
//! 自定义路径处理），改为独立端口（`GuiConfig::pacPort`，默认 8090）。
//!
//! pac.txt 的构成与 C# 一致：
//! ```text
//! var __USERRULES__ = [...];
//! var __RULES__ = [...];
//! <abp.js 模板>
//! ```
//! 服务时在头部追加 `var __PROXY__ = 'PROXY <ip>:<port>';`。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use md5::{Digest, Md5};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::config::GuiConfig;

pub const PAC_FILE: &str = "pac.txt";
pub const USER_RULE_FILE: &str = "user-rule.txt";
pub const RESOURCE_NAME: &str = "pac";

const ABP_TEMPLATE: &str = include_str!("../assets/abp.js");

// ---------------------------------------------------------------------------
// PAC 文件
// ---------------------------------------------------------------------------

/// 对应 `PACDaemon::TouchPACFile/TouchUserRuleFile`：不存在则生成默认文件。
pub fn touch_pac_files(dir: &Path) -> std::io::Result<()> {
    let pac = dir.join(PAC_FILE);
    if !pac.exists() {
        let content = generate_pac_content(&read_user_rules(dir));
        std::fs::write(&pac, content)?;
    }
    let user_rule = dir.join(USER_RULE_FILE);
    if !user_rule.exists() {
        std::fs::write(
            &user_rule,
            "! Put user rules line by line in this file.\n! See https://adblockplus.org/en/filter-cheatsheet\n",
        )?;
    }
    Ok(())
}

/// 对应 `PACDaemon::GetPACContent`：读取 pac.txt（缺失则重新生成）。
pub fn pac_content(dir: &Path) -> String {
    match std::fs::read_to_string(dir.join(PAC_FILE)) {
        Ok(c) if !c.trim().is_empty() => c,
        _ => {
            let content = generate_pac_content(&read_user_rules(dir));
            let _ = std::fs::write(dir.join(PAC_FILE), &content);
            content
        }
    }
}

/// 对应 `GeositeUpdater::MergePACFile`（M1 无 geosite 数据，白名单模式固定为
/// 全部代理 + 私网直连；geosite 规则生成在 M2 接入）。
pub fn generate_pac_content(userrules: &[String]) -> String {
    let userrules_json = to_json_array(userrules);
    // 白名单模式：/.*/ 全量代理；私网/localhost 由模板内 privateNet 判定直连
    let rules_json = to_json_array(&["/.*/".to_string()]);
    format!("var __USERRULES__ = {userrules_json};\nvar __RULES__ = {rules_json};\n{ABP_TEMPLATE}")
}

/// 对应 `GeositeUpdater::ProcessUserRules`：过滤空行与 `!`/`[` 注释。
pub fn read_user_rules(dir: &Path) -> Vec<String> {
    let content = match std::fs::read_to_string(dir.join(USER_RULE_FILE)) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('!') && !l.starts_with('['))
        .map(|l| l.to_string())
        .collect()
}

/// C# `JsonConvert.SerializeObject(lines, Formatting.Indented)` 的等价输出。
fn to_json_array(items: &[String]) -> String {
    serde_json::to_string_pretty(items).expect("string array serialization cannot fail")
}

// ---------------------------------------------------------------------------
// PAC URL / secret / hash
// ---------------------------------------------------------------------------

/// 生成随机 secret（对应 C# UrlTokenEncode(RNG(32))）。
pub fn generate_secret() -> String {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).expect("system RNG is available");
    url_token_encode(&buf)
}

/// 对应 C# `HttpServerUtility.UrlTokenEncode`：base64 去掉 `=` 填充，
/// 末尾追加被去掉的填充字符个数。
pub fn url_token_encode(data: &[u8]) -> String {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    let b64 = STANDARD.encode(data);
    let stripped = b64.trim_end_matches('=');
    let padding = b64.len() - stripped.len();
    format!("{stripped}{padding}")
}

/// 对应 `PACServer::GetHash`：MD5(pac 内容) 的 UrlToken 编码（仅作缓存刷新用途）。
pub fn content_hash(content: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(content.as_bytes());
    url_token_encode(&hasher.finalize())
}

/// 在线 PAC 地址不合法的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacUrlError {
    Empty,
    /// 不是 http / https 地址，或没有主机名
    NotHttpUrl,
}

/// 校验用户填写的在线 PAC 地址（对应 C# `UpdateOnlinePACURLItem_Click` 前的
/// `Uri.TryCreate` + scheme 检查），返回去掉首尾空白后的地址。
pub fn validate_pac_url(input: &str) -> Result<String, PacUrlError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(PacUrlError::Empty);
    }
    let ok = url::Url::parse(trimmed)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .is_some_and(|url| url.host_str().is_some_and(|h| !h.is_empty()));
    if ok {
        Ok(trimmed.to_string())
    } else {
        Err(PacUrlError::NotHttpUrl)
    }
}

/// 对应 `PACServer::UpdatePACURL`。
pub fn pac_url(cfg: &GuiConfig, content: &str, secret: Option<&str>) -> String {
    let host = if cfg.isIPv6Enabled { "[::1]" } else { "127.0.0.1" };
    let hash = content_hash(content);
    match secret.filter(|_| cfg.secureLocalPac) {
        Some(s) => format!("http://{host}:{}/{RESOURCE_NAME}?hash={hash}&secret={s}", cfg.pacPort),
        None => format!("http://{host}:{}/{RESOURCE_NAME}?hash={hash}", cfg.pacPort),
    }
}

// ---------------------------------------------------------------------------
// PAC HTTP 服务（独立端口）
// ---------------------------------------------------------------------------

/// PAC 服务运行时共享状态。
pub struct PacServiceState {
    pub cfg: GuiConfig,
    content: RwLock<String>,
    pub secret: Option<String>,
}

impl PacServiceState {
    pub fn content(&self) -> String {
        self.content.read().expect("pac content lock").clone()
    }
}

/// PAC 服务句柄：`stop()` 终止监听。
pub struct PacServer {
    task: Option<tokio::task::JoinHandle<()>>,
    shutdown: watch::Sender<bool>,
}

impl PacServer {
    /// 启动 PAC HTTP 服务与 pac.txt 轮询。需在 tokio 运行时上下文中调用。
    ///
    /// `content_changed`：pac.txt 内容变化时收到新内容（controller 借此刷新
    /// PAC URL 与系统代理设置），对应 C# 的 `PACFileChanged` 事件。
    pub fn start(
        cfg: GuiConfig,
        dir: PathBuf,
        secret: Option<String>,
        content_changed: watch::Sender<String>,
    ) -> anyhow::Result<Self> {
        let bind_ip: &str = if cfg.shareOverLan { "0.0.0.0" } else { "127.0.0.1" };
        let addr: SocketAddr = format!("{bind_ip}:{}", cfg.pacPort).parse()?;
        let std_listener = std::net::TcpListener::bind(addr)?;
        std_listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(std_listener)?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let state = Arc::new(PacServiceState {
            cfg,
            content: RwLock::new(pac_content(&dir)),
            secret,
        });

        let task = tokio::spawn(serve_loop(
            listener,
            state,
            dir,
            content_changed,
            shutdown_rx,
        ));
        Ok(Self {
            task: Some(task),
            shutdown: shutdown_tx,
        })
    }

    /// 停止 PAC 服务并等待监听端口实际释放（供随后同端口重启）。
    pub async fn stop(&mut self) {
        let _ = self.shutdown.send(true);
        let task = self.task.take();
        // abort 后任务被 drop 才会释放监听套接字，等待它结束避免重启时 AddrInUse
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

/// 用新的用户规则替换 pac.txt 头部的 `var __USERRULES__ = [...]`，
/// 其后的 `__RULES__` 与 abp.js 模板原样保留（迁移自 C# 的带 geosite 规则的
/// pac.txt 不会被覆盖掉）。找不到标准头部时返回 `None`。
fn replace_user_rules(pac_content: &str, userrules: &[String]) -> Option<String> {
    let rest = pac_content.strip_prefix("var __USERRULES__ = ")?;
    let rules_at = rest.find("var __RULES__ = ")?;
    Some(format!(
        "var __USERRULES__ = {};\n{}",
        to_json_array(userrules),
        &rest[rules_at..]
    ))
}

async fn serve_loop(
    listener: TcpListener,
    state: Arc<PacServiceState>,
    dir: PathBuf,
    content_changed: watch::Sender<String>,
    mut shutdown: watch::Receiver<bool>,
) {
    let addr = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    tracing::info!("PAC server listening on {addr}");

    // pac.txt / user-rule.txt 轮询（对应 PACDaemon 的 FileSystemWatcher；轮询避免
    // 额外依赖，2s 粒度对该场景足够）
    let mut poll = tokio::time::interval(Duration::from_secs(2));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut last_user_rules = read_user_rules(&dir);

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    tracing::info!("PAC server stopped");
                    break;
                }
            }
            _ = poll.tick() => {
                // user-rule.txt 变化 → 重新合并进 pac.txt
                // （对应 PacDaemon_UserRuleFileChanged → MergeAndWritePACFile）
                let user_rules = read_user_rules(&dir);
                if user_rules != last_user_rules {
                    tracing::info!("detected user rule file change, regenerating PAC file");
                    last_user_rules = user_rules.clone();
                    let pac_path = dir.join(PAC_FILE);
                    let current = pac_content(&dir);
                    let merged = replace_user_rules(&current, &user_rules)
                        .unwrap_or_else(|| generate_pac_content(&user_rules));
                    if std::fs::write(&pac_path, &merged).is_err() {
                        tracing::error!("failed to write {}", pac_path.display());
                    }
                }

                let new_content = pac_content(&dir);
                if new_content != state.content() {
                    tracing::info!("detected PAC file change");
                    *state.content.write().expect("pac content lock") = new_content.clone();
                    let _ = content_changed.send(new_content);
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let state = Arc::clone(&state);
                        tokio::spawn(handle_connection(stream, state));
                    }
                    Err(e) => {
                        tracing::warn!("PAC server accept error: {e}");
                    }
                }
            }
        }
    }
}

/// 读取请求头部直到空行；带超时与大小上限。返回 `None` 表示对端中断或超时
/// （shareOverLan 下防止慢速连接占着资源）。
async fn read_head(stream: &mut TcpStream) -> Option<String> {
    const MAX_HEAD: usize = 64 * 1024;
    const TIMEOUT: Duration = Duration::from_secs(5);

    let mut buf = vec![0u8; 4096];
    let mut raw = Vec::with_capacity(4096);
    loop {
        let n = tokio::time::timeout(TIMEOUT, stream.read(&mut buf))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.len() > MAX_HEAD {
            break;
        }
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

async fn handle_connection(mut stream: TcpStream, state: Arc<PacServiceState>) {
    let Some(text) = read_head(&mut stream).await else {
        return;
    };

    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();

    if method != "GET" {
        let _ = write_response(&mut stream, "405 Method Not Allowed", "text/plain", b"method not allowed").await;
        return;
    }

    // 解析路径与查询
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    let resource = path.trim_start_matches('/');
    if !resource.eq_ignore_ascii_case(RESOURCE_NAME) {
        let _ = write_response(&mut stream, "404 Not Found", "text/plain", b"not found").await;
        return;
    }

    // Host 头必须等于套接字的本地端点（对应 C# 的 hostMatch，防 DNS rebinding）
    let local_endpoint = stream
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    if !lines.any(|line| {
        match line.split_once(':') {
            Some((k, v)) => k == "Host" && v.trim() == local_endpoint,
            None => false,
        }
    }) {
        tracing::debug!("PAC request with mismatched Host header rejected");
        return;
    }

    // secret 校验（对应 PACServer.Handle 的 secretMatch）
    if state.cfg.secureLocalPac {
        let expected = state.secret.as_deref().unwrap_or_default();
        if expected.is_empty() || !query.contains(&format!("secret={expected}")) {
            // C# 版直接 Close：不发响应
            return;
        }
    }

    // __PROXY__ 指向本机 SOCKS/HTTP 端口；使用连接的本地地址，
    // 使 LAN 客户端拿到可达的代理地址（与 C# SendResponse 一致）
    let fallback_ip: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let local_ip = stream.local_addr().map(|a| a.ip()).unwrap_or(fallback_ip);
    let proxy_host = if local_ip.is_ipv6() {
        format!("[{local_ip}]")
    } else {
        local_ip.to_string()
    };
    let proxy_line = format!("var __PROXY__ = 'PROXY {proxy_host}:{};';\n", state.cfg.localPort);

    let body = format!("{proxy_line}{}", state.content());
    let server = format!("Server: ss-rust/{}\r\n", env!("CARGO_PKG_VERSION"));
    let head = format!(
        "HTTP/1.1 200 OK\r\n{server}Content-Type: application/x-ns-proxy-autoconfig\r\nContent-Length: {}\r\nConnection: Close\r\n\r\n",
        body.len()
    );
    let response = head + &body;
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: Close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_token_encode_matches_csharp() {
        // HttpServerUtility.UrlTokenEncode: 去 '=' 填充后追加填充个数
        assert_eq!(url_token_encode(b"abc"), "YWJj0"); // "YWJj" 无填充
        assert_eq!(url_token_encode(b"ab"), "YWI1"); // "YWI=" → "YWI" + "1"
        assert_eq!(url_token_encode(b"a"), "YQ2"); // "YQ==" → "YQ" + "2"
    }

    #[test]
    fn content_hash_is_stable() {
        let h1 = content_hash("hello");
        let h2 = content_hash("hello");
        assert_eq!(h1, h2);
        assert_ne!(h1, content_hash("world"));
        assert!(!h1.contains('='));
    }

    #[test]
    fn pac_url_formats() {
        let mut cfg = GuiConfig {
            pacPort: 8090,
            localPort: 1080,
            ..Default::default()
        };
        let url = pac_url(&cfg, "content", None);
        assert!(url.starts_with("http://127.0.0.1:8090/pac?hash="), "{url}");

        let url_secret = pac_url(&cfg, "content", Some("s3cret"));
        assert!(url_secret.ends_with("&secret=s3cret"), "{url_secret}");

        cfg.isIPv6Enabled = true;
        let url_v6 = pac_url(&cfg, "content", None);
        assert!(url_v6.starts_with("http://[::1]:8090/pac?hash="), "{url_v6}");
    }

    #[test]
    fn online_pac_url_must_be_http_with_a_host() {
        assert_eq!(validate_pac_url(" https://example.com/pac?x=1 "), Ok("https://example.com/pac?x=1".into()));
        assert_eq!(validate_pac_url("http://127.0.0.1:8090/pac"), Ok("http://127.0.0.1:8090/pac".into()));
        assert_eq!(validate_pac_url("   "), Err(PacUrlError::Empty));
        assert_eq!(validate_pac_url(""), Err(PacUrlError::Empty));
        for bad in ["ftp://example.com/pac", "example.com/pac", "/pac", "http://", "ss://x@h:1", "http://[::1"] {
            assert_eq!(validate_pac_url(bad), Err(PacUrlError::NotHttpUrl), "{bad}");
        }
    }

    #[test]
    fn generated_pac_structure() {
        let content = generate_pac_content(&["||example.com^".to_string()]);
        assert!(content.starts_with("var __USERRULES__ = [\n  \"||example.com^\"\n];"));
        assert!(content.contains("var __RULES__ = [\n  \"/.*/\"\n];"));
        assert!(content.contains("function FindProxyForURL(url, host)"));
    }

    #[test]
    fn user_rule_filtering() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_RULE_FILE),
            "! comment\n[AutoProxy 0.0.1]\n||example.com^\n\n  ||b.com^\n",
        )
        .unwrap();
        let rules = read_user_rules(dir.path());
        assert_eq!(rules, ["||example.com^", "||b.com^"]);
    }

    #[test]
    fn touch_creates_files() {
        let dir = tempfile::tempdir().unwrap();
        touch_pac_files(dir.path()).unwrap();
        assert!(dir.path().join(PAC_FILE).exists());
        assert!(dir.path().join(USER_RULE_FILE).exists());
        let content = pac_content(dir.path());
        assert!(content.contains("FindProxyForURL"));
    }

    #[test]
    fn replace_user_rules_keeps_rules_and_template() {
        let original = generate_pac_content(&["||old.com^".to_string()]);
        let merged = replace_user_rules(&original, &["||new.com^".to_string()]).unwrap();
        assert!(merged.starts_with(
            "var __USERRULES__ = [\n  \"||new.com^\"\n];\nvar __RULES__ = [\n  \"/.*/\"\n];"
        ));
        assert!(merged.ends_with(ABP_TEMPLATE));
        assert_eq!(replace_user_rules("garbage", &[]), None);
    }

    async fn get_pac(addr: SocketAddr, host: &str, target: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn pac_server_enforces_host_secret_and_restarts_on_same_port() {
        let dir = tempfile::tempdir().unwrap();
        touch_pac_files(dir.path()).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let cfg = GuiConfig {
            pacPort: port,
            localPort: 1080,
            secureLocalPac: true,
            ..Default::default()
        };

        let (tx, _rx) = watch::channel(String::new());
        let mut server = PacServer::start(cfg, dir.path().to_path_buf(), Some("s3cret".into()), tx).unwrap();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let host = addr.to_string();

        let ok = get_pac(addr, &host, "/pac?hash=x&secret=s3cret").await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");
        assert!(ok.contains("Content-Type: application/x-ns-proxy-autoconfig"));
        assert!(ok.contains("var __PROXY__ = 'PROXY 127.0.0.1:1080;'"));
        assert!(ok.contains("FindProxyForURL"));

        // secret 错误 / Host 不匹配：C# 版直接关闭连接，不发响应
        assert!(get_pac(addr, &host, "/pac?hash=x&secret=wrong").await.is_empty());
        assert!(get_pac(addr, "evil.example:80", "/pac?secret=s3cret").await.is_empty());

        let not_found = get_pac(addr, &host, "/other?secret=s3cret").await;
        assert!(not_found.starts_with("HTTP/1.1 404"), "{not_found}");

        // 同端口重启：stop() 返回时端口必须已经释放
        server.stop().await;
        let (tx2, _rx2) = watch::channel(String::new());
        let cfg2 = GuiConfig {
            pacPort: port,
            // 关闭"安全本地 PAC"后不带 secret 也可访问
            secureLocalPac: false,
            ..Default::default()
        };
        let mut server2 = PacServer::start(cfg2, dir.path().to_path_buf(), None, tx2).unwrap();
        let open = get_pac(addr, &host, "/pac").await;
        assert!(open.starts_with("HTTP/1.1 200 OK"), "{open}");
        server2.stop().await;
    }
}
