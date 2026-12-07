use super::*;
use crate::{
    browser_chrome::AttachmentEndpoint,
    browser_harvest::HarvestIntegrity,
    cdp::fake::{self, Reply},
    storage,
};

/// A legacy owned session whose creator and endpoint name the fake browser.
fn fixture(
    port: u16,
    endpoint: String,
) -> (
    tempfile::TempDir,
    SessionStore,
    String,
    HarvestSnapshot,
    Value,
) {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join("PUBLIC-store"));
    let metadata = store
        .create(
            json!({"prompt":"PUBLIC source","model":"gpt-6-pro"}),
            home.path(),
            None,
        )
        .unwrap();
    let id = metadata["id"].as_str().unwrap().to_owned();
    let endpoint = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port,
        browser_ws_endpoint: endpoint,
    };
    let owned = json!({"host":endpoint.host,"port":endpoint.port,"browserWSEndpoint":endpoint.browser_ws_endpoint,"targetId":"PUBLIC-owned","claimId":Uuid::new_v4().to_string(),"conversationId":"public-conversation"});
    let creator = json!({"version":1,"kind":"created","allocationId":Uuid::new_v4().to_string(),"target":owned,"sessionId":id,"controllerPid":u32::MAX,"controllerStartedAtMs":1.0,"createdAt":sessions::timestamp()});
    // Opening the journal creates its private directory before the record is planted.
    TargetJournal::open(&store).unwrap();
    storage::atomic_json(&store.home().join("target-dispositions").join(format!("{}.json",creator["allocationId"].as_str().unwrap())),&json!({"version":1,"creator":creator,"disposition":{"version":1,"allocationId":creator["allocationId"],"target":creator["target"],"decision":"retained","absence":"unknown","reason":"commit-missing","checkedAt":sessions::timestamp()}})).unwrap();
    let mut recorded = owned;
    recorded["creator"] = creator.clone();
    store.update(&id,|_|Ok(Some(json!({"mode":"browser","browser":{"config":{"keepBrowser":true},"runtime":{"chromeHost":endpoint.host,"chromePort":endpoint.port,"chromeBrowserWSEndpoint":endpoint.browser_ws_endpoint,"chromeTargetId":"PUBLIC-owned","controllerPid":u32::MAX,"controllerProcessStartedAtMs":1.0,"tabUrl":"https://chatgpt.com/c/public-conversation","conversationId":"public-conversation","submittedPromptHash":browser::prompt_fingerprint("PUBLIC source","PUBLIC-user"),"ownedRecoveryTarget":recorded}}})))).unwrap();
    let tab = json!({"host":endpoint.host,"port":endpoint.port,"targetId":"PUBLIC-owned","url":"https://chatgpt.com/c/public-conversation","conversationId":"public-conversation","state":"completed","authenticated":true,"completionConfirmed":true,"stopExists":false,"assistantFollowsLatestUser":true,"lastUserMessageId":"PUBLIC-user","lastUserTextRaw":"PUBLIC source","lastUserContentText":"PUBLIC source","lastAssistantMessageId":"PUBLIC-assistant","lastAssistantText":"PUBLIC answer","lastAssistantMarkdown":"**PUBLIC answer**"});
    let integrity = HarvestIntegrity {
        status: "matched".into(),
        observed_conversation_id: Some("public-conversation".into()),
        captured: vec![],
        unverified_sources: vec![],
        explicit_target: false,
        previous_harvest_conversation_id: None,
    };
    (
        home,
        store,
        id,
        HarvestSnapshot {
            endpoint,
            tab,
            integrity,
            cleanup_error: None,
        },
        creator,
    )
}

async fn complete(
    home: &tempfile::TempDir,
    store: &SessionStore,
    id: &str,
    snapshot: &HarvestSnapshot,
) -> HistoricalCompletion {
    crate::browser_chrome::TEST_STARTUP_LOCK
        .scope(
            home.path().join("PUBLIC-startup.lock"),
            complete_owned(store, id, snapshot, &CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_legacy_creator_completion_retires_its_absent_target_through_the_journal() {
    let fake = fake::browser(json!([]), |request| match request.method.as_str() {
        "Target.getTargets" => {
            Reply::Result(json!({"targetInfos":[{"targetId":"PUBLIC-user-tab","type":"page"}]}))
        }
        method => panic!("unexpected browser method {method}"),
    })
    .await;
    let (home, store, id, snapshot, creator) = fixture(fake.port, fake.browser_ws());
    let completion = complete(&home, &store, &id, &snapshot).await;
    assert_eq!(completion.session["status"], "completed");
    assert!(
        completion.cleanup_error.is_none(),
        "{:?}",
        completion.cleanup_error
    );
    let disposition = completion.disposition.unwrap();
    assert_eq!(disposition["decision"], "retired");
    assert_eq!(disposition["absence"], "confirmed-absent");
    assert_eq!(disposition["reason"], "already-absent");
    let record = TargetJournal::open(&store)
        .unwrap()
        .read(&creator["allocationId"])
        .unwrap();
    assert_eq!(record["disposition"], disposition);
    assert_eq!(fake.methods(), ["Target.getTargets"]);
}

#[tokio::test]
async fn a_legacy_creator_completion_keeps_the_answer_when_target_inventory_fails() {
    let fake = fake::browser(json!([]), |request| match request.method.as_str() {
        "Target.getTargets" => Reply::Error("PUBLIC inventory refused".into()),
        method => panic!("unexpected browser method {method}"),
    })
    .await;
    let (home, store, id, snapshot, creator) = fixture(fake.port, fake.browser_ws());
    let completion = complete(&home, &store, &id, &snapshot).await;
    assert_eq!(completion.session["status"], "completed");
    assert_eq!(store.stored_for_update(&id).unwrap()["status"], "completed");
    let cleanup = completion.cleanup_error.unwrap();
    assert!(
        cleanup.starts_with("Owned browser tab cleanup remains pending: "),
        "{cleanup}"
    );
    let disposition = completion.disposition.unwrap();
    assert_eq!(disposition["decision"], "retained");
    assert_eq!(disposition["absence"], "unknown");
    assert_eq!(
        TargetJournal::open(&store)
            .unwrap()
            .read(&creator["allocationId"])
            .unwrap()["disposition"],
        disposition
    );
}

#[tokio::test]
async fn a_creatorless_settlement_failure_is_reported_after_the_tab_is_retired() {
    use std::sync::{Arc, Mutex};
    // The fake browser learns the output path only after the session exists.
    let output = Arc::new(Mutex::new(None::<std::path::PathBuf>));
    let peer_output = Arc::clone(&output);
    let mut closed = false;
    let fake = fake::browser(json!([]), move |request| match request.method.as_str() {
        "Target.getTargets" => {
            let mut targets = vec![json!({"targetId":"PUBLIC-user-tab","type":"page"})];
            if !closed {
                targets.push(json!({"targetId":"PUBLIC-owned","type":"page"}));
            }
            Reply::Result(json!({"targetInfos":targets}))
        }
        "Target.attachToTarget" => Reply::Result(json!({"sessionId":"PUBLIC-cdp-session"})),
        "Runtime.evaluate" => match request.dom() {
            Some("claimed-mark" | "claimed-inspect") => Reply::value(json!(true)),
            _ => panic!("unexpected retirement operation"),
        },
        "Target.closeTarget" => {
            // The saved output disappears after the tab was closed.
            let path = peer_output.lock().unwrap().clone().unwrap();
            std::fs::remove_file(path).unwrap();
            closed = true;
            Reply::Result(json!({"success":true}))
        }
        method => panic!("unexpected browser method {method}"),
    })
    .await;
    let (home, store, id, snapshot, _) = fixture(fake.port, fake.browser_ws());
    let path = home.path().join("PUBLIC answer.md");
    *output.lock().unwrap() = Some(path.clone());
    store
        .update(&id, |current| {
            let mut browser = current["browser"].clone();
            let target = browser["runtime"]["ownedRecoveryTarget"]
                .as_object_mut()
                .unwrap();
            target.remove("creator");
            target.remove("conversationId");
            let options =
                sessions::merge_object(&current["options"], &json!({"writeOutputPath":path}));
            Ok(Some(json!({"browser":browser,"options":options})))
        })
        .unwrap();
    let completion = complete(&home, &store, &id, &snapshot).await;
    assert!(!path.exists());
    let disposition = completion.disposition.unwrap();
    assert_eq!(disposition["decision"], "retired");
    assert_eq!(disposition["reason"], "exact-target-absent");
    assert!(completion.cleanup_error.is_some());
    assert_eq!(completion.session["status"], "completed");
    assert_ne!(
        completion.session["browser"]["runtime"]["targetDispositionPending"],
        false
    );
    assert_eq!(
        fake.methods(),
        [
            "Target.getTargets",
            "Target.attachToTarget",
            "Runtime.evaluate",
            "Runtime.evaluate",
            "Target.closeTarget",
            "Target.getTargets",
        ]
    );
}

const UNREACHABLE_ENDPOINT: &str = "ws://127.0.0.1:1/devtools/browser/PUBLIC-historical";

#[tokio::test]
async fn an_unreadable_target_index_refuses_completion_before_any_write() {
    let (home, store, id, snapshot, _) = fixture(1, UNREACHABLE_ENDPOINT.into());
    let covered = store.home().join("sessions-target-index").join("covered");
    if covered.exists() {
        std::fs::remove_dir_all(&covered).unwrap();
    }
    std::fs::create_dir_all(covered.parent().unwrap()).unwrap();
    std::fs::write(&covered, b"PUBLIC not a directory").unwrap();
    let saved = store.stored_for_update(&id).unwrap();
    assert!(
        crate::browser_chrome::TEST_STARTUP_LOCK
            .scope(
                home.path().join("PUBLIC-startup.lock"),
                complete_owned(&store, &id, &snapshot, &CancellationToken::new()),
            )
            .await
            .is_err()
    );
    assert_eq!(store.stored_for_update(&id).unwrap(), saved);
}

#[tokio::test]
async fn native_completion_refuses_a_recorded_admission_directory_that_is_gone() {
    let (home, store, id, snapshot, _) = fixture(1, UNREACHABLE_ENDPOINT.into());
    let missing = home.path().join("PUBLIC-missing-profile");
    let identity = ProcessIdentity::current().unwrap();
    let saved = store
        .update(&id, |current| {
            let runtime = sessions::merge_object(
                &current["browser"]["runtime"],
                &json!({"profileDir": missing}),
            );
            Ok(Some(json!({
                "lifecycle": sessions::merge_object(&current["lifecycle"], &json!({"processIdentity": identity})),
                "browser": sessions::merge_object(&current["browser"], &json!({"runtime": runtime})),
            })))
        })
        .unwrap();
    let Err(error) = complete_owned(&store, &id, &snapshot, &CancellationToken::new()).await else {
        panic!("native completion accepted a missing admission directory");
    };
    assert!(
        error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound),
        "{error:#}"
    );
    assert_eq!(store.stored_for_update(&id).unwrap(), saved);
}
