use super::*;

fn leftovers(home: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(home)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_busy_replacement_is_retried_until_it_publishes() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("PUBLIC-record.json");
    TEST_BUSY_REPLACEMENTS.set(2);
    atomic_bytes(&path, b"PUBLIC published").unwrap();
    assert_eq!(TEST_BUSY_REPLACEMENTS.get(), 0);
    assert_eq!(fs::read(&path).unwrap(), b"PUBLIC published");
    assert_eq!(leftovers(home.path()), ["PUBLIC-record.json"]);
}

#[test]
fn a_replacement_still_busy_after_every_retry_fails_and_keeps_the_record() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("PUBLIC-record.json");
    fs::write(&path, b"PUBLIC preserved record").unwrap();
    TEST_BUSY_REPLACEMENTS.set(9);
    let error = atomic_bytes(&path, b"PUBLIC replacement").unwrap_err();
    // The first attempt and its 7 retries are refused; the ninth refusal is never requested.
    assert_eq!(TEST_BUSY_REPLACEMENTS.replace(0), 1);
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind),
        Some(std::io::ErrorKind::ResourceBusy)
    );
    assert_eq!(fs::read(&path).unwrap(), b"PUBLIC preserved record");
    assert_eq!(leftovers(home.path()), ["PUBLIC-record.json"]);
}

#[test]
fn a_busy_replacement_waits_no_longer_than_its_publication_deadline() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("PUBLIC-record.json");
    fs::write(&path, b"PUBLIC preserved record").unwrap();
    TEST_BUSY_REPLACEMENTS.set(9);
    let error = atomic_json_until(
        &path,
        &"PUBLIC replacement",
        Instant::now() + Duration::from_millis(50),
    )
    .unwrap_err();
    TEST_BUSY_REPLACEMENTS.set(0);
    assert_eq!(error.to_string(), "Atomic publication deadline reached");
    assert_eq!(fs::read(&path).unwrap(), b"PUBLIC preserved record");
    assert_eq!(leftovers(home.path()), ["PUBLIC-record.json"]);
}

#[test]
fn a_waiter_never_takes_a_lock_from_a_live_owner() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("PUBLIC-held.lock");
    let held = DirectoryLock::acquire(&path, Duration::from_secs(5)).unwrap();
    let error = DirectoryLock::acquire(&path, Duration::from_millis(30))
        .err()
        .expect("Never acquire a second lock over a live owner");
    assert!(
        error
            .to_string()
            .contains("Timed out waiting for Alcuin directory lock")
    );
    held.require_owned().unwrap();
    held.release().unwrap();
    assert!(!path.exists());
}
