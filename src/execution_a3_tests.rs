//! Coverage tests for the API dispatch guards and the session log observer in `execution`.

use super::*;

fn request(engine: &str, options: Value) -> ResolvedRequest {
    ResolvedRequest {
        options,
        engine: engine.to_owned(),
        files: Vec::new(),
        markdown: String::new(),
        user_prompt: "PUBLIC synthetic prompt".into(),
        browser: json!({}),
        browser_preview: json!({}),
        cookie_bootstrap: None,
        min_prompt_chars: None,
    }
}

fn route() -> Route {
    Route {
        model: "gpt-6-astra".into(),
        base_url: "https://synthetic.example/v1".into(),
        provider_label: "synthetic".into(),
        key_source: "SYNTHETIC_KEY".into(),
        azure_deployment_name: None,
        transport: providers::ApiTransport::Responses,
    }
}

#[test]
fn api_dispatch_refuses_a_browser_request_before_creating_a_session() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    let error = prepare(
        &store,
        &request("browser", json!({"prompt": "PUBLIC synthetic prompt"})),
        home.path(),
        route(),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), BROWSER_GATE);
    assert!(store.list(true).unwrap().is_empty());
}

#[test]
fn api_dispatch_reports_an_unbuildable_provider_request() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    let error = prepare(
        &store,
        &request(
            "api",
            json!({"prompt": "PUBLIC synthetic prompt", "reasoningEffort": "PUBLIC-extreme"}),
        ),
        home.path(),
        route(),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Reasoning effort \"PUBLIC-extreme\" is not supported for gpt-6-astra. Expected low, medium, high, xhigh, or max."
    );
    assert!(store.list(true).unwrap().is_empty());
}

/// A pending API session and a synthetic worker executable that runs `script`.
#[cfg(target_os = "linux")]
fn detached_fixture(home: &Path, script: &str) -> (SessionStore, String, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let store = SessionStore::new(home);
    let meta = store
        .create(
            json!({"prompt": "PUBLIC detached worker", "model": "gpt-6-astra"}),
            home,
            None,
        )
        .unwrap();
    let id = meta["id"].as_str().unwrap().to_owned();
    let worker = home.join("PUBLIC-worker.sh");
    fs::write(&worker, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    (store, id, worker)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_detached_worker_refused_ownership_is_ended_without_acknowledgement() {
    let home = tempfile::tempdir().unwrap();
    let (store, id, worker) = detached_fixture(home.path(), "exec /bin/sleep 30");
    store
        .update(&id, |_| Ok(Some(json!({"status": "running"}))))
        .unwrap();
    let error = launch_detached_owned(&store, &id, &worker, &Environment::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Session has already started; refusing automatic replay."
    );
    let meta = store.require(&id).unwrap();
    assert_eq!(meta["status"], "running");
    assert!(meta["lifecycle"]["processIdentity"].is_null());
    assert!(
        !store
            .directory(&id)
            .unwrap()
            .join("worker-started.json")
            .exists()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_detached_worker_that_never_acknowledges_leaves_the_session_for_recovery() {
    let home = tempfile::tempdir().unwrap();
    let (store, id, worker) = detached_fixture(
        home.path(),
        "/usr/bin/env > \"$ORACLE_HOME_DIR/PUBLIC-worker-env\"\n/bin/cat > /dev/null",
    );
    let env = Environment::from([
        ("PUBLIC_KEEP".into(), "1".into()),
        ("ORACLE_BROWSER_COOKIES_JSON".into(), "PUBLIC-cookie".into()),
        (
            "ORACLE_BROWSER_COOKIES_FILE".into(),
            "PUBLIC-cookie-file".into(),
        ),
    ]);
    let error = launch_detached_owned(&store, &id, &worker, &env)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Detached worker start acknowledgement was lost; session {id} is retained. Do not replay."
        )
    );
    let meta = store.require(&id).unwrap();
    assert_eq!(meta["lifecycle"]["startAcknowledgement"], "uncertain");
    assert_eq!(meta["recoveryRequired"], true);
    assert_eq!(meta["status"], "running");
    // The worker sees the caller's environment without browser cookie material.
    let seen = fs::read_to_string(store.home().join("PUBLIC-worker-env")).unwrap();
    assert!(seen.lines().any(|line| line == "PUBLIC_KEEP=1"), "{seen}");
    assert!(
        seen.lines()
            .any(|line| line == "ORACLE_DETACHED_START_GATE=1"),
        "{seen}"
    );
    assert!(!seen.contains("ORACLE_BROWSER_COOKIES"), "{seen}");
}

#[test]
fn the_session_log_leaves_deltas_to_the_response_observer() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    let log = SessionLog {
        store: &store,
        id: "public-delta",
        model: "gpt-6-astra".into(),
    };
    providers::ResponseObserver::delta(&log, "PUBLIC-delta").unwrap();
    assert!(store.list(true).unwrap().is_empty());
}
