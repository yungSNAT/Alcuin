//! Coverage tests for browser_runner settlement, logging and fallback helpers.
use super::*;
use crate::browser_chrome::{ChromeConnection, defer_fresh, take_deferred_fresh};
use crate::cdp::fake::{Reply, peer};

const IO_TIMEOUT: Duration = Duration::from_secs(5);

fn quick_limits() -> RunnerLimits {
    RunnerLimits {
        command: Duration::from_secs(1),
        poll: Duration::from_millis(10),
        ..RunnerLimits::default()
    }
}

/// A prepared, still pending browser session whose prompt names it.
fn prepared(home: &tempfile::TempDir, prompt: &str) -> (SessionStore, String) {
    let store = SessionStore::new(home.path().join(".oracle"));
    let request = crate::execution::resolve(
        &json!({"prompt":prompt,"engine":"browser"}),
        &json!({}),
        &crate::config::Environment::new(),
        home.path(),
    )
    .unwrap();
    let meta = prepare(&store, &request, home.path()).unwrap();
    (store, meta["id"].as_str().unwrap().to_owned())
}

/// A session record without a status, which every update refuses.
fn unreadable_record(store: &SessionStore, id: &str) -> std::path::PathBuf {
    let directory = store.directory(id).unwrap();
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("meta.json");
    fs::write(&path, json!({"id":id}).to_string()).unwrap();
    path
}

/// A borrowed connection over a peer that refuses every command.
async fn borrowed_connection() -> (ChromeConnection, tokio::task::JoinHandle<Vec<Value>>) {
    let (browser, task) = peer(IO_TIMEOUT, |request| {
        Reply::Error(format!("PUBLIC-unexpected {}", request.method))
    })
    .await;
    let endpoint = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port: 1,
        browser_ws_endpoint: "ws://127.0.0.1:1/devtools/browser/PUBLIC-a1".into(),
    };
    (
        ChromeConnection::fixture(endpoint, browser, None, None),
        task,
    )
}

/// One staged upload of `name` holding `PUBLIC-`.
fn staged(store: &SessionStore, id: &str, name: &str) -> StagedUploads {
    StagedUploads::capture_remote(
        store,
        id,
        &[json!({"fileName":name,"contentBase64":"UFVCTElDLQ=="})],
    )
    .unwrap()
}

#[test]
fn progress_without_a_session_record_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    progress(&store, "public-a1-missing", "PUBLIC progress line");
    assert!(store.read("public-a1-missing").unwrap().is_none());
    assert!(!store.directory("public-a1-missing").unwrap().exists());
}

#[test]
fn a_failed_transcript_save_is_logged_unless_the_run_was_cancelled() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = prepared(&home, "PUBLIC a1 transcript failure consultation");
    // A regular file where the artifacts directory belongs refuses every transcript write.
    fs::write(
        store.directory(&id).unwrap().join("artifacts"),
        "PUBLIC-blocker",
    )
    .unwrap();
    let model = store.require(&id).unwrap()["model"]
        .as_str()
        .unwrap()
        .to_owned();
    let log = store
        .directory(&id)
        .unwrap()
        .join(format!("models/{}.log", sessions::safe_model_slug(&model)));
    let cancel = CancellationToken::new();
    save_transcript(&store, &id, "PUBLIC answer text", &cancel, |_, _| Ok(())).unwrap();
    let logged = fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("[browser] Failed to save session artifact"),
        "{logged}"
    );
    let meta = store.require(&id).unwrap();
    assert!(
        !meta["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|artifact| artifact["kind"] == "transcript"),
        "{meta}"
    );

    cancel.cancel();
    let error =
        save_transcript(&store, &id, "PUBLIC answer text", &cancel, |_, _| Ok(())).unwrap_err();
    assert_eq!(fs::read_to_string(&log).unwrap(), logged, "{error:#}");
}

#[test]
fn fresh_profile_receipt_records_disposal_only_over_the_settled_outcome() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = prepared(&home, "PUBLIC a1 fresh receipt consultation");
    let identity = ProcessIdentity::current().unwrap();
    start_owner(&store, &id, &identity).unwrap();
    let witness = ExecutionWitness::capture(&store, &id, &identity).unwrap();
    let settled = store.stored_for_update(&id).unwrap();

    let mut stale = settled.clone();
    stale["status"] = json!("PUBLIC-stale");
    let error = fresh_profile_receipt(
        &store,
        &id,
        &witness,
        &stale,
        json!({"version":1,"disposition":"removed"}),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Browser outcome changed during fresh-profile cleanup"),
        "{error:#}"
    );
    assert!(
        store.require(&id).unwrap()["browser"]["runtime"]
            .get("freshProfileDisposal")
            .is_none()
    );

    let disposal = json!({"version":1,"disposition":"retained","reason":"PUBLIC-busy"});
    let recorded =
        fresh_profile_receipt(&store, &id, &witness, &settled, disposal.clone()).unwrap();
    assert_eq!(
        recorded["browser"]["runtime"]["freshProfileDisposal"],
        disposal
    );
    assert!(
        recorded["browser"]["runtime"]
            .get("copiedProfileCleanup")
            .is_none()
    );
    assert_eq!(recorded["status"], settled["status"]);
}

#[tokio::test]
async fn a_deferred_borrowed_connection_records_its_removal_without_commands() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = prepared(&home, "PUBLIC a1 deferred settlement record");
    let (connection, task) = borrowed_connection().await;
    defer_fresh(&id, connection);
    settle_deferred_fresh(&store, Some(&id)).await;
    assert!(take_deferred_fresh(Some(&id)).is_empty());
    assert_eq!(
        store.require(&id).unwrap()["browser"]["runtime"]["freshProfileDisposal"],
        json!({"version":1,"disposition":"removed"})
    );
    let trace = tokio::time::timeout(IO_TIMEOUT, task)
        .await
        .unwrap()
        .unwrap();
    assert!(trace.is_empty(), "{trace:?}");
}

#[tokio::test]
async fn deferred_settlement_leaves_unreadable_records_untouched() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let (deferred, saved) = (
        "public-a1-unreadable-deferred",
        "public-a1-unreadable-saved",
    );
    let paths = [
        unreadable_record(&store, deferred),
        unreadable_record(&store, saved),
    ];
    let (connection, task) = borrowed_connection().await;
    defer_fresh(deferred, connection);
    // The first holds a deferred connection; the second only its saved record.
    settle_deferred_fresh(&store, Some(deferred)).await;
    settle_deferred_fresh(&store, Some(saved)).await;
    assert!(take_deferred_fresh(Some(deferred)).is_empty());
    for (path, id) in paths.iter().zip([deferred, saved]) {
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap(),
            json!({"id":id})
        );
    }
    let trace = tokio::time::timeout(IO_TIMEOUT, task)
        .await
        .unwrap()
        .unwrap();
    assert!(trace.is_empty(), "{trace:?}");
}

#[tokio::test]
async fn a_borrowed_run_whose_reconciliation_fails_leaves_the_browser_alone() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    fs::create_dir_all(store.home()).unwrap();
    // A regular file where the target journal belongs makes reconciliation fail first.
    let blocker = store.home().join("target-dispositions");
    fs::write(&blocker, "PUBLIC-blocker").unwrap();
    let id = "public-a1-borrowed";
    let (mut connection, task) = borrowed_connection().await;
    assert!(!settle_completed_fresh(&store, id, &mut connection).await);
    settle_borrowed_run(&store, id, &mut connection, true, true).await;
    assert_eq!(fs::read_to_string(&blocker).unwrap(), "PUBLIC-blocker");
    assert!(store.read(id).unwrap().is_none());
    drop(connection);
    let trace = tokio::time::timeout(IO_TIMEOUT, task)
        .await
        .unwrap()
        .unwrap();
    assert!(trace.is_empty(), "{trace:?}");
}

#[tokio::test]
async fn a_headful_challenge_on_a_copied_profile_refuses_retention() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let (page, _task) = peer(IO_TIMEOUT, |request| match request.method.as_str() {
        "Runtime.evaluate" if request.expression() == "document.readyState" => {
            Reply::value(json!("complete"))
        }
        "Runtime.evaluate" => Reply::value(json!({"strong":true})),
        _ => Reply::Error(format!("PUBLIC-unexpected {}", request.method)),
    })
    .await;
    let error = ensure_not_blocked(
        &store,
        "public-a1-missing",
        &page,
        &json!({"copyProfileSource":"PUBLIC-source"}),
        home.path(),
        &quick_limits(),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("Copy-profile runs cannot be retained"),
        "{error:#}"
    );
    assert!(
        error
            .downcast_ref::<crate::browser_page::CloudflareChallenge>()
            .is_some_and(|challenge| !challenge.headless)
    );
    // The log line had no session to reach, and none was created for it.
    assert!(store.read("public-a1-missing").unwrap().is_none());
}

#[tokio::test]
async fn dialogs_are_answered_even_when_the_session_log_is_unavailable() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let (handled, mut answers) = tokio::sync::mpsc::unbounded_channel();
    let (page, _task) = peer(IO_TIMEOUT, move |request| match request.method.as_str() {
        "Page.enable" => Reply::WithEvents(
            json!({}),
            vec![json!({
                "method":"Page.javascriptDialogOpening",
                "params":{"type":"alert","message":"PUBLIC dialog"}
            })],
        ),
        "Page.handleJavaScriptDialog" => {
            let _ = handled.send(request.params.clone());
            Reply::ok()
        }
        _ => Reply::Error(format!("PUBLIC-unexpected {}", request.method)),
    })
    .await;
    let _dismissal = dismiss_dialogs(
        &store,
        "public-a1-missing",
        &page,
        &quick_limits(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let answer = tokio::time::timeout(IO_TIMEOUT, answers.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer, json!({"accept":true}));
    assert!(store.read("public-a1-missing").unwrap().is_none());
}

#[tokio::test]
async fn a_selected_tab_runs_one_borrowed_attempt_without_a_consultation() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let environment = crate::config::Environment::new();
    let mut resolved = crate::execution::resolve(
        &json!({"prompt":"PUBLIC a1 selected tab consultation","engine":"browser"}),
        &json!({"browser":{"cookieSync":false,"manualLogin":true}}),
        &environment,
        home.path(),
    )
    .unwrap();
    resolved.browser["browserTabRef"] = json!("TARGET-PUBLIC");
    resolved.options["browserConfig"] = resolved.browser.clone();
    let id = prepare(&store, &resolved, home.path()).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let identity = ProcessIdentity::current().unwrap();
    start_owner(&store, &id, &identity).unwrap();
    let ran = Arc::new(std::sync::Mutex::new(None));
    let seen = ran.clone();
    let script: ScriptedAttempt =
        Box::new(move |_: &SessionStore, attempt: &str| -> Result<Value> {
            *seen.lock().unwrap() = Some(attempt.to_owned());
            anyhow::bail!("PUBLIC borrowed tab refused")
        });
    TEST_SCRIPTED_ATTEMPTS.with_borrow_mut(|queue| queue.push_back(script));
    let error = run_native_consultation(
        &store,
        &id,
        &environment,
        &identity,
        &CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap_err();
    let left = TEST_SCRIPTED_ATTEMPTS.with_borrow_mut(|queue| queue.drain(..).count());
    assert_eq!(left, 0);
    // The session itself ran the attempt: no provider child was reserved.
    assert_eq!(ran.lock().unwrap().as_deref(), Some(id.as_str()));
    assert!(
        format!("{error:#}").contains("PUBLIC borrowed tab refused"),
        "{error:#}"
    );
    let meta = store.require(&id).unwrap();
    assert_eq!(meta["status"], "error", "{meta}");
    assert!(meta["browser"]["consultation"].is_null(), "{meta}");
}

#[test]
fn retire_inputs_removes_fallback_sources_only_from_their_own_session() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let create = |prompt: &str| {
        store
            .create(json!({"prompt":prompt}), home.path(), None)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let own = create("PUBLIC a1 own inputs session");
    let other = create("PUBLIC a1 other inputs session");
    let remote = staged(&store, &own, "remote.txt");
    let raw = staged(&store, &own, "raw.png");
    let retiring =
        |remote_source: Option<StagedUploads>, raw_source: Option<StagedUploads>| BrowserRequest {
            version: 1,
            session_id: own.clone(),
            reservation_id: "PUBLIC-reservation".into(),
            prompt: String::new(),
            prompt_sha256: String::new(),
            options_sha256: String::new(),
            upload_paths: vec![],
            staged_uploads: None,
            fallback: Some(BrowserFallback {
                composer_text: String::new(),
                pending_bundle: None,
                text_sources: vec![],
                raw_source,
                remote_source,
            }),
            fallback_used: false,
            extra: serde_json::Map::new(),
        };
    for request in [
        retiring(Some(remote.clone()), None),
        retiring(None, Some(raw.clone())),
    ] {
        let error = retire_inputs(&store, &other, &request).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Staged uploads must remain in their original session"),
            "{error:#}"
        );
    }
    assert!(remote.directory.exists());
    assert!(raw.directory.exists());

    retire_inputs(
        &store,
        &own,
        &retiring(Some(remote.clone()), Some(raw.clone())),
    )
    .unwrap();
    assert!(!remote.directory.exists());
    assert!(!raw.directory.exists());
}

#[tokio::test]
async fn an_unbundled_text_fallback_without_raw_media_commits_one_upload() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = prepared(&home, "PUBLIC a1 text fallback consultation");
    let identity = ProcessIdentity::current().unwrap();
    start_owner(&store, &id, &identity).unwrap();
    let mut original = request(&store, &id).unwrap();
    let text = staged(&store, &id, "notes.txt");
    let text_directory = text.directory.clone();
    original.fallback = Some(BrowserFallback {
        composer_text: "PUBLIC inspect the original notes".into(),
        pending_bundle: None,
        text_sources: vec![text],
        raw_source: None,
        remote_source: None,
    });
    atomic_json(
        &store.directory(&id).unwrap().join("browser-request.json"),
        &original,
    )
    .unwrap();
    let witness = ExecutionWitness::capture(&store, &id, &identity).unwrap();
    let mut committed = original.clone();
    materialize_fallback(
        &store,
        &id,
        &witness,
        &mut committed,
        &browser_dom::PromptTooLarge {
            prompt_length: original.prompt.encode_utf16().count(),
            observed_length: 7,
        },
        &CancellationToken::new(),
    )
    .unwrap();
    let saved = request(&store, &id).unwrap();
    assert!(saved.fallback_used);
    assert!(saved.extra["bundled"].is_null(), "{:?}", saved.extra);
    assert_eq!(saved.extra["inlineFileCount"], 0);
    assert_eq!(saved.upload_paths.len(), 1);
    assert_eq!(fs::read(&saved.upload_paths[0]).unwrap(), b"PUBLIC-");
    // Nothing raw was staged before, so the fallback names no raw source to delete.
    assert!(saved.fallback.as_ref().unwrap().raw_source.is_none());
    assert!(text_directory.exists());
    assert_eq!(
        serde_json::to_value(&committed).unwrap(),
        serde_json::to_value(&saved).unwrap()
    );
    let runtime = &store.require(&id).unwrap()["browser"]["runtime"];
    assert_eq!(runtime["fallbackSubmissionUsed"], true);
    assert_eq!(runtime["fallbackObservedLength"], 7);
}

#[tokio::test]
async fn a_deferred_text_only_bundle_counts_only_the_text_sources() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = prepared(&home, "PUBLIC a1 text-only bundle consultation");
    let identity = ProcessIdentity::current().unwrap();
    start_owner(&store, &id, &identity).unwrap();
    let mut original = request(&store, &id).unwrap();
    original.fallback = Some(BrowserFallback {
        composer_text: "PUBLIC inspect both notes".into(),
        pending_bundle: Some(PendingBundle {
            format: crate::browser_prompt::BundleFormat::Text,
            scope: crate::browser_prompt::BundleScope::TextOnly,
        }),
        text_sources: vec![
            staged(&store, &id, "notes.txt"),
            staged(&store, &id, "more-notes.txt"),
        ],
        raw_source: None,
        remote_source: None,
    });
    atomic_json(
        &store.directory(&id).unwrap().join("browser-request.json"),
        &original,
    )
    .unwrap();
    let witness = ExecutionWitness::capture(&store, &id, &identity).unwrap();
    let mut committed = original.clone();
    materialize_fallback(
        &store,
        &id,
        &witness,
        &mut committed,
        &browser_dom::PromptTooLarge {
            prompt_length: original.prompt.encode_utf16().count(),
            observed_length: 7,
        },
        &CancellationToken::new(),
    )
    .unwrap();
    let saved = request(&store, &id).unwrap();
    assert!(saved.fallback_used);
    // The 2 text files travel as one text bundle that names both of them.
    assert_eq!(
        saved.extra["bundled"]["format"], "text",
        "{:?}",
        saved.extra
    );
    assert_eq!(saved.extra["bundled"]["originalCount"], 2);
    assert_eq!(saved.upload_paths.len(), 1);
    assert_eq!(
        serde_json::to_value(&committed).unwrap(),
        serde_json::to_value(&saved).unwrap()
    );
}
