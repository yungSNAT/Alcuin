//! Coverage for allocation failure bookkeeping, late cleanup once the caller has gone away, and
//! the observation branch of `close_observed`.

use super::*;
use crate::browser_profile::ProfileRegistry;
use crate::cdp::fake::{Reply, peer};
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test]
async fn a_refused_create_marks_allocation_unconfirmed_and_refuses_replay() {
    let home = tempfile::tempdir().unwrap();
    let registry = ProfileRegistry::open(home.path()).unwrap();
    let lease = Arc::new(
        registry
            .acquire(
                "PUBLIC-refused-create",
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await
            .unwrap(),
    );
    let (cdp, _peer) = peer(Duration::from_secs(2), |request| {
        match request.method.as_str() {
            "Target.createTarget" => Reply::Error("PUBLIC-refused".into()),
            _ => Reply::ok(),
        }
    })
    .await;
    let acquisition = TargetAcquisition::default();
    assert_eq!(acquisition.state().await, AllocationState::Idle);
    let cancel = CancellationToken::new();
    let error = match acquisition
        .acquire(cdp.clone(), lease.clone(), &cancel, Duration::from_secs(2))
        .await
    {
        Ok(_) => panic!("a refused allocation must not yield a target"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains("Target.createTarget"),
        "{error:#}"
    );
    // The worker records that the allocation outcome is unknown, with no target identity.
    assert_eq!(
        acquisition.state().await,
        AllocationState::Unconfirmed(None)
    );
    let replay = match acquisition
        .acquire(cdp.clone(), lease.clone(), &cancel, Duration::from_secs(2))
        .await
    {
        Ok(_) => panic!("a second allocation attempt must be refused"),
        Err(error) => error,
    };
    assert!(
        replay
            .to_string()
            .contains("Target allocation was already attempted; refusing replay"),
        "{replay:#}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_allocation_after_the_caller_left_is_retired_and_marked_absent() {
    let home = tempfile::tempdir().unwrap();
    let registry = ProfileRegistry::open(home.path()).unwrap();
    let lease = Arc::new(
        registry
            .acquire(
                "PUBLIC-late-allocation",
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await
            .unwrap(),
    );
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let closed = Arc::new(AtomicBool::new(false));
    let seen_close = closed.clone();
    let (cdp, _peer) = peer(Duration::from_secs(3), move |request| {
        match request.method.as_str() {
            "Target.createTarget" => {
                // Hold the acknowledgement until the caller has abandoned the allocation.
                let _ =
                    tokio::task::block_in_place(|| gate_rx.recv_timeout(Duration::from_secs(3)));
                Reply::Result(json!({"targetId": "PUBLIC-late"}))
            }
            "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-session"})),
            "Target.getTargetInfo" => Reply::Result(json!({
                "targetInfo": {"targetId": "PUBLIC-late", "type": "page", "url": "about:blank"}
            })),
            "Target.getTargets" => {
                let mut rows = vec![json!({"targetId": "PUBLIC-user", "type": "page"})];
                if !seen_close.load(Ordering::SeqCst) {
                    rows.push(json!({"targetId": "PUBLIC-late", "type": "page"}));
                }
                Reply::Result(json!({"targetInfos": rows}))
            }
            "Target.closeTarget" => {
                if request.params["targetId"] == "PUBLIC-late" {
                    seen_close.store(true, Ordering::SeqCst);
                }
                Reply::Result(json!({"success": true}))
            }
            _ => Reply::ok(),
        }
    })
    .await;
    let acquisition = TargetAcquisition::default();
    let cancel = CancellationToken::new();
    // The caller gives up (its future is dropped) without cancelling the token.
    let abandoned = tokio::time::timeout(
        Duration::from_millis(150),
        acquisition.acquire(cdp.clone(), lease.clone(), &cancel, Duration::from_secs(4)),
    )
    .await;
    assert!(abandoned.is_err(), "the allocation must still be pending");
    assert!(!cancel.is_cancelled());
    assert_eq!(acquisition.state().await, AllocationState::Pending);
    gate_tx.send(()).unwrap();
    drop(gate_tx);
    let until = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        let state = acquisition.state().await;
        if state == AllocationState::Absent {
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "late target was not retired: {state:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        closed.load(Ordering::SeqCst),
        "the exact late target must have been closed"
    );
}

#[tokio::test]
async fn closing_an_observed_target_with_an_unverifiable_renderer_sends_no_close() {
    let home = tempfile::tempdir().unwrap();
    let registry = ProfileRegistry::open(home.path()).unwrap();
    let lease = Arc::new(
        registry
            .acquire(
                "PUBLIC-observed-close",
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await
            .unwrap(),
    );
    let url = "https://chatgpt.com/c/11111111-2222-4333-8444-555555555555";
    assert!(crate::browser::conversation_id(url).is_some());
    let refuse = Arc::new(AtomicBool::new(false));
    let refusing = refuse.clone();
    let closed = Arc::new(AtomicBool::new(false));
    let seen_close = closed.clone();
    let (cdp, _peer) = peer(Duration::from_secs(2), move |request| {
        match request.method.as_str() {
            "Target.closeTarget" => {
                seen_close.store(true, Ordering::SeqCst);
                Reply::Result(json!({"success": true}))
            }
            "Target.createTarget" => Reply::Result(json!({"targetId": "PUBLIC-observed"})),
            "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-session"})),
            _ if refusing.load(Ordering::SeqCst) => Reply::Error("PUBLIC-refused".into()),
            _ => Reply::ok(),
        }
    })
    .await;
    let acquisition = TargetAcquisition::default();
    let mut target = acquisition
        .acquire_observation(
            cdp.clone(),
            lease.clone(),
            url,
            &CancellationToken::new(),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(
        acquisition.state().await,
        AllocationState::Transferred("PUBLIC-observed".into())
    );
    assert_eq!(target.id(), "PUBLIC-observed");
    assert_eq!(
        target.creation().and_then(TargetCreation::observation_url),
        Some(url)
    );
    refuse.store(true, Ordering::SeqCst);
    let result = target.close_observed(Duration::from_secs(1)).await;
    assert!(result.is_err(), "{result:?}");
    assert!(!target.retired);
    let release = target.release_retired_lease().unwrap_err();
    assert!(
        release
            .to_string()
            .contains("Cannot release admission before confirmed target absence"),
        "{release:#}"
    );
    assert!(
        !closed.load(Ordering::SeqCst),
        "an unverified observation must not be closed"
    );
}

#[tokio::test]
async fn close_observation_requires_scope_locks_last_page_and_revalidates() {
    let url = "https://chatgpt.com/c/11111111-2222-4333-8444-555555555555";
    let home = tempfile::tempdir().unwrap();
    let registry = ProfileRegistry::open(home.path()).unwrap();
    let lease = Arc::new(
        registry
            .acquire(
                "PUBLIC-unscoped-obs",
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await
            .unwrap(),
    );
    let (cdp, unscoped_peer) = peer(Duration::from_secs(2), |request| {
        match request.method.as_str() {
            "Target.createTarget" => Reply::Result(json!({"targetId":"PUBLIC-unscoped"})),
            "Target.attachToTarget" => Reply::Result(json!({"sessionId":"PUBLIC-session"})),
            other => panic!("unexpected CDP call {other}"),
        }
    })
    .await;
    let mut unscoped = TargetAcquisition::default()
        .acquire_observation(
            cdp.clone(),
            lease.clone(),
            url,
            &CancellationToken::new(),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    let refused = unscoped
        .close_observation(url, Duration::from_secs(1))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("last-page lock scope"), "{refused}");
    cdp.disconnect_and_wait(Duration::from_secs(1))
        .await
        .unwrap();
    let trace = unscoped_peer.await.unwrap();
    assert!(!trace.iter().any(|m| m["method"] == "Target.closeTarget"));

    for case in [
        "last-page-survivor",
        "navigated-inside-lock",
        "release-warning",
    ] {
        let home = tempfile::tempdir().unwrap();
        let registry = ProfileRegistry::open(&home.path().join("profile")).unwrap();
        let oracle_home = home.path().join(".oracle");
        let lease = Arc::new(
            registry
                .acquire(
                    &format!("PUBLIC-obs-{case}"),
                    Duration::from_secs(5),
                    &CancellationToken::new(),
                )
                .await
                .unwrap(),
        );
        lease
            .update(&json!({"chromeHost":"127.0.0.1","chromePort":9222}))
            .unwrap();
        let key = crate::artifacts::sha256(b"loopback\n9222");
        let lock_path = oracle_home
            .join("target-dispositions")
            .join(format!("last-page-{key}.lock"));
        let survivor_created = Arc::new(AtomicBool::new(false));
        let survivor_seen = survivor_created.clone();
        let target_closed = Arc::new(AtomicBool::new(false));
        let close_seen = target_closed.clone();
        let target_closed_for_close = target_closed.clone();
        let survivor_for_close = survivor_created.clone();
        let lock_for_peer = lock_path.clone();
        let evals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let eval_seen = evals.clone();
        let (cdp, peer) = peer(Duration::from_secs(2), move |request| {
            match request.method.as_str() {
                "Target.createTarget" if !survivor_for_close.load(Ordering::SeqCst)
                    && request.params["url"] == "about:blank"
                    && !close_seen.load(Ordering::SeqCst)
                    && lock_for_peer.exists() =>
                {
                    survivor_seen.store(true, Ordering::SeqCst);
                    Reply::Result(json!({"targetId":"PUBLIC-survivor"}))
                }
                "Target.createTarget" => Reply::Result(json!({"targetId":"PUBLIC-obs"})),
                "Target.attachToTarget" => Reply::Result(json!({"sessionId":"PUBLIC-obs-session"})),
                "Target.getTargetInfo" => Reply::Result(json!({
                    "targetInfo":{
                        "targetId":"PUBLIC-obs",
                        "type":"page",
                        "url":if case == "navigated-inside-lock" {"https://chatgpt.com/c/22222222-3333-4444-8555-666666666666"} else {url}
                    }
                })),
                "Runtime.evaluate" => {
                    eval_seen.fetch_add(1, Ordering::SeqCst);
                    Reply::value(json!({"url":url,"unclaimed":true}))
                }
                "Target.getTargets" => {
                    assert!(lock_for_peer.exists(), "Target.getTargets ran without last-page lock");
                    let mut rows = vec![];
                    if !target_closed_for_close.load(Ordering::SeqCst) {
                        rows.push(json!({"targetId":"PUBLIC-obs","type":"page"}));
                    }
                    if case != "last-page-survivor" || survivor_for_close.load(Ordering::SeqCst) {
                        rows.push(json!({"targetId":"PUBLIC-survivor","type":"page"}));
                    }
                    Reply::Result(json!({"targetInfos":rows}))
                }
                "Target.closeTarget" => {
                    assert!(lock_for_peer.exists(), "Target.closeTarget ran without last-page lock");
                    if case == "release-warning" {
                        let _ = std::fs::remove_file(lock_for_peer.join("owner.json"));
                    }
                    target_closed_for_close.store(true, Ordering::SeqCst);
                    Reply::Result(json!({"success":true}))
                }
                _ => Reply::ok(),
            }
        })
        .await;
        let acquisition = TargetAcquisition::for_browser(&oracle_home, "127.0.0.1", 9222);
        let mut target = acquisition
            .acquire_observation(
                cdp.clone(),
                lease.clone(),
                url,
                &CancellationToken::new(),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        // Contend briefly on the shared last-page lock so close waits behind it.
        let held = crate::browser_retirement::last_page_lock_for_home(
            &oracle_home,
            "localhost",
            9222,
            std::time::Instant::now() + Duration::from_secs(2),
        )
        .unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(held);
        });
        let outcome = target.close_observation(url, Duration::from_secs(2)).await;
        releaser.join().unwrap();
        if case == "navigated-inside-lock" {
            assert!(outcome.is_err());
            assert!(!target_closed.load(Ordering::SeqCst));
            assert!(!lock_path.exists());
        } else {
            outcome.unwrap();
            assert!(target_closed.load(Ordering::SeqCst));
            assert_eq!(
                survivor_created.load(Ordering::SeqCst),
                case == "last-page-survivor"
            );
            assert!(
                registry.records().unwrap()["leases"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            if case != "release-warning" {
                assert!(!lock_path.exists());
            }
            if case == "last-page-survivor" {
                assert_eq!(evals.load(Ordering::SeqCst), 1);
            }
        }
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn close_observation_releases_last_page_lock_under_contention_after_spent_deadline() {
    let url = "https://chatgpt.com/c/11111111-2222-4333-8444-555555555555";
    let home = tempfile::tempdir().unwrap();
    let registry = ProfileRegistry::open(&home.path().join("profile")).unwrap();
    let oracle_home = home.path().join(".oracle");
    let lease = Arc::new(
        registry
            .acquire(
                "PUBLIC-obs-spent",
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await
            .unwrap(),
    );
    lease
        .update(&json!({"chromeHost":"127.0.0.1","chromePort":9222}))
        .unwrap();
    let key = crate::artifacts::sha256(b"loopback\n9222");
    let lock_path = oracle_home
        .join("target-dispositions")
        .join(format!("last-page-{key}.lock"));
    let lock_for_peer = lock_path.clone();
    let (holder_tx, mut holder_rx) = tokio::sync::mpsc::unbounded_channel();
    let (cdp, peer) = crate::cdp::fake::async_peer(Duration::from_secs(2), move |request| {
        let lock_for_peer = lock_for_peer.clone();
        let holder_tx = holder_tx.clone();
        async move {
            match request.method.as_str() {
                "Target.createTarget" => Reply::Result(json!({"targetId":"PUBLIC-obs"})),
                "Target.attachToTarget" => Reply::Result(json!({"sessionId":"PUBLIC-obs-session"})),
                "Target.getTargets" => {
                    assert!(lock_for_peer.exists());
                    // Contend on release's recovery mutex while exhausting the 250 ms close deadline.
                    holder_tx
                        .send(crate::storage::hold_recovery_mutex(
                            &lock_for_peer,
                            Duration::from_millis(600),
                        ))
                        .unwrap();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Reply::Result(json!({"targetInfos":[
                        {"targetId":"PUBLIC-obs","type":"page"},
                        {"targetId":"PUBLIC-survivor","type":"page"}
                    ]}))
                }
                _ => Reply::ok(),
            }
        }
    })
    .await;
    let acquisition = TargetAcquisition::for_browser(&oracle_home, "127.0.0.1", 9222);
    let mut target = acquisition
        .acquire_observation(
            cdp.clone(),
            lease.clone(),
            url,
            &CancellationToken::new(),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    let outcome = target
        .close_observation(url, Duration::from_millis(250))
        .await;
    assert!(outcome.is_err(), "{outcome:?}");
    holder_rx.recv().await.unwrap().join().unwrap();
    assert!(!lock_path.exists(), "contended last-page lock was stranded");
    cdp.disconnect_and_wait(Duration::from_secs(1))
        .await
        .unwrap();
    peer.await.unwrap();
}
