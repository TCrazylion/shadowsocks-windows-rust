//! 更新检查、附件下载与升级时的 PAC 版本迁移（对应 C# `Controller/Service/UpdateChecker.cs`）。
//!
//! 仓库坐标 [`RELEASE_FEED_URL`] 指向 GitHub Releases API；若留空则隐藏更新检查功能。

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use crate::config::GuiConfig;
use crate::net::{FetchError, Fetcher, UPDATE_MAX_BYTES};
use crate::pac::{generate_pac_content, read_user_rules, PAC_FILE};

/// GitHub Releases API 地址。
///
/// 留空表示功能隐藏；填 `https://api.github.com/repos/<owner>/<repo>/releases` 即启用。
pub const RELEASE_FEED_URL: &str =
    "https://api.github.com/repos/TCrazylion/shadowsocks-windows-rust/releases";

/// 发布源 JSON 的最大抓取体积（10 MiB）。
pub const RELEASES_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// 更新检查功能是否已启用。
pub fn update_check_enabled() -> bool {
    !RELEASE_FEED_URL.trim().is_empty()
}

/// 解析版本号为四段数字 `[major, minor, patch, revision]`。
///
/// 规则：去掉首尾空白；允许去掉**一个**前导 `v` / `V`；按 `.` 切分为 1–4 段，
/// 每段必须非空且全为 ASCII 数字并能放入 `u32`；不足四段尾部补 0；其余一律返回 `None`。
pub fn parse_version(s: &str) -> Option<[u32; 4]> {
    let trimmed = s.trim();
    let body = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if body.is_empty() {
        return None;
    }
    let mut parts = [0u32; 4];
    for (count, seg) in body.split('.').enumerate() {
        if count >= 4 || seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts[count] = seg.parse::<u32>().ok()?;
    }
    Some(parts)
}

/// 两个版本号的先后关系。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionOrder {
    Older,
    Same,
    Newer,
}

/// 逐段比较 `saved` 与 `current`。
///
/// - `current` 解析不了 → [`VersionOrder::Same`]（实际不会发生，通常为编译期常量）。
/// - `saved` 解析不了 → [`VersionOrder::Older`]（视为更旧，触发一次迁移）。
pub fn compare_versions(saved: &str, current: &str) -> VersionOrder {
    let Some(cur) = parse_version(current) else {
        return VersionOrder::Same;
    };
    let Some(old) = parse_version(saved) else {
        return VersionOrder::Older;
    };
    match old.cmp(&cur) {
        Ordering::Less => VersionOrder::Older,
        Ordering::Equal => VersionOrder::Same,
        Ordering::Greater => VersionOrder::Newer,
    }
}

/// GitHub Release 条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag_name: String,
    pub prerelease: bool,
    pub body: String,
    pub assets: Vec<ReleaseAsset>,
}

/// Release 附件条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: Option<u64>,
}

/// 更新检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheck {
    UpToDate,
    Available(Box<Release>),
}

/// 更新检查错误（结构化，不带面向用户的自然语言文案）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateCheckError {
    #[error("update check is disabled")]
    Disabled,
    #[error("fetch failed: {0}")]
    Fetch(#[from] FetchError),
    #[error("bad release feed: {0}")]
    BadFeed(String),
}

fn parse_releases_feed(raw: &[u8]) -> Result<Vec<Release>, UpdateCheckError> {
    let value: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|e| UpdateCheckError::BadFeed(format!("invalid json: {e}")))?;
    let Some(items) = value.as_array() else {
        return Err(UpdateCheckError::BadFeed(
            "top-level JSON value must be an array".to_string(),
        ));
    };

    let mut releases = Vec::with_capacity(items.len());
    for item in items {
        let Some(tag_name) = item.get("tag_name").and_then(|v| v.as_str()) else {
            continue;
        };
        let prerelease = item
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let body = item
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let assets = item
            .get("assets")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        let name = a.get("name")?.as_str()?.to_string();
                        let url = a.get("browser_download_url")?.as_str()?.to_string();
                        let size = a.get("size").and_then(|v| v.as_u64());
                        Some(ReleaseAsset { name, url, size })
                    })
                    .collect()
            })
            .unwrap_or_default();
        releases.push(Release {
            tag_name: tag_name.to_string(),
            prerelease,
            body,
            assets,
        });
    }
    Ok(releases)
}

/// 向 `feed_url` 拉取发布列表并检查是否存在可更新版本。
pub async fn check_for_update(
    fetcher: &Fetcher,
    feed_url: &str,
    current_version: &str,
    skipped_tag: &str,
    include_prerelease: bool,
) -> Result<UpdateCheck, UpdateCheckError> {
    if feed_url.trim().is_empty() {
        return Err(UpdateCheckError::Disabled);
    }
    let raw = fetcher.fetch(feed_url, RELEASES_MAX_BYTES).await?;
    let releases = parse_releases_feed(&raw)?;
    let skipped = skipped_tag.trim();

    for release in releases {
        let tag = release.tag_name.trim();
        if !skipped.is_empty() && tag == skipped {
            return Ok(UpdateCheck::UpToDate);
        }
        if parse_version(tag).is_none() {
            continue;
        }
        if compare_versions(tag, current_version) == VersionOrder::Newer
            && (!release.prerelease || include_prerelease)
        {
            return Ok(UpdateCheck::Available(Box::new(release)));
        }
    }

    Ok(UpdateCheck::UpToDate)
}

/// 返回发布中第一个以 `.zip` 结尾（不区分大小写）的附件。
pub fn zip_asset(release: &Release) -> Option<&ReleaseAsset> {
    release
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(".zip"))
}

/// 更新下载临时目录：`dir/ss_win_temp`。
pub fn temp_dir(dir: &Path) -> PathBuf {
    dir.join("ss_win_temp")
}

/// 将发布附件下载到 `dir/ss_win_temp/<name>`，返回落盘后的完整路径。
pub async fn download_asset(
    fetcher: &Fetcher,
    dir: &Path,
    asset: &ReleaseAsset,
) -> anyhow::Result<PathBuf> {
    let name = asset.name.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
    {
        anyhow::bail!("invalid asset filename: {:?}", asset.name);
    }

    let data = fetcher.fetch(&asset.url, UPDATE_MAX_BYTES).await?;
    let dest_dir = temp_dir(dir);
    std::fs::create_dir_all(&dest_dir)?;
    let dest = dest_dir.join(name);
    std::fs::write(&dest, &data)?;
    Ok(dest)
}

/// 升级后首次启动时对 `pac.txt` 的迁移结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacMigration {
    NotNeeded,
    Regenerated,
    KeptCustom,
}

/// 版本升级后按需重建标准 `pac.txt`；自定义 `pac.txt` 任何情况下都不会被删除。
pub fn migrate_pac_on_version_change(
    dir: &Path,
    cfg: &GuiConfig,
    saved_version: &str,
) -> PacMigration {
    if compare_versions(saved_version, crate::CONFIG_VERSION) != VersionOrder::Older {
        return PacMigration::NotNeeded;
    }
    if !cfg.regeneratePacOnUpdate {
        return PacMigration::NotNeeded;
    }
    let pac_path = dir.join(PAC_FILE);
    if !pac_path.exists() {
        return PacMigration::NotNeeded;
    }

    let expected = generate_pac_content(&read_user_rules(dir));
    let actual = match std::fs::read_to_string(&pac_path) {
        Ok(content) => content,
        Err(err) => {
            tracing::info!(
                error = %err,
                "failed to read pac.txt during version migration; keeping existing file"
            );
            return PacMigration::KeptCustom;
        }
    };
    if actual != expected {
        tracing::info!(
            saved_version = %saved_version,
            current_version = %crate::CONFIG_VERSION,
            "pac.txt has custom content; keeping it during version migration"
        );
        return PacMigration::KeptCustom;
    }

    match std::fs::remove_file(&pac_path) {
        Ok(()) => {
            tracing::info!(
                saved_version = %saved_version,
                current_version = %crate::CONFIG_VERSION,
                "removed standard pac.txt for regeneration after version upgrade"
            );
            PacMigration::Regenerated
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to remove standard pac.txt during version migration; keeping file"
            );
            PacMigration::KeptCustom
        }
    }
}
