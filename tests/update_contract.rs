//! Offline update fixtures. Never download, install, spawn a helper or replace an EXE.
use internet_uptime_monitor::updates;
use rust_auto_updator::{Architecture, checksum, hash, parse_release, verify_executable};

fn release() -> serde_json::Value {
    let root = format!("https://github.com/{}", updates::REPOSITORY);
    serde_json::json!({"tag_name":"v9.0.0","html_url":format!("{root}/releases/tag/v9.0.0"),"draft":false,"prerelease":false,
        "assets":[{"name":"InternetUptimeMonitor-v9.0.0.exe","size":4096,"browser_download_url":format!("{root}/releases/download/v9.0.0/InternetUptimeMonitor-v9.0.0.exe")},
        {"name":"SHA256SUMS.txt","size":120,"browser_download_url":format!("{root}/releases/download/v9.0.0/SHA256SUMS.txt")}]})
}
#[test]
fn bundled_updater_selects_versioned_official_asset_and_rejects_bad_metadata() {
    let config = updates::config().unwrap();
    let mut fixture = release();
    let found = parse_release(&fixture.to_string(), &config)
        .unwrap()
        .unwrap();
    assert_eq!(found.executable_name(), "InternetUptimeMonitor-v9.0.0.exe");
    fixture["assets"][0]["browser_download_url"] = "https://example.invalid/foreign.exe".into();
    assert!(parse_release(&fixture.to_string(), &config).is_err());
    assert!(parse_release(r#"{"message":"Not Found"}"#, &config).is_err());
    let mut fixture = release();
    fixture["prerelease"] = true.into();
    assert!(
        parse_release(&fixture.to_string(), &config)
            .unwrap()
            .is_none()
    );
    fixture["prerelease"] = false.into();
    fixture["assets"][0]["digest"] = "sha256:broken".into();
    assert!(parse_release(&fixture.to_string(), &config).is_err());
}
#[test]
fn damaged_download_fixture_never_passes_integrity_or_executable_validation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("download.fixture");
    std::fs::write(&path, b"partial download").unwrap();
    let name = "InternetUptimeMonitor-v9.0.0.exe";
    let digest = hash(&path).unwrap();
    assert_eq!(
        checksum(&format!("{digest}  {name}\n"), name).unwrap(),
        digest
    );
    assert!(checksum(&format!("{digest}  AnotherProduct.exe\n"), name).is_err());
    assert!(verify_executable(&path, &digest, 4096, Architecture::X64).is_err());
    assert!(
        verify_executable(&path, &digest, 16, Architecture::X64).is_err(),
        "matching a hash does not make non-PE bytes an executable"
    );
}
