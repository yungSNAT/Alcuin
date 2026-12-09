//! Coverage tests for `grok`: witness cleanup warnings, deferred reconciliation and error paths.
use super::*;
use crate::browser_disposition::TargetCreation;
use crate::browser_runner::alternate_support_tests::prepare_parent;
use crate::cdp::fake::{Reply, peer};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::browser_runner::cov_support_tests::grok_receipt;

#[derive(Clone, Copy)]
enum FailAt {
    InitialRequire,
    FirstRuntimePatch,
    ProviderPatch,
    AfterModelPatch,
    AfterReconcile,
    AfterWitnessInstall,
    BeforeCommitPoll,
    AfterAck,
    DuringAnswerPoll,
    StopWitnessWarning,
    DeferredReconcile,
}

async fn run_deliver_case(case: FailAt) -> Result<Delivered> {
    let temp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let mut prepared = prepare_parent(
        temp.path(),
        "PUBLIC grok prompt",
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
    let id = link.child_id.clone();
    start_owner(&prepared.store, &id, &prepared.identity).unwrap();
    let profile_dir = PathBuf::from(
        prepared.store.require(&id).unwrap()["browser"]["config"]["manualLoginProfileDir"]
            .as_str()
            .unwrap(),
    );
    let profile = ProfileRegistry::open(&profile_dir).unwrap();
    let limits = RunnerLimits {
        command: Duration::from_secs(2),
        poll: Duration::from_millis(20),
        commit: Duration::from_secs(2),
        answer: Duration::from_secs(2),
        ..RunnerLimits::default()
    };
    let lease = Arc::new(
        profile
            .acquire_with_limit(&id, 1, limits.admission, &cancel)
            .await
            .unwrap(),
    );
    let target_id = "PUBLIC-target-grok";
    let claim_id = Uuid::new_v4().to_string();
    let endpoint = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port: 9222,
        browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC".into(),
    };
    let creation = TargetCreation::allocated(target_id);
    let journal = TargetJournal::open(&prepared.store).unwrap();
    let creator = journal
        .record_creation(
            &creation,
            &json!({"targetId": target_id, "claimId": claim_id, "host": endpoint.host, "port": endpoint.port}),
            &prepared.identity,
            Some(&id),
            None,
        )
        .unwrap();
    prepared
        .store
        .update(&id, |current| {
            let mut browser = current["browser"].clone();
            let runtime = browser["runtime"].as_object_mut().unwrap();
            runtime.insert("chromeTargetId".into(), json!(target_id));
            runtime.insert("chromeHost".into(), json!(endpoint.host));
            runtime.insert("chromePort".into(), json!(endpoint.port));
            runtime.insert(
                "browserWSEndpoint".into(),
                json!(endpoint.browser_ws_endpoint),
            );
            runtime.insert(
                "chromeBrowserWSEndpoint".into(),
                json!(endpoint.browser_ws_endpoint),
            );
            runtime.insert("profileDir".into(), json!(profile_dir));
            runtime.insert("tabLeaseId".into(), json!(lease.id()));
            runtime.insert(
                "ownedRecoveryTarget".into(),
                json!({
                    "creator": creator,
                    "targetId": target_id,
                    "host": endpoint.host,
                    "port": endpoint.port,
                    "browserWSEndpoint": endpoint.browser_ws_endpoint,
                }),
            );
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();

    let store_cb = prepared.store.clone();
    let id_cb = id.clone();
    let corrupt = move || {
        store_cb
            .update(&id_cb, |current| {
                let mut browser = current["browser"].clone();
                browser["runtime"]["controllerPid"] = json!(999_999_999);
                Ok(Some(json!({"browser": browser})))
            })
            .unwrap();
    };
    let dispatch_seen = Arc::new(std::sync::Mutex::new(String::new()));
    let dispatch_cb = dispatch_seen.clone();
    let owner_seen = Arc::new(std::sync::Mutex::new(Value::Null));
    let owner_cb = owner_seen.clone();
    let prompt_str = "PUBLIC grok prompt";
    let prompt_sha = sha256(prompt_str.as_bytes());
    let witness_reads = Arc::new(AtomicUsize::new(0));
    let witness_reads_cb = witness_reads.clone();
    let corrupted_once = Arc::new(AtomicBool::new(false));
    let corrupted_cb = corrupted_once.clone();

    let (browser, _task) = peer(limits.command, move |req| match req.method.as_str() {
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": target_id, "type": "page", "url": "https://grok.com/", "attached": true}
        })),
        "Target.getTargets" => {
            if matches!(case, FailAt::AfterReconcile) {
                corrupt();
            }
            Reply::Result(json!({"targetInfos": []}))
        },
        "Runtime.evaluate" => {
            let expr = req.params["expression"].as_str().unwrap_or("");
            let arg = req.arg();
            if expr.contains("witness.stop()") {
                if matches!(case, FailAt::StopWitnessWarning) {
                    Reply::Error("PUBLIC-stop-witness-failed".into())
                } else {
                    Reply::value(json!(true))
                }
            } else if expr.contains("alcuin-dom:grok-private") || arg.is_null() || arg == json!({}) {
                Reply::value(json!(true))
            } else if expr.contains("alcuin-dom:submission") {
                if let Some(o) = arg.get("owner") {
                    *owner_cb.lock().unwrap() = o.clone();
                }
                if arg["action"] == "acknowledge" && matches!(case, FailAt::AfterAck) {
                    corrupt();
                }
                Reply::value(json!(true))
            } else if arg["action"] == "open-mode" {
                Reply::value(json!(true))
            } else if arg["action"] == "choose-mode" {
                Reply::value(json!({"status": "selected", "mode": "Fast"}))
            } else if arg["action"] == "inspect" {
                Reply::value(json!({"mode": "Fast"}))
            } else if arg["action"] == "type" {
                if matches!(case, FailAt::AfterModelPatch) {
                    corrupt();
                }
                Reply::value(json!(true))
            } else if arg.get("lifetimeMs").is_some() {
                if let Some(d) = arg["dispatchId"].as_str() {
                    *dispatch_cb.lock().unwrap() = d.to_owned();
                }
                if matches!(case, FailAt::AfterWitnessInstall) {
                    corrupt();
                }
                if matches!(case, FailAt::StopWitnessWarning) {
                    return Reply::value(json!(true));
                }
                Reply::value(json!(true))
            } else if arg["action"] == "send" || (arg.get("promptSha256").is_some() && arg.get("lifetimeMs").is_none()) {
                if matches!(case, FailAt::StopWitnessWarning) {
                    return Reply::Error("PUBLIC-send-failed".into());
                }
                if matches!(case, FailAt::BeforeCommitPoll) {
                    corrupt();
                }
                Reply::value(json!(true))
            } else if arg.get("dispatchId").is_some() && arg.get("owner").is_some() {
                let n = witness_reads_cb.fetch_add(1, Ordering::SeqCst);
                if matches!(case, FailAt::DeferredReconcile) && n == 0 {
                    // Fail cleanly after deferred reconciliation ran.
                    return Reply::Error("PUBLIC-stop-after-reconcile".into());
                }
                let d = dispatch_cb.lock().unwrap().clone();
                let o = owner_cb.lock().unwrap().clone();
                Reply::value(grok_receipt(&o, &d, &prompt_sha, "committed"))
            } else {
                if matches!(case, FailAt::DuringAnswerPoll) && !corrupted_cb.swap(true, Ordering::SeqCst) {
                    corrupt();
                }
                Reply::value(json!({"state": "pending"}))
            }
        }
        _ => Reply::ok(),
    })
    .await;

    let target = OwnedTarget::recover(
        browser,
        lease.clone(),
        target_id.into(),
        limits.command,
        &cancel,
    )
    .await
    .unwrap();
    let mut reservation =
        RendererReservation::acquire_grok(target.page().clone(), claim_id, limits.command, &cancel)
            .await
            .unwrap();
    let bringup = DirectoryLock::acquire_async(
        &profile.path().join("oracle-browser-bringup.lock"),
        limits.command,
        &cancel,
    )
    .await
    .unwrap();
    let witness = ExecutionWitness::capture(&prepared.store, &id, &prepared.identity).unwrap();
    let committed = request(&prepared.store, &id).unwrap();
    let session_dir = prepared.store.directory(&id).unwrap();
    let models_dir = session_dir.join("models");
    if matches!(case, FailAt::InitialRequire) {
        prepared
            .store
            .update(&id, |current| {
                let mut browser = current["browser"].clone();
                browser["runtime"]["controllerPid"] = json!(999_999_999);
                Ok(Some(json!({"browser": browser})))
            })
            .unwrap();
    } else if matches!(case, FailAt::FirstRuntimePatch) {
        fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o500)).unwrap();
    } else if matches!(case, FailAt::ProviderPatch) {
        fs::set_permissions(&models_dir, fs::Permissions::from_mode(0o500)).unwrap();
    }
    let deferred = matches!(case, FailAt::DeferredReconcile | FailAt::AfterReconcile);
    let res = deliver(
        &prepared.store,
        &id,
        &witness,
        &committed,
        &target,
        &endpoint,
        &creator,
        &mut reservation,
        bringup,
        deferred,
        &limits,
        &cancel,
    )
    .await;
    if matches!(case, FailAt::FirstRuntimePatch) {
        fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o700)).unwrap();
    } else if matches!(case, FailAt::ProviderPatch) {
        fs::set_permissions(&models_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    if matches!(case, FailAt::StopWitnessWarning) {
        let saved = prepared.store.require(&id).unwrap();
        assert!(saved["browser"]["runtime"]["grokWitnessCleanupWarning"].is_string());
    }
    res
}

#[tokio::test]
async fn grok_deliver_covers_error_cleanup_and_deferred_reconciliation() {
    for case in [
        FailAt::InitialRequire,
        FailAt::FirstRuntimePatch,
        FailAt::ProviderPatch,
        FailAt::AfterModelPatch,
        FailAt::AfterReconcile,
        FailAt::AfterWitnessInstall,
        FailAt::BeforeCommitPoll,
        FailAt::AfterAck,
        FailAt::DuringAnswerPoll,
        FailAt::StopWitnessWarning,
        FailAt::DeferredReconcile,
    ] {
        assert!(run_deliver_case(case).await.is_err());
    }
}
