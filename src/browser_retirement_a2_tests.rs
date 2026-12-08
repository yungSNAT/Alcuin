use super::*;

fn save(store: &SessionStore, meta: Value) {
    store.ensure_storage().unwrap();
    let dir = store.directory(meta["id"].as_str().unwrap()).unwrap();
    crate::storage::private_dir(&dir).unwrap();
    crate::storage::atomic_json(&dir.join("meta.json"), &meta).unwrap();
}

#[test]
fn live_identity_drops_assistant_content_and_keeps_other_values_whole() {
    assert_eq!(
        live_identity(
            &json!({"text":"PUBLIC","html":"<p>PUBLIC</p>","images":[],"files":[],
            "withheld":0,"unloaded":0,"lastAssistantMessageId":"PUBLIC-message"})
        ),
        json!({"lastAssistantMessageId":"PUBLIC-message"})
    );
    assert_eq!(live_identity(&json!("PUBLIC")), json!("PUBLIC"));
    assert_eq!(live_identity(&Value::Null), Value::Null);
}

#[test]
fn research_retirement_owner_follows_the_native_marker() {
    let record = json!({"creator":{"target":{"claimId":"PUBLIC-claim"}},"nativeOwnerIdentity":{}});
    let session = json!({"browser":{"runtime":{"submissionOwner":{"claimId":"PUBLIC-native"},
        "userCommitReceipt":{"id":"PUBLIC-receipt"}}}});
    assert_eq!(
        research_retirement_config(&record, &session, None),
        json!({"disposition":true,"owner":{"claimId":"PUBLIC-claim"},
            "receipt":{"id":"PUBLIC-receipt"},"retirementId":null})
    );
    assert_eq!(
        research_retirement_config(&record, &session, Some("PUBLIC-marker")),
        json!({"disposition":false,"owner":{"claimId":"PUBLIC-native"},
            "receipt":{"id":"PUBLIC-receipt"},"retirementId":"PUBLIC-marker"})
    );
    // A marker without a native owner keeps the creator's claim.
    let unmarked = json!({"creator":{"target":{"claimId":"PUBLIC-claim"}}});
    assert_eq!(
        research_retirement_config(&unmarked, &session, Some("PUBLIC-marker"))["owner"],
        json!({"claimId":"PUBLIC-claim"})
    );
}

#[test]
fn a_failed_child_attempt_without_a_parent_is_not_closed() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    save(
        &store,
        json!({"id":"public-orphan","status":"error","createdAt":"2026-12-01T00:00:00.000Z",
            "options":{},"browser":{"attempt":{"provider":"chatgpt"}}}),
    );
    save(
        &store,
        json!({"id":"public-parent","status":"error","createdAt":"2026-12-01T00:00:00.000Z","options":{}}),
    );
    save(
        &store,
        json!({"id":"public-child","status":"error","createdAt":"2026-12-01T00:00:00.000Z",
            "options":{},"browser":{"attempt":{"provider":"chatgpt","parentId":"public-parent"}}}),
    );
    let record = |id: &str| json!({"creator":{"sessionId":id}});
    assert!(!failed_owner(&store, &record("public-orphan"), None).unwrap());
    // The same failed attempt under a failed parent is closed.
    assert!(failed_owner(&store, &record("public-child"), None).unwrap());
}

#[test]
fn a_target_without_an_id_checks_every_session_controller() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    let current = ProcessIdentity::current().unwrap();
    save(
        &store,
        json!({"id":"public-owner","status":"running","createdAt":"2026-12-01T00:00:00.000Z",
            "options":{},"lifecycle":{"workerPid":current.pid,"workerProcessStartedAtMs":current.started_at_ms},
            "browser":{"runtime":{}}}),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    // No target ID or port, so the session's runtime, which names neither, matches it.
    let error = require_target_controllers(
        &store,
        None,
        &json!({"host":"127.0.0.1"}),
        None,
        deadline,
        false,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Another live or unknown session controller owns this target"
    );
    // A port the session does not name rules it out.
    require_target_controllers(
        &store,
        None,
        &json!({"host":"127.0.0.1","port":9333}),
        None,
        deadline,
        false,
    )
    .unwrap();
}

#[test]
fn a_consultation_skips_an_unreadable_attempt_and_keeps_the_next_childs_record() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    let journal = TargetJournal::open(&store).unwrap();
    let creation = crate::browser_disposition::TargetCreation::allocated("PUBLIC-target");
    let creator = journal
        .record_creation(
            &creation,
            &json!({"host":"127.0.0.1","port":9222,"targetId":"PUBLIC-target",
                "claimId":Uuid::new_v4().to_string()}),
            &ProcessIdentity::current().unwrap(),
            Some("public-child"),
            None,
        )
        .unwrap();
    // The first attempt names no valid session directory, so it cannot be read.
    save(
        &store,
        json!({"id":"public-consultation","status":"error","createdAt":"2026-12-01T00:00:00.000Z",
            "options":{},"browser":{"consultation":{"attempts":[
                {"childId":"../PUBLIC-escape"},{"childId":"public-child"}]}}}),
    );
    save(
        &store,
        json!({"id":"public-child","status":"error","createdAt":"2026-12-01T00:00:00.000Z",
            "options":{},"browser":{"runtime":{"ownedRecoveryTarget":{"creator":creator}}}}),
    );
    let records = consultation_records(&store, &journal, "public-consultation").unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["creator"], creator);
}

#[test]
fn unused_authentication_without_a_session_is_settled_without_reading_the_journal() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    let journal = TargetJournal::open(&store).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    // No record exists for this allocation, so a journal read would fail.
    let creator = json!({"allocationId":Uuid::new_v4().to_string()});
    settle_unused_authentication(&store, &journal, &creator, &json!({}), deadline).unwrap();
    let mut owned = creator;
    owned["sessionId"] = json!("public-unused");
    settle_unused_authentication(&store, &journal, &owned, &json!({}), deadline)
        .expect_err("a session's creator needs its journal record");
}
