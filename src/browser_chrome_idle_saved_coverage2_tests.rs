use super::*;

#[tokio::test]
async fn saved_idle_ignores_non_object_receipts_but_rejects_malformed_owners() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let profile = temp.path().join("profile");
    std::fs::create_dir(&profile).unwrap();
    let marker = profile.join("PUBLIC-profile-marker");
    std::fs::write(&marker, b"PUBLIC profile contents").unwrap();

    let created = store
        .create(
            json!({"prompt": "PUBLIC saved idle receipt", "model": "gpt-6-pro", "engine": "browser"}),
            &profile,
            None,
        )
        .unwrap();
    let session = created["id"].as_str().unwrap();

    for (receipt, expected_error) in [
        (None, None),
        (Some(Value::Null), None),
        (Some(json!(false)), None),
        (Some(json!("PUBLIC-not-an-owner")), None),
        (Some(json!(["PUBLIC-not-an-owner"])), None),
        (
            Some(json!({"version": "PUBLIC-invalid-version"})),
            Some("expected u8"),
        ),
    ] {
        if let Some(receipt) = &receipt {
            store
                .update(session, |current| {
                    let runtime = merge_object(
                        &current["browser"]["runtime"],
                        &json!({"persistentBrowserOwner": receipt}),
                    );
                    let browser = merge_object(&current["browser"], &json!({"runtime": runtime}));
                    Ok(Some(json!({"browser": browser})))
                })
                .unwrap();
        }

        let before = store.stored_for_update(session).unwrap();
        assert_eq!(
            &before["browser"]["runtime"]["persistentBrowserOwner"],
            receipt.as_ref().unwrap_or(&Value::Null),
            "receipt fixture: {receipt:?}"
        );

        let outcome = retire_saved_idle(&store, session, Duration::ZERO).await;
        if let Some(expected) = expected_error {
            let error = outcome.unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        } else {
            assert_eq!(outcome.unwrap(), None, "receipt: {receipt:?}");
        }

        assert_eq!(store.stored_for_update(session).unwrap(), before);
        assert_eq!(std::fs::read(&marker).unwrap(), b"PUBLIC profile contents");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn saved_idle_dead_owner_with_no_observed_processes_returns_exited_unverified() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let profile_dir = temp.path().join("profile");
    std::fs::create_dir(&profile_dir).unwrap();
    let _registry = ProfileRegistry::open(&profile_dir).unwrap();

    let mut child = Command::new("sleep").arg("5").spawn().unwrap();
    let dead_identity = ProcessIdentity::read(child.id()).unwrap().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(dead_identity.liveness(), Liveness::Dead);

    let exe = std::env::current_exe().unwrap();
    let exe_identity = NativeEntry::open(&exe, false).unwrap().identity;
    let profile_identity = NativeEntry::open(&profile_dir, true).unwrap().identity;
    let parent_identity = NativeEntry::open(temp.path(), true).unwrap().identity;
    let endpoint = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port: 1,
        browser_ws_endpoint: "ws://127.0.0.1:1/devtools/browser/PUBLIC-dead".into(),
    };
    let startup_url = idle_retirement::startup_url();
    let launch_json = json!({
        "version": 1,
        "processIdentity": dead_identity,
        "profileIdentity": profile_identity,
        "executable": exe,
        "executableIdentity": exe_identity,
        "headless": false,
        "endpoint": endpoint,
        (idle_retirement::STARTUP_KEY): startup_url,
    });
    std::fs::write(
        profile_dir.join("oracle-chrome-native.json"),
        serde_json::to_vec(&launch_json).unwrap(),
    )
    .unwrap();
    let (_, launch_sha256) = launch(&profile_dir).unwrap();

    let created = store
        .create(
            json!({"prompt": "PUBLIC dead owner", "model": "gpt-6-pro", "engine": "browser"}),
            &profile_dir,
            None,
        )
        .unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    let controller = ProcessIdentity::current().unwrap();
    let journal = crate::browser_disposition::TargetJournal::open(&store).unwrap();
    let creation = crate::browser_disposition::TargetCreation::allocated("PUBLIC-dead-target");
    let creator = journal
        .record_creation(
            &creation,
            &json!({
                "host": endpoint.host,
                "port": endpoint.port,
                "browserWSEndpoint": endpoint.browser_ws_endpoint,
                "targetId": "PUBLIC-dead-target",
                "claimId": uuid::Uuid::new_v4().to_string(),
            }),
            &controller,
            Some(&id),
            Some(json!({"id": uuid::Uuid::new_v4().to_string(), "profileDir": profile_dir})),
        )
        .unwrap();
    fresh_retirement::prepare_disposal_fixture(
        &store,
        id.clone(),
        controller.clone(),
        Value::Null,
        creator.clone(),
    );
    journal
        .retire_finalised(&creator, |_| async {
            Ok(("confirmed-absent".into(), "PUBLIC dead owner target".into()))
        })
        .await
        .unwrap();

    let owner = serde_json::to_value(IdleOwner {
        version: 1,
        kind: "persistent-browser-idle".into(),
        session_id: id.clone(),
        controller_identity: controller,
        profile: profile_dir.clone(),
        profile_identity,
        parent_identity,
        process_identity: dead_identity,
        endpoint,
        startup: idle_retirement::IdleStartup {
            target: None,
            url: startup_url,
        },
        launch_sha256,
    })
    .unwrap();
    store
        .update(&id, |current| {
            Ok(Some(json!({
                "browser": merge_object(
                    &current["browser"],
                    &json!({"runtime": merge_object(
                        &current["browser"]["runtime"],
                        &json!({"persistentBrowserOwner": owner, "targetRetiredAt": "PUBLIC retired"})
                    )})
                )
            })))
        })
        .unwrap();

    let outcome = retire_saved_idle(&store, &id, Duration::from_secs(5))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome["disposition"], "exited-unverified");
    assert_eq!(outcome["profileRetained"], true);
}
