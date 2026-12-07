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
