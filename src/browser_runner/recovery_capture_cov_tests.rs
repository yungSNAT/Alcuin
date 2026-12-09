//! Coverage tests for `recovery_capture`: saved-turn verification and remember_turn errors.
use super::*;
use crate::browser_runner::cov_support_tests::{CONV_ID, ChatgptSetup, assert_err_contains};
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
