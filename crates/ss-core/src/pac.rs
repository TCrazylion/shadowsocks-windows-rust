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
use crate::ssengine::{effective_ipv6, listen_addresses};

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

/// 对应 .NET `StreamReader(fs, Encoding.UTF8)`：读出的文本不带开头的 UTF-8 BOM。
/// `pac.txt` / `user-rule.txt` 常被编辑器存成带 BOM 的 UTF-8；`read_to_string`
/// 不剥离 BOM，`str::trim` 也不把它当空白。
fn read_text(path: &Path) -> std::io::Result<String> {
    let text = std::fs::read_to_string(path)?;
    Ok(match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    })
}

/// 读盘上的 pac.txt：`Ok(Some(..))` 有内容；`Ok(None)` 缺失或为空，需要生成；
/// `Err` 是文件存在但读不出来（不是 UTF-8 等），只能另给默认内容、不能覆盖。
fn read_pac_file(path: &Path) -> std::io::Result<Option<String>> {
    match read_text(path) {
        Ok(content) if !content.trim().is_empty() => Ok(Some(content)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 对应 `PACDaemon::GetPACContent`：读取 pac.txt，缺失或为空时生成默认内容并落盘。
/// 文件存在但读不出来时只在内存里用默认内容——C# 版从不覆盖已有的 pac.txt。
pub fn pac_content(dir: &Path) -> String {
    match read_pac_file(&dir.join(PAC_FILE)) {
        Ok(Some(content)) => content,
        Ok(None) => {
            let content = generate_pac_content(&read_user_rules(dir));
            let _ = std::fs::write(dir.join(PAC_FILE), &content);
            content
        }
        Err(e) => {
            tracing::warn!(
                "failed to read {}: {e}; serving the default PAC without overwriting the file",
                dir.join(PAC_FILE).display()
            );
            generate_pac_content(&read_user_rules(dir))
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
    let content = match read_text(&dir.join(USER_RULE_FILE)) {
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

/// 对应 C# `HttpServerUtility.UrlTokenEncode`：URL-safe base64（`+` 写作 `-`、
/// `/` 写作 `_`），去掉 `=` 填充后在末尾追加被去掉的填充字符个数。
pub fn url_token_encode(data: &[u8]) -> String {
    use base64::engine::general_purpose::URL_SAFE;
    use base64::Engine;
    let b64 = URL_SAFE.encode(data);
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

/// 对应 `PACServer::UpdatePACURL`。主机与 PAC 服务的实际监听一致：
/// 只有"IPv6 开启且系统有可用 IPv6"时输出 `[::1]`（共享模式下 PAC 服务监听
/// 双栈 `[::]`，`[::1]` 同样可达），否则输出 `127.0.0.1`。
pub fn pac_url(cfg: &GuiConfig, content: &str, secret: Option<&str>) -> String {
    let host = if effective_ipv6(cfg) { "[::1]" } else { "127.0.0.1" };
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
    /// 监听地址与本地代理共用 [`crate::ssengine::listen_addresses`] 的判定：
    /// IPv6 关闭时与旧版一致；开启且未共享时在 `127.0.0.1` 与 `[::1]` 上都提供服务；
    /// 开启且共享时只在 `[::]` 上提供一个双栈监听。
    ///
    /// `content_changed`：pac.txt 内容变化时收到新内容（controller 借此刷新
    /// PAC URL 与系统代理设置），对应 C# 的 `PACFileChanged` 事件。
    pub async fn start(
        cfg: GuiConfig,
        dir: PathBuf,
        secret: Option<String>,
        content_changed: watch::Sender<String>,
    ) -> anyhow::Result<Self> {
        let addrs = listen_addresses(&cfg, effective_ipv6(&cfg));
        let mut listeners = Vec::with_capacity(addrs.len());
        for ip in addrs {
            let addr = SocketAddr::new(ip, cfg.pacPort);
            listeners.push(bind_pac_listener(addr).await.map_err(|e| {
                anyhow::anyhow!("failed to bind PAC listener on {addr}: {e}")
            })?);
        }
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let state = Arc::new(PacServiceState {
            cfg,
            content: RwLock::new(pac_content(&dir)),
            secret,
        });

        let task = tokio::spawn(serve_loop(
            listeners,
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

/// `user-rule.txt` 变化时把新规则合并进 pac.txt（对应 `MergeAndWritePACFile`），
/// 返回是否写了盘。标准头部的 pac.txt 只换 `__USERRULES__`，其余重新生成；
/// 读不出来的文件保持原样（同 [`pac_content`]）。
fn merge_user_rules(pac_path: &Path, userrules: &[String]) -> bool {
    let merged = match read_pac_file(pac_path) {
        Ok(Some(current)) => replace_user_rules(&current, userrules)
            .unwrap_or_else(|| generate_pac_content(userrules)),
        Ok(None) => generate_pac_content(userrules),
        Err(e) => {
            tracing::warn!(
                "failed to read {}: {e}; user rules were not merged into it",
                pac_path.display()
            );
            return false;
        }
    };
    if std::fs::write(pac_path, merged).is_err() {
        tracing::error!("failed to write {}", pac_path.display());
        return false;
    }
    true
}

/// 绑定一个 PAC 监听。通配 v6（共享模式的 `[::]`）走引擎 crate 的双栈绑定
/// （`IPV6_V6ONLY = false`，与本地代理同一套实现，tokio 自身不暴露该选项）；
/// 其余地址用标准监听。
async fn bind_pac_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    match addr {
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            let listener = shadowsocks::net::TcpListener::bind_with_opts(
                &addr,
                shadowsocks::net::AcceptOpts::default(),
            )
            .await?;
            Ok(listener.into_inner())
        }
        _ => TcpListener::bind(addr).await,
    }
}

/// 在全部监听上等待新连接（任一监听就绪即返回，等价于对它们做竞争 select）。
async fn accept_from_any(listeners: &[TcpListener]) -> std::io::Result<(TcpStream, SocketAddr)> {
    // accept() 的 future 不是 Unpin，装进 Pin<Box<_>> 供 select_all 使用
    let accepts = listeners.iter().map(|l| Box::pin(l.accept()));
    let (accepted, _, _) = futures::future::select_all(accepts).await;
    accepted
}

fn file_stamp(path: &Path) -> Option<(Option<std::time::SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

async fn serve_loop(
    listeners: Vec<TcpListener>,
    state: Arc<PacServiceState>,
    dir: PathBuf,
    content_changed: watch::Sender<String>,
    mut shutdown: watch::Receiver<bool>,
) {
    let addrs: Vec<String> = listeners
        .iter()
        .map(|l| l.local_addr().map(|a| a.to_string()).unwrap_or_default())
        .collect();
    tracing::info!("PAC server listening on {}", addrs.join(", "));

    // pac.txt / user-rule.txt 轮询（对应 PACDaemon 的 FileSystemWatcher；轮询避免
    // 额外依赖，2s 粒度对该场景足够）
    let mut poll = tokio::time::interval(Duration::from_secs(2));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let pac_path = dir.join(PAC_FILE);
    let user_rule_path = dir.join(USER_RULE_FILE);
    let mut last_user_rules = read_user_rules(&dir);
    let mut last_user_rule_stamp = file_stamp(&user_rule_path);
    let mut last_pac_stamp = file_stamp(&pac_path);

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
                let user_rule_stamp = file_stamp(&user_rule_path);
                if user_rule_stamp != last_user_rule_stamp {
                    last_user_rule_stamp = user_rule_stamp;
                    let user_rules = read_user_rules(&dir);
                    if user_rules != last_user_rules {
                        tracing::info!("detected user rule file change, regenerating PAC file");
                        last_user_rules = user_rules.clone();
                        // 同秒等长重写时 mtime 粒度可能一致，强制下面重读一次
                        if merge_user_rules(&pac_path, &user_rules) {
                            last_pac_stamp = None;
                        }
                    }
                }

                let pac_stamp = file_stamp(&pac_path);
                if pac_stamp != last_pac_stamp || pac_stamp.is_none() {
                    let new_content = pac_content(&dir);
                    last_pac_stamp = file_stamp(&pac_path);
                    if new_content != state.content() {
                        tracing::info!("detected PAC file change");
                        *state.content.write().expect("pac content lock") = new_content.clone();
                        let _ = content_changed.send(new_content);
                    }
                }
            }
            accepted = accept_from_any(&listeners) => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let state = Arc::clone(&state);
                        tokio::spawn(handle_connection(stream, state));
                    }
                    Err(e) => {
                        tracing::warn!("PAC server accept error: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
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
        .map(|a| canonical_local(a).to_string())
        .unwrap_or_default();
    if !lines.any(|line| {
        match line.split_once(':') {
            Some((k, v)) => {
                k.trim().eq_ignore_ascii_case("Host")
                    && v.trim().eq_ignore_ascii_case(&local_endpoint)
            }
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
    let local_ip = stream
        .local_addr()
        .map(|a| canonical_local(a).ip())
        .unwrap_or(fallback_ip);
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

/// 双栈监听（`[::]`）上来自 IPv4 客户端的连接，本机地址呈 IPv4 映射形式（`[::ffff:a.b.c.d]:port`）。
/// 还原为标准 IPv4 地址，以匹配浏览器的 `Host` 头并生成合法的 `__PROXY__`。
fn canonical_local(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => addr,
        },
        SocketAddr::V4(_) => addr,
    }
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
    use crate::ssengine::system_ipv6_available;

    #[test]
    fn url_token_encode_matches_csharp() {
        // HttpServerUtility.UrlTokenEncode: URL-safe 字母表，去 '=' 填充后追加填充个数
        assert_eq!(url_token_encode(&[0xfb, 0xff, 0xbf]), "-_-_0"); // 标准 base64 为 "+/+/"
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
    fn canonical_local_unmaps_ipv4_mapped_v6() {
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:8090".parse().unwrap();
        let v4: SocketAddr = "127.0.0.1:8090".parse().unwrap();
        let v6: SocketAddr = "[::1]:8090".parse().unwrap();
        assert_eq!(canonical_local(mapped), v4);
        assert_eq!((canonical_local(v6), canonical_local(v4)), (v6, v4));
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
        // IPv6 开启且系统有可用 IPv6 → [::1]；系统没有可用 IPv6 → 回退 127.0.0.1
        let want = if system_ipv6_available() {
            "http://[::1]:8090/pac?hash="
        } else {
            "http://127.0.0.1:8090/pac?hash="
        };
        assert!(url_v6.starts_with(want), "{url_v6}");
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
    fn pac_content_strips_bom() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PAC_FILE), "\u{feff}var proxy = __PROXY__;").unwrap();
        assert_eq!(pac_content(dir.path()), "var proxy = __PROXY__;");
    }

    #[test]
    fn user_rules_strip_bom() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_RULE_FILE),
            "\u{feff}! comment\n||example.com^\n",
        )
        .unwrap();
        assert_eq!(read_user_rules(dir.path()), ["||example.com^"]);
    }

    #[test]
    fn undecodable_pac_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let pac = dir.path().join(PAC_FILE);
        // UTF-16 LE 的 "var"：不是合法 UTF-8
        let utf16: &[u8] = b"\xff\xfe\x76\x00\x61\x00\x72\x00";
        std::fs::write(&pac, utf16).unwrap();

        let _ = pac_content(dir.path());
        assert_eq!(std::fs::read(&pac).unwrap(), utf16);

        // user-rule.txt 变化那条路径同样不写盘
        merge_user_rules(&pac, &["||example.com^".to_string()]);
        assert_eq!(std::fs::read(&pac).unwrap(), utf16);
    }

    #[test]
    fn user_rule_change_is_merged_into_pac_file() {
        let dir = tempfile::tempdir().unwrap();
        let pac = dir.path().join(PAC_FILE);
        std::fs::write(&pac, generate_pac_content(&["||old.com^".to_string()])).unwrap();
        merge_user_rules(&pac, &["||new.com^".to_string()]);
        assert!(std::fs::read_to_string(&pac)
            .unwrap()
            .starts_with("var __USERRULES__ = [\n  \"||new.com^\"\n];"));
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
        let mut server = PacServer::start(cfg, dir.path().to_path_buf(), Some("s3cret".into()), tx)
            .await
            .unwrap();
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
        let mut server2 = PacServer::start(cfg2, dir.path().to_path_buf(), None, tx2)
            .await
            .unwrap();
        let open = get_pac(addr, &host, "/pac").await;
        assert!(open.starts_with("HTTP/1.1 200 OK"), "{open}");
        server2.stop().await;
    }

    /// V4：IPv6 开启且系统有可用 IPv6 时，按 `pac_url()` 的地址经 `[::1]` 能取到
    /// PAC 内容；PAC URL 的主机必须落在实际监听里（不变量 I2）。
    #[tokio::test]
    async fn pac_server_serves_on_ipv6_loopback_when_enabled() {
        if !system_ipv6_available() {
            println!("SKIP: no usable IPv6 on this system");
            return;
        }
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
            isIPv6Enabled: true,
            // 无 secret 场景：关掉"安全本地 PAC"，否则服务端会按 C# 语义静默关连接
            secureLocalPac: false,
            ..Default::default()
        };

        let content = pac_content(dir.path());
        let url = pac_url(&cfg, &content, None);

        let (tx, _rx) = watch::channel(String::new());
        let mut server =
            PacServer::start(cfg, dir.path().to_path_buf(), None, tx).await.unwrap();

        let requested: SocketAddr = url
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let expected: SocketAddr = format!("[::1]:{port}").parse().unwrap();
        assert_eq!(requested, expected, "pac_url host must be [::1] when ipv6 on");

        let body = get_pac(
            requested,
            &requested.to_string(),
            &format!("/pac?hash={}", content_hash(&content)),
        )
        .await;
        assert!(body.starts_with("HTTP/1.1 200 OK"), "{body}");
        assert!(body.contains("FindProxyForURL"), "{body}");

        server.stop().await;
    }

    #[tokio::test]
    async fn pac_server_accepts_lowercase_host_header() {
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
            secureLocalPac: false,
            ..Default::default()
        };

        let (tx, _rx) = watch::channel(String::new());
        let mut server =
            PacServer::start(cfg, dir.path().to_path_buf(), None, tx).await.unwrap();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(format!("GET /pac HTTP/1.1\r\nhost: {addr}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out)).await;
        let resp = String::from_utf8_lossy(&out);
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");

        server.stop().await;
    }

    #[test]
    fn file_stamp_tracks_creation_update_and_removal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.txt");

        assert_eq!(file_stamp(&path), None);

        std::fs::write(&path, "abc").unwrap();
        let s1 = file_stamp(&path);
        assert!(s1.is_some());

        std::fs::write(&path, "abcdef").unwrap();
        let s2 = file_stamp(&path);
        assert_ne!(s2, s1);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(file_stamp(&path), None);
    }
}
