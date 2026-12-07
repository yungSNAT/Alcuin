use super::*;

fn exited_identity() -> ProcessIdentity {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert!(ProcessIdentity::read(pid).unwrap().is_none());
    ProcessIdentity {
        pid,
        started_at_ms: 1_000_000_000_000.0,
        native_start: 1_234_567,
    }
}

#[tokio::test]
async fn reaper_without_time_to_confirm_an_exit_keeps_the_record() {
    let home = tempfile::tempdir().unwrap();
    let registry = ProfileRegistry::open(home.path()).unwrap();
    let dead = exited_identity();
    let lease = json!({"id":"PUBLIC-unconfirmed","waiterId":Uuid::new_v4().to_string(),"pid":dead.pid,
        "processStartedAtMs":dead.started_at_ms,"processIdentity":dead,"sessionId":"public-reaped",
        "chromeHost":"127.0.0.1","chromePort":9303,"chromeTargetId":"PUBLIC-GONE",
        "targetDispositionPending":true,"capacityReleased":true,"promptSubmitted":true,
        "createdAt":"2000-01-01T00:00:00Z","updatedAt":"2000-01-01T00:00:00Z"});
    fs::write(
        registry.path().join(REGISTRY),
        serde_json::to_vec(&json!({"version":1,"leases":[lease.clone()]})).unwrap(),
    )
    .unwrap();
    let gone: TargetLister =
        Arc::new(|_host, _port, _budget| Box::pin(async { EndpointTargets::Gone }));
    // The endpoint is gone and the owner exited, but no budget is left for the second probe.
    assert_eq!(
        registry
            .reap_with(true, Duration::ZERO, &CancellationToken::new(), gone)
            .await
            .unwrap(),
        0
    );
    assert_eq!(registry.records().unwrap()["leases"], json!([lease]));
}

#[tokio::test]
async fn a_non_loopback_host_is_listed_without_a_refusal_probe() {
    let fake = crate::cdp::fake::browser(
        json!([{"id": "PUBLIC-page", "type": "page"}, {"id": "PUBLIC-worker", "type": "service_worker"}]),
        |_| crate::cdp::fake::Reply::ok(),
    )
    .await;
    // "127.1" is not one of the loopback spellings, so only `/json/list` decides.
    assert_eq!(
        list_endpoint_targets("127.1".into(), fake.port, Duration::from_secs(1)).await,
        EndpointTargets::Listed(["PUBLIC-page".to_owned(), "PUBLIC-worker".to_owned()].into())
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_loopback_listener_that_never_answers_proves_nothing() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    // A zero backlog queues one connection; Linux drops the SYN of the next.
    let listener = socket.listen(0).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _queued = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    assert_eq!(
        list_endpoint_targets("127.0.0.1".into(), port, Duration::from_millis(300)).await,
        EndpointTargets::Unknown
    );
}

#[tokio::test(start_paused = true)]
async fn heartbeat_failures_preserve_the_registry_until_stopped() {
    let home = tempfile::tempdir().unwrap();
    let registry = ProfileRegistry::open(home.path()).unwrap();
    let lease = Arc::new(
        registry
            .acquire(
                "PUBLIC-heartbeat",
                Duration::from_secs(10),
                &CancellationToken::new(),
            )
            .await
            .unwrap(),
    );
    let emptied = r#"{"version":1,"leases":[]}"#;
    fs::write(home.path().join(REGISTRY), emptied).unwrap();
    assert_eq!(
        lease.update(&json!({})).unwrap_err().to_string(),
        "Browser slot ownership was lost; preserving replacement"
    );
    let mut heartbeat = lease.heartbeat();
    // Two beats fail: the first warns, the second stays quiet. Neither rewrites the registry.
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(
        fs::read_to_string(home.path().join(REGISTRY)).unwrap(),
        emptied
    );
    heartbeat.stop.cancel();
    (&mut heartbeat.task).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_historical_receipt_whose_creator_pid_is_absent_releases_its_slot() {
    use crate::{
        browser_disposition::{TargetCreation, TargetJournal},
        sessions::SessionStore,
    };
    let home = tempfile::tempdir().unwrap();
    let registry = ProfileRegistry::open(&home.path().join("PUBLIC-profile")).unwrap();
    let lease = registry
        .acquire(
            "PUBLIC-session",
            Duration::from_secs(30),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let journal = TargetJournal::open(&store).unwrap();
    let creation = TargetCreation::allocated("PUBLIC-target");
    lease.update(&json!({"chromeHost":"127.0.0.1","chromePort":9222,"chromeTargetId":"PUBLIC-target","targetDispositionPending":true,"targetDispositionAllocationId":creation.allocation_id()})).unwrap();
    let mut creator = journal.record_creation(&creation,
        &json!({"host":"127.0.0.1","port":9222,"targetId":"PUBLIC-target","claimId":Uuid::new_v4().to_string()}),
        &ProcessIdentity::current().unwrap(), Some("PUBLIC-session"),
        Some(json!({"id":lease.id(),"profileDir":registry.path()}))).unwrap();
    let disposed = journal
        .record_disposition(&creator, "confirmed-absent", "PUBLIC independently absent")
        .unwrap();
    // A record written before native owner identities, by a controller whose PID no longer exists.
    let absent = u32::MAX;
    assert!(ProcessIdentity::read(absent).unwrap().is_none());
    creator["controllerPid"] = json!(absent);
    let mut record = journal.read(&creator["allocationId"]).unwrap();
    record
        .as_object_mut()
        .unwrap()
        .remove("nativeOwnerIdentity");
    record["creator"] = creator.clone();
    atomic_json(
        &store.home().join("target-dispositions").join(format!(
            "{}.json",
            creator["allocationId"].as_str().unwrap()
        )),
        &record,
    )
    .unwrap();
    // The slot was leased by that same historical controller.
    let mut records = registry.records().unwrap();
    records["leases"][0]["pid"] = json!(absent);
    records["leases"][0]
        .as_object_mut()
        .unwrap()
        .remove("processIdentity");
    atomic_json(&registry.path().join(REGISTRY), &records).unwrap();
    assert!(
        registry
            .release_disposed(
                &journal,
                &creator,
                &disposed,
                std::time::Instant::now() + Duration::from_secs(30),
                false,
            )
            .unwrap()
    );
    assert!(
        registry.records().unwrap()["leases"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}
