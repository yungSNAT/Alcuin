#![cfg(target_os = "linux")]
//! Delivery through a fake `notify-send` on a private PATH, run in a child test process
//! whose environment has no notification guard. No desktop notification is shown.

use super::*;
use std::os::unix::fs::PermissionsExt;

const CHILD_ARG: &str = "--skip=PUBLIC-w4a6-notify-child";

/// Runs this test alone in a child with only PATH (and the coverage profile) set, where
/// `notify-send` is a script that records its arguments and exits with `exit_code`.
async fn deliver_through_fake(exit_code: i32) -> (std::process::Output, Option<String>) {
    let directory = tempfile::tempdir().expect("create the fake notifier directory");
    let recorded = directory.path().join("args");
    let script = directory.path().join("notify-send");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit {exit_code}\n",
        recorded.display()
    );
    tokio::task::spawn_blocking(move || {
        std::fs::write(&script, body).expect("write the fake notifier");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
            .expect("make the fake notifier executable");
    })
    .await
    .expect("set up the fake notifier");
    let (_, module) = module_path!()
        .split_once("::")
        .expect("the test module is below the crate root");
    let test_name = format!("{module}::completion_delivers_through_the_platform_notifier");
    let mut child =
        tokio::process::Command::new(std::env::current_exe().expect("locate the test executable"));
    child
        .env_clear()
        .env("PATH", directory.path())
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .current_dir(directory.path())
        .args(["--exact", test_name.as_str(), "--nocapture", CHILD_ARG]);
    let output = tokio::time::timeout(Duration::from_secs(30), child.output())
        .await
        .expect("the isolated test finishes")
        .expect("run the isolated test");
    let recorded = tokio::task::spawn_blocking(move || std::fs::read_to_string(recorded).ok())
        .await
        .expect("read the recorded arguments");
    (output, recorded)
}

#[tokio::test]
async fn completion_delivers_through_the_platform_notifier() {
    if std::env::args_os().any(|arg| arg == CHILD_ARG) {
        assert!(!disabled_here(), "an empty environment must allow delivery");
        let metadata = json!({
            "id": "PUBLIC-run",
            "notifications": {"enabled": true, "sound": false}
        });
        completed(&metadata, "PUBLIC answer").await;
        return;
    }

    let (output, recorded) = deliver_through_fake(0).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "isolated test failed: {stderr}");
    assert!(!stderr.contains("notify skipped"), "{stderr}");
    assert_eq!(
        recorded.as_deref(),
        Some(
            "--app-name=Alcuin\n--\nAlcuin\u{1f9ff} finished\n\
             PUBLIC-run \u{b7} 13 chars \u{b7} PUBLIC answer\n"
        )
    );

    // A failing notifier is reported on stderr and never fails the run.
    let (output, recorded) = deliver_through_fake(3).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "isolated test failed: {stderr}");
    assert!(recorded.is_some(), "the failing notifier still ran");
    assert!(
        stderr.contains("(notify skipped: notifier exited with exit status: 3)"),
        "{stderr}"
    );
}
