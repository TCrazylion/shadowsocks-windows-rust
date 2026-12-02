//! SIP008 在线配置（订阅）：解析、整组替换、选中项保持。
//! 对应 C# `Controller/Service/OnlineConfigResolver.cs` 与控制器里的 SIP008 段。
//!
//! 解析规则与 C# 一致：递归遍历 JSON，凡是同时含 `server`、`server_port`、`password`、`method`
//! 的对象都是一台服务器，`group` 一律设为订阅地址。在此之外额外支持两种 C# 不认、但很常见的格式：
//! base64（标准或 URL 安全字母表）编码的 `ss://` 列表，以及明文的 `ss://` 列表。
//! 响应顶层的 `bytes_used` / `bytes_remaining` / `expiry`（SIP008 的流量信息）一并读出，只放内存。
//!
//! 与 C# 的差异：订阅里的 `plugin_args` 一律丢弃。它是原样传给插件进程的命令行，不在 SIP008 之内；
//! 采纳它等于让订阅提供方（或被篡改的 `http://` 订阅）在本机执行任意命令。SIP008 的 `plugin` 与
//! `plugin_opts` 照常保留；插件程序本身只从程序目录启动（见 [`crate::plugin`]）。

use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use base64::Engine;
use serde_json::Value;

use crate::config::Server;

/// 一次订阅响应的解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Subscription {
    pub servers: Vec<Server>,
    /// 顶层的流量信息，字段缺省时为 `None`
    pub usage: Usage,
}

/// SIP008 的流量信息（字节；`expiry` 为 unix 秒）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub bytes_used: Option<u64>,
    pub bytes_remaining: Option<u64>,
    pub expiry: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("not JSON and not a base64 ss:// list: {0}")]
    NotJson(String),
    #[error("a server entry has invalid fields: {0}")]
    InvalidServer(String),
    #[error("no server found in the response")]
    Empty,
}

/// 解析订阅响应体。
pub fn parse_subscription(body: &[u8]) -> Result<Subscription, ParseError> {
    let text = String::from_utf8_lossy(body);
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => parse_json(&value),
        Err(json_error) => {
            let decoded = decode_base64(&text)
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_else(|| text.to_string());
            let servers = Server::get_servers(&decoded);
            if servers.is_empty() {
                return Err(ParseError::NotJson(json_error.to_string()));
            }
            Ok(Subscription {
                servers,
                usage: Usage::default(),
            })
        }
    }
}

/// 对应 C# `OnlineConfigResolverEx.GetServers`：按文档顺序递归查找。
fn parse_json(root: &Value) -> Result<Subscription, ParseError> {
    let mut servers = Vec::new();
    collect_servers(root, &mut servers)?;
    if servers.is_empty() {
        return Err(ParseError::Empty);
    }
    Ok(Subscription {
        servers,
        usage: parse_usage(root),
    })
}

fn collect_servers(value: &Value, out: &mut Vec<Server>) -> Result<(), ParseError> {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_servers(item, out)?;
            }
        }
        Value::Object(map) => {
            if is_server_object(map) {
                let mut server: Server = serde_json::from_value(Value::Object(map.clone()))
                    .map_err(|e| ParseError::InvalidServer(e.to_string()))?;
                server.group.clear();
                server.warnLegacyUrl = false;
                // 原始命令行不在 SIP008 内，也不采纳：它会被原样拼进插件进程的命令行
                server.plugin_args.clear();
                out.push(server);
                // 与 C# 一致：已是服务器的对象不再向下找
                return Ok(());
            }
            for (_, child) in map {
                collect_servers(child, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn is_server_object(map: &serde_json::Map<String, Value>) -> bool {
    ["server", "server_port", "password", "method"]
        .iter()
        .all(|field| map.contains_key(*field))
}

/// 顶层流量信息：数字按字节计；`expiry` 接受 unix 秒、 unix 毫秒或 RFC 3339 字符串。
fn parse_usage(root: &Value) -> Usage {
    let Value::Object(map) = root else {
        return Usage::default();
    };
    let number = |key: &str| match map.get(key) {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    Usage {
        bytes_used: number("bytes_used"),
        bytes_remaining: number("bytes_remaining"),
        expiry: map.get("expiry").and_then(parse_expiry),
    }
}

fn parse_expiry(value: &Value) -> Option<i64> {
    let secs = match value {
        Value::Number(n) => n.as_i64()?,
        Value::String(s) => {
            let s = s.trim();
            if let Ok(secs) = s.parse::<i64>() {
                secs
            } else {
                chrono::DateTime::parse_from_rfc3339(s).ok()?.timestamp()
            }
        }
        _ => return None,
    };
    // 毫秒时间戳（2001-09 之后的都超过这个数）换成秒
    Some(if secs.abs() >= 100_000_000_000 { secs / 1000 } else { secs })
}

/// base64 解码：兼容标准 / URL 安全字母表、缺失的填充与空白。
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if cleaned.is_empty() || !cleaned.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'/' | b'_' | b'=')) {
        return None;
    }
    let trimmed = cleaned.trim_end_matches('=');
    let padded = format!("{trimmed}{}", "=".repeat((4 - trimmed.len() % 4) % 4));
    STANDARD
        .decode(padded.as_bytes())
        .ok()
        .or_else(|| URL_SAFE.decode(padded.as_bytes()).ok())
}

// ---------------------------------------------------------------------------
// 合并与选中项
// ---------------------------------------------------------------------------

/// 用新列表整组替换 `group` 的服务器（对应 C# `UpdateOnlineConfigInternal`）：
/// 新成员的 `group` 设为该地址（同 C# `GetOnline`），去掉旧成员、追加新成员，
/// 再按"无分组在前"稳定排序（`GuiConfig::sort_servers`）。
pub fn replace_group(configs: &mut Vec<Server>, group: &str, mut fresh: Vec<Server>) {
    for server in &mut fresh {
        server.group = group.to_string();
    }
    configs.retain(|server| server.group != group);
    let mut sorted = std::mem::take(configs);
    sorted.extend(fresh);
    sorted.sort_by_key(|server| !server.group.is_empty());
    *configs = sorted;
}

/// 移除一个来源的全部服务器（对应 C# `RemoveOnlineConfig`）。
pub fn remove_group(configs: &mut Vec<Server>, group: &str) {
    configs.retain(|server| server.group != group);
}

/// 更新后重新定位选中项：按 host:port 找回原来的服务器（对应 C# `Server.Equals`），
/// 它被替换掉了就回到第 0 台。`previous` 为 `None` 表示原本就没有选中项。
pub fn locate_selected(configs: &[Server], previous: Option<&Server>) -> usize {
    previous
        .and_then(|old| {
            configs
                .iter()
                .position(|server| server.server == old.server && server.server_port == old.server_port)
        })
        .unwrap_or(0)
        .min(configs.len().saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_json(server: &str, port: u16, remark: &str) -> String {
        format!(
            r#"{{"server":"{server}","server_port":{port},"password":"p","method":"aes-256-gcm","remarks":"{remark}"}}"#
        )
    }

    #[test]
    fn parses_the_sip008_document_with_nested_nodes() {
        let a = server_json("a.example.com", 8388, "A");
        let b = server_json("b.example.com", 443, "B");
        let body = format!(
            r#"{{
              "version": 1,
              "bytes_used": 329898119,
              "bytes_remaining": 689689,
              "servers": [
                {{}},
                {a},
                {{"remark": "not a server", "child": [{b}]}},
                {{"server": "only-server.com", "password": "x", "method": "aes-128-gcm"}}
              ]
            }}"#
        );
        let sub = parse_subscription(body.as_bytes()).unwrap();
        assert_eq!(sub.servers.len(), 2, "only objects with all four fields count");
        assert_eq!(sub.servers[0].server, "a.example.com");
        assert_eq!(sub.servers[0].remarks, "A");
        assert_eq!(sub.servers[1].server, "b.example.com", "nested nodes are searched in document order");
        assert_eq!(sub.usage, Usage {
            bytes_used: Some(329_898_119),
            bytes_remaining: Some(689_689),
            expiry: None,
        });
    }

    #[test]
    fn reads_plugin_fields_and_expiry_in_every_common_shape() {
        let body = r#"{"expiry": 1700000000, "servers": [{"server":"h","server_port":1,"password":"p","method":"chacha20-ietf-poly1305","plugin":"obfs-local","plugin_opts":"obfs=http","plugin_args":"-v","timeout":7}]}"#;
        let sub = parse_subscription(body.as_bytes()).unwrap();
        let s = &sub.servers[0];
        // SIP008 的 plugin / plugin_opts 保留；plugin_args 是原样执行的命令行，订阅里的一律丢弃
        assert_eq!((s.plugin.as_str(), s.plugin_opts.as_str()), ("obfs-local", "obfs=http"));
        assert!(s.plugin_args.is_empty(), "a subscription must not supply a plugin command line");
        assert_eq!(s.timeout, 7);
        assert_eq!(s.method, "chacha20-ietf-poly1305");
        assert_eq!(sub.usage.expiry, Some(1_700_000_000));

        let body = format!(r#"{{"expiry": 1700000000123, "servers": [{}]}}"#, server_json("h", 1, ""));
        assert_eq!(parse_subscription(body.as_bytes()).unwrap().usage.expiry, Some(1_700_000_000), "milliseconds");
        let body = format!(r#"{{"expiry": "2023-11-14T22:13:20Z", "servers": [{}]}}"#, server_json("h", 1, ""));
        assert_eq!(parse_subscription(body.as_bytes()).unwrap().usage.expiry, Some(1_700_000_000), "RFC 3339");
        let body = format!(r#"{{"expiry": "soon", "servers": [{}]}}"#, server_json("h", 1, ""));
        assert_eq!(parse_subscription(body.as_bytes()).unwrap().usage.expiry, None, "unparseable expiry is ignored");
    }

    #[test]
    fn accepts_base64_encoded_and_plain_ss_lists() {
        let list = "ss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xMDAuMTo4ODg4#example-server+1\nss://YmYtY2ZiOnRlc3RAMTkyLjE2OC4xMDAuMTo4ODg4/\n";
        let mut b64 = STANDARD.encode(list);
        b64 = b64.trim_end_matches('=').to_string();
        let sub = parse_subscription(b64.as_bytes()).unwrap();
        assert_eq!(sub.servers.len(), 2);
        assert_eq!(sub.servers[0].remarks, "example-server 1");
        assert_eq!(sub.usage, Usage::default());

        // URL 安全字母表 + 换行
        let url_safe: String = URL_SAFE.encode(list).chars().collect::<Vec<_>>().chunks(40).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("\n");
        assert_eq!(parse_subscription(url_safe.as_bytes()).unwrap().servers.len(), 2);

        // 明文列表
        assert_eq!(parse_subscription(list.as_bytes()).unwrap().servers.len(), 2);
    }

    #[test]
    fn rejects_garbage_and_empty_results() {
        assert!(matches!(parse_subscription(b""), Err(ParseError::NotJson(_))));
        assert!(matches!(parse_subscription(b"<html>login</html>"), Err(ParseError::NotJson(_))));
        assert!(matches!(parse_subscription(b"not base64 !!!"), Err(ParseError::NotJson(_))));
        assert!(matches!(parse_subscription(br#"{"servers": []}"#), Err(ParseError::Empty)));
        assert!(matches!(parse_subscription(br#"{"a": {"b": 1}}"#), Err(ParseError::Empty)));
        // 端口越界：整份订阅算失败，与 C# 的 ToObject 抛异常一致
        let bad = br#"{"servers":[{"server":"h","server_port":70000,"password":"p","method":"x"}]}"#;
        assert!(matches!(parse_subscription(bad), Err(ParseError::InvalidServer(_))));
    }

    fn s(server: &str, group: &str) -> Server {
        Server {
            server: server.into(),
            group: group.into(),
            ..Default::default()
        }
    }

    #[test]
    fn replace_group_swaps_the_whole_group_and_keeps_ungrouped_first() {
        let mut configs = vec![s("u1", ""), s("old1", "G"), s("u2", ""), s("old2", "G")];
        replace_group(&mut configs, "G", vec![s("new1", ""), s("new2", "elsewhere")]);
        let names: Vec<&str> = configs.iter().map(|s| s.server.as_str()).collect();
        assert_eq!(names, ["u1", "u2", "new1", "new2"]);
        assert!(configs[2..].iter().all(|s| s.group == "G"), "fresh servers join the group");

        // 未知分组：只追加
        let mut configs = vec![s("u1", "")];
        replace_group(&mut configs, "other", vec![s("n", "other")]);
        let names: Vec<&str> = configs.iter().map(|s| s.server.as_str()).collect();
        assert_eq!(names, ["u1", "n"]);

        // 空列表：整组清掉
        replace_group(&mut configs, "other", Vec::new());
        let names: Vec<&str> = configs.iter().map(|s| s.server.as_str()).collect();
        assert_eq!(names, ["u1"]);
    }

    #[test]
    fn locate_selected_keeps_the_selection_by_host_port_or_falls_back_to_zero() {
        let old = s("old1", "G");
        let configs = vec![s("u1", ""), s("old1", "G"), s("x", "G")];
        assert_eq!(locate_selected(&configs, Some(&old)), 1, "same host:port after the update");
        let mut changed = old.clone();
        changed.server_port = 8443;
        assert_eq!(locate_selected(&configs, Some(&changed)), 0, "replaced server falls back to 0");
        assert_eq!(locate_selected(&configs, None), 0);
        assert_eq!(locate_selected(&[], Some(&old)), 0, "empty list never panics");
    }
}
