//! Coverage tests for `deliveries`: remote warnings, invalid inventories and download setup errors.
use super::*;
use crate::browser_commit::SubmissionOwner;
use crate::browser_runner::cov_support_tests::{
    CONV_ID, ChatgptSetup, assert_err_contains, assert_io_err, block_store_writes, sample_receipt,
    unblock_store_writes, write_locks_path,
};
use crate::cdp::fake::{Reply, peer};
use std::sync::atomic::{AtomicBool, Ordering};

async fn run_inventory(
    setup: &ChatgptSetup,
    outcome: &OutcomeWitness,
    observed: &Value,
) -> Result<Vec<Value>> {
    collect_delivery_inventory(
        &setup.store,
        &setup.id,
        &setup.witness,
        outcome,
        &setup.target,
        &setup.endpoint,
        &setup.reservation,
        observed,
        &setup.limits,
        false,
        false,
        &setup.cancel,
    )
    .await
}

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
    assert_err_contains(
        turn_image_deliveries(&store, &metadata, 1),
        "invalid-turn-image-inventory",
        "image",
    );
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
    assert_err_contains(
        run_inventory(&setup, &outcome, &bad_obs).await,
        "invalid-observed-image-inventory",
        "image",
    );

    let remote_file_obs = json!({
        "images": [],
        "files": [{"url": "https://chatgpt.com/backend-api/estuary/content?id=file_pub", "candidateId": "c1", "filename": "report.csv"}],
        "lastAssistantMessageId": "m1", "lastAssistantTurnId": "t1",
    });
    assert!(
        run_inventory(&setup, &outcome, &remote_file_obs)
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
    assert_err_contains(
        run_inventory(&setup, &outcome, &remote_file_obs).await,
        "remote-file-warning-log-error",
        "Session write requires a native regular file",
    );

    let remote_img_obs = json!({
        "images": [{"url": "https://chatgpt.com/backend-api/estuary/content?id=file_img_pub", "fileId": "img_pub", "alt": "chart"}],
        "files": [], "lastAssistantMessageId": "m1", "lastAssistantTurnId": "t1",
    });
    assert!(
        run_inventory(&setup, &outcome, &remote_img_obs)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn collect_deliveries_covers_missing_button_file_and_download_setup_errors() {
    let target_id = "PUBLIC-target-local-del";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let block_on_dl = Arc::new(AtomicBool::new(false));
    let block_on_dl_cb = block_on_dl.clone();
    let block_fired = Arc::new(AtomicBool::new(false));
    let block_fired_cb = block_fired.clone();
    let bad_receipt_on_dl = Arc::new(AtomicBool::new(false));
    let bad_receipt_cb = bad_receipt_on_dl.clone();
    let bad_receipt_fired = Arc::new(AtomicBool::new(false));
    let bad_receipt_fired_cb = bad_receipt_fired.clone();
    let hook_state = Arc::new(std::sync::Mutex::new(None::<(SessionStore, String)>));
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
                if block_on_dl_cb.swap(false, Ordering::SeqCst) {
                    let (store, _) = hook_cb.lock().unwrap().clone().unwrap();
                    block_store_writes(&store);
                    block_fired_cb.store(true, Ordering::SeqCst);
                }
                if bad_receipt_cb.swap(false, Ordering::SeqCst) {
                    let (store, id) = hook_cb.lock().unwrap().clone().unwrap();
                    store
                        .update(&id, |current| {
                            let mut browser = current["browser"].clone();
                            browser["runtime"]["userCommitReceipt"] = json!("not-a-receipt");
                            Ok(Some(json!({"browser": browser})))
                        })
                        .unwrap();
                    bad_receipt_fired_cb.store(true, Ordering::SeqCst);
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
    *hook_state.lock().unwrap() = Some((setup.store.clone(), setup.id.clone()));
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
    assert_io_err(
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
            &setup.cancel,
        )
        .await,
        "missing-button-artifact-file",
    );

    let file_obs = json!({
        "images": [],
        "files": [{"url": "https://chatgpt.com/backend-api/estuary/content?id=file_local", "candidateId": "f1", "filename": "a.csv"}],
        "lastAssistantMessageId": "m1", "lastAssistantTurnId": "t1",
    });
    let locks = block_store_writes(&setup.store);
    let e506 = run_inventory(&setup, &outcome, &file_obs).await;
    unblock_store_writes(&locks);
    assert_io_err(e506, "download-context-settled-write-failure");

    bad_receipt_on_dl.store(true, Ordering::SeqCst);
    assert_err_contains(
        run_inventory(&setup, &outcome, &file_obs).await,
        "invalid-user-commit-receipt",
        "invalid type",
    );
    assert!(
        bad_receipt_fired.load(Ordering::SeqCst),
        "bad-receipt callback did not fire"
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
    block_on_dl.store(true, Ordering::SeqCst);
    let e515 = run_inventory(&setup, &outcome, &file_obs).await;
    unblock_store_writes(&write_locks_path(&setup.store));
    assert!(
        block_fired.load(Ordering::SeqCst),
        "download-stage write-block callback did not fire"
    );
    assert_io_err(e515, "download-stage-write-failure");
}

#[tokio::test]
async fn deliveries_cover_saved_image_write_error_automatic_image_warning_and_settle_outcome() {
    let target_id = "PUBLIC-target-del-settle";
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
    let png = [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];
    let options = json!({
        "prompt": "PUBLIC auto image prompt",
        "model": "gpt-6-pro",
        "mode": "browser",
    });
    let setup = ChatgptSetup::new(
        "127.0.0.1",
        target_id,
        options,
        browser,
        move |store, id, _, cancel| {
            let artifacts_dir = store.directory(id).unwrap().join("artifacts");
            fs::create_dir_all(&artifacts_dir).unwrap();
            let img_path = artifacts_dir.join("file_saved_1.png");
            let publication = artifacts::publish(&png, &img_path, true, cancel).unwrap();
            json!({
                "artifacts": [{
                    "kind": "image",
                    "fileId": "file_saved_1",
                    "url": "https://chatgpt.com/backend-api/estuary/content?id=file_saved_1",
                    "path": publication.path,
                    "sha256": publication.sha256,
                    "sizeBytes": publication.size_bytes,
                    "mimeType": "image/png",
                    "publicationReceipt": publication,
                    "origin": {
                        "mode": "local",
                        "targetId": target_id,
                        "assistantMessageId": "m1",
                        "assistantTurnId": "t1",
                    },
                }]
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

    // 1. candidates.is_empty() with saved images -> save_image_delivery fails on store write error.
    let saved_obs = json!({
        "text": "PUBLIC image answer",
        "images": [{
            "fileId": "file_saved_1",
            "url": "https://chatgpt.com/backend-api/estuary/content?id=file_saved_1",
        }],
        "files": [],
        "lastAssistantMessageId": "m1",
        "lastAssistantTurnId": "t1",
    });
    let locks = block_store_writes(&setup.store);
    let err = run_inventory(&setup, &outcome, &saved_obs).await;
    unblock_store_writes(&locks);
    assert_io_err(err, "save-image-delivery-write-error");

    // 2. publish_downloaded_candidate: automatic image save error records warning and stops loop.
    let mut image_delivery = ImageDelivery::after_previous(
        &saved["options"],
        &setup.temp_path,
        &setup.temp_path,
        &[],
        0,
    )
    .unwrap();
    let mut artifacts_out = Vec::new();
    let candidate = json!({
        "fileId": "file_auto_fail",
        "url": "https://chatgpt.com/backend-api/estuary/content?id=file_auto_fail",
        "filename": "auto.png",
    });
    let origin = json!({"mode": "local", "targetId": target_id});
    let cont = publish_downloaded_candidate(
        &setup.store,
        &setup.id,
        &setup.witness,
        &outcome,
        &saved,
        &mut image_delivery,
        &setup.temp_path,
        "image",
        false,
        &candidate,
        "auto.png",
        origin,
        b"not-a-valid-image",
        |_| Ok(()),
        &mut artifacts_out,
        &setup.cancel,
    )
    .unwrap();
    assert!(!cont, "automatic image publish failure should stop loop");
    assert_eq!(artifacts_out.len(), 1);
    assert_eq!(artifacts_out[0]["code"], "image-download-failed");
    assert_eq!(artifacts_out[0]["fallbackAllowed"], false);

    // 3. settle_download_outcome: warning, ok-without-warning, saved-err, finished-err.
    let warned = settle_download_outcome(
        &setup.store,
        &setup.id,
        &setup.witness,
        &outcome,
        &saved,
        Ok(vec![]),
        Ok(Some("PUBLIC cleanup warning".into())),
        &setup.cancel,
    )
    .unwrap();
    assert_eq!(warned.len(), 1);
    assert_eq!(warned[0]["code"], "artifact-staging-cleanup-failed");

    let locks = block_store_writes(&setup.store);
    let warn_write_err = settle_download_outcome(
        &setup.store,
        &setup.id,
        &setup.witness,
        &outcome,
        &saved,
        Ok(vec![]),
        Ok(Some("PUBLIC cleanup warning".into())),
        &setup.cancel,
    );
    unblock_store_writes(&locks);
    assert_io_err(warn_write_err, "settle-warning-write-err");

    let clean = settle_download_outcome(
        &setup.store,
        &setup.id,
        &setup.witness,
        &outcome,
        &saved,
        Ok(vec![]),
        Ok(None),
        &setup.cancel,
    )
    .unwrap();
    assert!(clean.is_empty());

    assert_err_contains(
        settle_download_outcome(
            &setup.store,
            &setup.id,
            &setup.witness,
            &outcome,
            &saved,
            Err(anyhow::anyhow!("PUBLIC saved err")),
            Ok(None),
            &setup.cancel,
        ),
        "settle-saved-err",
        "PUBLIC saved err",
    );
    assert_err_contains(
        settle_download_outcome(
            &setup.store,
            &setup.id,
            &setup.witness,
            &outcome,
            &saved,
            Ok(vec![]),
            Err(anyhow::anyhow!("PUBLIC finish err")),
            &setup.cancel,
        ),
        "settle-finish-err",
        "PUBLIC finish err",
    );
}
