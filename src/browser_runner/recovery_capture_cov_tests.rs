//! Coverage tests for `recovery_capture`: saved-turn verification and remember_turn errors.
use super::*;
use crate::browser_disposition::TargetCreation;
use crate::browser_runner::alternate_support_tests::prepare_parent;
use crate::browser_runner::cov_support_tests::{
    CONV_ID, ChatgptSetup, assert_err_contains, mark_dead_consultation,
};
use crate::cdp::fake::{Reply, peer};

async fn run_capture(
    setup: &ChatgptSetup,
    outcome: &mut OutcomeWitness,
    saved: &Value,
    selection: &Value,
) -> Result<(CaptureReceipt, String)> {
    capture_recovered_answer(
        &setup.store,
        &setup.id,
        &setup.witness,
        outcome,
        saved,
        &setup.target,
        &setup.endpoint,
        &setup.reservation,
        &setup.receipt,
        selection,
        &setup.limits,
        &setup.cancel,
    )
    .await
}

#[tokio::test]
async fn capture_recovered_answer_verifies_saved_turn_and_propagates_errors() {
    let prompt = "PUBLIC first turn";
    let answer_text = "PUBLIC recovered turn answer text";
    let target_id = "PUBLIC-target-turn";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let observed_payload = json!({
        "pending": false,
        "completionVisible": true,
        "stopExists": false,
        "strongThinkingActive": false,
        "text": answer_text,
        "url": url,
        "conversationId": CONV_ID,
        "lastUserTurnIndex": 0,
        "lastUserMessageId": "PUBLIC-msg-1",
        "lastUserOriginalSourceMessageId": "PUBLIC-msg-1",
        "lastUserOriginalSourceText": prompt,
        "assistantFollowsLatestUser": true,
        "userTurnId": "PUBLIC-turn-1",
        "turnsCount": 2,
        "lastAssistantMessageId": "PUBLIC-asst-1",
        "lastAssistantTurnId": "PUBLIC-aturn-1",
        "lastAssistantTurnIndex": 1,
        "report": null,
        "images": [],
        "files": [],
    });
    let payload_cb = observed_payload.clone();
    let url_cb = url.clone();
    let (browser, _task) = peer(Duration::from_secs(2), move |req| match req.method.as_str() {
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": target_id, "type": "page", "url": url_cb, "attached": true}
        })),
        "Runtime.evaluate" => {
            let expr = req.params["expression"].as_str().unwrap_or("");
            if expr.contains("alcuin-dom:temporary-chat") {
                Reply::value(json!({"state": true}))
            } else if expr.contains("alcuin-dom:submission") {
                Reply::value(json!(true))
            } else if expr.contains("alcuin-dom:copy-markdown") {
                Reply::value(json!({"ok": true, "text": answer_text}))
            } else {
                Reply::value(payload_cb.clone())
            }
        }
        _ => Reply::ok(),
    })
    .await;

    let options = json!({
        "prompt": prompt,
        "browserFollowUps": ["PUBLIC second turn"],
        "model": "gpt-6-pro",
        "mode": "browser",
    });
    let setup = ChatgptSetup::new(
        "127.0.0.1",
        target_id,
        options,
        browser,
        |store, id, receipt, cancel| {
            let cap0 = artifacts::capture(store, id, "turn-0.md", b"PUBLIC turn 0 answer", cancel)
                .unwrap();
            let cap1 =
                artifacts::capture(store, id, "turn-1.md", answer_text.as_bytes(), cancel).unwrap();
            let turn_sha = sha256(answer_text.as_bytes());
            let row0 = json!({
                "index": 0, "receipt": receipt, "assistantMessageId": "PUBLIC-asst-0",
                "assistantTurnId": "PUBLIC-aturn-0", "report": null,
                "sourceSha256": sha256(b"PUBLIC turn 0 answer"), "capture": cap0, "images": [],
            });
            let row1 = json!({
                "index": 1, "receipt": receipt, "assistantMessageId": "PUBLIC-asst-1",
                "assistantTurnId": "PUBLIC-aturn-1", "report": null,
                "sourceSha256": turn_sha, "capture": cap1, "images": [],
            });
            json!({
                "dispatch": {
                    "turnIndex": 1,
                    "turnCapture": cap1,
                    "history": [{
                        "userMessageId": receipt.message_id,
                        "assistantMessageId": "PUBLIC-asst-0",
                        "assistantTurnId": "PUBLIC-aturn-0",
                        "report": null,
                        "answerSha256": sha256(b"PUBLIC turn 0 answer"),
                        "capture": cap0,
                    }],
                },
                "browser": {
                    "runtime": {
                        "completedBrowserTurns": [row0, row1],
                    }
                }
            })
        },
    )
    .await;

    let saved = setup.store.require(&setup.id).unwrap();
    let selection = json!({
        "modelSelection": {"verified": true, "source": "chatgpt-model-picker", "requestedModel": "gpt-6", "resolvedLabel": "Latest"},
        "thinkingSelection": {"verified": true, "strictFailClosed": true, "source": "chatgpt-thinking-picker", "requestedLevel": "pro", "resolvedLabel": "Pro"},
        "effectiveModel": "gpt-6-pro",
    });
    let mut outcome = OutcomeWitness::capture(
        &saved,
        &setup.target,
        &setup.endpoint,
        &setup.receipt,
        &setup.committed.options_sha256,
        TargetAuthority::Created(Some(&setup.creator)),
    )
    .unwrap();

    // Extra trailing turn lets `verify_turn` succeed and fails `remember_turn`.
    setup
        .store
        .update(&setup.id, |current| {
            let mut browser = current["browser"].clone();
            browser["runtime"]["completedBrowserTurns"]
                .as_array_mut()
                .unwrap()
                .push(json!({"index": 2}));
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();
    assert_err_contains(
        run_capture(&setup, &mut outcome, &saved, &selection).await,
        "remember-turn-extra-trailing-turn",
        "Saved sequential answer changed before recovery",
    );
    setup
        .store
        .update(&setup.id, |current| {
            let mut browser = current["browser"].clone();
            browser["runtime"]["completedBrowserTurns"]
                .as_array_mut()
                .unwrap()
                .pop();
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();

    let (_cap, text) = run_capture(&setup, &mut outcome, &saved, &selection)
        .await
        .unwrap();
    assert!(text.contains(answer_text));
}

#[tokio::test]
async fn recover_child_capture_rejects_mismatched_owned_recovery_target() {
    let temp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let prompt = "PUBLIC child capture target mismatch";
    let mut prepared = prepare_parent(temp.path(), prompt, json!({}), &cancel).unwrap();
    let link = prepared.coordinator.reserve_first(&cancel).unwrap();
    let id = link.child_id.clone();
    start_owner(&prepared.store, &id, &prepared.identity).unwrap();
    let profile_dir = temp.path().join("profile");
    fs::create_dir_all(&profile_dir).unwrap();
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
    let target_id = "PUBLIC-target-cap-mismatch";
    let claim_id = Uuid::new_v4().to_string();
    let reservation_id = request(&prepared.store, &id).unwrap().reservation_id;
    let endpoint = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port: 9222,
        browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC".into(),
    };
    lease
        .update(&json!({
            "chromeTargetId": target_id,
            "chromeHost": endpoint.host,
            "chromePort": endpoint.port,
        }))
        .unwrap();
    let creation = TargetCreation::allocated(target_id);
    let journal = TargetJournal::open(&prepared.store).unwrap();
    let mut creator = journal
        .record_creation(
            &creation,
            &json!({"targetId": target_id, "claimId": claim_id, "host": endpoint.host, "port": endpoint.port}),
            &prepared.identity,
            Some(&id),
            None,
        )
        .unwrap();
    mark_dead_consultation(&prepared.store, &prepared.parent_id, &id, &mut creator);
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let owner = json!({"claimId": claim_id, "reservationId": reservation_id});
    let snapshot = json!({
        "owner": owner,
        "navigation": {"origin": "https://chatgpt.com", "conversationId": CONV_ID, "landingPath": null},
        "messageIds": [],
        "turnIds": [],
        "canonicalPrompt": prompt,
    });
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
            runtime.insert("submissionOwner".into(), owner.clone());
            runtime.insert("commitSnapshot".into(), snapshot.clone());
            runtime.insert(
                "modelSelection".into(),
                json!({"verified": true, "source": "chatgpt-model-picker", "requestedModel": "gpt-6", "resolvedLabel": "Latest"}),
            );
            runtime.insert(
                "thinkingSelection".into(),
                json!({"verified": true, "strictFailClosed": true, "source": "chatgpt-thinking-picker", "requestedLevel": "pro", "resolvedLabel": "Pro"}),
            );
            runtime.insert("effectiveModel".into(), json!("gpt-6-pro"));
            runtime.insert(
                "ownedRecoveryTarget".into(),
                json!({
                    "creator": creator,
                    "targetId": "PUBLIC-wrong-target",
                    "host": endpoint.host,
                    "port": endpoint.port,
                    "browserWSEndpoint": endpoint.browser_ws_endpoint,
                }),
            );
            Ok(Some(json!({
                "status": "running",
                "recoveryRequired": true,
                "dispatch": {
                    "state": "started",
                    "submissionOwner": owner,
                    "reservationId": reservation_id,
                    "promptSha256": sha256(prompt.as_bytes()),
                    "turnIndex": 0,
                },
                "browser": browser,
            })))
        })
        .unwrap();
    let url_cb = url.clone();
    let (browser, _task) = peer(limits.command, move |req| match req.method.as_str() {
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": target_id, "type": "page", "url": url_cb, "attached": true}
        })),
        "Runtime.evaluate" => {
            let expr = req.params["expression"].as_str().unwrap_or("");
            if expr.contains("alcuin-dom:temporary-chat") {
                Reply::value(json!({"state": true}))
            } else if expr.contains("alcuin-dom:recovery") {
                Reply::value(json!("submission"))
            } else if expr.contains("alcuin-dom:submission-receipt") {
                Reply::value(json!({
                    "submission": {"state": "none"},
                    "probe": {
                        "currentUrl": url_cb,
                        "workSelected": false,
                        "modeUnverified": false,
                        "invalid": false,
                        "turnIds": ["PUBLIC-turn-1"],
                        "messages": [{
                            "id": "PUBLIC-msg-1",
                            "turnId": "PUBLIC-turn-1",
                            "index": 0,
                            "matches": true,
                            "fingerprintText": prompt,
                        }],
                        "canonicalPrompt": prompt,
                    }
                }))
            } else {
                Reply::value(json!(true))
            }
        }
        _ => Reply::ok(),
    })
    .await;
    let res = recover_attached(
        &prepared.store,
        &prepared.parent_id,
        profile,
        browser,
        endpoint,
        &limits,
        &cancel,
    )
    .await;
    assert_err_contains(
        res,
        "child-capture-mismatched-owned-target",
        "Browser outcome has no exact saved recovery target",
    );
}
