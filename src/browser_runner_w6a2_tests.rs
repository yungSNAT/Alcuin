//! Completed recovery of a legacy record whose owned target names no creator.
use super::*;

#[tokio::test]
async fn completed_recovery_retires_a_creatorless_target_without_touching_the_journal() {
    let f = fixture(Fault::CleanupRetry, false).await;
    let before = run(&f).await.unwrap();
    assert_eq!(before["status"], "completed");
    assert_eq!(before["recoveryRequired"], true);
    let creator = &before["browser"]["runtime"]["ownedRecoveryTarget"]["creator"];
    let journal = TargetJournal::open(&f.store).unwrap();
    let record = journal.read(&creator["allocationId"]).unwrap();
    // Records saved before creator journals carry no creator on their owned target.
    f.store.update(&f.id,|current| {let mut owned=current["browser"]["runtime"]["ownedRecoveryTarget"].clone();assert!(owned.as_object_mut().unwrap().remove("creator").is_some());Ok(Some(json!({"browser":merge_object(&current["browser"],&json!({"runtime":merge_object(&current["browser"]["runtime"],&json!({"ownedRecoveryTarget":owned}))}))})))}).unwrap();

    let recovered = recover(&f).await.unwrap();

    assert_eq!(recovered["status"], "completed");
    assert_eq!(recovered["recoveryRequired"], false);
    assert_eq!(
        recovered["browser"]["runtime"]["targetDispositionPending"],
        false
    );
    assert!(
        recovered["browser"]["runtime"]["ownedRecoveryTarget"]
            .get("creator")
            .is_none()
    );
    assert_eq!(recovered["capturedAnswer"], before["capturedAnswer"]);
    // Without a creator the exact quarantine marker closes the tab; no journal retirement runs.
    assert_eq!(journal.read(&creator["allocationId"]).unwrap(), record);
    assert_eq!(f.sends.load(Ordering::SeqCst), 1);
    assert_eq!(f.closes.load(Ordering::SeqCst), 1);
    stop(f).await;
}
