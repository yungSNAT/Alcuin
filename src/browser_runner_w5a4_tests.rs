//! Parent adoption over the in-memory exchange: a transcript that cannot be saved, and the
//! saved files a selected capture reports.
use super::*;

#[cfg(unix)]
#[tokio::test]
async fn a_transcript_that_cannot_be_saved_is_logged_and_the_parent_still_completes() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = fixture_attempt(Fault::None, false, true, json!({})).await;
    let child = run_attempt_capture(&f).await.unwrap();
    let parent_id = parent_of(&child);
    // Adoption selects the capture and saves the transcript, so the artifact directory is
    // read-only during adoption: it refuses the transcript but still serves the capture.
    let artifacts = f.store.directory(&parent_id).unwrap().join("artifacts");
    let chmod = |mode: u32| {
        let artifacts = artifacts.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&artifacts)?;
            std::fs::set_permissions(&artifacts, std::fs::Permissions::from_mode(mode))
        })
    };
    chmod(0o500).await.unwrap().unwrap();
    let adopted = f.coordinator.as_mut().unwrap().adopt(&f.id, &f.cancel);
    chmod(0o700).await.unwrap().unwrap();
    adopted.unwrap();
    f.coordinator.as_ref().unwrap().complete(&f.cancel).unwrap();
    let parent = f.store.require(&parent_id).unwrap();
    assert!(
        !parent["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|artifact| artifact["kind"] == "transcript"),
        "{parent}"
    );
    assert!(
        f.store
            .log(&parent_id)
            .unwrap()
            .contains("[browser] Failed to save session artifact: ")
    );
    crate::browser_attempt::require_selected(&f.store, &parent_id, &f.cancel).unwrap();
    stop(f).await;
}

#[tokio::test]
async fn a_selected_capture_lists_the_files_its_parent_saved() {
    let mut f = fixture_attempt(Fault::File, false, true, json!({})).await;
    let child = run_attempt_capture(&f).await.unwrap();
    let parent_id = parent_of(&child);
    let coordinator = f.coordinator.as_mut().unwrap();
    coordinator.adopt(&f.id, &f.cancel).unwrap();
    coordinator.complete(&f.cancel).unwrap();
    let files: Vec<Value> = f.store.require(&parent_id).unwrap()["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|artifact| artifact["kind"] == "file")
        .cloned()
        .collect();
    assert!(!files.is_empty());
    let captured = crate::browser_attempt::captured_selected(&f.store, &parent_id).unwrap();
    assert_eq!(captured["savedFiles"], json!(files));
    assert!(captured.get("savedImages").is_none(), "{captured}");
    stop(f).await;
}

/// Recovery revalidates the saved model and thinking evidence before it captures anything.
#[tokio::test]
async fn recovery_refuses_saved_selection_evidence_that_is_damaged_or_not_accepted() {
    for (field, damaged) in [
        ("modelSelection", json!("PUBLIC-not-evidence")),
        ("thinkingSelection", json!("PUBLIC-not-evidence")),
        ("effectiveModel", json!("PUBLIC-other-model")),
    ] {
        let (_root, manifest) = dead_provider_attempt_state(false, false, None, None);
        let home = PathBuf::from(manifest["home"].as_str().unwrap());
        let store = SessionStore::new(home.join(".oracle"));
        let parent_id = manifest["parentId"].as_str().unwrap();
        let child_id = manifest["childId"].as_str().unwrap();
        store
            .update(child_id, |meta| {
                let mut runtime = meta["browser"]["runtime"].clone();
                runtime[field] = damaged.clone();
                Ok(Some(
                    json!({"browser":merge_object(&meta["browser"],&json!({"runtime":runtime}))}),
                ))
            })
            .unwrap();
        let child = store.require(child_id).unwrap();
        let profile = ProfileRegistry::open_existing(&home.join("synthetic-profile")).unwrap();
        let (client, server) = tokio::io::duplex(1024 * 1024);
        let browser = Cdp::from_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            Duration::from_secs(1),
        );
        let socket = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let original_sends = manifest["sends"].as_u64().unwrap() as usize;
        let sends = Arc::new(AtomicUsize::new(original_sends));
        let cancel = CancellationToken::new();
        let peer = tokio::spawn(
            Exchange {
                fault: Fault::None,
                prompt: request(&store, child_id).unwrap().prompt,
                url: "https://chatgpt.com/c/consult-public".into(),
                owner: child["browser"]["runtime"]["submissionOwner"].clone(),
                commit: Value::Null,
                before: false,
                turns: vec![],
                sends: sends.clone(),
                closes: Arc::new(AtomicUsize::new(0)),
                closed: false,
                externally_closed: Arc::default(),
                trace: Arc::new(Mutex::new(vec![])),
                cancel: cancel.clone(),
                store: store.clone(),
                id: child_id.into(),
                download_stage: None,
                result_reads: 0,
                recovery_observed: false,
                download_count: 0,
                delayed_image_visible: false,
                retirement_marker: None,
                pending_retirement_read: false,
                cleanup_lock: None,
            }
            .run(socket),
        );
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC".into(),
        };
        let recovered = recover_existing(
            &store,
            parent_id,
            profile,
            browser.clone(),
            endpoint,
            &limits(),
            &cancel,
        )
        .await;
        assert!(recovered.is_err(), "{field}: {recovered:?}");
        assert_ne!(
            store.require(parent_id).unwrap()["status"],
            "completed",
            "{field}"
        );
        assert_eq!(
            store.require(child_id).unwrap()["capturedAnswer"],
            child["capturedAnswer"],
            "{field}"
        );
        assert_eq!(sends.load(Ordering::SeqCst), original_sends, "{field}");
        browser
            .disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        peer.await.unwrap();
    }
}
