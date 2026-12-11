//! Coverage tests for `grok`: witness cleanup warnings, deferred reconciliation and error paths.
use super::*;
use crate::browser_runner::cov_support_tests::{
    GrokSetup, assert_err_contains, assert_io_err, block_store_writes, grok_receipt,
    unblock_store_writes, write_locks_path,
};
use crate::cdp::fake::{Reply, peer};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug)]
enum FailAt {
    InitialRequire,
    FirstRuntimePatch,
    ProviderPatch,
    AfterModelPatch,
    AfterReconcile,
    AfterWitnessInstall,
    BeforeCommitPoll,
    AfterAck,
    AfterAckOriginal,
    DuringAnswerPoll,
    StopWitnessWarning,
    DeferredReconcile,
}

impl FailAt {
    fn name(self) -> &'static str {
        match self {
            Self::InitialRequire => "InitialRequire",
            Self::FirstRuntimePatch => "FirstRuntimePatch",
            Self::ProviderPatch => "ProviderPatch",
            Self::AfterModelPatch => "AfterModelPatch",
            Self::AfterReconcile => "AfterReconcile",
            Self::AfterWitnessInstall => "AfterWitnessInstall",
            Self::BeforeCommitPoll => "BeforeCommitPoll",
            Self::AfterAck => "AfterAck",
            Self::AfterAckOriginal => "AfterAckOriginal",
            Self::DuringAnswerPoll => "DuringAnswerPoll",
            Self::StopWitnessWarning => "StopWitnessWarning",
            Self::DeferredReconcile => "DeferredReconcile",
        }
    }

    fn uses_callback_fault(self) -> bool {
        !matches!(
            self,
            Self::InitialRequire | Self::FirstRuntimePatch | Self::ProviderPatch
        )
    }
}

async fn run_deliver_case(case: FailAt) -> Result<Delivered> {
    let target_id = "PUBLIC-target-grok";
    let prompt_str = "PUBLIC grok prompt";
    let setup = GrokSetup::new(prompt_str, target_id).await;
    let id = setup.id.clone();
    setup
        .prepared
        .store
        .update(&id, |current| {
            let mut browser = current["browser"].clone();
            let runtime = browser["runtime"].as_object_mut().unwrap();
            runtime.insert("chromeTargetId".into(), json!(target_id));
            runtime.insert("chromeHost".into(), json!(setup.endpoint.host));
            runtime.insert("chromePort".into(), json!(setup.endpoint.port));
            runtime.insert(
                "browserWSEndpoint".into(),
                json!(setup.endpoint.browser_ws_endpoint),
            );
            runtime.insert(
                "chromeBrowserWSEndpoint".into(),
                json!(setup.endpoint.browser_ws_endpoint),
            );
            runtime.insert("profileDir".into(), json!(setup.profile_dir));
            runtime.insert("tabLeaseId".into(), json!(setup.lease.id()));
            runtime.insert(
                "ownedRecoveryTarget".into(),
                json!({
                    "creator": setup.creator,
                    "targetId": target_id,
                    "host": setup.endpoint.host,
                    "port": setup.endpoint.port,
                    "browserWSEndpoint": setup.endpoint.browser_ws_endpoint,
                }),
            );
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();

    let store_cb = setup.prepared.store.clone();
    let id_cb = id.clone();
    let store_cb2 = setup.prepared.store.clone();
    let id_cb2 = id.clone();
    let fault_injected = Arc::new(AtomicBool::new(false));
    let fault_cb = fault_injected.clone();
    let stop_attempted = Arc::new(AtomicBool::new(false));
    let stop_cb = stop_attempted.clone();
    let corrupt = move || {
        fault_cb.store(true, Ordering::SeqCst);
        store_cb
            .update(&id_cb, |current| {
                let mut browser = current["browser"].clone();
                browser["runtime"]["controllerPid"] = json!(999_999_999);
                Ok(Some(json!({"browser": browser})))
            })
            .unwrap();
    };
    let fault_cb2 = fault_injected.clone();
    let dispatch_seen = Arc::new(std::sync::Mutex::new(String::new()));
    let dispatch_cb = dispatch_seen.clone();
    let owner_seen = Arc::new(std::sync::Mutex::new(Value::Null));
    let owner_cb = owner_seen.clone();
    let prompt_sha = sha256(prompt_str.as_bytes());
    let witness_reads = Arc::new(AtomicUsize::new(0));
    let witness_reads_cb = witness_reads.clone();
    let corrupted_once = Arc::new(AtomicBool::new(false));
    let corrupted_cb = corrupted_once.clone();
    let ack_seen = Arc::new(AtomicBool::new(false));
    let ack_cb = ack_seen.clone();
    let poll_corrupted = Arc::new(AtomicBool::new(false));
    let poll_corrupted_cb = poll_corrupted.clone();

    let (browser, _task) = peer(setup.limits.command, move |req| match req.method.as_str() {
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": target_id, "type": "page", "url": "https://grok.com/", "attached": true}
        })),
        "Target.getTargets" => {
            if matches!(case, FailAt::AfterReconcile) {
                corrupt();
            }
            Reply::Result(json!({"targetInfos": []}))
        }
        "Runtime.evaluate" => {
            let expr = req.params["expression"].as_str().unwrap_or("");
            let arg = req.arg();
            if expr.contains("witness.stop()") {
                if matches!(case, FailAt::StopWitnessWarning) {
                    stop_cb.store(true, Ordering::SeqCst);
                    Reply::Error("PUBLIC-stop-witness-failed".into())
                } else {
                    Reply::value(json!(true))
                }
            } else if ack_cb.load(Ordering::SeqCst)
                && !expr.contains("alcuin-dom:submission")
                && !expr.contains("witness.read()")
            {
                if matches!(case, FailAt::DuringAnswerPoll)
                    && !corrupted_cb.swap(true, Ordering::SeqCst)
                {
                    poll_corrupted_cb.store(true, Ordering::SeqCst);
                    corrupt();
                }
                Reply::value(json!({"state": "pending"}))
            } else if expr.contains("alcuin-dom:grok-private") || arg.is_null() || arg == json!({})
            {
                Reply::value(json!(true))
            } else if expr.contains("alcuin-dom:submission") {
                if let Some(o) = arg.get("owner") {
                    *owner_cb.lock().unwrap() = o.clone();
                }
                if arg["action"] == "acknowledge" {
                    ack_cb.store(true, Ordering::SeqCst);
                    if matches!(case, FailAt::AfterAck) {
                        corrupt();
                    } else if matches!(case, FailAt::AfterAckOriginal) {
                        fault_cb2.store(true, Ordering::SeqCst);
                        store_cb2
                            .update(&id_cb2, |current| {
                                let mut browser = current["browser"].clone();
                                browser["runtime"]["chromeTargetId"] = json!("PUBLIC-wrong-target");
                                Ok(Some(json!({"browser": browser})))
                            })
                            .unwrap();
                    }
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
                Reply::value(json!(true))
            } else if !ack_cb.load(Ordering::SeqCst)
                && (arg["action"] == "send"
                    || (arg.get("promptSha256").is_some() && arg.get("lifetimeMs").is_none()))
            {
                if matches!(case, FailAt::StopWitnessWarning) {
                    fault_cb2.store(true, Ordering::SeqCst);
                    return Reply::Error("PUBLIC-send-failed".into());
                }
                if matches!(case, FailAt::BeforeCommitPoll) {
                    corrupt();
                }
                Reply::value(json!(true))
            } else if expr.contains("witness.read()") {
                if ack_cb.load(Ordering::SeqCst)
                    && matches!(case, FailAt::DuringAnswerPoll)
                    && !corrupted_cb.swap(true, Ordering::SeqCst)
                {
                    poll_corrupted_cb.store(true, Ordering::SeqCst);
                    corrupt();
                }
                let n = witness_reads_cb.fetch_add(1, Ordering::SeqCst);
                if matches!(case, FailAt::DeferredReconcile) && n == 0 {
                    fault_cb2.store(true, Ordering::SeqCst);
                    return Reply::Error("PUBLIC-stop-after-reconcile".into());
                }
                let d = dispatch_cb.lock().unwrap().clone();
                let o = owner_cb.lock().unwrap().clone();
                Reply::value(grok_receipt(&o, &d, &prompt_sha, "committed"))
            } else {
                Reply::value(json!({"state": "pending"}))
            }
        }
        _ => Reply::ok(),
    })
    .await;

    let target = OwnedTarget::recover(
        browser,
        setup.lease.clone(),
        target_id.into(),
        setup.limits.command,
        &setup.cancel,
    )
    .await
    .unwrap();
    let mut reservation = RendererReservation::acquire_grok(
        target.page().clone(),
        setup.claim_id.clone(),
        setup.limits.command,
        &setup.cancel,
    )
    .await
    .unwrap();
    let bringup = DirectoryLock::acquire_async(
        &setup.profile.path().join("oracle-browser-bringup.lock"),
        setup.limits.command,
        &setup.cancel,
    )
    .await
    .unwrap();
    let witness =
        ExecutionWitness::capture(&setup.prepared.store, &id, &setup.prepared.identity).unwrap();
    let committed = request(&setup.prepared.store, &id).unwrap();
    let session_dir = setup.prepared.store.directory(&id).unwrap();
    let models_dir = session_dir.join("models");
    let model_name = setup.prepared.store.require(&id).unwrap()["model"]
        .as_str()
        .unwrap()
        .to_owned();
    let model_file = models_dir.join(format!("{model_name}.json"));
    if matches!(case, FailAt::InitialRequire) {
        setup
            .prepared
            .store
            .update(&id, |current| {
                let mut browser = current["browser"].clone();
                browser["runtime"]["controllerPid"] = json!(999_999_999);
                Ok(Some(json!({"browser": browser})))
            })
            .unwrap();
    } else if matches!(case, FailAt::FirstRuntimePatch) {
        block_store_writes(&setup.prepared.store);
    } else if matches!(case, FailAt::ProviderPatch) {
        fs::create_dir_all(&models_dir).unwrap();
        fs::write(&model_file, b"{}").unwrap();
    }
    let deferred = matches!(case, FailAt::DeferredReconcile | FailAt::AfterReconcile);
    let res = deliver(
        &setup.prepared.store,
        &id,
        &witness,
        &committed,
        &target,
        &setup.endpoint,
        &setup.creator,
        &mut reservation,
        bringup,
        deferred,
        &setup.limits,
        &setup.cancel,
    )
    .await;
    if matches!(case, FailAt::FirstRuntimePatch) {
        unblock_store_writes(&write_locks_path(&setup.prepared.store));
        let saved = setup.prepared.store.require(&id).unwrap();
        assert!(
            saved["browser"]["runtime"]["provider"].is_null(),
            "FirstRuntimePatch should fail before setting runtime.provider"
        );
    } else if matches!(case, FailAt::ProviderPatch) {
        let _ = fs::remove_file(&model_file);
        let saved = setup.prepared.store.require(&id).unwrap();
        assert_eq!(
            saved["browser"]["runtime"]["provider"], "grok",
            "ProviderPatch should fail after FirstRuntimePatch succeeded"
        );
    }
    if case.uses_callback_fault() {
        assert!(
            fault_injected.load(Ordering::SeqCst),
            "scenario '{}': fault-injection callback did not fire",
            case.name()
        );
    }
    if matches!(case, FailAt::DuringAnswerPoll) {
        assert!(
            ack_seen.load(Ordering::SeqCst) && poll_corrupted.load(Ordering::SeqCst),
            "DuringAnswerPoll did not corrupt during post-acknowledgement answer poll"
        );
    }
    if matches!(case, FailAt::StopWitnessWarning) {
        assert!(
            stop_attempted.load(Ordering::SeqCst),
            "StopWitnessWarning did not attempt witness.stop()"
        );
        let saved = setup.prepared.store.require(&id).unwrap();
        let warning = saved["browser"]["runtime"]["grokWitnessCleanupWarning"]
            .as_str()
            .unwrap_or("");
        assert!(
            warning.contains("CDP command Runtime.evaluate was refused by the endpoint."),
            "unexpected grokWitnessCleanupWarning: {warning}"
        );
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
        FailAt::AfterAckOriginal,
        FailAt::DuringAnswerPoll,
        FailAt::StopWitnessWarning,
        FailAt::DeferredReconcile,
    ] {
        let res = run_deliver_case(case).await;
        match case {
            FailAt::FirstRuntimePatch => assert_io_err(res, case.name()),
            FailAt::ProviderPatch => {
                assert_err_contains(res, case.name(), "Invalid stored model metadata")
            }
            FailAt::StopWitnessWarning => assert_err_contains(
                res,
                case.name(),
                "CDP command Runtime.evaluate was refused by the endpoint.",
            ),
            FailAt::AfterAckOriginal => assert_err_contains(
                res,
                case.name(),
                "Grok attempt, source or original allocation changed",
            ),
            FailAt::DeferredReconcile => assert_err_contains(
                res,
                case.name(),
                "CDP command Runtime.evaluate was refused by the endpoint.",
            ),
            _ => assert_err_contains(res, case.name(), "Session controller incarnation changed"),
        }
    }
}
