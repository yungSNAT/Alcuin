#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn packaged_cli_reports_which_smoke_check_failed() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "alcuin-package-test-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir(&root).unwrap();
    let _cleanup = TempDir(root.clone());
    let server = root.join("alcuin-mcp.exe");
    script(
        &root.join("alcuin.exe"),
        r#"#!/bin/sh
case "$#" in
  1) [ "$1" = --version ] || exit 64
     printf '%s\n' "$FIXTURE_VERSION" ;;
  7) [ "$1 $2 $3 $4" = '--dry-run summary --files-report -p' ] &&
     [ "$5" = 'Smoke test' ] && [ "$6" = --file ] && [ "$7" = smoke.rs ] && [ -f "$7" ] || exit 64
     printf '%s\n' "$FIXTURE_SUMMARY" ;;
  *) exit 64 ;;
esac
exit "$FIXTURE_CLI_EXIT"
"#,
    );
    script(
        &server,
        r#"#!/bin/sh
for method in initialize notifications/initialized tools/list; do
  IFS= read -r request || exit 65
  case "$request" in *'"method"'*"\"$method\""*) ;; *) exit 65 ;; esac
done
printf '%s\n' "$FIXTURE_REPLY"
exit "$FIXTURE_SERVER_EXIT"
"#,
    );
    let identity = r#"{"serverInfo":{"name":"alcuin-mcp","version":"9.8.7"}}"#;
    let tools = ["consult", "ground", "project_sources", "sessions", "wait"]
        .map(|name| format!(r#"{{"name":"{name}"}}"#))
        .join(",");
    let replies = format!("{identity}\n{{\"tools\":[{tools}]}}");
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_alcuin-smoke"));
        cmd.env_clear()
            .env("TMPDIR", &root)
            .env("FIXTURE_VERSION", "9.8.7")
            .env("FIXTURE_SUMMARY", "Alcuin (9.8.7) smoke.rs")
            .env("FIXTURE_REPLY", &replies)
            .env("FIXTURE_CLI_EXIT", "0")
            .env("FIXTURE_SERVER_EXIT", "0");
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", profile);
        }
        cmd
    };

    let usage = command().output().unwrap();
    assert_eq!(usage.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&usage.stderr).contains("Usage: alcuin-smoke"));

    let success = command().arg(&root).arg("9.8.7").output().unwrap();
    assert!(
        success.status.success(),
        "{}",
        String::from_utf8_lossy(&success.stderr)
    );
    assert!(String::from_utf8_lossy(&success.stdout).contains("smoke test passed:"));

    for (field, value, expected) in [
        (
            "FIXTURE_VERSION",
            "0.0.1",
            "alcuin --version printed \"0.0.1\"",
        ),
        (
            "FIXTURE_SUMMARY",
            "Alcuin (9.8.7)",
            "the dry run does not mention \"smoke.rs\"",
        ),
        ("FIXTURE_CLI_EXIT", "3", "exited with exit status: 3"),
        ("FIXTURE_REPLY", "{}", "alcuin-mcp did not answer with"),
        (
            "FIXTURE_REPLY",
            identity,
            "alcuin-mcp does not list the consult tool",
        ),
        (
            "FIXTURE_SERVER_EXIT",
            "4",
            "alcuin-mcp exited with exit status: 4",
        ),
    ] {
        let output = command()
            .arg(&root)
            .arg("9.8.7")
            .arg(&server)
            .env(field, value)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{field}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{field}: {stderr}");
    }
}
