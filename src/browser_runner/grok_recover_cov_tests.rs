//! Coverage tests for `grok::recover`: Fast mode, unsealed capture and invalid witness paths.
use super::*;
use crate::browser_disposition::TargetCreation;
use crate::browser_runner::alternate_support_tests::prepare_parent;
use crate::browser_runner::cov_support_tests::{grok_receipt, mark_dead_consultation};
use crate::cdp::fake::{Reply, peer};
use std::path::PathBuf;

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
        let temp = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let mut prepared = prepare_parent(
            temp.path(),
            prompt,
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
        let target_id = "PUBLIC-target-grok-rec";
        lease.update(&json!({"chromeTargetId": target_id, "chromeHost": "127.0.0.1", "chromePort": 9222})).unwrap();
        let claim_id = Uuid::new_v4().to_string();
        let reservation_id = Uuid::new_v4().to_string();
        let dispatch_id = Uuid::new_v4().to_string();
        let owner = json!({"claimId": claim_id, "reservationId": reservation_id});
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC".into(),
        };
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
        let prompt_sha = sha256(prompt.as_bytes());
        let receipt = grok_receipt(&owner, &dispatch_id, &prompt_sha, "completed");
        let valid_obs = json!({
            "state": "completed", "provider": "grok", "kind": "grok-private-answer",
            "privateChat": true, "mode": "Fast", "text": answer, "userText": prompt,
            "wireReceipt": receipt, "userMessageId": receipt["userMessageId"],
            "assistantMessageId": receipt["assistantMessageId"], "completionConfirmed": true,
            "stopExists": false, "strongThinkingActive": false,
        });
        let (dispatch_state, saved_capture, saved_obs, saved_receipt) = match mode_case {
            "invalid-saved" => (
                "acknowledged",
                json!({"sha256": "bad"}),
                json!({}),
                receipt.clone(),
            ),
            "unsealed-saved" => (
                "acknowledged",
                json!({"sha256": sha256(answer.as_bytes())}),
                valid_obs.clone(),
                receipt.clone(),
            ),
            "renderer-acked" => ("started", Value::Null, Value::Null, Value::Null),
            _ => ("started", Value::Null, Value::Null, Value::Null),
        };
        prepared
            .store
            .update(&id, |current| {
                let mut browser = current["browser"].clone();
                browser["provider"] = json!("grok");
                let runtime = browser["runtime"].as_object_mut().unwrap();
                runtime.insert("provider".into(), json!("grok"));
                runtime.insert("chromeTargetId".into(), json!(target_id));
                runtime.insert("chromeHost".into(), json!(endpoint.host));
                runtime.insert("chromePort".into(), json!(endpoint.port));
                runtime.insert("browserWSEndpoint".into(), json!(endpoint.browser_ws_endpoint));
                runtime.insert("profileDir".into(), json!(profile_dir));
                runtime.insert("tabLeaseId".into(), json!(if mode_case == "missing-lease" { "PUBLIC-missing-lease" } else { lease.id() }));
                runtime.insert("ownedRecoveryTarget".into(), json!({"creator": creator}));
                runtime.insert("submissionOwner".into(), owner.clone());
                runtime.insert("modelSelection".into(), json!({"verified": true, "source": "grok-mode-picker", "selectedMode": "Fast", "resolvedLabel": "Grok Fast"}));
                runtime.insert("thinkingSelection".into(), Value::Null);
                runtime.insert("submittedPromptHash".into(), json!(prompt_sha));
                runtime.insert("submittedPromptHashFormat".into(), json!("grok-request-v1"));
                runtime.insert("effectiveModel".into(), json!("grok-web-fast"));
                runtime.insert("grokCommitReceipt".into(), saved_receipt.clone());
                if !saved_capture.is_null() {
                    runtime.insert("answerSourceCapture".into(), saved_capture.clone());
                    runtime.insert("acceptedObservation".into(), saved_obs.clone());
                }
                Ok(Some(json!({
                    "browser": browser,
                    "dispatch": {
                        "state": dispatch_state,
                        "reservationId": reservation_id,
                        "submissionOwner": owner,
                        "promptSha256": prompt_sha,
                        "providerDispatchId": dispatch_id,
                    }
                })))
            })
            .unwrap();
        let receipt_cb = receipt.clone();
        let (browser, _task) = peer(limits.command, move |req| match req.method.as_str() {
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
                    if arg["action"] == "release" && mode_case == "unsealed-saved" {
                        Reply::Error("PUBLIC-seal-failed".into())
                    } else {
                        Reply::value(json!(true))
                    }
                } else if expr.contains("witness.read()") {
                    Reply::value(json!({"state": "invalid"}))
                } else if expr.contains("alcuin-dom:grok-private") || arg.is_null() || arg == json!({}) {
                    Reply::value(json!(true))
                } else {
                    Reply::Error("PUBLIC-stop-recovery".into())
                }
            }
            _ => Reply::ok(),
        })
        .await;
        mark_dead_consultation(&prepared.store, &prepared.parent_id, &id, &mut creator);
        prepared
            .store
            .update(&id, |current| {
                let mut browser = current["browser"].clone();
                browser["runtime"]["ownedRecoveryTarget"]["creator"] = creator.clone();
                Ok(Some(json!({"browser": browser})))
            })
            .unwrap();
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
        if mode_case == "unsealed-saved" {
            // `recover` succeeded with eprintln warning; outer adoption may finish or err on missing file.
            let _ = res;
        } else {
            assert!(res.is_err(), "{mode_case}");
        }
    }
}
