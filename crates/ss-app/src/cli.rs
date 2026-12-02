//! 命令行参数解析（目前仅支持 `ss://` 协议关联传入的 `--open-url`）。

/// 解析后的命令行参数。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CliArgs {
    /// 通过 `--open-url <url>` 或 `--open-url=<url>` 传入的待导入 URL。
    pub open_url: Option<String>,
}

/// 解析命令行参数（`args` 不包含 `argv[0]`）。
///
/// 规则：
/// - 只识别 `--open-url <url>` 与 `--open-url=<url>`；
/// - 缺失值或 trim 后为空的值视作无效并忽略；
/// - 未知选项与多余位置参数静默忽略；
/// - 多次出现 `--open-url` 时保留第一个有效非空值。
pub fn parse_args<I, S>(args: I) -> CliArgs
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = CliArgs::default();
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--open-url" {
            if let Some(next) = iter.next() {
                let trimmed = next.as_ref().trim();
                if out.open_url.is_none() && !trimmed.is_empty() {
                    out.open_url = Some(trimmed.to_string());
                }
            }
        } else if let Some(val) = s.strip_prefix("--open-url=") {
            let trimmed = val.trim();
            if out.open_url.is_none() && !trimmed.is_empty() {
                out.open_url = Some(trimmed.to_string());
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_open_url_separate_arg() {
        let parsed = parse_args(["--open-url", "ss://YWVzLTI1Ni1nY206cGFzcw@1.2.3.4:8388#hk"]);
        assert_eq!(
            parsed.open_url.as_deref(),
            Some("ss://YWVzLTI1Ni1nY206cGFzcw@1.2.3.4:8388#hk")
        );
    }

    #[test]
    fn parses_open_url_equals_form() {
        let parsed = parse_args(["--open-url=ss://YWVzLTI1Ni1nY206cGFzcw@1.2.3.4:8388#jp"]);
        assert_eq!(
            parsed.open_url.as_deref(),
            Some("ss://YWVzLTI1Ni1nY206cGFzcw@1.2.3.4:8388#jp")
        );
    }

    #[test]
    fn ignores_missing_or_empty_values() {
        assert_eq!(parse_args(["--open-url"]).open_url, None);
        assert_eq!(parse_args(["--open-url", "   "]).open_url, None);
        assert_eq!(parse_args(["--open-url="]).open_url, None);
        assert_eq!(parse_args(["--open-url=   "]).open_url, None);
    }

    #[test]
    fn ignores_unknown_args_and_keeps_first_valid_open_url() {
        let parsed = parse_args([
            "--unknown",
            "positional",
            "--open-url=",
            "--open-url",
            "   ",
            "--open-url",
            "ss://first",
            "--open-url=ss://second",
        ]);
        assert_eq!(parsed.open_url.as_deref(), Some("ss://first"));
    }
}
