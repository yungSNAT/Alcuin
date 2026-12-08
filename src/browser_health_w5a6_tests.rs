use super::*;

#[test]
fn health_reports_a_missing_browser_when_none_is_configured_or_detected() {
    let home = tempfile::tempdir().unwrap();
    let profile_dir = home.path().join("PUBLIC-profile");
    ProfileRegistry::open(&profile_dir).unwrap();
    let env = Environment::from([
        ("HOME".into(), home.path().to_string_lossy().into_owned()),
        (
            "USERPROFILE".into(),
            home.path().to_string_lossy().into_owned(),
        ),
        (
            "ORACLE_HOME_DIR".into(),
            home.path().join(".oracle").to_string_lossy().into_owned(),
        ),
    ]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime
        .block_on(TEST_DETECTED.scope(
            None,
            inspect(
                &json!({"manualLoginProfileDir":profile_dir,"chromePath":"  "}),
                &env,
                home.path(),
                Duration::from_secs(5),
                &CancellationToken::new(),
            ),
        ))
        .unwrap();
    assert_eq!(result["status"], "browser_missing");
    assert_eq!(result["observations"]["browserConnected"], false);
}

#[test]
fn detection_outside_a_test_scope_uses_the_chrome_path_override() {
    let home = tempfile::tempdir().unwrap();
    let browser = home.path().join("PUBLIC-chrome");
    std::fs::write(&browser, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let env = Environment::from([("CHROME_PATH".into(), browser.to_string_lossy().into_owned())]);
    assert_eq!(detect(&env), Some(browser));
}
