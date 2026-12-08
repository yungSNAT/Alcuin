//! Combined spaced-HOME offline dispatch-counting contract test covering:
//! definite-unsent, uncertain/recovered, expired recovery + authorised fallback,
//! attachment fallback refusal and reopen reuse.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn spaced_home() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("spaced home dir");
    fs::create_dir_all(&home).unwrap();
    (root, home)
}

fn chatgpt_expired(store: &SessionStore, id: &str, count: &Arc<AtomicUsize>) -> Result<Value> {
    count.fetch_add(1, Ordering::SeqCst);
    store.update(id, |meta| {
        let runtime = merge_object(
            &meta["browser"]["runtime"],
            &json!({"chromeTargetId":"PUBLIC-chatgpt-target","providerReadRecovery":{"version":1,
                "state":"expired","readOnly":true,"targetId":"PUBLIC-chatgpt-target"}}),
        );
        Ok(Some(json!({
            "dispatch":{"state":"uncertain","reservationId":"PUBLIC"},
            "browser":merge_object(&meta["browser"], &json!({"runtime":runtime}))
        })))
    })?;
    Err(
        anyhow::Error::new(crate::browser_provider::Failure::AnswerDeadline)
            .context("PUBLIC bounded original-target observation expired"),
    )
}

fn capture_answer(
    store: &SessionStore,
    id: &str,
    provider: &str,
    answer: &str,
    uncertain: bool,
) -> Result<Value> {
    let req = request(store, id)?;
    let identity = ProcessIdentity::current()?;
    let journal = TargetJournal::open(store)?;
    let claim_id = Uuid::new_v4().to_string();
    let creator = journal.record_creation(
        &crate::browser_disposition::TargetCreation::allocated("TARGET-SPACED"),
        &json!({"host":"127.0.0.1","port":9222,"targetId":"TARGET-SPACED","claimId":claim_id}),
        &identity,
        Some(id),
        None,
    )?;
    if uncertain {
        store.update(id, |_| {
            Ok(Some(json!({
                "dispatch":{"state":"uncertain","reservationId":req.reservation_id}
            })))
        })?;
    }
    let capture = artifacts::capture(
        store,
        id,
        "captured-answer.md",
        answer.as_bytes(),
        &CancellationToken::new(),
    )?;
    let (dispatch, runtime) = if provider == "gemini" {
        let (dispatch, _obs, mut runtime) = super::alternate_support_tests::gemini_evidence(
            &req,
            &identity,
            &claim_id,
            "acknowledged",
            answer,
            true,
        );
        runtime["capturedAnswer"] = json!(capture);
        runtime["ownedRecoveryTarget"] =
            json!({"targetId":"TARGET-SPACED","claimId":claim_id,"creator":creator});
        (dispatch, runtime)
    } else {
        let hash = crate::browser::prompt_fingerprint(&req.prompt, "PUBLIC-user");
        let observed = json!({
            "currentUrl": "https://chatgpt.com/c/consult-public",
            "conversationId": "consult-public",
            "lastUserMessageId": "PUBLIC-user",
            "lastUserOriginalSourceMessageId": "PUBLIC-user",
            "lastUserOriginalSourceText": req.prompt,
            "lastAssistantMessageId": "PUBLIC-assistant",
            "assistantFollowsLatestUser": true,
            "lastUserTurnIndex": 1,
            "lastAssistantTurnIndex": 2,
            "lastUserTurnId": "PUBLIC-t1",
            "lastAssistantTurnId": "PUBLIC-t2",
            "completionConfirmed": true,
            "stopExists": false,
            "strongThinkingActive": false,
            "text": answer,
        });
        let owner = crate::browser_commit::SubmissionOwner {
            claim_id: claim_id.clone(),
            reservation_id: req.reservation_id.clone(),
        };
        let dispatch = json!({
            "state": "acknowledged",
            "reservationId": req.reservation_id,
            "submissionOwner": owner,
            "promptSha256": req.prompt_sha256,
        });
        let runtime = json!({
            "provider": "chatgpt",
            "controllerPid": identity.pid,
            "controllerProcessStartedAtMs": identity.started_at_ms,
            "submissionOwner": owner,
            "userCommitReceipt": {"messageId": "PUBLIC-user"},
            "conversationId": "consult-public",
            "submittedPromptHash": hash,
            "submittedPromptHashFormat": "original-source-v1",
            "effectiveModel": "gpt-6-pro",
            "modelSelection": {
                "verified": true,
                "source": "chatgpt-model-picker",
                "requestedModel": "gpt-6",
                "resolvedLabel": "GPT-6"
            },
            "thinkingSelection": {
                "verified": true,
                "strictFailClosed": true,
                "source": "chatgpt-thinking-picker",
                "requestedLevel": "pro",
                "resolvedLabel": "Pro"
            },
            "acceptedObservation": observed,
            "capturedAnswer": capture,
            "ownedRecoveryTarget": {"targetId":"TARGET-SPACED","claimId":claim_id,"creator":creator},
        });
        (dispatch, runtime)
    };
    store.update(id, |current| {
        Ok(Some(json!({
            "dispatch": dispatch,
            "capturedAnswer": capture,
            "browser": merge_object(
                &current["browser"],
                &json!({"provider": provider, "capturedAnswer": capture, "runtime": runtime}),
            ),
        })))
    })?;
    store.require(id)
}

async fn run_spaced(
    home: &Path,
    input: Value,
    scripts: Vec<ScriptedAttempt>,
) -> (SessionStore, String, Result<Value>, usize) {
    let store = SessionStore::new(home.join(".oracle"));
    let environment = super::alternate_support_tests::fixture_env(home, &store);
    let mut request = json!({"prompt":"PUBLIC spaced-home dispatch","engine":"browser","model":"gpt-6-pro","notify":false});
    for (key, value) in input.as_object().unwrap() {
        request[key] = value.clone();
    }
    let resolved = crate::execution::resolve(
        &request,
        &json!({"browser":{"cookieSync":false,"manualLogin":true}}),
        &environment,
        home,
    )
    .unwrap();
    let id = prepare(&store, &resolved, home).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let identity = ProcessIdentity::current().unwrap();
    start_owner(&store, &id, &identity).unwrap();
    TEST_SCRIPTED_ATTEMPTS.with_borrow_mut(|queue| queue.extend(scripts));
    let outcome = run_native_consultation(
        &store,
        &id,
        &environment,
        &identity,
        &CancellationToken::new(),
        None,
        None,
    )
    .await;
    let left = TEST_SCRIPTED_ATTEMPTS.with_borrow_mut(|queue| queue.drain(..).count());
    (store, id, outcome, left)
}

#[tokio::test]
async fn spaced_home_offline_dispatch_counting_matrix() {
    let (_root, home) = spaced_home();
    let never = |_: &SessionStore, id: &str| -> Result<Value> {
        panic!("unexpected dispatch for attempt {id}")
    };

    // 1. Definite-unsent: ChatGPT fails before Send; fallback must not run.
    let unsent_count = Arc::new(AtomicUsize::new(0));
    let c1 = Arc::clone(&unsent_count);
    let (store, id, outcome, left) = run_spaced(
        &home,
        json!({"browserFallback":"gemini"}),
        vec![
            Box::new(move |_: &SessionStore, _: &str| {
                c1.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("PUBLIC refused before Send")
            }),
            Box::new(never),
        ],
    )
    .await;
    assert!(outcome.is_err());
    assert_eq!(unsent_count.load(Ordering::SeqCst), 1);
    assert_eq!(left, 1, "fallback ran on definite-unsent failure");
    assert!(store.require(&id).unwrap()["browser"]["consultation"]["switch"].is_null());

    // 2. Uncertain/recovered: ChatGPT records uncertain dispatch then recovers answer without fallback.
    let rec_count = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&rec_count);
    let (store, id, outcome, left) = run_spaced(
        &home,
        json!({"browserFallback":"gemini"}),
        vec![
            Box::new(move |s: &SessionStore, child: &str| {
                c2.fetch_add(1, Ordering::SeqCst);
                capture_answer(s, child, "chatgpt", "PUBLIC recovered answer", true)
            }),
            Box::new(never),
        ],
    )
    .await;
    let recovered = outcome.unwrap();
    assert_eq!(rec_count.load(Ordering::SeqCst), 1);
    assert_eq!(left, 1, "fallback ran after ChatGPT recovered");
    assert_eq!(recovered["status"], "completed");
    assert_eq!(
        String::from_utf8(captured(&store, &id).unwrap()).unwrap(),
        "PUBLIC recovered answer"
    );

    // 3. Expired recovery + authorised fallback: switches once to Gemini and adopts its answer.
    let fb_count = Arc::new(AtomicUsize::new(0));
    let c3a = Arc::clone(&fb_count);
    let c3b = Arc::clone(&fb_count);
    let (store, id, outcome, left) = run_spaced(
        &home,
        json!({"browserFallback":"gemini"}),
        vec![
            Box::new(move |s: &SessionStore, child: &str| chatgpt_expired(s, child, &c3a)),
            Box::new(move |s: &SessionStore, child: &str| {
                c3b.fetch_add(1, Ordering::SeqCst);
                capture_answer(s, child, "gemini", "PUBLIC fallback answer", false)
            }),
            Box::new(never),
        ],
    )
    .await;
    let completed = outcome.unwrap();
    assert_eq!(fb_count.load(Ordering::SeqCst), 2);
    assert_eq!(left, 1, "third attempt ran after authorised fallback");
    assert_eq!(completed["status"], "completed");
    assert_eq!(
        store.require(&id).unwrap()["browser"]["consultation"]["switch"]["to"],
        "gemini"
    );
    assert_eq!(
        String::from_utf8(captured(&store, &id).unwrap()).unwrap(),
        "PUBLIC fallback answer"
    );

    // 4. Attachment fallback refusal: spaced-path file attachment blocks switching to fallback.
    let attached = home.join("spaced input.txt");
    fs::write(&attached, "PUBLIC attachment body").unwrap();
    let att_count = Arc::new(AtomicUsize::new(0));
    let c4 = Arc::clone(&att_count);
    let (store_att, id_att, outcome_att, left_att) = run_spaced(
        &home,
        json!({"browserFallback":"gemini","files":[attached.to_string_lossy().as_ref()]}),
        vec![
            Box::new(move |s: &SessionStore, child: &str| chatgpt_expired(s, child, &c4)),
            Box::new(never),
        ],
    )
    .await;
    assert!(outcome_att.is_err());
    assert_eq!(att_count.load(Ordering::SeqCst), 1);
    assert_eq!(left_att, 1, "fallback ran despite file attachment");
    assert!(store_att.require(&id_att).unwrap()["browser"]["consultation"]["switch"].is_null());

    // 5. Reopen reuse: re-invoking the completed spaced-HOME consultation refuses replay
    // and dispatches nothing new whilst preserving the completed captured answer.
    let reopen_env = super::alternate_support_tests::fixture_env(&home, &store);
    let identity = ProcessIdentity::current().unwrap();
    TEST_SCRIPTED_ATTEMPTS.with_borrow_mut(|queue| queue.push_back(Box::new(never)));
    let reused = run_native_consultation(
        &store,
        &id,
        &reopen_env,
        &identity,
        &CancellationToken::new(),
        None,
        None,
    )
    .await;
    let reopen_left = TEST_SCRIPTED_ATTEMPTS.with_borrow_mut(|queue| queue.drain(..).count());
    assert_eq!(reopen_left, 1, "reopen dispatched a duplicate attempt");
    let replay_err = reused.expect_err("completed consultation must refuse replay");
    assert!(
        format!("{replay_err:#}").contains("refusing replay"),
        "{replay_err:#}"
    );
    assert_eq!(store.require(&id).unwrap()["status"], "completed");
    assert_eq!(
        String::from_utf8(captured(&store, &id).unwrap()).unwrap(),
        "PUBLIC fallback answer"
    );
}
