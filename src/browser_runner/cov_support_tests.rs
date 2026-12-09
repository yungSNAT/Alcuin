//! Shared deterministic helpers for `browser_runner` coverage tests.
use super::*;
use crate::browser_commit::{CommitReceipt, Conversation, SubmissionOwner};
use crate::browser_disposition::TargetCreation;
use std::path::PathBuf;

pub(super) const CONV_ID: &str = "00000000-0000-4000-8000-000000000001";

pub(super) fn sample_receipt(owner: &SubmissionOwner) -> CommitReceipt {
    CommitReceipt {
        owner: owner.clone(),
        version: 1,
        kind: "user-commit".into(),
        message_id: "PUBLIC-msg-1".into(),
        turn_id: "PUBLIC-turn-1".into(),
        message_fingerprint: "PUBLIC-fp".into(),
        message_fingerprint_format: "normalised-v1".into(),
        prompt_text_fingerprint: "PUBLIC-pfp".into(),
        conversation: Conversation {
            origin: "https://chatgpt.com".into(),
            conversation_id: CONV_ID.into(),
        },
        turns_count: 1,
        submission_witness: None,
    }
}

pub(super) fn grok_receipt(
    owner: &Value,
    dispatch_id: &str,
    prompt_sha: &str,
    state: &str,
) -> Value {
    json!({
        "version": 1,
        "provider": "grok",
        "kind": "grok-websocket-v1",
        "claimId": owner["claimId"],
        "reservationId": owner["reservationId"],
        "state": state,
        "privateChat": true,
        "mode": "Fast",
        "dispatchId": dispatch_id,
        "clientMessageId": "00000000-0000-4000-8000-000000000001",
        "userMessageId": "response-00000000-0000-4000-8000-000000000002",
        "responseId": "00000000-0000-4000-8000-000000000004",
        "assistantMessageId": "response-00000000-0000-4000-8000-000000000003",
        "promptSha256": prompt_sha,
    })
}

pub(super) struct ChatgptSetup {
    pub(super) _temp: tempfile::TempDir,
    pub(super) temp_path: PathBuf,
    pub(super) store: SessionStore,
    pub(super) id: String,
    pub(super) endpoint: AttachmentEndpoint,
    pub(super) committed: BrowserRequest,
    pub(super) creator: Value,
    pub(super) target: OwnedTarget,
    pub(super) reservation: RendererReservation,
    pub(super) receipt: CommitReceipt,
    pub(super) limits: RunnerLimits,
    pub(super) cancel: CancellationToken,
    pub(super) witness: ExecutionWitness,
}

impl ChatgptSetup {
    pub(super) async fn new(
        host: &str,
        target_id: &str,
        options: Value,
        browser: Cdp,
        extra_meta: impl FnOnce(&SessionStore, &str, &CommitReceipt, &CancellationToken) -> Value,
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let store = SessionStore::new(temp_path.join("sessions"));
        let profile_dir = temp_path.join("profile");
        fs::create_dir_all(&profile_dir).unwrap();
        let identity = ProcessIdentity::current().unwrap();
        let prompt = options["prompt"].as_str().unwrap().to_owned();
        let created = store.create(options, &temp_path, None).unwrap();
        let id = created["id"].as_str().unwrap().to_owned();
        let reservation_id = Uuid::new_v4().to_string();
        let endpoint = AttachmentEndpoint {
            host: host.into(),
            port: 9222,
            browser_ws_endpoint: format!("ws://{host}:9222/devtools/browser/PUBLIC"),
        };
        let committed = BrowserRequest {
            version: 1,
            session_id: id.clone(),
            reservation_id: reservation_id.clone(),
            prompt: prompt.clone(),
            prompt_sha256: sha256(prompt.as_bytes()),
            options_sha256: sha256(&serde_json::to_vec(&created["options"]).unwrap()),
            upload_paths: vec![],
            staged_uploads: None,
            fallback: None,
            fallback_used: false,
            extra: Default::default(),
        };
        let profile = ProfileRegistry::open(&profile_dir).unwrap();
        let cancel = CancellationToken::new();
        let lease = Arc::new(
            profile
                .acquire_with_limit(&id, 1, Duration::from_secs(2), &cancel)
                .await
                .unwrap(),
        );
        let claim_id = Uuid::new_v4().to_string();
        let creation = TargetCreation::allocated(target_id);
        let journal = TargetJournal::open(&store).unwrap();
        let creator = journal
            .record_creation(
                &creation,
                &json!({"targetId": target_id, "claimId": claim_id, "host": endpoint.host, "port": endpoint.port}),
                &identity,
                Some(&id),
                None,
            )
            .unwrap();
        let limits = RunnerLimits {
            command: Duration::from_secs(2),
            poll: Duration::from_millis(30),
            answer: Duration::from_secs(2),
            ..RunnerLimits::default()
        };
        let target = OwnedTarget::recover(
            browser,
            lease.clone(),
            target_id.into(),
            limits.command,
            &cancel,
        )
        .await
        .unwrap();
        let reservation =
            RendererReservation::acquire(target.page().clone(), claim_id, limits.command, &cancel)
                .await
                .unwrap();
        let receipt = sample_receipt(reservation.owner());
        atomic_json(
            &store.directory(&id).unwrap().join("browser-request.json"),
            &committed,
        )
        .unwrap();
        start_owner(&store, &id, &identity).unwrap();
        let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
        let base = json!({
            "status": "running",
            "models": [{"model": "gpt-6-pro", "status": "running"}],
            "dispatch": {
                "state": "acknowledged",
                "reservationId": reservation_id,
                "submissionOwner": reservation.owner(),
                "promptSha256": committed.prompt_sha256,
            },
            "browser": {
                "config": {"researchMode": "none"},
                "runtime": {
                    "controllerPid": identity.pid,
                    "controllerStartedAtMs": identity.started_at_ms,
                    "controllerNativeStart": identity.native_start,
                    "chromeTargetId": target_id,
                    "chromeHost": endpoint.host,
                    "chromePort": endpoint.port,
                    "browserWSEndpoint": endpoint.browser_ws_endpoint,
                    "conversationId": CONV_ID,
                    "tabUrl": url,
                    "submissionOwner": reservation.owner(),
                    "profileDir": profile_dir,
                    "tabLeaseId": lease.id(),
                    "ownedRecoveryTarget": {
                        "creator": creator,
                        "claimId": reservation.owner().claim_id,
                        "targetId": target_id,
                        "host": endpoint.host,
                        "port": endpoint.port,
                        "browserWSEndpoint": endpoint.browser_ws_endpoint,
                        "conversationId": CONV_ID,
                    },
                    "userCommitReceipt": receipt,
                    "submittedPromptHashFormat": "original-source-v1",
                    "submittedPromptHash": browser::prompt_fingerprint(&prompt, "PUBLIC-msg-1"),
                }
            }
        });
        let patch_val = extra_meta(&store, &id, &receipt, &cancel);
        let mut merged = merge_object(&base, &patch_val);
        if let Some(d) = patch_val.get("dispatch") {
            merged["dispatch"] = merge_object(&base["dispatch"], d);
        }
        if let Some(r) = patch_val.get("browser").and_then(|b| b.get("runtime")) {
            let mut b = base["browser"].clone();
            b["runtime"] = merge_object(&base["browser"]["runtime"], r);
            merged["browser"] = b;
        }
        store.update(&id, |_| Ok(Some(merged))).unwrap();
        let witness = ExecutionWitness::capture(&store, &id, &identity).unwrap();
        Self {
            _temp: temp,
            temp_path,
            store,
            id,
            endpoint,
            committed,
            creator,
            target,
            reservation,
            receipt,
            limits,
            cancel,
            witness,
        }
    }
}

pub(super) fn mark_dead_consultation(
    store: &SessionStore,
    parent_id: &str,
    child_id: &str,
    creator: &mut Value,
) {
    let alloc = creator["allocationId"].as_str().unwrap();
    let path = store
        .home()
        .join("target-dispositions")
        .join(format!("{alloc}.json"));
    let mut rec: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    rec["creator"]["controllerPid"] = json!(999_999_999);
    rec["nativeOwnerIdentity"]["pid"] = json!(999_999_999);
    fs::write(&path, serde_json::to_vec_pretty(&rec).unwrap()).unwrap();
    creator["controllerPid"] = json!(999_999_999);

    let updated_parent = store
        .update(parent_id, |current| {
            let mut lifecycle = current["lifecycle"].clone();
            lifecycle["processIdentity"]["pid"] = json!(999_999_999);
            lifecycle["workerPid"] = json!(999_999_999);
            let mut browser = current["browser"].clone();
            browser["runtime"]["controllerPid"] = json!(999_999_999);
            let mut next = current.clone();
            next["lifecycle"] = lifecycle.clone();
            next["browser"] = browser.clone();
            let ctrl = crate::execution::controller_identity(&next);
            browser["consultation"]["active"]["parentController"] = ctrl.clone();
            if browser["consultation"]["ready"]["link"].is_object() {
                browser["consultation"]["ready"]["link"]["parentController"] = ctrl.clone();
            }
            if let Some(list) = browser["consultation"]["attempts"].as_array_mut() {
                for item in list {
                    item["parentController"] = ctrl.clone();
                }
            }
            Ok(Some(json!({"lifecycle": lifecycle, "browser": browser})))
        })
        .unwrap();
    let link = updated_parent["browser"]["consultation"]["active"].clone();
    let req_path = store
        .directory(child_id)
        .unwrap()
        .join("browser-request.json");
    let mut committed: BrowserRequest =
        serde_json::from_slice(&fs::read(&req_path).unwrap()).unwrap();
    committed
        .extra
        .insert("providerAttempt".into(), link.clone());
    atomic_json(&req_path, &committed).unwrap();
    let req_sha = sha256(&serde_json::to_vec(&committed).unwrap());
    store
        .update(parent_id, |current| {
            let mut browser = current["browser"].clone();
            if browser["consultation"]["ready"].is_object() {
                browser["consultation"]["ready"]["childRequestSha256"] = json!(req_sha);
            }
            Ok(Some(json!({"browser": browser})))
        })
        .unwrap();
    store
        .update(child_id, |current| {
            let mut lifecycle = current["lifecycle"].clone();
            lifecycle["processIdentity"]["pid"] = json!(999_999_999);
            lifecycle["workerPid"] = json!(999_999_999);
            let mut browser = current["browser"].clone();
            browser["runtime"]["controllerPid"] = json!(999_999_999);
            browser["attempt"] = link.clone();
            if browser["attemptReady"].is_object() {
                browser["attemptReady"]["link"] = link.clone();
                browser["attemptReady"]["childRequestSha256"] = json!(req_sha);
            }
            Ok(Some(json!({"lifecycle": lifecycle, "browser": browser})))
        })
        .unwrap();
}
