//! Coverage tests for `turn_retry`: menu timeout and log/patch error paths.
use super::*;
use crate::browser_runner::cov_support_tests::{
    CONV_ID, ChatgptSetup, assert_err_contains, assert_io_err, block_store_writes,
    unblock_store_writes, write_locks_path,
};
use crate::cdp::fake::{Reply, peer};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone, Copy)]
enum Mode {
    MenuTimeout,
    RuntimePatchError,
    RetryLogError,
    StandsLogError,
}

async fn run_case(mode: Mode) -> Result<bool> {
    let target_id = "PUBLIC-target-retry";
    let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
    let menu_reads = Arc::new(AtomicUsize::new(0));
    let menu_reads_cb = menu_reads.clone();
    let store_slot = Arc::new(std::sync::Mutex::new(None::<SessionStore>));
    let store_cb = store_slot.clone();
    let blocked = Arc::new(AtomicBool::new(false));
    let blocked_cb = blocked.clone();
    let (browser, _task) = peer(Duration::from_secs(2), move |req| {
        match req.method.as_str() {
            "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
            "Target.getTargetInfo" => Reply::Result(json!({
                "targetInfo": {"targetId": target_id, "type": "page", "url": url, "attached": true}
            })),
            "Input.dispatchMouseEvent" => Reply::Result(json!({})),
            "Runtime.evaluate" => {
                let expr = req.params["expression"].as_str().unwrap_or("");
                if expr.contains("alcuin-dom:temporary-chat") {
                    Reply::value(json!({"state": true}))
                } else if expr.contains("alcuin-dom:turn-retry") {
                    let arg = req.arg();
                    match mode {
                        Mode::MenuTimeout => {
                            if arg["menu"] == true {
                                menu_reads_cb.fetch_add(1, Ordering::SeqCst);
                                Reply::value(json!({"ok": false, "failed": true}))
                            } else {
                                Reply::value(json!({
                                    "ok": true, "failed": true, "menu": true,
                                    "x": 1, "y": 1, "baseline": 0, "label": "Regenerate"
                                }))
                            }
                        }
                        Mode::StandsLogError => Reply::value(json!({"ok": false, "failed": true})),
                        Mode::RuntimePatchError | Mode::RetryLogError => Reply::value(json!({
                            "ok": true, "failed": true, "menu": false,
                            "x": 3, "y": 3, "baseline": 0, "label": "Retry"
                        })),
                    }
                } else if expr.contains("alcuin-dom:submission") {
                    Reply::value(json!(true))
                } else if expr.contains("alcuin-dom:ui-warnings") || req.arg() == json!({}) {
                    Reply::value(json!({}))
                } else {
                    if matches!(mode, Mode::RuntimePatchError)
                        && !blocked_cb.swap(true, Ordering::SeqCst)
                    {
                        let store = store_cb.lock().unwrap().clone().unwrap();
                        block_store_writes(&store);
                    }
                    Reply::value(json!(true))
                }
            }
            _ => Reply::ok(),
        }
    })
    .await;

    let options = json!({"prompt": "PUBLIC retry prompt", "model": "gpt-6-pro", "mode": "browser"});
    let setup = ChatgptSetup::new("127.0.0.1", target_id, options, browser, |_, _, _, _| {
        json!({})
    })
    .await;
    let session_dir = setup.store.directory(&setup.id).unwrap();
    *store_slot.lock().unwrap() = Some(setup.store.clone());
    let context = read_recovery::Context::capture(
        &setup.store,
        &setup.id,
        &setup.witness,
        &setup.committed,
        &setup.target,
        &setup.endpoint,
        TargetAuthority::Created(Some(&setup.creator)),
        &setup.reservation,
    )
    .unwrap();
    let log_path = session_dir.join("models").join(format!(
        "{}.log",
        crate::sessions::safe_model_slug("gpt-6-pro")
    ));
    if matches!(mode, Mode::StandsLogError | Mode::RetryLogError) {
        let _ = fs::remove_file(&log_path);
        fs::create_dir_all(&log_path).unwrap();
    }
    let outcome = attempt(
        &setup.store,
        &setup.id,
        &setup.witness,
        &context,
        &setup.reservation,
        &setup.receipt,
        &setup.limits,
        &setup.cancel,
    )
    .await;
    if matches!(mode, Mode::RuntimePatchError) {
        unblock_store_writes(&write_locks_path(&setup.store));
        assert!(
            blocked.load(Ordering::SeqCst),
            "RuntimePatchError fault-injection callback did not fire"
        );
    }
    if matches!(mode, Mode::MenuTimeout) {
        assert!(
            menu_reads.load(Ordering::SeqCst) >= 1,
            "MenuTimeout never polled menu item"
        );
        let log_text = fs::read_to_string(&log_path).unwrap();
        assert!(
            log_text.contains("its menu offered no Try again"),
            "MenuTimeout log missing timeout reason: {log_text}"
        );
    }
    outcome
}

#[tokio::test]
async fn turn_retry_covers_menu_timeout_and_log_or_patch_errors() {
    assert!(!run_case(Mode::MenuTimeout).await.unwrap());
    assert_err_contains(
        run_case(Mode::StandsLogError).await,
        "StandsLogError",
        "Session write requires a native regular file",
    );
    assert_io_err(run_case(Mode::RuntimePatchError).await, "RuntimePatchError");
    assert_err_contains(
        run_case(Mode::RetryLogError).await,
        "RetryLogError",
        "Session write requires a native regular file",
    );
}
