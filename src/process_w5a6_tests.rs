use super::{Liveness, ProcessIdentity};
use std::fs;

/// A `stat` line whose comm holds a space and a parenthesis, with `state` and start ticks.
fn stat(pid: u32, state: &str, start: u64) -> String {
    let middle = ["0"; 18].join(" ");
    format!("{pid} (PUBLIC (worker) x) {state} {middle} {start} 0 0\n")
}

#[test]
fn a_process_record_is_read_from_the_given_proc_root() {
    let proc = tempfile::tempdir().unwrap();
    fs::create_dir(proc.path().join("7")).unwrap();
    fs::write(proc.path().join("7/stat"), stat(7, "S", 0)).unwrap();
    fs::create_dir(proc.path().join("8")).unwrap();
    fs::write(proc.path().join("8/stat"), stat(8, "Z", 0)).unwrap();
    fs::write(proc.path().join("stat"), "cpu 0\nbtime 1000\n").unwrap();

    assert_eq!(
        ProcessIdentity::read_in(proc.path(), 7).unwrap(),
        Some(ProcessIdentity {
            pid: 7,
            started_at_ms: 1_000_000.0,
            native_start: 0,
        })
    );
    assert_eq!(ProcessIdentity::read_in(proc.path(), 8).unwrap(), None);
    assert_eq!(ProcessIdentity::read_in(proc.path(), 9).unwrap(), None);
}

#[test]
fn liveness_is_unknown_when_the_process_record_cannot_be_read() {
    let identity = ProcessIdentity {
        pid: 7,
        started_at_ms: 1_000_000.0,
        native_start: 5,
    };
    let reread = |native_start: u64| {
        move |pid: u32| -> anyhow::Result<Option<ProcessIdentity>> {
            Ok(Some(ProcessIdentity {
                pid,
                started_at_ms: 1_000_000.0,
                native_start,
            }))
        }
    };
    assert_eq!(identity.liveness_with(reread(5)), Liveness::Alive);
    assert_eq!(identity.liveness_with(reread(6)), Liveness::Dead);
    assert_eq!(identity.liveness_with(|_| Ok(None)), Liveness::Dead);
    assert_eq!(
        identity.liveness_with(|_| Err(anyhow::anyhow!("PUBLIC unreadable record"))),
        Liveness::Unknown
    );
}

#[test]
fn an_unreadable_process_record_is_an_error_rather_than_an_absent_process() {
    let proc = tempfile::tempdir().unwrap();
    // A directory in place of the record fails to read for a reason other than absence.
    fs::create_dir_all(proc.path().join("7/stat")).unwrap();

    let error = ProcessIdentity::read_in(proc.path(), 7).unwrap_err();
    let error = error.downcast_ref::<std::io::Error>().unwrap();
    assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
}
