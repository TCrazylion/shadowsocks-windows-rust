//! 更新检查、附件下载与升级时 PAC 版本迁移的集成测试（全部使用本地 127.0.0.1 源站）。

mod common;

use ss_core::config::GuiConfig;
use ss_core::net::Fetcher;
use ss_core::pac::{touch_pac_files, PAC_FILE};
use ss_core::update::{
    check_for_update, compare_versions, download_asset, migrate_pac_on_version_change,
    parse_version, temp_dir, update_check_enabled, zip_asset, PacMigration, Release, ReleaseAsset,
    UpdateCheck, UpdateCheckError, VersionOrder, RELEASE_FEED_URL,
};

#[test]
fn t1_parse_version_cases() {
    assert_eq!(
        (
            parse_version("v1.2.3"),
            parse_version("1.2.3.4"),
            parse_version("ss-rust/0.1.0"),
            parse_version(""),
            parse_version("1.2.3-beta"),
        ),
        (Some([1, 2, 3, 0]), Some([1, 2, 3, 4]), None, None, None)
    );
}

#[test]
fn t2_compare_versions_cases() {
    assert_eq!(
        (
            compare_versions("0.1.9.9", "0.2.0.0"),
            compare_versions("0.2.0.0", "0.2.0.0"),
            compare_versions("ss-rust/0.1.0", "0.2.0.0"),
            compare_versions("0.3.0.0", "0.2.0.0"),
        ),
        (
            VersionOrder::Older,
            VersionOrder::Same,
            VersionOrder::Older,
            VersionOrder::Newer,
        )
    );
}

#[tokio::test]
async fn t3_check_for_update_release_selection() {
    let feed = r#"[
        {"tag_name": "v0.3.0", "prerelease": true, "body": "pre", "assets": []},
        {"tag_name": "0.2.0", "prerelease": false, "body": "cur", "assets": []},
        {"tag_name": "0.1.0", "prerelease": false, "body": "old", "assets": []}
    ]"#;
    let addr = common::start_static_http_origin(vec![("/releases".into(), feed.into())]).await;
    let url = format!("http://{addr}/releases");
    let fetcher = Fetcher::new(&GuiConfig::default(), None);

    let r1 = check_for_update(&fetcher, &url, "0.2.0", "", false).await.unwrap();
    let r2 = check_for_update(&fetcher, &url, "0.2.0", "", true).await.unwrap();
    let r3 = check_for_update(&fetcher, &url, "0.2.0", "v0.3.0", true).await.unwrap();
    let r4 = check_for_update(&fetcher, &url, "0.1.0", "", false).await.unwrap();

    let tag_of = |res: UpdateCheck| match res {
        UpdateCheck::UpToDate => None,
        UpdateCheck::Available(rel) => Some(rel.tag_name),
    };
    assert_eq!(
        (tag_of(r1), tag_of(r2), tag_of(r3), tag_of(r4)),
        (None, Some("v0.3.0".into()), None, Some("0.2.0".into()))
    );
}

#[tokio::test]
async fn t4_check_for_update_skips_unparseable_and_rejects_non_array() {
    let mixed = r#"[{"tag_name": "nightly-2026"}, {"tag_name": "0.3.0"}]"#;
    let obj = r#"{"message": "not an array"}"#;
    let addr = common::start_static_http_origin(vec![
        ("/mixed".into(), mixed.into()),
        ("/obj".into(), obj.into()),
    ])
    .await;
    let fetcher = Fetcher::new(&GuiConfig::default(), None);

    let ok_tag = match check_for_update(&fetcher, &format!("http://{addr}/mixed"), "0.2.0", "", false)
        .await
        .unwrap()
    {
        UpdateCheck::Available(r) => Some(r.tag_name),
        UpdateCheck::UpToDate => None,
    };
    let bad = check_for_update(&fetcher, &format!("http://{addr}/obj"), "0.2.0", "", false).await;

    assert_eq!(
        (ok_tag, matches!(bad, Err(UpdateCheckError::BadFeed(_)))),
        (Some("0.3.0".into()), true)
    );
}

#[tokio::test]
async fn t5_update_check_disabled_when_feed_empty() {
    let fetcher = Fetcher::new(&GuiConfig::default(), None);
    let res = check_for_update(&fetcher, "", "0.2.0", "", false).await;
    assert_eq!(
        (
            res,
            RELEASE_FEED_URL,
            update_check_enabled(),
        ),
        (
            Err(UpdateCheckError::Disabled),
            "https://api.github.com/repos/TCrazylion/shadowsocks-windows-rust/releases",
            true,
        )
    );
}

#[tokio::test]
async fn t6_download_asset_and_zip_selection() {
    let payload = b"PK\x03\x04fake-zip-payload".to_vec();
    let addr = common::start_static_http_origin(vec![("/pkg.zip".into(), payload.clone())]).await;
    let url = format!("http://{addr}/pkg.zip");
    let fetcher = Fetcher::new(&GuiConfig::default(), None);
    let dir = tempfile::tempdir().unwrap();

    let asset = ReleaseAsset {
        name: "ss-rust-0.3.0.ZIP".into(),
        url: url.clone(),
        size: Some(payload.len() as u64),
    };
    let saved = download_asset(&fetcher, dir.path(), &asset).await.unwrap();
    assert_eq!(
        (saved.clone(), std::fs::read(&saved).unwrap()),
        (temp_dir(dir.path()).join("ss-rust-0.3.0.ZIP"), payload)
    );

    let bad_dir = tempfile::tempdir().unwrap();
    let bad_slash = ReleaseAsset {
        name: "sub/evil.zip".into(),
        url: url.clone(),
        size: None,
    };
    let bad_dotdot = ReleaseAsset {
        name: "..".into(),
        url,
        size: None,
    };
    let err1 = download_asset(&fetcher, bad_dir.path(), &bad_slash).await.is_err();
    let err2 = download_asset(&fetcher, bad_dir.path(), &bad_dotdot).await.is_err();
    assert_eq!((err1, err2, temp_dir(bad_dir.path()).exists()), (true, true, false));

    let release = Release {
        tag_name: "0.3.0".into(),
        prerelease: false,
        body: String::new(),
        assets: vec![
            ReleaseAsset {
                name: "checksums.txt".into(),
                url: "http://127.0.0.1/checksums.txt".into(),
                size: None,
            },
            asset.clone(),
        ],
    };
    assert_eq!(zip_asset(&release), Some(&asset));
}

#[test]
fn t7_migrate_pac_on_version_change_cases() {
    let cfg_on = GuiConfig {
        regeneratePacOnUpdate: true,
        ..Default::default()
    };
    let cfg_off = GuiConfig {
        regeneratePacOnUpdate: false,
        ..Default::default()
    };

    // 1. 旧版本更旧 + 开关开 + 标准 pac.txt → Regenerated 且文件消失
    let dir = tempfile::tempdir().unwrap();
    touch_pac_files(dir.path()).unwrap();
    let r_regen = migrate_pac_on_version_change(dir.path(), &cfg_on, "0.1.0.0");
    let gone_after_regen = !dir.path().join(PAC_FILE).exists();

    // 2. 同一目录换成自定义内容 → KeptCustom 且文件内容不变
    let custom = "function FindProxyForURL() { return 'DIRECT'; }\n";
    std::fs::write(dir.path().join(PAC_FILE), custom).unwrap();
    let r_custom = migrate_pac_on_version_change(dir.path(), &cfg_on, "0.1.0.0");
    let custom_intact = std::fs::read_to_string(dir.path().join(PAC_FILE)).unwrap() == custom;

    // 3. 版本相同 → NotNeeded（文件保留）
    std::fs::remove_file(dir.path().join(PAC_FILE)).unwrap();
    touch_pac_files(dir.path()).unwrap();
    let r_same = migrate_pac_on_version_change(dir.path(), &cfg_on, ss_core::CONFIG_VERSION);
    let kept_same = dir.path().join(PAC_FILE).exists();

    // 4. 开关关 → NotNeeded（文件保留）
    let r_off = migrate_pac_on_version_change(dir.path(), &cfg_off, "0.1.0.0");
    let kept_off = dir.path().join(PAC_FILE).exists();

    // 5. saved_version = "ss-rust/0.1.0" + 标准文件 → Regenerated 且文件消失
    let r_legacy = migrate_pac_on_version_change(dir.path(), &cfg_on, "ss-rust/0.1.0");
    let gone_legacy = !dir.path().join(PAC_FILE).exists();

    assert_eq!(
        (r_regen, r_custom, r_same, r_off, r_legacy),
        (
            PacMigration::Regenerated,
            PacMigration::KeptCustom,
            PacMigration::NotNeeded,
            PacMigration::NotNeeded,
            PacMigration::Regenerated,
        )
    );
    assert_eq!(
        (gone_after_regen, custom_intact, kept_same, kept_off, gone_legacy),
        (true, true, true, true, true)
    );
}
