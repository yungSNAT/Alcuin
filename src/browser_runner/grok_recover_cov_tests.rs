//! Coverage tests for `grok::recover`: Fast mode, unsealed capture and invalid witness paths.
use super::*;
use crate::browser_runner::cov_support_tests::{
    GrokSetup, assert_err_contains, grok_receipt, mark_dead_consultation,
};
use crate::cdp::fake::{Reply, peer};
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test]
async fn grok_recover_covers_fast_mode_unsealed_capture_and_invalid_witness() {
    let prompt = "PUBLIC grok recover prompt";
    let answer = "PUBLIC grok recovered answer";
    for mode_case in [
        "missing-lease",
        "invalid-saved",
        "unsealed-saved",
        "renderer-acked",
        "invalid-witness",
    ] {
        let target_id = "PUBLIC-target-grok-rec";
        let mut setup = GrokSetup::new(prompt, target_id).await;
        let id = setup.id.clone();
        setup
            .lease
            .update(&json!({"chromeTargetId": target_id, "chromeHost": "127.0.0.1", "chromePort": 9222}))
            .unwrap();
        let reservation_id = request(&setup.prepared.store, &id).unwrap().reservation_id;
        let dispatch_id = Uuid::new_v4().to_string();
        let owner = json!({"claimId": setup.claim_id, "reservationId": reservation_id});
        let prompt_sha = sha256(prompt.as_bytes());
        let receipt = grok_receipt(&owner, &dispatch_id, &prompt_sha, "completed");
        let valid_obs = json!({
            "state": "completed", "provider": "grok", "kind": "grok-private-answer",
            "privateChat": true, "mode": "Fast", "text": answer, "userText": prompt,
            "wireReceipt": receipt, "userMessageId": receipt["userMessageId"],
            "assistantMessageId": receipt["assistantMessageId"], "completionConfirmed": true,
            "stopExists": false, "strongThinkingActive": false,
            "providerText": answer, "images": [], "files": [],
        });
        let (dispatch_state, saved_capture, saved_obs, saved_receipt) = match mode_case {
            "invalid-saved" => (
                "acknowledged",
                json!({"sha256": "bad"}),
                json!({}),
                receipt.clone(),
            ),
            "unsealed-saved" => {
                let cap = artifacts::capture(
                    &setup.prepared.store,
                    &id,
                    "answer.md",
                    answer.as_bytes(),
                    &setup.cancel,
                )
                .unwrap();
                (
                    "acknowledged",
                    json!(cap),
                    valid_obs.clone(),
                    receipt.clone(),
                )
            }
            _ => ("started", Value::Null, Value::Null, Value::Null),
        };
        setup
            .prepared
            .store
            .update(&id, |current| {
                let mut browser = current["browser"].clone();
                browser["provider"] = json!("grok");
                if mode_case == "unsealed-saved" {
                    browser["capturedAnswer"] = saved_capture.clone();
                }
                let runtime = browser["runtime"].as_object_mut().unwrap();
                runtime.insert("provider".into(), json!("grok"));
                runtime.insert("chromeTargetId".into(), json!(target_id));
                runtime.insert("chromeHost".into(), json!(setup.endpoint.host));
                runtime.insert("chromePort".into(), json!(setup.endpoint.port));
                runtime.insert(
                    "browserWSEndpoint".into(),
                    json!(setup.endpoint.browser_ws_endpoint),
                );
                runtime.insert("profileDir".into(), json!(setup.profile_dir));
                runtime.insert(
                    "tabLeaseId".into(),
                    json!(if mode_case == "missing-lease" {
                        "PUBLIC-missing-lease"
                    } else {
                        setup.lease.id()
                    }),
                );
                runtime.insert("ownedRecoveryTarget".into(), json!({"creator": setup.creator, "claimId": setup.claim_id, "targetId": target_id}));
                runtime.insert("submissionOwner".into(), owner.clone());
                runtime.insert(
                    "modelSelection".into(),
                    json!({"verified": true, "source": "grok-mode-picker", "selectedMode": "Fast", "resolvedLabel": "Grok Fast"}),
                );
                runtime.insert("thinkingSelection".into(), Value::Null);
                runtime.insert("submittedPromptHash".into(), json!(prompt_sha));
                runtime.insert("submittedPromptHashFormat".into(), json!("grok-request-v1"));
                runtime.insert("effectiveModel".into(), json!("grok-web-fast"));
                runtime.insert("grokCommitReceipt".into(), saved_receipt.clone());
                if !saved_capture.is_null() {
                    runtime.insert("answerSourceCapture".into(), saved_capture.clone());
                    runtime.insert("acceptedObservation".into(), saved_obs.clone());
                    if mode_case == "unsealed-saved" {
                        runtime.insert("capturedAnswer".into(), saved_capture.clone());
                    }
                }
                let mut patch = json!({
                    "browser": browser,
                    "dispatch": {
                        "state": dispatch_state,
                        "reservationId": reservation_id,
                        "submissionOwner": owner,
                        "promptSha256": prompt_sha,
                        "providerDispatchId": dispatch_id,
                    }
                });
                if mode_case == "unsealed-saved" {
                    patch["capturedAnswer"] = saved_capture.clone();
                }
                Ok(Some(patch))
            })
            .unwrap();
        let receipt_cb = receipt.clone();
        let fault_fired = Arc::new(AtomicBool::new(false));
        let fault_cb = fault_fired.clone();
        let (browser, _task) = peer(setup.limits.command, move |req| match req.method.as_str() {
            "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
            "Target.getTargetInfo" => Reply::Result(json!({
                "targetInfo": {"targetId": target_id, "type": "page", "url": "https://grok.com/", "attached": true}
            })),
            "Runtime.evaluate" => {
                let expr = req.params["expression"].as_str().unwrap_or("");
                let arg = req.arg();
                if expr.contains("oracle:target-claim") && expr.contains("__oracleGrokWitness") {
                    match mode_case {
                        "unsealed-saved" | "renderer-acked" => Reply::value(json!({
                            "dispatch": "acknowledged",
                            "commitReceipt": receipt_cb,
                        })),
                        _ => Reply::value(json!({
                            "dispatch": "started",
                            "commitReceipt": null,
                        })),
                    }
                } else if expr.contains("alcuin-dom:submission") {
                    Reply::value(json!(true))
                } else if expr.contains("witness.stop()") {
                    if mode_case == "unsealed-saved" {
                        fault_cb.store(true, Ordering::SeqCst);
                        Reply::Error("PUBLIC-seal-failed".into())
                    } else {
                        Reply::value(json!(true))
                    }
                } else if expr.contains("witness.read()") {
                    if mode_case == "invalid-witness" || mode_case == "renderer-acked" {
                        fault_cb.store(true, Ordering::SeqCst);
                    }
                    Reply::value(json!({"state": "invalid"}))
                } else if expr.contains("alcuin-dom:grok-private")
                    || arg.is_null()
                    || arg == json!({})
                {
                    Reply::value(json!(true))
                } else {
                    if mode_case == "renderer-acked" {
                        fault_cb.store(true, Ordering::SeqCst);
                    }
                    Reply::Error("PUBLIC-stop-recovery".into())
                }
            }
            _ => Reply::ok(),
        })
        .await;
        mark_dead_consultation(
            &setup.prepared.store,
            &setup.prepared.parent_id,
            &id,
            &mut setup.creator,
        );
        setup
            .prepared
            .store
            .update(&id, |current| {
                let mut browser = current["browser"].clone();
                browser["runtime"]["ownedRecoveryTarget"]["creator"] = setup.creator.clone();
                Ok(Some(json!({"browser": browser})))
            })
            .unwrap();
        let res = recover_attached(
            &setup.prepared.store,
            &setup.prepared.parent_id,
            setup.profile,
            browser,
            setup.endpoint,
            &setup.limits,
            &setup.cancel,
        )
        .await;
        match mode_case {
            "unsealed-saved" => {
                assert!(
                    fault_fired.load(Ordering::SeqCst),
                    "unsealed-saved sealing-failure callback did not fire"
                );
                assert_err_contains(
                    res,
                    mode_case,
                    "Selected child target absence remains unconfirmed",
                );
                let parent_saved = setup
                    .prepared
                    .store
                    .require(&setup.prepared.parent_id)
                    .unwrap();
                assert_eq!(
                    parent_saved["status"], "completed",
                    "unsealed-saved persisted parent status"
                );
                assert_eq!(
                    parent_saved["capturedAnswer"]["sha256"],
                    sha256(answer.as_bytes()),
                    "unsealed-saved persisted parent capture sha256"
                );
            }
            "missing-lease" => assert_err_contains(res, mode_case, "lease"),
            "invalid-saved" => assert_err_contains(res, mode_case, "Grok"),
            "renderer-acked" => {
                assert!(
                    fault_fired.load(Ordering::SeqCst),
                    "renderer-acked fault callback did not fire"
                );
                assert_err_contains(res, mode_case, "Grok completion witness is invalid");
                let child_saved = setup.prepared.store.require(&id).unwrap();
                assert_eq!(
                    child_saved["dispatch"]["state"], "acknowledged",
                    "renderer-acked should persist acknowledged dispatch"
                );
            }
            "invalid-witness" => {
                assert!(
                    fault_fired.load(Ordering::SeqCst),
                    "invalid-witness fault callback did not fire"
                );
                assert_err_contains(
                    res,
                    mode_case,
                    "Original Grok submission identity is invalid",
                );
            }
            _ => unreachable!(),
        }
    }
}
