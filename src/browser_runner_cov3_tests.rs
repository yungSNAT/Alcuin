//! Unit coverage tests for `browser_runner` pure helpers and capture verification.
use super::*;
use crate::config::Environment;

#[test]
fn gate_tunables_answer_timeout_and_slot_wait_cover_edge_values() {
    let env = Environment::from([
        ("ORACLE_BAR_CONFIRM_CYCLES".into(), "0.5".into()),
        ("ORACLE_TERMINAL_MIN_STABLE_MS".into(), "250.9".into()),
    ]);
    assert_eq!(gate_tunables(&env), (0, 250));

    let bad = Environment::from([
        ("ORACLE_BAR_CONFIRM_CYCLES".into(), "not-a-number".into()),
        ("ORACLE_TERMINAL_MIN_STABLE_MS".into(), " ".into()),
    ]);
    let defaults = RunnerLimits::default();
    assert_eq!(
        gate_tunables(&bad),
        (defaults.confirm_cycles, defaults.stable_ms)
    );

    assert_eq!(
        answer_timeout(&json!({"researchMode": "deep"})),
        Duration::from_millis(2_400_000)
    );
    assert_eq!(answer_timeout(&json!({})), Duration::from_millis(1_200_000));
    assert_eq!(
        answer_timeout(&json!({"timeoutMs": 5000})),
        Duration::from_millis(5000)
    );
    assert_eq!(
        slot_wait(&json!({})),
        Duration::from_millis(DEFAULT_SLOT_WAIT_MS)
    );
    assert_eq!(
        slot_wait(&json!({"slotWaitMs": 9000})),
        Duration::from_millis(9000)
    );
}

#[test]
fn stream_end_line_and_captured_cover_all_variants() {
    let ended = stream_end_line(
        &json!({"state": "ended", "ms": 420, "fetch": "native"}),
        500,
    );
    assert!(ended.contains("ended 420 ms after send; fetch looked native; gate confirmed 500 ms"));

    let pending = stream_end_line(
        &json!({"state": "pending", "ms": null, "fetch": "wrapped"}),
        600,
    );
    assert!(pending.contains("pending; fetch looked wrapped; gate confirmed 600 ms"));

    let unavail = stream_end_line(&json!({"state": "unavailable", "ms": null}), 700);
    assert!(unavail.contains("unavailable; gate confirmed 700 ms"));

    let fallback = stream_end_line(&json!({"state": "other", "ms": 10}), 800);
    assert!(fallback.contains("not observed; gate confirmed 800 ms"));

    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path().join("sessions"));
    let created = store
        .create(
            json!({"prompt": "PUBLIC cap", "model": "gpt-6-pro"}),
            temp.path(),
            None,
        )
        .unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    let err = captured(&store, &id).expect_err("missing-captured-answer should fail");
    assert!(
        format!("{err:#}").contains("captured")
            || format!("{err:#}").contains("missing")
            || format!("{err:#}").contains("invalid"),
        "missing-captured-answer unexpected error: {err:#}"
    );

    let cancel = CancellationToken::new();
    let receipt =
        artifacts::capture(&store, &id, "answer.md", b"PUBLIC captured body", &cancel).unwrap();
    store
        .update(&id, |_| Ok(Some(json!({"capturedAnswer": receipt}))))
        .unwrap();
    assert_eq!(captured(&store, &id).unwrap(), b"PUBLIC captured body");
}
