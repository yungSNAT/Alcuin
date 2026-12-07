//! Preparation refusals, tab selection without a listed match, unusable window bounds and
//! heartbeat progress, each through the shared in-memory CDP fixture.
use super::*;

/// The fixture consultation resolved for preparation, with an uploaded file when `upload`.
fn resolved_input(home: &tempfile::TempDir, upload: bool) -> crate::execution::ResolvedRequest {
    let input = fixture_input(home, Fault::None, upload, &json!({}));
    crate::execution::resolve(&input, &json!({}), &Environment::new(), home.path()).unwrap()
}

/// Merges `patch` into the saved browser configuration of the fixture session.
fn patch_config(f: &Fixture, patch: Value) {
    f.store
        .update(&f.id, |current| {
            let browser = &current["browser"];
            let config = merge_object(&browser["config"], &patch);
            Ok(Some(
                json!({"browser":merge_object(browser,&json!({"config":config}))}),
            ))
        })
        .unwrap();
}

#[test]
fn an_unknown_bundle_format_is_refused_before_a_session_is_created() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let mut resolved = resolved_input(&home, false);
    resolved.options["browserBundleFormat"] = json!("PUBLIC-tar");
    let error = prepare_with_base(&store, &resolved, home.path(), None).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Browser bundle format must be auto, text or zip."
    );
    assert!(store.list(false).unwrap_or_default().is_empty());
}

#[test]
fn an_upload_edited_after_its_scan_fails_its_session_without_recovery() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let resolved = resolved_input(&home, true);
    fs::write(
        home.path().join("public.txt"),
        b"PUBLIC file contents, edited",
    )
    .unwrap();
    let error = prepare_with_base(&store, &resolved, home.path(), None).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("changed after its credential scan. Nothing was sent; run it again."),
        "{error:#}"
    );
    let sessions = store.list(false).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["status"], "error");
    assert_eq!(sessions[0]["errorMessage"], error.to_string());
    assert_eq!(sessions[0]["recoveryRequired"], false);
}

#[tokio::test]
async fn unusable_window_bounds_do_not_stop_an_owned_run() {
    let f = fixture(Fault::None, false).await;
    patch_config(&f, json!({"windowBounds":"PUBLIC-invalid"}));
    assert_eq!(run(&f).await.unwrap()["status"], "completed");
    let placed = f
        .trace
        .lock()
        .unwrap()
        .iter()
        .any(|call| call["method"] == "Browser.getWindowForTarget");
    assert!(!placed);
    stop(f).await;
}

#[tokio::test]
async fn a_wait_past_the_heartbeat_interval_logs_a_progress_line() {
    let f = fixture_attempt(
        Fault::AnswerNeverCompletes,
        false,
        false,
        json!({"heartbeatSeconds":1}),
    )
    .await;
    let slow = RunnerLimits {
        answer: Duration::from_millis(1500),
        ..recovery_limits()
    };
    let error = run_within(&f, &slow).await.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<crate::browser_provider::Failure>(),
            Some(crate::browser_provider::Failure::AnswerDeadline)
        ),
        "{error:#}"
    );
    let log = f.store.log(&f.id).unwrap();
    assert!(
        log.contains("[browser] Waiting for ChatGPT response - ")
            || log.contains("[browser] ChatGPT thinking - "),
        "{log}"
    );
    stop(f).await;
}

#[tokio::test]
async fn a_tab_reference_matching_no_listed_tab_fails_tab_selection() {
    let mut f = fixture(Fault::Borrowed, false).await;
    patch_config(&f, json!({"browserTabRef":"PUBLIC-missing-tab"}));
    // The fallback lookup opens its own connection; this endpoint drops every one unanswered.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let refuse = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            drop(socket);
        }
    });
    f.endpoint.port = port;
    f.endpoint.browser_ws_endpoint = format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC");
    let error = run(&f).await.unwrap_err();
    refuse.abort();
    let saved = f.store.require(&f.id).unwrap();
    assert_eq!(saved["status"], "error");
    assert_eq!(saved["errorPhase"], "browser-tab-selection");
    assert_eq!(saved["errorMessage"], error.to_string());
    assert_eq!(f.sends.load(Ordering::SeqCst), 0);
    stop(f).await;
}
