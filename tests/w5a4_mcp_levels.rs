//! A client's `logging/setLevel` above info silences the info-level run log, and info restores
//! it. Each server process has one level, so this runs in its own `alcuin-mcp` child.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[test]
fn a_level_above_info_silences_run_log_notifications_until_info_is_set_again() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_alcuin-mcp"))
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .envs(std::env::var_os("SystemRoot").map(|value| ("SystemRoot", value)))
        .env("ORACLE_DISABLE_NOTIFICATIONS", "1")
        .env("ORACLE_HOME_DIR", home.path())
        .env("USERPROFILE", home.path())
        .env("HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    // Returns the response with this id and the log notifications that preceded it.
    let mut receive = |id: i64| {
        let mut logged = Vec::new();
        loop {
            let mut line = String::new();
            assert_ne!(output.read_line(&mut line).unwrap(), 0, "MCP child exited");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == id {
                return (frame, logged);
            }
            if frame["method"] == "notifications/message" {
                logged.push(frame["params"]["data"]["text"].clone());
            }
        }
    };
    let mut send = |message: Value| {
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    };
    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"PUBLIC","version":"0.0.0"}}}),
    );
    assert_eq!(
        receive(1).0["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let dry_run = json!({"name":"consult","arguments":{"prompt":"PUBLIC synthetic consultation prompt","engine":"api","dryRun":true}});
    for (id, level, forwarded) in [(2, "error", false), (4, "info", true)] {
        send(json!({"jsonrpc":"2.0","id":id,"method":"logging/setLevel","params":{"level":level}}));
        let (set, _) = receive(id);
        assert!(set.get("result").is_some(), "{set}");
        send(json!({"jsonrpc":"2.0","id":id + 1,"method":"tools/call","params":dry_run}));
        let (frame, logged) = receive(id + 1);
        assert_eq!(
            frame["result"]["structuredContent"]["status"], "dry-run",
            "{frame}"
        );
        let summary = logged.iter().any(|text| {
            text.as_str()
                .is_some_and(|text| text.starts_with("[dry-run] Alcuin ("))
        });
        assert_eq!(summary, forwarded, "level {level} forwarded {logged:?}");
        assert_eq!(logged.is_empty(), !forwarded, "level {level}: {logged:?}");
    }
    drop(input);
    assert!(child.wait().is_ok());
}
