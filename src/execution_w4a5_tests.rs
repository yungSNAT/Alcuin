//! Coverage tests for the heartbeat, failure logging and the lost-acknowledgement reaper.

use super::*;

const MODEL: &str = "gpt-6-astra";

fn session(home: &Path) -> (SessionStore, String) {
    let store = SessionStore::new(home);
    let meta = store
        .create(
            json!({"prompt": "PUBLIC w4a5 session", "model": MODEL}),
            home,
            None,
        )
        .unwrap();
    (store, meta["id"].as_str().unwrap().to_owned())
}

/// The model log the store writes for `MODEL`, created by an empty append.
fn model_log(store: &SessionStore, id: &str) -> std::path::PathBuf {
    store.append_log(id, Some(MODEL), "").unwrap();
    let logs: Vec<_> = fs::read_dir(store.directory(id).unwrap().join("models"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
        .collect();
    assert_eq!(logs.len(), 1, "{logs:?}");
    logs[0].clone()
}

#[tokio::test(start_paused = true)]
async fn the_heartbeat_logs_while_active_and_then_never_completes() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = session(home.path());
    let path = model_log(&store, &id);
    let log = SessionLog {
        store: &store,
        id: &id,
        model: MODEL.into(),
    };
    let checks = std::sync::atomic::AtomicUsize::new(0);
    let beat = heartbeat(
        Some(&log as &dyn ResponseObserver),
        Some(Duration::from_secs(1)),
        || checks.fetch_add(1, Ordering::SeqCst) < 2,
        |elapsed| format!("PUBLIC beat {}s", elapsed.as_secs()),
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(10), beat)
            .await
            .is_err()
    );
    assert_eq!(checks.load(Ordering::SeqCst), 3);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "PUBLIC beat 1s\nPUBLIC beat 2s\n"
    );
    // Without an output or an interval it logs nothing and still never completes.
    let silent = heartbeat(None, None, || true, |elapsed| format!("{elapsed:?}"));
    assert!(
        tokio::time::timeout(Duration::from_secs(10), silent)
            .await
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "PUBLIC beat 1s\nPUBLIC beat 2s\n"
    );
}

#[test]
fn a_failure_that_cannot_be_logged_reports_the_log_error() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = session(home.path());
    let path = model_log(&store, &id);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(log_failure(&store, &id, &anyhow::anyhow!("PUBLIC failure")).is_err());
    assert!(path.is_dir());
    assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_worker_whose_acknowledgement_is_lost_is_still_reaped() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let (store, id) = session(home.path());
    let worker = home.path().join("PUBLIC-worker.sh");
    fs::write(&worker, "#!/bin/sh\n/bin/cat > /dev/null\n").unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    let error = launch_detached_owned(&store, &id, &worker, &Environment::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Detached worker start acknowledgement was lost; session {id} is retained. Do not replay."
        )
    );
    let pid = store.require(&id).unwrap()["lifecycle"]["processIdentity"]["pid"]
        .as_u64()
        .unwrap();
    // The worker exits once its start gate closes; until the reaper waits on it, it stays a
    // zombie with its /proc entry.
    let proc_entry = std::path::PathBuf::from(format!("/proc/{pid}"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while proc_entry.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker {pid} was never reaped"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
