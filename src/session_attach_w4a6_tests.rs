use super::test_helpers::{dead_worker, fixture, lifecycle};
use super::*;
use std::io;

const TEST_LIMIT: Duration = Duration::from_secs(15);
const REFUSED: &str = "PUBLIC-w4a6 output refused";
const PRESERVED: &str = "Model metadata is terminal while the session commit is incomplete. Session ownership was preserved.";
const PROMPT: &str = "PUBLIC-coverage prompt";
const CLEANUP_LINE: &str = "Recovered answer is saved; browser tab cleanup failed: Recovered observation disposition is unconfirmed";

/// Accepts output until the written text contains `needle`, then refuses that write.
struct Refuse {
    needle: &'static str,
    attempted: Vec<u8>,
}

impl Refuse {
    fn new(needle: &'static str) -> Self {
        Self {
            needle,
            attempted: Vec::new(),
        }
    }
}

impl Write for Refuse {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.attempted.extend_from_slice(bytes);
        if String::from_utf8_lossy(&self.attempted).contains(self.needle) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, REFUSED));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_cleanup_failure_after_success_is_the_error_with_optional_context() {
    let error = with_cleanup(
        Ok::<_, anyhow::Error>(1),
        Err::<(), _>(anyhow::anyhow!("PUBLIC cleanup failed")),
        Some("PUBLIC cleanup context"),
        "PUBLIC also",
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "PUBLIC cleanup context");
    assert_eq!(
        format!("{error:#}"),
        "PUBLIC cleanup context: PUBLIC cleanup failed"
    );

    let error = with_cleanup(
        Ok::<_, anyhow::Error>(1),
        Err::<(), _>(anyhow::anyhow!("PUBLIC cleanup failed")),
        None,
        "PUBLIC also",
    )
    .unwrap_err();
    assert_eq!(format!("{error:#}"), "PUBLIC cleanup failed");
}

/// A running legacy browser session whose recorded endpoint is `browser`.
fn legacy_session(store: &SessionStore, id: &str, browser: &crate::cdp::fake::Browser) -> Value {
    let dead = dead_worker();
    let hash = crate::browser::prompt_fingerprint(PROMPT, "PUBLIC-user");
    store.update(id, |_| Ok(Some(json!({
        "mode":"browser","status":"running",
        "lifecycle":{"detached":true,"workerPid":dead.pid,"workerProcessStartedAtMs":dead.started_at_ms},
        "browser":{"config":{"inputTimeoutMs":5000},"runtime":{
            "controllerPid":dead.pid,
            "chromeHost":"127.0.0.1","chromePort":browser.port,"chromeBrowserWSEndpoint":browser.browser_ws(),
            "conversationId":"public-conversation","tabUrl":"https://chatgpt.com/c/public-conversation",
            "submittedPromptHash":hash,"submittedPromptHashFormat":"original-source-v1"}}
    })))).unwrap();
    store.stored_for_update(id).unwrap()
}

#[tokio::test]
async fn a_refused_status_line_stops_legacy_recovery_before_completion() {
    // The refused line cancels the tail, completed or running, so the reattachment error is
    // returned with the write error as context.
    for completed in [true, false] {
        let browser = crate::cdp::fake::reopen_fail_close_browser(completed, true, PROMPT).await;
        let (_home, store, id) = fixture();
        let saved = legacy_session(&store, &id, &browser);
        let mut output = Refuse::new("snippet=");
        let error = tokio::time::timeout(
            TEST_LIMIT,
            recover_legacy(
                &store,
                &id,
                &saved,
                &Environment::new(),
                &CancellationToken::new(),
                &mut output,
            ),
        )
        .await
        .expect("legacy recovery did not return")
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Recovery status output failed: {REFUSED}")
        );
        let attempted = String::from_utf8(output.attempted).unwrap();
        assert!(attempted.contains("snippet="), "{attempted}");
        assert!(!attempted.contains(CLEANUP_LINE), "{attempted}");
        assert_ne!(store.require(&id).unwrap()["status"], "completed");
    }
}

#[tokio::test]
async fn attachment_continues_after_a_successful_legacy_recovery() {
    let browser = crate::cdp::fake::reopen_fail_close_browser(true, true, PROMPT).await;
    let (_home, store, id) = fixture();
    legacy_session(&store, &id, &browser);
    let mut output = Vec::new();
    let exit = tokio::time::timeout(
        TEST_LIMIT,
        attach(
            &store,
            &id,
            &AttachView {
                model: None,
                hide_prompt: true,
                render: false,
            },
            &Environment::new(),
            &CancellationToken::new(),
            &mut output,
        ),
    )
    .await
    .expect("attachment did not return")
    .unwrap();
    let text = String::from_utf8(output).unwrap();
    assert_eq!(exit, 0, "{text}");
    assert_eq!(text.matches(CLEANUP_LINE).count(), 1, "{text}");
    assert_eq!(store.require(&id).unwrap()["status"], "completed");
}

#[tokio::test]
async fn a_refused_cancellation_failure_line_is_returned() {
    let (_home, store, id) = fixture();
    let mut worker = dead_worker();
    store
        .update(&id, |_| {
            Ok(Some(json!({
                "mode": "api",
                "status": "running",
                "lifecycle": lifecycle(&worker)
            })))
        })
        .unwrap();
    let before = store.stored_for_update(&id).unwrap();
    worker.started_at_ms += 1.0;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut output = Refuse::new("Unable to request cancellation from launched worker:");
    let error = tokio::time::timeout(
        TEST_LIMIT,
        attach_launched(
            &store,
            &id,
            &worker,
            &Environment::new(),
            &cancel,
            &mut output,
        ),
    )
    .await
    .expect("cancelled launched attachment did not return")
    .unwrap_err();
    assert_eq!(error.to_string(), REFUSED);
    assert_eq!(store.stored_for_update(&id).unwrap(), before);
}

#[tokio::test]
async fn a_refused_preserved_ownership_notice_is_returned() {
    let (_home, store, id) = fixture();
    let worker = dead_worker();
    store
        .update(&id, |_| {
            Ok(Some(json!({
                "mode": "api",
                "status": "running",
                "lifecycle": lifecycle(&worker)
            })))
        })
        .unwrap();
    store
        .update_model(&id, "PUBLIC-a", &json!({"status": "completed"}))
        .unwrap();
    let before = store.stored_for_update(&id).unwrap();
    let mut output = Refuse::new(PRESERVED);
    let error = tokio::time::timeout(
        TEST_LIMIT,
        attach_launched(
            &store,
            &id,
            &worker,
            &Environment::new(),
            &CancellationToken::new(),
            &mut output,
        ),
    )
    .await
    .expect("launched attachment did not return")
    .unwrap_err();
    assert_eq!(error.to_string(), REFUSED);
    assert_eq!(store.stored_for_update(&id).unwrap(), before);
}

/// Accepts every write and runs `hook` on each flush with all bytes written so far.
#[cfg(unix)]
struct FlushHook<F> {
    bytes: Vec<u8>,
    hook: F,
}

#[cfg(unix)]
impl<F: FnMut(&[u8])> Write for FlushHook<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        (self.hook)(&self.bytes);
        Ok(())
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_requested_cancellation_is_cleared_when_a_terminal_model_preserves_ownership() {
    const LOG: &str = "PUBLIC-w4a6 last worker log";
    let (home, store, id) = fixture();
    // A live worker accepts the cancellation request, then exits before settlement.
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let worker = ProcessIdentity::read(child.id()).unwrap().unwrap();
    assert_eq!(worker.liveness(), Liveness::Alive);
    store
        .update(&id, |_| {
            Ok(Some(json!({
                "mode": "api",
                "status": "running",
                "lifecycle": lifecycle(&worker)
            })))
        })
        .unwrap();
    store
        .update_model(&id, "PUBLIC-a", &json!({"status": "completed"}))
        .unwrap();
    store
        .append_log(&id, Some("PUBLIC-a"), &format!("{LOG}\n"))
        .unwrap();
    let marker = store
        .directory(&id)
        .unwrap()
        .join(format!(".cancel-requested-{}", worker.pid));
    let mut marker_seen = false;
    let mut output = FlushHook {
        bytes: Vec::new(),
        hook: |bytes: &[u8]| {
            if !marker_seen && String::from_utf8_lossy(bytes).contains(LOG) {
                // The log drain follows the cancellation request and precedes settlement.
                marker_seen = marker.exists();
                child.kill().unwrap();
                child.wait().unwrap();
            }
        },
    };
    let cancel = CancellationToken::new();
    cancel.cancel();
    let exit = tokio::time::timeout(
        TEST_LIMIT,
        attach_launched(
            &store,
            &id,
            &worker,
            &Environment::new(),
            &cancel,
            &mut output,
        ),
    )
    .await
    .expect("launched attachment did not return")
    .unwrap();
    let text = String::from_utf8(std::mem::take(&mut output.bytes)).unwrap();
    drop(output);
    // Reap the worker even when the hook never fired; a reaped child returns its saved status.
    tokio::task::spawn_blocking(move || {
        let _ = child.kill();
        child.wait()
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(exit, 130, "{text}");
    assert!(text.contains(PRESERVED), "{text}");
    assert!(
        marker_seen,
        "cancellation was not requested before settlement"
    );
    assert!(!marker.exists(), "the cancellation request was not cleared");
    assert_eq!(store.require(&id).unwrap()["status"], "running");
    drop(home);
}
