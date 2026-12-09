//! Coverage tests for `deliveries`: remote warnings, invalid inventories and download setup errors.
use super::*;
use crate::browser_commit::SubmissionOwner;
use crate::browser_runner::cov_support_tests::{CONV_ID, ChatgptSetup, sample_receipt};
use crate::cdp::fake::{Reply, peer};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn turn_image_deliveries_rejects_invalid_turn_image_inventory() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let cancel = CancellationToken::new();
    let created = store
        .create(
            json!({"prompt": "PUBLIC p", "model": "gpt-6-pro"}),
            temp.path(),
            None,
        )
        .unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    let cap = artifacts::capture(&store, &id, "turn-0.md", b"PUBLIC turn", &cancel).unwrap();
    let owner = SubmissionOwner {
        claim_id: Uuid::new_v4().to_string(),
        reservation_id: Uuid::new_v4().to_string(),
    };
    let receipt = sample_receipt(&owner);
    let metadata = json!({
        "id": id,
        "cwd": temp.path(),
        "options": {},
        "artifacts": [],
        "dispatch": {"turnIndex": 0, "turnCapture": cap},
        "browser": {
            "runtime": {
                "chromeTargetId": "PUBLIC-t",
                "conversationId": receipt.conversation.conversation_id,
                "userCommitReceipt": receipt,
                "completedBrowserTurns": [{
                    "index": 0, "receipt": receipt, "assistantMessageId": "m1",
                    "assistantTurnId": "t1", "report": null,
                    "sourceSha256": sha256(b"PUBLIC turn"), "capture": cap, "images": [123]
                }]
            }
        }
    });
    assert!(turn_image_deliveries(&store, &metadata, 1).is_err());
}

#[tokio::test]
async fn collect_delivery_inventory_covers_remote_warning_and_validation_errors() {
    let target_id = "PUBLIC-target-del";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let (browser, _task) = peer(Duration::from_secs(2), move |req| {
        match req.method.as_str() {
            "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
            "Target.getTargetInfo" => Reply::Result(json!({
                "targetInfo": {"targetId": target_id, "type": "page", "url": url, "attached": true}
            })),
            "Runtime.evaluate" => {
                let expr = req.params["expression"].as_str().unwrap_or("");
                if expr.contains("alcuin-dom:temporary-chat") {
                    Reply::value(json!({"state": true}))
                } else {
                    Reply::value(json!(true))
                }
            }
            _ => Reply::ok(),
        }
    })
    .await;
    let options = json!({
        "prompt": "PUBLIC delivery prompt", "model": "gpt-6-pro",
        "mode": "browser", "verbose": true,
    });
    let setup = ChatgptSetup::new("10.0.0.2", target_id, options, browser, |_, _, _, _| {
        json!({})
    })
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

    let bad_obs = json!({"images": [123], "files": [], "lastAssistantMessageId": "m1", "lastAssistantTurnId": "t1"});
    assert!(
        collect_delivery_inventory(
            &setup.store,
            &setup.id,
            &setup.witness,
            &outcome,
            &setup.target,
            &setup.endpoint,
            &setup.reservation,
            &bad_obs,
            &setup.limits,
            false,
            false,
            &setup.cancel
        )
        .await
        .is_err()
    );

    let remote_file_obs = json!({
        "images": [],
        "files": [{"url": "https://chatgpt.com/backend-api/estuary/content?id=file_pub", "candidateId": "c1", "filename": "report.csv"}],
        "lastAssistantMessageId": "m1", "lastAssistantTurnId": "t1",
    });
    assert!(
        collect_delivery_inventory(
            &setup.store,
            &setup.id,
            &setup.witness,
            &outcome,
            &setup.target,
            &setup.endpoint,
            &setup.reservation,
            &remote_file_obs,
            &setup.limits,
            false,
            false,
            &setup.cancel
        )
        .await
        .unwrap()
        .is_empty()
    );

    let log = setup
        .store
        .directory(&setup.id)
        .unwrap()
        .join("models")
        .join(format!(
            "{}.log",
            crate::sessions::safe_model_slug("gpt-6-pro")
        ));
    let _ = fs::remove_file(&log);
    fs::create_dir_all(&log).unwrap();
    assert!(
        collect_delivery_inventory(
            &setup.store,
            &setup.id,
            &setup.witness,
            &outcome,
            &setup.target,
            &setup.endpoint,
            &setup.reservation,
            &remote_file_obs,
            &setup.limits,
            false,
            false,
            &setup.cancel
        )
        .await
        .is_err()
    );

    let remote_img_obs = json!({
        "images": [{"url": "https://chatgpt.com/backend-api/estuary/content?id=file_img_pub", "fileId": "img_pub", "alt": "chart"}],
        "files": [], "lastAssistantMessageId": "m1", "lastAssistantTurnId": "t1",
    });
    assert!(
        collect_delivery_inventory(
            &setup.store,
            &setup.id,
            &setup.witness,
            &outcome,
            &setup.target,
            &setup.endpoint,
            &setup.reservation,
            &remote_img_obs,
            &setup.limits,
            false,
            false,
            &setup.cancel
        )
        .await
        .unwrap()
        .is_empty()
    );
}

#[tokio::test]
async fn collect_deliveries_covers_missing_button_file_and_download_setup_errors() {
    let target_id = "PUBLIC-target-local-del";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let lock_on_dl = Arc::new(AtomicBool::new(false));
    let lock_on_dl_cb = lock_on_dl.clone();
    let bad_receipt_on_dl = Arc::new(AtomicBool::new(false));
    let bad_receipt_cb = bad_receipt_on_dl.clone();
    let hook_state = Arc::new(std::sync::Mutex::new(
        None::<(SessionStore, String, std::path::PathBuf)>,
    ));
    let hook_cb = hook_state.clone();
    let (browser, _task) = peer(Duration::from_secs(2), move |req| {
        match req.method.as_str() {
            "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
            "Target.getTargetInfo" => Reply::Result(json!({
                "targetInfo": {"targetId": target_id, "type": "page", "url": url, "attached": true}
            })),
            "Page.getFrameTree" => {
                Reply::Result(json!({"frameTree": {"frame": {"id": "PUBLIC-frame-1"}}}))
            }
            "Browser.setDownloadBehavior" => {
                if lock_on_dl_cb.swap(false, Ordering::SeqCst) {
                    let (_, _, dir) = hook_cb.lock().unwrap().clone().unwrap();
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
                }
                if bad_receipt_cb.swap(false, Ordering::SeqCst) {
                    let (store, id, _) = hook_cb.lock().unwrap().clone().unwrap();
                    store
                        .update(&id, |current| {
                            let mut browser = current["browser"].clone();
                            browser["runtime"]["userCommitReceipt"] = json!("not-a-receipt");
                            Ok(Some(json!({"browser": browser})))
                        })
                        .unwrap();
                }
                Reply::Result(json!({}))
            }
            "Runtime.evaluate" => {
                let expr = req.params["expression"].as_str().unwrap_or("");
                if expr.contains("alcuin-dom:temporary-chat") {
                    Reply::value(json!({"state": true}))
                } else if expr.contains("alcuin-dom:image-buttons") {
                    Reply::value(json!([{
                        "url": "browser-download", "candidateId": "btn-1",
                        "filename": "missing.bin", "buttonReceiptId": "r1"
                    }]))
                } else if expr.contains("alcuin-dom:ui-warnings") || req.arg() == json!({}) {
                    Reply::value(json!({}))
                } else {
                    Reply::value(json!(true))
                }
            }
            _ => Reply::ok(),
        }
    })
    .await;

    let options = json!({
        "prompt": "PUBLIC local delivery prompt", "model": "gpt-6-pro",
        "mode": "browser", "generateImage": "out.png",
    });
    let setup = ChatgptSetup::new("127.0.0.1", target_id, options, browser, |store, _, _, _| {
        json!({
            "artifacts": [{
                "kind": "file", "sourceUrl": "browser-download", "candidateId": "btn-1",
                "filename": "missing.bin", "path": store.home().join("does-not-exist.bin"),
                "sha256": sha256(b"x"), "sizeBytes": 1,
                "origin": {"targetId": target_id, "assistantMessageId": "m1", "assistantTurnId": "t1"},
            }]
        })
    })
    .await;
    let session_dir = setup.store.directory(&setup.id).unwrap();
    *hook_state.lock().unwrap() =
        Some((setup.store.clone(), setup.id.clone(), session_dir.clone()));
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

    let empty_obs = json!({"images": [], "files": [], "lastAssistantMessageId": "m1", "lastAssistantTurnId": "t1"});
    assert!(
        collect_deliveries(
            &setup.store,
            &setup.id,
            &setup.witness,
            &outcome,
            &setup.target,
            &setup.endpoint,
            &setup.reservation,
            &empty_obs,
            &setup.limits,
            false,
            &setup.cancel
        )
        .await
        .is_err()
    );

    let file_obs = json!({
        "images": [],
        "files": [{"url": "https://chatgpt.com/backend-api/estuary/content?id=file_local", "candidateId": "f1", "filename": "a.csv"}],
        "lastAssistantMessageId": "m1", "lastAssistantTurnId": "t1",
    });
    fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o500)).unwrap();
    let e506 = collect_delivery_inventory(
        &setup.store,
        &setup.id,
        &setup.witness,
        &outcome,
        &setup.target,
        &setup.endpoint,
        &setup.reservation,
        &file_obs,
        &setup.limits,
        false,
        false,
        &setup.cancel,
    )
    .await;
    fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(e506.is_err());

    bad_receipt_on_dl.store(true, Ordering::SeqCst);
    assert!(
        collect_delivery_inventory(
            &setup.store,
            &setup.id,
            &setup.witness,
            &outcome,
            &setup.target,
            &setup.endpoint,
            &setup.reservation,
            &file_obs,
            &setup.limits,
            false,
            false,
            &setup.cancel
        )
        .await
        .is_err()
    );

    let _ = fs::remove_dir_all(setup.temp_path.join(".alcuin"));
    setup
        .store
        .update(&setup.id, |current| {
            let mut browser = current["browser"].clone();
            browser["runtime"]["userCommitReceipt"] = json!(setup.receipt);
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();
    lock_on_dl.store(true, Ordering::SeqCst);
    let e515 = collect_delivery_inventory(
        &setup.store,
        &setup.id,
        &setup.witness,
        &outcome,
        &setup.target,
        &setup.endpoint,
        &setup.reservation,
        &file_obs,
        &setup.limits,
        false,
        false,
        &setup.cancel,
    )
    .await;
    fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(e515.is_err());
}
