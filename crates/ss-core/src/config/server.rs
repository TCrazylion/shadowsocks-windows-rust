//! 服务器配置（对应 `Model/Server.cs`）与 SIP002/legacy `ss://` URL 解析/生成。
//!
//! URL 编解码行为对齐 C# 的 `HttpUtility.UrlEncode/UrlDecode`：
//! 空格编码为 `+`、十六进制小写、解码时 `+` 还原为空格。

use base64::engine::general_purpose::STANDARD as B64_STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};

pub const SERVER_DEFAULT_METHOD: &str = "chacha20-ietf-poly1305";
pub const SERVER_DEFAULT_PORT: u16 = 8388;
const DEFAULT_SERVER_TIMEOUT_SEC: u32 = 5;

/// 对应 C# `Server` 类。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Server {
    #[serde(deserialize_with = "crate::config::deserialize_string_lenient")]
    pub server: String,
    #[serde(deserialize_with = "crate::config::deserialize_u16_lenient")]
    pub server_port: u16,
    #[serde(deserialize_with = "crate::config::deserialize_string_lenient")]
    pub password: String,
    #[serde(deserialize_with = "crate::config::deserialize_string_lenient")]
    pub method: String,
    // 可选字段：C# 标注了 NullValueHandling.Ignore + DefaultValueHandling.IgnoreAndPopulate，
    // 为空时不出现在 JSON 中。
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "crate::config::deserialize_string_lenient"
    )]
    pub plugin: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "crate::config::deserialize_string_lenient"
    )]
    pub plugin_opts: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "crate::config::deserialize_string_lenient"
    )]
    pub plugin_args: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "crate::config::deserialize_string_lenient"
    )]
    pub remarks: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "crate::config::deserialize_string_lenient"
    )]
    pub group: String,

    #[serde(deserialize_with = "crate::config::deserialize_u32_lenient")]
    pub timeout: u32,
    /// 从 legacy `ss://` URL 导入时置位（C# 公共字段，始终序列化）。
    pub warnLegacyUrl: bool,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            server: String::new(),
            server_port: SERVER_DEFAULT_PORT,
            password: String::new(),
            method: SERVER_DEFAULT_METHOD.to_string(),
            plugin: String::new(),
            plugin_opts: String::new(),
            plugin_args: String::new(),
            remarks: String::new(),
            group: String::new(),
            timeout: DEFAULT_SERVER_TIMEOUT_SEC,
            warnLegacyUrl: false,
        }
    }
}

impl Server {
    /// 对应 C# `Server.ToString()` 的首段判断：地址为空即"尚未配置"。
    /// 显示名由界面层按语言生成（`ss-app` 的 `server_label`），ss-core 不产生文案。
    pub fn is_unconfigured(&self) -> bool {
        self.server.trim().is_empty()
    }

    /// 在更新后的列表里找回这一台：先找完全相等的，再找「地址 + 端口 + 分组」都相同的第一个。
    pub fn locate_in(&self, configs: &[Server]) -> Option<usize> {
        if let Some(pos) = configs.iter().position(|s| s == self) {
            return Some(pos);
        }
        configs.iter().position(|s| {
            s.server == self.server && s.server_port == self.server_port && s.group == self.group
        })
    }

    /// 对应 `Server.Identifier()`，作为插件实例 map 的 key。
    pub fn identifier(&self) -> String {
        format!("{}:{}", self.server, self.server_port)
    }

    /// 对应 `Server.FormalHostName`：IPv6 加方括号（RFC 3986）。
    pub fn formal_host_name(&self) -> String {
        if self.server.contains(':') {
            format!("[{}]", self.server)
        } else {
            self.server.clone()
        }
    }

    /// 对应 `Server.GetURL()`。
    pub fn get_url(&self, legacy_url: bool) -> String {
        let mut url = if legacy_url && self.plugin.is_empty() {
            // 旧格式：整体 base64（带填充）
            let parts = format!(
                "{}:{}@{}:{}",
                self.method, self.password, self.server, self.server_port
            );
            B64_STANDARD.encode(parts.as_bytes())
        } else {
            // SIP002
            let parts = format!("{}:{}", self.method, self.password);
            let b64 = B64_STANDARD.encode(parts.as_bytes());
            let websafe = b64.replace('+', "-").replace('/', "_");
            let websafe = websafe.trim_end_matches('=');

            let mut u = format!(
                "{websafe}@{}:{}/",
                self.formal_host_name(),
                self.server_port
            );
            if !self.plugin.trim().is_empty() {
                let mut plugin_part = self.plugin.clone();
                if !self.plugin_opts.trim().is_empty() {
                    plugin_part.push(';');
                    plugin_part.push_str(&self.plugin_opts);
                }
                u.push_str("?plugin=");
                u.push_str(&url_encode(&plugin_part));
            }
            u
        };

        if !self.remarks.is_empty() {
            url.push('#');
            url.push_str(&url_encode(&self.remarks));
        }
        format!("ss://{url}")
    }

    /// 对应 `Server.ParseURL()`：解析单个 `ss://` URL（legacy 或 SIP002）。
    pub fn parse_url(server_url: &str) -> Option<Server> {
        let s = server_url.trim();
        if !s.to_ascii_lowercase().starts_with("ss://") {
            return None;
        }
        if let Some(srv) = parse_legacy_url(s) {
            return Some(srv);
        }
        parse_sip002_url(s)
    }

    /// 对应 `Server.GetServers()`：按空白/换行拆分后逐条解析，忽略无法解析的条目。
    pub fn get_servers(ss_url: &str) -> Vec<Server> {
        ss_url
            .split(['\r', '\n', ' '])
            .filter_map(Server::parse_url)
            .collect()
    }

    /// 对应 `Configuration.CheckServer`（不含密码/地址非空校验的 UI 提示细分）。
    pub fn validate(&self) -> Result<(), crate::config::ConfigError> {
        crate::config::check_port(self.server_port)?;
        if self.password.is_empty() {
            return Err(crate::config::ConfigError::BlankPassword);
        }
        if self.server.is_empty() {
            return Err(crate::config::ConfigError::BlankServer);
        }
        crate::config::check_timeout(self.timeout, crate::config::MAX_SERVER_TIMEOUT_SEC)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// URL 编解码（对齐 HttpUtility.UrlEncode/UrlDecode）
// ---------------------------------------------------------------------------

fn is_url_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'*')
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b' ' => out.push('+'),
            b if is_url_safe(b) => out.push(b as char),
            b => out.push_str(&format!("%{b:02x}")),
        }
    }
    out
}

fn url_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = (bytes[i + 1] as char).to_digit(16)?;
                let lo = (bytes[i + 2] as char).to_digit(16)?;
                out.push((hi * 16 + lo) as u8);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

// ---------------------------------------------------------------------------
// legacy / SIP002 解析
// ---------------------------------------------------------------------------

fn is_base64_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'/' | b'_' | b'=')
}

/// 对应 `Server.ParseLegacyURL`：`ss://<base64(method:password@host:port)>[#tag]`。
fn parse_legacy_url(ss_url: &str) -> Option<Server> {
    let rest = &ss_url[5..];
    let (b64_part, tag) = match rest.find('#') {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    // 对应 C# UrlFinder 的字符集约束
    if b64_part.is_empty() || !b64_part.bytes().all(is_base64_char) {
        return None;
    }
    let b64 = b64_part.trim_end_matches('/');

    let decoded = decode_base64_lossy_padding(b64)?;
    let text = String::from_utf8(decoded).ok()?;
    // 对应 DetailsParser：^method:password@host:port$（密码可含 '@'，取最后一个）
    let at = text.rfind('@')?;
    let (left, right) = (&text[..at], &text[at + 1..]);
    let colon = left.find(':')?;
    let method = &left[..colon];
    let password = &left[colon + 1..];
    let (host, port) = right.rsplit_once(':')?;
    if host.is_empty() || method.is_empty() {
        return None;
    }
    let port: u16 = port.parse().ok()?;

    let mut server = Server {
        server: host.to_string(),
        server_port: port,
        password: password.to_string(),
        method: method.to_string(),
        ..Default::default()
    };
    if let Some(tag) = tag {
        server.remarks = url_decode(tag).unwrap_or_default();
    }
    server.warnLegacyUrl = true;
    Some(server)
}

/// 对应 `Server.ParseURL` 的 SIP002 分支。
fn parse_sip002_url(ss_url: &str) -> Option<Server> {
    let url = url::Url::parse(ss_url).ok()?;
    if url.scheme() != "ss" {
        return None;
    }
    // url crate 对 IPv6 host 返回带方括号的形式（"[::1]"），去掉方括号
    // 与 C# `Uri.Host`（不带括号）行为一致
    let host = url
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = url.port()?;

    // userinfo：web-safe base64（可能仍是标准 base64 或带百分号编码）
    let raw_userinfo = url.username();
    if raw_userinfo.is_empty() {
        return None;
    }
    let b64 = url_decode(raw_userinfo)?;
    let b64 = b64.replace('-', "+").replace('_', "/");
    let decoded = decode_base64_lossy_padding(&b64)?;
    let userinfo = String::from_utf8(decoded).ok()?;
    let (method, password) = userinfo.split_once(':')?;

    let mut server = Server {
        server: host,
        server_port: port,
        password: password.to_string(),
        method: method.to_string(),
        ..Default::default()
    };

    // tag（fragment）→ remarks
    if let Some(fragment) = url.fragment() {
        server.remarks = url_decode(fragment).unwrap_or_default();
    }

    // 查询串 plugin 参数（忽略其他参数）
    if let Some(query) = url.query() {
        for pair in query.split('&') {
            // 不带 '=' 的参数（如裸 flag）直接跳过；插件参数本身解码失败仍拒绝整条链接
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            if key == "plugin" {
                let plugin = url_decode(value)?;
                let mut parts = plugin.splitn(2, ';');
                server.plugin = parts.next().unwrap_or_default().to_string();
                server.plugin_opts = parts.next().unwrap_or_default().to_string();
                break;
            }
        }
    }

    Some(server)
}

/// 补齐 base64 填充后解码。
fn decode_base64_lossy_padding(b64: &str) -> Option<Vec<u8>> {
    let padded = match b64.len() % 4 {
        0 => b64.to_string(),
        n => format!("{b64}{}", "=".repeat(4 - n)),
    };
    B64_STANDARD.decode(padded.as_bytes()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server1() -> Server {
        Server {
            server: "192.168.100.1".into(),
            server_port: 8888,
            password: "test".into(),
            method: "bf-cfb".into(),
            ..Default::default()
        }
    }

    fn server2() -> Server {
        Server {
            server: "192.168.1.1".into(),
            server_port: 8388,
            password: "test".into(),
            method: "bf-cfb".into(),
            ..Default::default()
        }
    }

    fn with_remarks(s: Server, remarks: &str) -> Server {
        let mut s = s;
        s.remarks = remarks.into();
        s
    }

    fn with_plugin(s: Server) -> Server {
        let mut s = s;
        s.plugin = "obfs-local".into();
        s.plugin_opts = "obfs=http;obfs-host=google.com".into();
        s
    }

    #[test]
    fn url_generate_legacy() {
        // 移植自 UrlTest.cs TestUrlGenerate
        let s1 = server1();
        assert_eq!(
            s1.get_url(true),
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xMDAuMTo4ODg4"
        );
        let s1r = with_remarks(server1(), "example-server 1");
        assert_eq!(
            s1r.get_url(true),
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xMDAuMTo4ODg4#example-server+1"
        );
        let s1p = with_plugin(server1());
        assert_eq!(
            s1p.get_url(true),
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888/?plugin=obfs-local%3bobfs%3dhttp%3bobfs-host%3dgoogle.com"
        );
        let s1pr = with_remarks(with_plugin(server1()), "example-server 1");
        assert_eq!(
            s1pr.get_url(true),
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888/?plugin=obfs-local%3bobfs%3dhttp%3bobfs-host%3dgoogle.com#example-server+1"
        );
    }

    #[test]
    fn url_generate_legacy_with_padding() {
        // server2 的 base64 带填充
        let s2 = server2();
        assert_eq!(
            s2.get_url(true),
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xLjE6ODM4OA=="
        );
    }

    #[test]
    fn url_parse_legacy_and_sip002() {
        // 移植自 UrlTest.cs TestParseUrl_Server1
        let input = [
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xMDAuMTo4ODg4",
            "\r\n",
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xMDAuMTo4ODg4/",
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xMDAuMTo4ODg4#example-server+1",
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xMDAuMTo4ODg4/#example-server+1",
        ]
        .join("\r\n");

        let expected = [
            server1(),
            server1(),
            with_remarks(server1(), "example-server 1"),
            with_remarks(server1(), "example-server 1"),
        ];
        let actual = Server::get_servers(&input);
        assert_eq!(actual.len(), expected.len(), "wrong number of configs");
        for (e, a) in expected.iter().zip(actual.iter()) {
            assert_eq!(e.server, a.server);
            assert_eq!(e.server_port, a.server_port);
            assert_eq!(e.password, a.password);
            assert_eq!(e.method, a.method);
            assert_eq!(e.plugin, a.plugin);
            assert_eq!(e.plugin_opts, a.plugin_opts);
            assert_eq!(e.remarks, a.remarks);
            assert_eq!(e.timeout, a.timeout);
        }

        let input2 = [
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888",
            "\r\n",
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888/",
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888#example-server+1",
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888/#example-server+1",
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888/?plugin=obfs-local%3bobfs%3dhttp%3bobfs-host%3dgoogle.com",
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888/?plugin=obfs-local%3bobfs%3dhttp%3bobfs-host%3dgoogle.com#example-server+1",
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888/?plugin=obfs-local%3bobfs%3dhttp%3bobfs-host%3dgoogle.com&unsupported=1#example-server+1",
        ]
        .join("\r\n");
        let expected2 = [
            server1(),
            server1(),
            with_remarks(server1(), "example-server 1"),
            with_remarks(server1(), "example-server 1"),
            with_plugin(server1()),
            with_remarks(with_plugin(server1()), "example-server 1"),
            with_remarks(with_plugin(server1()), "example-server 1"),
        ];
        let actual2 = Server::get_servers(&input2);
        assert_eq!(actual2.len(), expected2.len(), "wrong number of configs");
        for (e, a) in expected2.iter().zip(actual2.iter()) {
            assert_eq!(e.server, a.server);
            assert_eq!(e.server_port, a.server_port);
            assert_eq!(e.password, a.password);
            assert_eq!(e.method, a.method);
            assert_eq!(e.plugin, a.plugin);
            assert_eq!(e.plugin_opts, a.plugin_opts);
            assert_eq!(e.remarks, a.remarks);
            assert_eq!(e.timeout, a.timeout);
        }
    }

    #[test]
    fn url_parse_server2_with_padding() {
        let input = [
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xLjE6ODM4OA==",
            "\r\n",
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xLjE6ODM4OA==/",
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xLjE6ODM4OA==#example-server+2",
            "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xLjE6ODM4OA==/#example-server+2",
        ]
        .join("\r\n");
        let actual = Server::get_servers(&input);
        assert_eq!(actual.len(), 4);
        assert_eq!(actual[0].server, "192.168.1.1");
        assert_eq!(actual[0].server_port, 8388);
        assert_eq!(actual[3].remarks, "example-server 2");
    }

    #[test]
    fn url_roundtrip_sip002() {
        let mut s = server1();
        s.remarks = "备注 test".into();
        s.plugin = "v2ray-plugin".into();
        s.plugin_opts = "mode=websocket".into();
        let url = s.get_url(false);
        let parsed = Server::parse_url(&url).expect("parse failed");
        assert_eq!(parsed.server, s.server);
        assert_eq!(parsed.server_port, s.server_port);
        assert_eq!(parsed.password, s.password);
        assert_eq!(parsed.method, s.method);
        assert_eq!(parsed.plugin, s.plugin);
        assert_eq!(parsed.plugin_opts, s.plugin_opts);
        assert_eq!(parsed.remarks, s.remarks);
    }

    #[test]
    fn url_parse_ipv6() {
        let s = Server {
            server: "::1".into(),
            server_port: 8388,
            password: "p".into(),
            method: "aes-256-gcm".into(),
            ..Default::default()
        };
        let url = s.get_url(false);
        assert!(url.contains("@[::1]:8388/"), "url = {url}");
        let parsed = Server::parse_url(&url).unwrap();
        assert_eq!(parsed.server, "::1");
        assert_eq!(parsed.server_port, 8388);
    }

    #[test]
    fn url_parse_rejects_garbage() {
        assert!(Server::parse_url("http://example.com").is_none());
        assert!(Server::parse_url("ss://").is_none());
        assert!(Server::parse_url("").is_none());
        assert!(Server::parse_url("ss://!!!!").is_none());
    }

    #[test]
    fn legacy_password_with_at_and_colon() {
        // 密码含 '@' 与 ':'（legacy 正则语义：密码贪婪到最后的 '@'）
        let s = Server {
            server: "example.com".into(),
            server_port: 1234,
            method: "aes-256-gcm".into(),
            password: "p@ss:word".into(),
            ..Default::default()
        };
        let url = s.get_url(true);
        assert_eq!(
            url,
            "ss://YWVzLTI1Ni1nY206cEBzczp3b3JkQGV4YW1wbGUuY29tOjEyMzQ="
        );
        let parsed = Server::parse_url(&url).unwrap();
        assert_eq!(parsed.password, "p@ss:word");
        assert!(parsed.warnLegacyUrl);
    }

    #[test]
    fn query_param_without_equals_is_skipped() {
        // 查询串里混进不带 '=' 的参数（裸 flag）不能让整条链接被拒
        let parsed = Server::parse_url(
            "ss://YmYtY2ZiOnRlc3Q@192.168.100.1:8888/?flag&plugin=obfs-local%3bobfs%3dhttp",
        )
        .unwrap();
        assert_eq!(parsed.plugin, "obfs-local");
    }
}
