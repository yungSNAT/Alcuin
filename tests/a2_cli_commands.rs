//! Command paths of the CLI dispatcher run through the built binary.
use alcuin::{sessions::SessionStore, storage};
use serde_json::json;
use std::{path::Path, process::Command};

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_alcuin"));
    command
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .env("ORACLE_DISABLE_NOTIFICATIONS", "1")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("ORACLE_HOME_DIR", home)
        .current_dir(home);
    command
}
fn cli(home: &Path, args: &[&str]) -> std::process::Output {
    command(home).args(args).output().unwrap()
}
fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}
fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n")
}
fn refused(output: &std::process::Output, message: &str) {
    assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
    assert_eq!(stderr(output), format!("✖ {message}\n"));
}

#[test]
fn docs_check_prints_its_text_summary_without_json() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("good.md"), "alcuin doctor --json\n").unwrap();
    std::fs::write(home.path().join("bad.md"), "alcuin status --json\n").unwrap();
    let output = cli(home.path(), &["docs", "check", "--docs-path", "good.md"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.starts_with("Docs/help check: ok ("), "{text}");
    assert!(text.ends_with(" files)\n"), "{text}");
    let output = cli(home.path(), &["docs", "check", "--docs-path", "bad.md"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.starts_with("Docs/help drift:\n- "), "{text}");
    assert!(text.contains("bad.md"), "{text}");
}

#[test]
fn status_refuses_ids_with_cleanup_or_tab_listing_and_the_old_clear_spelling() {
    let home = tempfile::tempdir().unwrap();
    refused(
        &cli(home.path(), &["status", "PUBLIC-id", "--clear"]),
        "Cannot combine a session ID with --clear. Remove the ID to delete cached sessions.",
    );
    refused(
        &cli(home.path(), &["status", "PUBLIC-id", "--browser-tabs"]),
        "Cannot combine a session ID with --browser-tabs. Remove the ID to inspect live browser tabs.",
    );
    refused(
        &cli(home.path(), &["status", "clear"]),
        "Session cleanup now uses --clear. Run \"alcuin status --clear --hours <n>\" instead.",
    );
}

#[test]
fn status_browser_tabs_reports_when_no_known_endpoint_has_a_tab() {
    let home = tempfile::tempdir().unwrap();
    let output = cli(home.path(), &["status", "--browser-tabs"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "No live ChatGPT tabs found on known Chrome DevTools endpoints.\n"
    );
}

#[test]
fn status_names_a_follow_up_parent_created_outside_the_window() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    store.ensure_storage().unwrap();
    let dir = store.directory("public-parent").unwrap();
    storage::private_dir(&dir).unwrap();
    storage::atomic_json(
        &dir.join("meta.json"),
        &json!({"id":"public-parent","status":"completed","mode":"api","createdAt":"2020-01-01T00:00:00.000Z",
            "options":{"prompt":"PUBLIC parent","model":"gpt-6-astra"},"response":{"id":"resp_public_parent_0001"}}),
    )
    .unwrap();
    store
        .create(
            json!({"prompt":"PUBLIC child","model":"gpt-6-astra","mode":"api",
                "previousResponseId":"resp_public_parent_0001"}),
            home.path(),
            None,
        )
        .unwrap();
    let output = cli(home.path(), &["status"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = stdout(&output);
    // The parent is outside the 24-hour window, so it is not listed, yet the child names it.
    assert!(text.contains(" <- public-parent"), "{text}");
    assert!(
        !text
            .lines()
            .any(|line| line.trim_start().starts_with("public-parent")),
        "{text}"
    );
}

#[test]
fn serve_reads_its_profile_and_configured_capacity_before_the_token_check() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.json"),
        serde_json::to_vec(&json!({"browser":{"maxConcurrentTabs":3}})).unwrap(),
    )
    .unwrap();
    refused(
        &cli(
            home.path(),
            &[
                "serve",
                "--manual-login-profile-dir",
                "PUBLIC-profile",
                "--token",
                "PUBLIC-token",
                "--token-file",
                "PUBLIC-token-file",
            ],
        ),
        "Use --token or --token-file, not both.",
    );
}

#[test]
fn project_sources_refuse_invalid_size_and_tab_limits_before_any_browser() {
    let home = tempfile::tempdir().unwrap();
    let output = cli(
        home.path(),
        &["project-sources", "--max-file-size-bytes", "PUBLIC", "list"],
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).starts_with("✖ max-file-size-bytes must be a positive integer"),
        "{}",
        stderr(&output)
    );
    refused(
        &cli(
            home.path(),
            &[
                "project-sources",
                "--browser-inline-cookies",
                "PUBLIC-cookies",
                "--max-file-size-bytes",
                "0",
                "list",
            ],
        ),
        "max-file-size-bytes must be positive",
    );
    refused(
        &cli(
            home.path(),
            &[
                "project-sources",
                "--browser-max-concurrent-tabs",
                "0",
                "list",
            ],
        ),
        "--browser-max-concurrent-tabs must be a positive integer.",
    );
}

#[test]
fn doctor_provider_and_no_azure_override_a_configured_azure_endpoint() {
    let home = tempfile::tempdir().unwrap();
    let doctor = |args: &[&str]| {
        command(home.path())
            .env("AZURE_OPENAI_ENDPOINT", "https://public-azure.invalid")
            .args(["doctor", "--providers"])
            .args(args)
            .output()
            .unwrap()
    };
    let azure = doctor(&[]);
    assert_eq!(azure.status.code(), Some(1), "{}", stderr(&azure));
    assert!(
        stdout(&azure).starts_with(
            "Provider readiness\n\ngpt-6-astra: not ready\n  provider: Azure OpenAI\n"
        ),
        "{}",
        stdout(&azure)
    );
    for args in [&["--provider", "openai"][..], &["--no-azure"][..]] {
        let output = doctor(args);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert!(
            stdout(&output).starts_with(
                "Provider readiness\n\ngpt-6-astra: not ready\n  provider: OpenAI\n  base: api.openai.com\n  key: missing\n"
            ),
            "{args:?}: {}",
            stdout(&output)
        );
    }
}

#[test]
fn an_api_run_without_an_azure_endpoint_refuses_before_any_request() {
    let home = tempfile::tempdir().unwrap();
    refused(
        &cli(
            home.path(),
            &["-p", "PUBLIC azure prompt", "--provider", "azure"],
        ),
        "--provider azure requires --azure-endpoint or AZURE_OPENAI_ENDPOINT.",
    );
}

#[test]
fn browser_health_reads_the_configured_thinking_time() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.json"),
        serde_json::to_vec(&json!({"browser":{"thinkingTime":"PUBLIC-unknown"}})).unwrap(),
    )
    .unwrap();
    refused(
        &cli(home.path(), &["browser-health", "--json"]),
        "Unknown browser thinking time",
    );
}

#[test]
fn browser_health_forwards_configured_remote_chrome_from_config() {
    let home = tempfile::tempdir().unwrap();
    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = unused.local_addr().unwrap().port();
    drop(unused);
    std::fs::write(
        home.path().join("config.json"),
        serde_json::to_vec(&json!({
            "browser": {
                "remoteChrome": {"host": "127.0.0.1", "port": port},
                "remoteChromeBrowserWSEndpoint": format!("ws://127.0.0.1:{port}/devtools/browser/REMOTE")
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let output = cli(home.path(), &["browser-health", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(parsed["status"], "controls_broken");
    assert_eq!(parsed["reason"], "remote_chrome_unreachable");
    assert_eq!(parsed["observations"]["browserConnected"], false);
    assert_eq!(parsed["cleanupComplete"], true);

    // String `remoteChrome` without `remoteChromeBrowserWSEndpoint`.
    std::fs::write(
        home.path().join("config.json"),
        serde_json::to_vec(&json!({
            "browser": {"remoteChrome": format!("127.0.0.1:{port}")}
        }))
        .unwrap(),
    )
    .unwrap();
    let string_output = cli(home.path(), &["browser-health", "--json"]);
    assert_eq!(
        string_output.status.code(),
        Some(1),
        "{}",
        stderr(&string_output)
    );
    let string_parsed: serde_json::Value = serde_json::from_str(&stdout(&string_output)).unwrap();
    assert_eq!(string_parsed["reason"], "remote_chrome_unreachable");

    // Explicit `remoteChrome: null` takes the non-object branch cleanly.
    std::fs::write(
        home.path().join("config.json"),
        serde_json::to_vec(&json!({
            "browser": {"remoteChrome": null, "thinkingTime": "PUBLIC-unknown"}
        }))
        .unwrap(),
    )
    .unwrap();
    refused(
        &cli(home.path(), &["browser-health", "--json"]),
        "Unknown browser thinking time",
    );
}

#[cfg(not(windows))]
#[test]
fn the_window_keeper_entry_checks_its_identity_and_readiness_path() {
    let home = tempfile::tempdir().unwrap();
    let ready = home.path().join("PUBLIC-ready");
    let ready_arg = ready.to_str().unwrap();
    // Clap requires --keeper-ready with --exec-window-keeper, so the identity is parsed first.
    let output = cli(
        home.path(),
        &["--exec-window-keeper", "{", "--keeper-ready", ready_arg],
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("EOF while parsing"),
        "{}",
        stderr(&output)
    );
    let identity =
        serde_json::to_string(&alcuin::process::ProcessIdentity::current().unwrap()).unwrap();
    refused(
        &cli(
            home.path(),
            &[
                "--exec-window-keeper",
                &identity,
                "--keeper-ready",
                ready_arg,
            ],
        ),
        "The Chrome window keeper is only supported on Windows",
    );
    assert!(!ready.exists());
}

#[cfg(unix)]
#[test]
fn a_non_utf8_argument_is_left_to_the_parser_error() {
    use std::os::unix::ffi::OsStrExt;
    let home = tempfile::tempdir().unwrap();
    let output = command(home.path())
        .arg(std::ffi::OsStr::from_bytes(b"PUBLIC-\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("invalid UTF-8"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn browser_health_prints_its_text_summary_without_json() {
    let home = tempfile::tempdir().unwrap();
    let profile = home.path().join("PUBLIC text health profile");
    let missing = home.path().join("PUBLIC missing Chrome");
    let output = command(home.path())
        .args(["browser-health", "--browser-chrome-path"])
        .arg(&missing)
        .arg("--browser-manual-login-profile-dir")
        .arg(&profile)
        // A hang guard: the missing executable fails right after admission, well inside it.
        .args(["--browser-timeout", "120s"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.starts_with("Browser health: controls_broken"),
        "{text}"
    );
    assert!(text.contains("cleanup confirmed."), "{text}");
    assert!(serde_json::from_str::<serde_json::Value>(text.trim()).is_err());
}
