//! Deterministic coverage tests for `browser_runner` helpers, disposal, recovery and edge paths.
use super::*;
use crate::browser_chrome::{ChromeConnection, take_deferred_fresh};
use crate::browser_runner::alternate_support_tests::prepare_parent;
use crate::browser_runner::cov_support_tests::{
    CONV_ID, ChatgptSetup, assert_err_contains, assert_io_err, block_store_writes,
    unblock_store_writes,
};
use crate::cdp::fake::{Reply, peer};
use std::sync::atomic::{AtomicUsize, Ordering};

const TEST_TIMEOUT: Duration = Duration::from_secs(3);

async fn borrowed_fixture() -> (ChromeConnection, tokio::task::JoinHandle<Vec<Value>>) {
    let (browser, task) = peer(TEST_TIMEOUT, |req| {
        Reply::Error(format!("PUBLIC-unexpected {}", req.method))
    })
    .await;
    let endpoint = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port: 1,
        browser_ws_endpoint: "ws://127.0.0.1:1/devtools/browser/PUBLIC-cov".into(),
    };
    (
        ChromeConnection::fixture(endpoint, browser, None, None),
        task,
    )
}

fn prepare_session(home: &Path, prompt: &str, extra: Value) -> (SessionStore, String) {
    let store = SessionStore::new(home.join(".oracle"));
    let mut input = json!({"prompt": prompt, "engine": "browser"});
    if let Some(map) = extra.as_object() {
        for (k, v) in map {
            input[k] = v.clone();
        }
    }
    let req =
        crate::execution::resolve(&input, &json!({}), &crate::config::Environment::new(), home)
            .unwrap();
    let meta = prepare(&store, &req, home).unwrap();
    (store, meta["id"].as_str().unwrap().to_owned())
}

#[test]
fn pure_helpers_cover_disposal_thinking_signals_and_research_progress() {
    // deferred_fresh_disposal: Ok/Ok and Err/Err
    assert_eq!(
        deferred_fresh_disposal(Ok(()), Ok(())),
        json!({"version": 1, "disposition": "removed"})
    );
    let retained = deferred_fresh_disposal(
        Err(anyhow::anyhow!("PUBLIC retain")),
        Err(anyhow::anyhow!("PUBLIC disconnect")),
    );
    assert_eq!(retained["disposition"], "retained");
    assert_eq!(retained["reason"], "PUBLIC retain");

    // classify_saved_idle_outcome & classify_saved_fresh_outcome
    assert!(classify_saved_idle_outcome(Ok(None)).is_none());
    assert!(matches!(
        classify_saved_idle_outcome(Ok(Some(json!({"disposition": "exited"})))),
        Some((Ok(_), None))
    ));
    assert!(matches!(
        classify_saved_idle_outcome(Err(anyhow::anyhow!("PUBLIC idle err"))),
        Some((Err(_), _))
    ));
    assert!(classify_saved_fresh_outcome(Ok(None)).is_none());
    assert!(matches!(
        classify_saved_fresh_outcome(Ok(Some(json!({"disposition": "removed"})))),
        Some(Ok(_))
    ));
    assert!(matches!(
        classify_saved_fresh_outcome(Err(anyhow::anyhow!("PUBLIC fresh err"))),
        Some(Err(_))
    ));

    // selected_thinking_label
    assert_eq!(
        selected_thinking_label(policy::ThinkingTime::Pro).unwrap(),
        "pro"
    );
    assert_eq!(
        selected_thinking_label(policy::ThinkingTime::ExtraHigh).unwrap(),
        "extra-high"
    );
    assert_err_contains(
        selected_thinking_label(policy::ThinkingTime::Standard),
        "unsupported-thinking-level",
        "permitted thinking effort",
    );

    // pre_allocation_failure_patch
    let current = json!({"recoveryRequired": false, "browser": {"runtime": {}}});
    let err = anyhow::anyhow!("PUBLIC prealloc fail");
    let ok_patch = pre_allocation_failure_patch(
        &current,
        "lease-1",
        Path::new("PUBLIC-profile"),
        false,
        &err,
        &Ok(()),
    );
    assert_eq!(ok_patch["status"], "error");
    assert_eq!(ok_patch["recoveryRequired"], false);
    let err_patch = pre_allocation_failure_patch(
        &current,
        "lease-1",
        Path::new("PUBLIC-profile"),
        true,
        &err,
        &Err(anyhow::anyhow!("PUBLIC cleanup err")),
    );
    assert_eq!(err_patch["status"], "cancelled");
    assert_eq!(err_patch["recoveryRequired"], true);
    assert_eq!(
        err_patch["browser"]["runtime"]["admissionCleanupWarning"],
        "PUBLIC cleanup err"
    );
    assert_eq!(err_patch["browser"]["runtime"]["tabLeaseId"], "lease-1");

    // log_signal_line & log_research_progress_with
    let temp = tempfile::tempdir().unwrap();
    let (store, id) = prepare_session(
        temp.path(),
        "PUBLIC pure helper prompt",
        json!({"verbose": true}),
    );
    log_signal_line(&store, &id, "PUBLIC signal line");
    let mut logged = Instant::now();
    let started = Instant::now();
    log_research_progress_with(
        &store,
        &id,
        false,
        &mut logged,
        Duration::ZERO,
        started,
        true,
        None,
    )
    .unwrap();
    log_research_progress_with(
        &store,
        &id,
        true,
        &mut logged,
        Duration::ZERO,
        started,
        true,
        Some(&json!({"text": "PUBLIC report text"})),
    )
    .unwrap();
    log_research_progress_with(
        &store,
        &id,
        true,
        &mut logged,
        Duration::ZERO,
        started,
        false,
        None,
    )
    .unwrap();
    let locks = block_store_writes(&store);
    let log_err = log_research_progress_with(
        &store,
        &id,
        true,
        &mut logged,
        Duration::ZERO,
        started,
        true,
        None,
    );
    unblock_store_writes(&locks);
    assert_io_err(log_err, "research-progress-write-err");
}

#[test]
fn fail_owned_transition_and_release_automation_cover_edges() {
    let temp = tempfile::tempdir().unwrap();
    let (store, id) = prepare_session(temp.path(), "PUBLIC fail_owned prompt", json!({}));
    let identity = ProcessIdentity::current().unwrap();
    start_owner(&store, &id, &identity).unwrap();
    let witness = ExecutionWitness::capture(&store, &id, &identity).unwrap();
    let active = store.require(&id).unwrap();

    // Active session transitions to Some
    let some = fail_owned_transition(&witness, &active, None, |_| json!({"status": "error"}));
    assert!(some.is_some());

    // Terminal session transitions to None
    let mut terminal = active.clone();
    terminal["status"] = json!("completed");
    assert!(fail_owned_transition(&witness, &terminal, None, |_| json!({})).is_none());

    // Mismatched witness transitions to None
    let mut wrong_owner = active;
    wrong_owner["browser"]["runtime"]["controllerPid"] = json!(999_999_999);
    assert!(fail_owned_transition(&witness, &wrong_owner, None, |_| json!({})).is_none());

    // release_automation logs Err when DirectoryLock owner changed
    let lock_path = temp.path().join("PUBLIC-automation.lock");
    let lock = DirectoryLock::acquire(&lock_path, Duration::from_secs(2)).unwrap();
    fs::write(lock_path.join("owner.json"), b"{}").unwrap();
    release_automation(Some(lock));
}

struct FakeIdle {
    has_idle: bool,
    retain_err: bool,
    settle_err: bool,
}
impl IdleCleanup for FakeIdle {
    fn has_idle_startup(&self) -> bool {
        self.has_idle
    }
    fn retain_process(&mut self) -> Result<()> {
        if self.retain_err {
            bail!("PUBLIC retain err");
        }
        Ok(())
    }
    async fn settle_idle(&mut self, _timeout: Duration) -> Result<()> {
        if self.settle_err {
            bail!("PUBLIC settle_idle err");
        }
        Ok(())
    }
}

#[tokio::test]
async fn settle_completed_idle_covers_owner_fallback_and_trait_impl() {
    let temp = tempfile::tempdir().unwrap();
    let (store, id) = prepare_session(temp.path(), "PUBLIC idle cleanup prompt", json!({}));

    // 1. has_idle = false
    let mut none = FakeIdle {
        has_idle: false,
        retain_err: false,
        settle_err: false,
    };
    assert!(!settle_completed_idle(&store, &id, &mut none, true).await);

    // 2. persistentBrowserOwner present: retain_process Err, then Ok with grace=true and grace=false
    store
        .update(&id, |current| {
            let mut browser = current["browser"].clone();
            browser["runtime"]["persistentBrowserOwner"] = json!({"version": 1});
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();
    let mut owner_err = FakeIdle {
        has_idle: true,
        retain_err: true,
        settle_err: false,
    };
    assert!(settle_completed_idle(&store, &id, &mut owner_err, true).await);
    let mut owner_ok = FakeIdle {
        has_idle: true,
        retain_err: false,
        settle_err: false,
    };
    assert!(settle_completed_idle(&store, &id, &mut owner_ok, true).await);
    assert!(settle_completed_idle(&store, &id, &mut owner_ok, false).await);

    // 3. No persistentBrowserOwner: missing session, incomplete session, completed Ok, completed Err, write Err
    let mut fallback_ok = FakeIdle {
        has_idle: true,
        retain_err: false,
        settle_err: false,
    };
    assert!(settle_completed_idle(&store, "PUBLIC-missing-idle", &mut fallback_ok, true).await);

    store
        .update(&id, |current| {
            let mut browser = current["browser"].clone();
            browser["runtime"]
                .as_object_mut()
                .unwrap()
                .remove("persistentBrowserOwner");
            Ok(Some(json!({"status": "running", "browser": browser})))
        })
        .unwrap();
    assert!(settle_completed_idle(&store, &id, &mut fallback_ok, true).await);
    assert_eq!(
        store.require(&id).unwrap()["browser"]["runtime"]["persistentBrowserDisposal"]["disposition"],
        "retained"
    );

    store
        .update(&id, |current| {
            let mut browser = current["browser"].clone();
            browser["runtime"]["targetDispositionPending"] = json!(false);
            browser["runtime"]["targetRetiredAt"] = json!("2026-01-01T00:00:00Z");
            Ok(Some(json!({
                "status": "completed",
                "recoveryRequired": false,
                "browser": browser,
            })))
        })
        .unwrap();
    assert!(settle_completed_idle(&store, &id, &mut fallback_ok, true).await);
    assert_eq!(
        store.require(&id).unwrap()["browser"]["runtime"]["persistentBrowserDisposal"]["disposition"],
        "exited"
    );

    let mut fallback_err = FakeIdle {
        has_idle: true,
        retain_err: false,
        settle_err: true,
    };
    assert!(settle_completed_idle(&store, &id, &mut fallback_err, true).await);
    assert_eq!(
        store.require(&id).unwrap()["browser"]["runtime"]["persistentBrowserDisposal"]["disposition"],
        "retained"
    );

    let locks = block_store_writes(&store);
    assert!(settle_completed_idle(&store, &id, &mut fallback_ok, true).await);
    unblock_store_writes(&locks);

    // 4. Exercise IdleCleanup impl on ChromeConnection directly
    let (mut conn, _task) = borrowed_fixture().await;
    assert!(!IdleCleanup::has_idle_startup(&conn));
    IdleCleanup::retain_process(&mut conn).unwrap();
    assert!(
        IdleCleanup::settle_idle(&mut conn, Duration::from_millis(50))
            .await
            .is_err()
    );
}

struct FakeFresh {
    fresh: bool,
    retain_err: bool,
    release_err: bool,
}
impl FreshCleanup for FakeFresh {
    fn is_fresh(&self) -> bool {
        self.fresh
    }
    fn retain_process(&mut self) -> Result<()> {
        if self.retain_err {
            bail!("PUBLIC fresh retain err");
        }
        Ok(())
    }
    fn release_fresh_for_saved_disposal(&mut self) -> Result<()> {
        if self.release_err {
            bail!("PUBLIC fresh release err");
        }
        Ok(())
    }
}

#[tokio::test]
async fn settle_completed_fresh_covers_all_guard_and_handoff_paths() {
    let temp = tempfile::tempdir().unwrap();
    let (store, id) = prepare_session(temp.path(), "PUBLIC fresh cleanup prompt", json!({}));

    // 1. Missing session + retain_process Err
    let mut retain_err = FakeFresh {
        fresh: true,
        retain_err: true,
        release_err: false,
    };
    assert!(settle_completed_fresh_inner(&store, "PUBLIC-missing-fresh", &mut retain_err).await);

    // 2. Non-completed status -> returns false
    assert!(!settle_completed_fresh_inner(&store, &id, &mut retain_err).await);

    // 3. Completed without freshProfileOwner + retain_process Err
    store
        .update(&id, |_| Ok(Some(json!({"status": "completed"}))))
        .unwrap();
    assert!(settle_completed_fresh_inner(&store, &id, &mut retain_err).await);

    // 4. Completed with freshProfileOwner + release Err
    store
        .update(&id, |current| {
            let mut browser = current["browser"].clone();
            browser["runtime"]["freshProfileOwner"] = json!({"version": 1});
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();
    let mut release_err = FakeFresh {
        fresh: true,
        retain_err: false,
        release_err: true,
    };
    assert!(settle_completed_fresh_inner(&store, &id, &mut release_err).await);

    // 5. Completed with freshProfileOwner + release Ok
    let mut release_ok = FakeFresh {
        fresh: true,
        retain_err: false,
        release_err: false,
    };
    assert!(settle_completed_fresh_inner(&store, &id, &mut release_ok).await);

    // 5b. settle_saved_fresh_inner with completed + targetDispositionPending=false + invalid owner
    store
        .update(&id, |current| {
            let mut browser = current["browser"].clone();
            browser["runtime"]["targetDispositionPending"] = json!(false);
            Ok(Some(json!({
                "recoveryRequired": false,
                "browser": browser,
            })))
        })
        .unwrap();
    assert!(settle_saved_fresh_inner(&store, &id).await.is_some());
    assert_eq!(
        store.require(&id).unwrap()["browser"]["runtime"]["freshProfileDisposal"]["disposition"],
        "retained"
    );

    // 6. Exercise FreshCleanup impl on ChromeConnection directly
    let (mut conn, _task) = borrowed_fixture().await;
    assert!(!FreshCleanup::is_fresh(&conn));
    FreshCleanup::retain_process(&mut conn).unwrap();
    assert!(FreshCleanup::release_fresh_for_saved_disposal(&mut conn).is_err());
}

struct FakePrepared {
    deferred_calls: usize,
    idle_recorded: Option<String>,
}
impl PreparedDisposal for FakePrepared {
    async fn defer_copy_retirement(&mut self, _timeout: Duration) -> Result<()> {
        self.deferred_calls += 1;
        Ok(())
    }
    fn fresh_disposal_owner(
        &self,
        _id: &str,
        _identity: &ProcessIdentity,
    ) -> Result<Option<Value>> {
        Ok(Some(json!({"version": 1, "kind": "fresh"})))
    }
    fn idle_disposal_owner(&self, _id: &str, _identity: &ProcessIdentity) -> Result<Option<Value>> {
        Ok(Some(json!({"version": 1, "kind": "idle"})))
    }
    fn record_idle_owner(&self, _id: &str) {
        let _ = &self.idle_recorded;
    }
}

#[tokio::test]
async fn prepared_connection_helpers_cover_disposal_deferral_and_warnings() {
    let temp = tempfile::tempdir().unwrap();
    let (store, id) = prepare_session(temp.path(), "PUBLIC prepared helpers prompt", json!({}));
    let identity = ProcessIdentity::current().unwrap();
    start_owner(&store, &id, &identity).unwrap();
    let witness = ExecutionWitness::capture(&store, &id, &identity).unwrap();

    // 1. prepare_connection_disposal with FakePrepared
    let mut fake = FakePrepared {
        deferred_calls: 0,
        idle_recorded: Some(id.clone()),
    };
    prepare_connection_disposal(
        &store,
        &id,
        &witness,
        &identity,
        &CaptureBoundary::ParentAttempt,
        Duration::from_millis(50),
        &mut fake,
    )
    .await
    .unwrap();
    assert_eq!(fake.deferred_calls, 1);
    let saved = store.require(&id).unwrap();
    assert_eq!(
        saved["browser"]["runtime"]["freshProfileOwner"]["kind"],
        "fresh"
    );
    assert_eq!(
        saved["browser"]["runtime"]["persistentBrowserOwner"]["kind"],
        "idle"
    );

    // 2. Exercise PreparedDisposal impl on ChromeConnection
    let (mut conn, _task) = borrowed_fixture().await;
    PreparedDisposal::defer_copy_retirement(&mut conn, Duration::from_millis(50))
        .await
        .unwrap();
    assert!(
        PreparedDisposal::fresh_disposal_owner(&conn, &id, &identity)
            .unwrap()
            .is_none()
    );
    assert!(
        PreparedDisposal::idle_disposal_owner(&conn, &id, &identity)
            .unwrap()
            .is_none()
    );
    PreparedDisposal::record_idle_owner(&conn, &id);

    // 3. settle_prepared_connection deferred branch
    let deferred_res = settle_prepared_connection(
        &store,
        &id,
        &witness,
        &json!({}),
        &CaptureBoundary::ParentAttempt,
        conn,
        true,
        Ok(json!({"ok": true})),
    )
    .await
    .unwrap();
    assert_eq!(deferred_res["ok"], true);
    assert_eq!(take_deferred_fresh(Some(&id)).len(), 1);

    // 3b. settle_prepared_connection when settle_completed_fresh returns true (durable_fresh=true)
    let fresh_profile = crate::browser_profile_copy::TemporaryProfile::create(temp.path()).unwrap();
    let (conn_fresh, _task_fresh) = borrowed_fixture().await;
    let durable_res = settle_prepared_connection(
        &store,
        "PUBLIC-missing-fresh-settle",
        &witness,
        &json!({}),
        &CaptureBoundary::Direct,
        conn_fresh.with_fresh_profile(fresh_profile),
        false,
        Ok(json!({"ok": true})),
    )
    .await
    .unwrap();
    assert_eq!(durable_res["ok"], true);

    // 4. finish_fresh_disposal: kept, removed, retained, and receipt error
    let settled = store.stored_for_update(&id).unwrap();
    finish_fresh_disposal(
        &store,
        &id,
        &witness,
        &json!({"keepBrowser": true}),
        Some(Ok(settled)),
        false,
        Ok(()),
    )
    .await;
    let settled = store.stored_for_update(&id).unwrap();
    finish_fresh_disposal(
        &store,
        &id,
        &witness,
        &json!({}),
        Some(Ok(settled)),
        false,
        Ok(()),
    )
    .await;
    let settled = store.stored_for_update(&id).unwrap();
    finish_fresh_disposal(
        &store,
        &id,
        &witness,
        &json!({}),
        Some(Ok(settled)),
        false,
        Err(anyhow::anyhow!("PUBLIC retain fresh")),
    )
    .await;
    finish_fresh_disposal(
        &store,
        &id,
        &witness,
        &json!({}),
        Some(Err(anyhow::anyhow!("PUBLIC stale settled"))),
        false,
        Ok(()),
    )
    .await;

    // 5. record_copied_disposal_and_warnings: receipt error, disconnect error, dispose error
    record_copied_disposal_and_warnings(
        &store,
        &id,
        &witness,
        Some(Err(anyhow::anyhow!("PUBLIC copied settled err"))),
        Err(anyhow::anyhow!("PUBLIC disconnect err")),
        Err(anyhow::anyhow!("PUBLIC dispose err")),
    );
    let settled = store.stored_for_update(&id).unwrap();
    record_copied_disposal_and_warnings(&store, &id, &witness, Some(Ok(settled)), Ok(()), Ok(true));
}

#[tokio::test]
async fn persist_run_failure_complete_and_classify_connection_loss_cover_edges() {
    let temp = tempfile::tempdir().unwrap();
    let (store, id) = prepare_session(temp.path(), "PUBLIC persist failure prompt", json!({}));
    let identity = ProcessIdentity::current().unwrap();
    start_owner(&store, &id, &identity).unwrap();
    let witness = ExecutionWitness::capture(&store, &id, &identity).unwrap();
    let committed = request(&store, &id).unwrap();
    let cancel = CancellationToken::new();

    // 1. persist_run_failure borrowed + ConnectionLost
    let lost_err = anyhow::anyhow!("PUBLIC transport closed").context(ConnectionLost {
        cause: crate::browser::DisconnectCause::CdpClientDisconnect,
        remote: false,
    });
    let _ = persist_run_failure(
        &store,
        &id,
        &witness,
        &committed,
        None,
        &cancel,
        Err(lost_err),
    );
    let saved = store.require(&id).unwrap();
    assert_eq!(saved["error"]["details"]["stage"], "connection-lost");

    // 2. persist_run_failure persistence error for both borrowed and owned
    let (store2, id2) = prepare_session(temp.path(), "PUBLIC persist err 2", json!({}));
    start_owner(&store2, &id2, &identity).unwrap();
    let witness2 = ExecutionWitness::capture(&store2, &id2, &identity).unwrap();
    let committed2 = request(&store2, &id2).unwrap();
    let locks = block_store_writes(&store2);
    let borrowed_err = persist_run_failure(
        &store2,
        &id2,
        &witness2,
        &committed2,
        None,
        &cancel,
        Err(anyhow::anyhow!("PUBLIC borrowed orig")),
    );
    let owned_err = persist_run_failure(
        &store2,
        &id2,
        &witness2,
        &committed2,
        Some("PUBLIC-target"),
        &cancel,
        Err(anyhow::anyhow!("PUBLIC owned orig")),
    );
    unblock_store_writes(&locks);
    assert_err_contains(
        borrowed_err,
        "borrowed-persist-err",
        "error state persistence failed",
    );
    assert_err_contains(
        owned_err,
        "owned-persist-err",
        "error state persistence failed",
    );

    // 3. complete() when changes has no "browser" object -> falls back to &meta["browser"]
    let target_id = "PUBLIC-target-comp";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let (browser, _task) = peer(TEST_TIMEOUT, move |req| match req.method.as_str() {
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": target_id, "type": "page", "url": url, "attached": true}
        })),
        "Runtime.evaluate" => Reply::value(json!(true)),
        _ => Reply::ok(),
    })
    .await;
    let setup = ChatgptSetup::new(
        "127.0.0.1",
        target_id,
        json!({"prompt": "PUBLIC complete fallback", "model": "gpt-6-pro", "mode": "browser"}),
        browser,
        |_, _, _, _| json!({}),
    )
    .await;
    let saved_setup = setup.store.require(&setup.id).unwrap();
    let outcome = OutcomeWitness::capture(
        &saved_setup,
        &setup.target,
        &setup.endpoint,
        &setup.receipt,
        &setup.committed.options_sha256,
        TargetAuthority::Created(Some(&setup.creator)),
    )
    .unwrap();
    complete(
        &setup.store,
        &setup.id,
        &setup.witness,
        &outcome,
        |_| Ok(json!({})),
        &json!({}),
        "PUBLIC answer",
        &setup.cancel,
    )
    .unwrap();

    // 4. classify_connection_loss: cancelled during probe AND automation_log failure
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accept_task = tokio::spawn(async move {
        if let Ok((_sock, _)) = listener.accept().await {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    let (closed_browser, _peer_task) = peer(TEST_TIMEOUT, move |req| match req.method.as_str() {
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess-c"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": "PUBLIC-t-ccl", "type": "page", "url": "about:blank", "attached": true}
        })),
        _ => Reply::ok(),
    })
    .await;
    let profile = ProfileRegistry::open(&temp.path().join("prof-ccl")).unwrap();
    let lease = Arc::new(
        profile
            .acquire_with_limit("ccl-1", 1, Duration::from_secs(2), &cancel)
            .await
            .unwrap(),
    );
    let target = OwnedTarget::recover(
        closed_browser.clone(),
        lease,
        "PUBLIC-t-ccl".into(),
        Duration::from_secs(2),
        &cancel,
    )
    .await
    .unwrap();
    let _ = closed_browser
        .disconnect_and_wait(Duration::from_secs(1))
        .await;
    let ep_hang = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port,
        browser_ws_endpoint: format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC"),
    };
    let cancel_probe = CancellationToken::new();
    let cancel_trigger = cancel_probe.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_trigger.cancel();
    });
    let res_cancelled = classify_connection_loss(
        &store,
        &id,
        &target,
        &ep_hang,
        &cancel_probe,
        Err(anyhow::anyhow!("PUBLIC closed")),
    )
    .await;
    assert_err_contains(res_cancelled, "ccl-cancelled", "PUBLIC closed");
    accept_task.abort();

    // automation_log error branch (nonexistent session id on refused port)
    let ep_refused = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port: 1,
        browser_ws_endpoint: "ws://127.0.0.1:1/devtools/browser/PUBLIC".into(),
    };
    let res_log_err = classify_connection_loss(
        &store,
        "PUBLIC-nonexistent-ccl",
        &target,
        &ep_refused,
        &cancel,
        Err(anyhow::anyhow!("PUBLIC closed 2")),
    )
    .await;
    assert!(res_log_err.is_err());
}

#[tokio::test]
async fn reuse_published_capture_covers_deep_research_report() {
    let target_id = "PUBLIC-target-dr-reuse";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let url_cb = url.clone();
    let (browser, _task) = peer(TEST_TIMEOUT, move |req| match req.method.as_str() {
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": target_id, "type": "page", "url": url_cb, "attached": true}
        })),
        "Runtime.evaluate" => Reply::value(json!(true)),
        _ => Reply::ok(),
    })
    .await;
    let report_text = "PUBLIC Deep Research full report text that exceeds forty characters easily.";
    let report_meta = json!({
        "version": 1,
        "scope": "page-frame",
        "pageTargetId": target_id,
        "targetId": "PUBLIC-frame-target-1",
        "frameId": "PUBLIC-frame-1",
        "url": "https://chatgpt.com/deep-research/PUBLIC-frame-1",
        "ownerTurnIndex": 0,
        "completed": true,
        "researchStarted": false,
        "textSha256": sha256(report_text.as_bytes()),
        "title": "PUBLIC Report",
    });
    let accepted = json!({
        "kind": "deep-research-report",
        "currentUrl": url,
        "conversationId": CONV_ID,
        "report": report_meta,
        "text": report_text,
        "providerText": report_text,
        "html": "<p>PUBLIC</p>",
        "lastUserMessageId": "PUBLIC-msg-1",
        "lastUserTurnIndex": 0,
        "lastUserOriginalSourceMessageId": "PUBLIC-msg-1",
        "lastUserOriginalSourceText": "PUBLIC dr prompt",
        "lastAssistantMessageId": Value::Null,
        "lastAssistantTurnId": Value::Null,
        "images": [],
        "files": [],
    });
    let accepted_cb = accepted.clone();
    let setup = ChatgptSetup::new(
        "127.0.0.1",
        target_id,
        json!({
            "prompt": "PUBLIC dr prompt",
            "model": "gpt-6-pro",
            "mode": "browser",
            "researchMode": "deep",
        }),
        browser,
        move |store, id, _receipt, cancel| {
            let cap =
                artifacts::capture(store, id, "captured-dr.md", report_text.as_bytes(), cancel)
                    .unwrap();
            json!({
                "capturedAnswer": cap,
                "browser": {
                    "config": {"researchMode": "deep"},
                    "capturedAnswer": cap,
                    "runtime": {
                        "capturedAnswer": cap,
                        "answerSourceCapture": cap,
                        "acceptedObservation": accepted_cb,
                        "researchTargetBaseline": {
                            "version": 1,
                            "pageTargetId": target_id,
                            "targetIds": [],
                        },
                    }
                }
            })
        },
    )
    .await;
    let saved = setup.store.require(&setup.id).unwrap();
    let outcome = OutcomeWitness::capture(
        &saved,
        &setup.target,
        &setup.endpoint,
        &setup.receipt,
        &setup.committed.options_sha256,
        TargetAuthority::Created(Some(&setup.creator)),
    )
    .unwrap();
    let reused = reuse_published_capture(
        &setup.store,
        &setup.id,
        &setup.witness,
        &outcome,
        &saved,
        &accepted,
        &setup.cancel,
    );
    assert!(reused.is_ok(), "{reused:?}");

    let mut changed = accepted;
    changed["report"]["title"] = json!("PUBLIC Different Report");
    assert_err_contains(
        reuse_published_capture(
            &setup.store,
            &setup.id,
            &setup.witness,
            &outcome,
            &saved,
            &changed,
            &setup.cancel,
        ),
        "dr-report-mismatch",
        "Published research report identity changed",
    );
}

#[tokio::test]
async fn execute_with_boundary_covers_acquisition_failure_and_borrowed_startup_release() {
    let temp = tempfile::tempdir().unwrap();
    let identity = ProcessIdentity::current().unwrap();
    let cancel = CancellationToken::new();
    let limits = RunnerLimits {
        command: Duration::from_secs(2),
        admission: Duration::from_secs(2),
        bringup: Duration::from_secs(2),
        poll: Duration::from_millis(20),
        ..RunnerLimits::default()
    };

    // 1. TargetAcquisition::acquire failure hits lines 2401-2408
    let (store, id) = prepare_session(temp.path(), "PUBLIC acq fail", json!({}));
    start_owner(&store, &id, &identity).unwrap();
    let profile = ProfileRegistry::open(&temp.path().join("prof-acq")).unwrap();
    let (browser, _task) = peer(TEST_TIMEOUT, |req| match req.method.as_str() {
        "Target.getTargets" => Reply::Result(json!({"targetInfos": []})),
        "Target.createTarget" => Reply::Error("PUBLIC-create-target-denied".into()),
        _ => Reply::ok(),
    })
    .await;
    let endpoint = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port: 9222,
        browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC".into(),
    };
    let res = execute_with_boundary(
        &store,
        &id,
        profile,
        browser,
        endpoint.clone(),
        &identity,
        &limits,
        &cancel,
        &CaptureBoundary::Direct,
        None,
        None,
        None,
    )
    .await;
    assert_err_contains(
        res,
        "target-acquire-err",
        "CDP command Target.createTarget was refused by the endpoint.",
    );
    assert_eq!(
        store.require(&id).unwrap()["browser"]["runtime"]["allocationUncertain"],
        true
    );

    // 1b. Pre-allocation setup failure when fail_owned persistence also fails (lines 2460-2463)
    let (store_p, id_p) = prepare_session(temp.path(), "PUBLIC acq persist fail", json!({}));
    start_owner(&store_p, &id_p, &identity).unwrap();
    let profile_p = ProfileRegistry::open(&temp.path().join("prof-acq-p")).unwrap();
    let held_bringup = DirectoryLock::acquire(
        &profile_p.path().join("oracle-browser-bringup.lock"),
        Duration::from_secs(2),
    )
    .unwrap();
    let (browser_p, _task_p) =
        peer(TEST_TIMEOUT, |_| Reply::Result(json!({"targetInfos": []}))).await;
    let short_bringup = RunnerLimits {
        bringup: Duration::from_millis(20),
        ..limits.clone()
    };
    let locks_p = block_store_writes(&store_p);
    let res_p = execute_with_boundary(
        &store_p,
        &id_p,
        profile_p,
        browser_p,
        endpoint.clone(),
        &identity,
        &short_bringup,
        &cancel,
        &CaptureBoundary::Direct,
        None,
        None,
        None,
    )
    .await;
    unblock_store_writes(&locks_p);
    drop(held_bringup);
    assert_err_contains(
        res_p,
        "target-acquire-persist-err",
        "pre-allocation failure persistence failed",
    );

    // 2. Borrowed tab with startup: Some(lock) hits startup.is_none()==false AND startup.release()?
    let target_id = "PUBLIC-borrowed-t1";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let (store_b, id_b) = prepare_session(
        temp.path(),
        "PUBLIC borrowed startup",
        json!({"browserTabRef": target_id}),
    );
    start_owner(&store_b, &id_b, &identity).unwrap();
    let profile_b = ProfileRegistry::open(&temp.path().join("prof-bor")).unwrap();
    let startup_lock = DirectoryLock::acquire(
        &temp.path().join("PUBLIC-startup.lock"),
        Duration::from_secs(2),
    )
    .unwrap();
    let url_cb = url.clone();
    let (browser_b, _task_b) = peer(TEST_TIMEOUT, move |req| match req.method.as_str() {
        "Target.getTargets" => Reply::Result(json!({
            "targetInfos": [{"targetId": target_id, "type": "page", "url": url_cb}]
        })),
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess-b"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": target_id, "type": "page", "url": url_cb, "attached": true}
        })),
        "Runtime.evaluate" => Reply::Error("PUBLIC-stop-after-startup-release".into()),
        _ => Reply::ok(),
    })
    .await;
    let res_b = execute_with_boundary(
        &store_b,
        &id_b,
        profile_b,
        browser_b,
        endpoint,
        &identity,
        &limits,
        &cancel,
        &CaptureBoundary::Direct,
        None,
        None,
        Some(startup_lock),
    )
    .await;
    assert!(res_b.is_err());
    assert!(!temp.path().join("PUBLIC-startup.lock").exists());
}

#[tokio::test]
async fn retirement_authority_pre_dispatch_absent_retire_inputs_and_upload_unstaged() {
    let target_id = "PUBLIC-target-ret-auth";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let url_cb = url.clone();
    let (browser, _task) = peer(TEST_TIMEOUT, move |req| match req.method.as_str() {
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": target_id, "type": "page", "url": url_cb, "attached": true}
        })),
        "Target.getTargets" => Reply::Result(json!({"targetInfos": []})),
        "Runtime.evaluate" => Reply::value(json!(true)),
        _ => Reply::ok(),
    })
    .await;
    let setup = ChatgptSetup::new(
        "127.0.0.1",
        target_id,
        json!({"prompt": "PUBLIC ret auth", "model": "gpt-6-pro", "mode": "browser"}),
        browser,
        |store, id, _, cancel| {
            let cap =
                artifacts::capture(store, id, "captured-ret.md", b"PUBLIC answer", cancel).unwrap();
            json!({
                "completedAt": "2026-01-01T00:00:00Z",
                "browser": {
                    "capturedAnswer": cap,
                    "runtime": {
                        "acceptedObservation": {
                            "text": "PUBLIC answer",
                            "providerText": "PUBLIC answer",
                            "lastAssistantMessageId": "PUBLIC-asst-1",
                            "lastAssistantTurnId": "PUBLIC-aturn-1",
                        }
                    }
                }
            })
        },
    )
    .await;

    // 1. require_retirement_authority: dead workerPid, foreign session on different port, second lease
    let other = setup
        .store
        .create(
            json!({"prompt": "PUBLIC foreign", "model": "gpt-6-pro", "mode": "browser"}),
            &setup.temp_path,
            None,
        )
        .unwrap();
    let other_id = other["id"].as_str().unwrap().to_owned();
    setup
        .store
        .update(&other_id, |current| {
            let mut browser = current["browser"].clone();
            browser["runtime"]["chromeTargetId"] = json!(target_id);
            browser["runtime"]["chromePort"] = json!(9999);
            browser["runtime"]["chromeHost"] = json!("127.0.0.1");
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();
    let second_lease = setup
        .target
        .lease()
        .profile()
        .acquire_with_limit(&other_id, 4, Duration::from_secs(2), &setup.cancel)
        .await
        .unwrap();
    second_lease
        .update(&json!({"chromeTargetId": "PUBLIC-other-target", "chromeHost": "127.0.0.1", "chromePort": 9222}))
        .unwrap();
    setup
        .store
        .update(&setup.id, |current| {
            let mut lifecycle = current["lifecycle"].clone();
            lifecycle["workerPid"] = json!(999_999_999);
            Ok(Some(json!({"status": "completed", "lifecycle": lifecycle})))
        })
        .unwrap();
    let journal = TargetJournal::open(&setup.store).unwrap();
    let saved = setup.store.require(&setup.id).unwrap();
    let commit = journal.session_commit(&setup.creator, &saved).unwrap();
    require_retirement_authority(
        &setup.store,
        &setup.id,
        &setup.target,
        &setup.creator,
        &commit,
        &journal,
    )
    .unwrap();
    second_lease.release().unwrap();

    // 2. retire_pre_dispatch when Target.getTargets reports target already absent (line 4314)
    setup
        .store
        .update(&setup.id, |current| {
            let mut next = current.clone();
            next.as_object_mut().unwrap().remove("dispatch");
            Ok(Some(json!({"status": "running", "dispatch": Value::Null})))
        })
        .unwrap();
    let mut target = setup.target;
    let mut reservation = setup.reservation;
    let _ = retire_pre_dispatch(
        &setup.store,
        &setup.witness,
        &mut target,
        &reservation,
        &journal,
        &setup.creator,
    )
    .await;

    // 3. retire_inputs with fallback.raw_source: Some(...)
    let raw_file = setup.temp_path.join("PUBLIC-raw.png");
    fs::write(
        &raw_file,
        [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
    )
    .unwrap();
    let staged_raw = StagedUploads::capture(
        &setup.store,
        &setup.id,
        &[crate::browser_prompt::Attachment {
            path: raw_file,
            display_path: "PUBLIC-raw.png".into(),
            size_bytes: 8,
            generated_bundle: false,
            scanned_sha256: None,
        }],
    )
    .unwrap();
    let mut req_with_raw = setup.committed.clone();
    req_with_raw.fallback = Some(BrowserFallback {
        composer_text: "PUBLIC".into(),
        pending_bundle: None,
        remote_source: None,
        text_sources: vec![],
        raw_source: Some(staged_raw),
    });
    retire_inputs(&setup.store, &setup.id, &req_with_raw).unwrap();

    // 4. upload_inputs with staged_uploads: None hits UploadFile::open(path)?
    let txt_file = setup.temp_path.join("PUBLIC-unstaged.txt");
    fs::write(&txt_file, b"PUBLIC unstaged upload").unwrap();
    let mut req_unstaged = setup.committed;
    req_unstaged.staged_uploads = None;
    req_unstaged.upload_paths = vec![txt_file];
    let _ = upload_inputs(
        &setup.store,
        &setup.id,
        &setup.witness,
        &mut reservation,
        &req_unstaged,
        &json!({}),
        Duration::from_secs(2),
        false,
        &setup.cancel,
    )
    .await;
}

#[tokio::test]
async fn wait_answer_covers_privacy_stall_and_deep_research_short_text_and_report() {
    let target_id = "PUBLIC-target-wa-dr";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let privacy_calls = Arc::new(AtomicUsize::new(0));
    let privacy_cb = privacy_calls.clone();
    let report_calls = Arc::new(AtomicUsize::new(0));
    let report_cb = report_calls.clone();
    let url_cb = url.clone();
    let (browser, _task) = peer(TEST_TIMEOUT, move |req| match req.method.as_str() {
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": target_id, "type": "page", "url": url_cb, "attached": true}
        })),
        "Target.getTargets" => Reply::Result(json!({
            "targetInfos": [{"targetId": target_id, "type": "page", "url": url_cb}]
        })),
        "Runtime.evaluate" => {
            let expr = req.params["expression"].as_str().unwrap_or("");
            if expr.contains("alcuin-dom:temporary-chat") {
                if privacy_cb.fetch_add(1, Ordering::SeqCst) == 0 {
                    Reply::Silent
                } else {
                    Reply::value(json!({"state": true}))
                }
            } else if expr.contains("alcuin-dom:submission") {
                Reply::value(json!(true))
            } else if expr.contains("alcuin-dom:research") {
                let n = report_cb.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Reply::value(json!({
                        "researchObserved": false,
                        "pendingResearch": false,
                        "plan": null,
                        "report": null,
                    }))
                } else {
                    Reply::value(json!({
                        "researchObserved": true,
                        "pendingResearch": false,
                        "plan": null,
                        "report": {
                            "kind": "deep-research-report",
                            "pending": false,
                            "completionVisible": true,
                            "stopExists": false,
                            "strongThinkingActive": false,
                            "text": "PUBLIC completed deep research report with more than forty characters.",
                            "html": "<p>PUBLIC</p>",
                            "lastUserMessageId": "PUBLIC-msg-1",
                            "lastUserOriginalSourceMessageId": "PUBLIC-msg-1",
                            "lastUserOriginalSourceText": "PUBLIC dr wait",
                            "images": [],
                            "files": [],
                            "report": {"frameTargetId": target_id, "title": "PUBLIC"},
                        }
                    }))
                }
            } else {
                Reply::value(json!({
                    "pending": false,
                    "completionVisible": true,
                    "stopExists": false,
                    "strongThinkingActive": false,
                    "text": "short",
                    "html": "<p>short</p>",
                    "lastUserMessageId": "PUBLIC-msg-1",
                    "lastUserOriginalSourceMessageId": "PUBLIC-msg-1",
                    "lastUserOriginalSourceText": "PUBLIC dr wait",
                    "lastAssistantMessageId": "PUBLIC-asst-1",
                    "lastAssistantTurnId": "PUBLIC-aturn-1",
                    "images": [],
                    "files": [],
                }))
            }
        }
        _ => Reply::ok(),
    })
    .await;
    let setup = ChatgptSetup::new(
        "127.0.0.1",
        target_id,
        json!({
            "prompt": "PUBLIC dr wait",
            "model": "gpt-6-pro",
            "mode": "browser",
            "researchMode": "deep",
            "verbose": true,
        }),
        browser,
        move |_, _, _, _| {
            json!({
                "browser": {
                    "config": {"researchMode": "deep", "verbose": true},
                    "runtime": {
                        "researchTargetBaseline": {
                            "version": 1,
                            "pageTargetId": target_id,
                            "targetIds": [],
                        }
                    }
                }
            })
        },
    )
    .await;
    let selection = json!({
        "modelSelection": {"verified": true, "source": "chatgpt-model-picker", "requestedModel": "gpt-6", "resolvedLabel": "Latest"},
        "thinkingSelection": {"verified": true, "strictFailClosed": true, "source": "chatgpt-thinking-picker", "requestedLevel": "pro", "resolvedLabel": "Pro"},
        "effectiveModel": "gpt-6-pro",
    });
    let mut wait_limits = setup.limits.clone();
    wait_limits.command = Duration::from_millis(80);
    let _ = wait_answer(
        &setup.store,
        &setup.id,
        &setup.reservation,
        &setup.receipt,
        &selection,
        &wait_limits,
        true,
        None,
        &setup.cancel,
    )
    .await;
    assert!(privacy_calls.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn run_native_prepared_grok_configured_error_and_remote_capture_hook() {
    let temp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let mut prepared = prepare_parent(
        temp.path(),
        "PUBLIC grok remote err",
        json!({"browserProvider": "grok"}),
        &cancel,
    )
    .unwrap();
    let link = prepared
        .coordinator
        .reserve_first_alternate(
            crate::browser_attempt::Provider::Grok,
            &prepared.environment,
            &cancel,
        )
        .unwrap();
    start_owner(&prepared.store, &link.child_id, &prepared.identity).unwrap();
    prepared
        .store
        .update(&link.child_id, |current| {
            let mut browser = current["browser"].clone();
            browser["config"]["remoteChrome"] = json!({"host": "127.0.0.1", "port": 1});
            browser["config"]["inputTimeoutMs"] = json!(500);
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();
    let res = run_native_prepared(
        &prepared.store,
        &link.child_id,
        &prepared.environment,
        &prepared.identity,
        &cancel,
        CaptureBoundary::ParentAttempt,
        None,
    )
    .await;
    assert!(res.is_err(), "expected remoteChrome connect error for Grok");
}
