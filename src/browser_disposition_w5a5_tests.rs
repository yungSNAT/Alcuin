use super::*;

// Linux's maximum PID limit is exclusive.
const ABSENT_LINUX_PID: u32 = 4_194_304;

fn finalised(home: &Path) -> (TargetJournal, Value) {
    let journal = TargetJournal::open(&SessionStore::new(home.join(".oracle"))).unwrap();
    let creation = TargetCreation::allocated("TARGET-PUBLIC");
    let creator = journal
        .record_creation(
            &creation,
            &json!({"host":"127.0.0.1","port":9222,"targetId":"TARGET-PUBLIC","claimId":Uuid::new_v4().to_string()}),
            &ProcessIdentity::current().unwrap(),
            None,
            None,
        )
        .unwrap();
    let file = home.join("PUBLIC-native.md");
    let bytes = b"PUBLIC exact native answer";
    fs::write(&file, bytes).unwrap();
    let commit = json!({"version":1,"kind":"native","allocationId":creator["allocationId"],"claimId":creator["target"]["claimId"],"conversationId":"consult-public","output":{"file":file,"bytes":bytes.len(),"sha256":sha256(bytes)},"committedAt":"PUBLIC first commitment","userMessageId":"user-public","assistantMessageId":"assistant-public","userText":"PUBLIC original source"});
    journal.commit(&creator, &commit).unwrap();
    journal.finalise(&commit).unwrap();
    (journal, creator)
}

#[test]
fn an_unreadable_legacy_creator_is_never_presumed_dead() {
    let record = json!({"creator":{"controllerPid":ABSENT_LINUX_PID,"controllerStartedAtMs":1.0}});
    TEST_IDENTITY_READ_FAILURES.set(1);
    assert!(!creator_dead(&record));
    assert_eq!(TEST_IDENTITY_READ_FAILURES.get(), 0);
    assert!(creator_dead(&record));
}

/// A finalised session record this process owns; native commits are never retirable.
fn finalised_session(home: &Path) -> (TargetJournal, Value) {
    let store = SessionStore::new(home.join(".oracle"));
    let output = home.join("PUBLIC-output.md");
    let session=store.create(json!({"prompt":"PUBLIC journal source","model":"gpt-6-astra","engine":"browser","writeOutputPath":output}),home,None).unwrap();
    let id = session["id"].as_str().unwrap();
    let journal = TargetJournal::open(&store).unwrap();
    let identity = ProcessIdentity::current().unwrap();
    let creator=journal.record_creation(&TargetCreation::allocated("TARGET-PUBLIC"),&json!({"host":"127.0.0.1","port":9222,"targetId":"TARGET-PUBLIC","claimId":Uuid::new_v4().to_string()}),&identity,Some(id),None).unwrap();
    let bytes = b"PUBLIC exact session answer";
    let capture = crate::artifacts::capture(
        &store,
        id,
        "captured-public.md",
        bytes,
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    fs::write(&output, bytes).unwrap();
    let required = json!({"file":output,"bytes":bytes.len(),"sha256":sha256(bytes)});
    store.update(id,|_|Ok(Some(json!({"status":"completed","completedAt":"PUBLIC completion time","browser":{"capturedAnswer":capture,"requiredTextOutput":required,"runtime":{"controllerPid":identity.pid,"controllerProcessStartedAtMs":identity.started_at_ms,"conversationId":"consult-public","submittedPromptHash":"PUBLIC committed prompt hash","submittedPromptHashFormat":"original-source-v1","ownedRecoveryTarget":{"targetId":"TARGET-PUBLIC","claimId":creator["target"]["claimId"],"creator":creator}}}})))).unwrap();
    let commit = json!({"version":1,"kind":"session","allocationId":creator["allocationId"],"claimId":creator["target"]["claimId"],"conversationId":"consult-public","output":{"file":store.directory(id).unwrap().join(&capture.file),"bytes":capture.bytes,"sha256":capture.sha256},"sessionId":id,"completedAt":"PUBLIC completion time","submittedPromptHash":"PUBLIC committed prompt hash","submittedPromptHashFormat":"original-source-v1","assistantMessageId":"assistant-public","assistantContent":{"sha256":sha256(bytes),"representation":"text"},"committedAt":"PUBLIC commitment time","requiredOutputs":[required]});
    completed_dispatch_fixture(&store, id, &creator);
    journal.commit(&creator, &commit).unwrap();
    journal.finalise(&commit).unwrap();
    (journal, creator)
}

#[test]
fn an_unreadable_current_identity_owns_no_completed_record() {
    let home = tempfile::tempdir().unwrap();
    let (journal, creator) = finalised_session(home.path());
    let record = journal.read(&creator["allocationId"]).unwrap();
    TEST_IDENTITY_READ_FAILURES.set(1);
    assert!(!journal.is_current_completed_owner(&record));
    assert_eq!(TEST_IDENTITY_READ_FAILURES.get(), 0);
    assert!(journal.is_current_completed_owner(&record));
}

#[tokio::test]
async fn a_legacy_record_whose_creator_cannot_be_read_is_retained() {
    let home = tempfile::tempdir().unwrap();
    let (journal, creator) = finalised(home.path());
    let mut record = journal.read(&creator["allocationId"]).unwrap();
    record
        .as_object_mut()
        .unwrap()
        .remove("nativeOwnerIdentity");
    record["creator"]["controllerPid"] = json!(ABSENT_LINUX_PID);
    atomic_json(&journal.file(&creator["allocationId"]).unwrap(), &record).unwrap();
    let owner = &record["creator"];
    TEST_IDENTITY_READ_FAILURES.set(1);
    let deadline = Instant::now() + Duration::from_secs(5);
    let result = journal
        .retire_record_until(owner, deadline, |_| async { unreachable!() })
        .await
        .unwrap();
    assert_eq!(TEST_IDENTITY_READ_FAILURES.get(), 0);
    assert_eq!(result["decision"], "retained");
    assert_eq!(result["reason"], "active-owner");
}
