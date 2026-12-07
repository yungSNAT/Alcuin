//! A compiled `alcuin serve` that reports its tab-capped admission and generated token, then
//! stops cleanly on SIGTERM.
#![cfg(unix)]
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::test]
async fn a_capped_service_with_a_generated_token_stops_cleanly_on_termination() {
    let home = tempfile::tempdir().unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_alcuin"))
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .env("ORACLE_DISABLE_NOTIFICATIONS", "1")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("ORACLE_HOME_DIR", home.path())
        .env("ORACLE_BROWSER_MAX_CONCURRENT_TABS", "1")
        .current_dir(home.path())
        .kill_on_drop(true)
        .args(["serve", "--browser-attach-running", "--host", "127.0.0.1"])
        .args(["--port", "0", "--max-concurrent-runs", "3"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let identity = alcuin::process::ProcessIdentity::read(child.id().unwrap())
        .unwrap()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut lines = vec![];
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(line) = reader.next_line().await.unwrap() {
            let done = line.starts_with("Leave this terminal running");
            lines.push(line);
            if done {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("serve did not start: {lines:?}"));
    assert_eq!(
        lines[1],
        "[serve] Admitting 1 concurrent run(s): the host tab cap is lower than the requested 3.",
        "{lines:?}"
    );
    let token = lines
        .iter()
        .find_map(|line| line.strip_prefix("Access token: "))
        .unwrap_or_else(|| panic!("{lines:?}"));
    assert!(
        !token.is_empty() && token != "supplied (not printed)",
        "{lines:?}"
    );
    // SAFETY: this unreaped child and its verified native identity belong to the fixture.
    assert_eq!(unsafe { libc::kill(identity.pid as i32, libc::SIGTERM) }, 0);
    let stopped = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(stopped.success());
}
