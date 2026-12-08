//! An `alcuin-mcp` installed without its CLI refuses a detached consult and names the missing
//! sibling.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[test]
fn a_detached_consult_from_a_lone_mcp_binary_names_the_missing_cli() {
    let home = tempfile::tempdir().unwrap();
    let source = std::path::Path::new(env!("CARGO_BIN_EXE_alcuin-mcp"));
    let lone = home.path().join(source.file_name().unwrap());
    std::fs::copy(source, &lone).unwrap();
    let mut command = Command::new(&lone);
    command
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .envs(std::env::var_os("SystemRoot").map(|value| ("SystemRoot", value)))
        .env("ORACLE_DISABLE_NOTIFICATIONS", "1")
        .env("ORACLE_HOME_DIR", home.path())
        .env("USERPROFILE", home.path())
        .env("HOME", home.path())
        .env("AZURE_OPENAI_ENDPOINT", "http://127.0.0.1:9")
        .env("AZURE_OPENAI_DEPLOYMENT", "PUBLIC-deployment")
        .env("AZURE_OPENAI_API_KEY", "PUBLIC-SYNTHETIC-KEY");
    let mut child = command
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut receive = |id: i64| loop {
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0, "MCP child exited");
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["id"] == id {
            return frame;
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
        receive(1)["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    send(
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":"PUBLIC synthetic consultation prompt","engine":"api","waitForCompletion":false}}}),
    );
    let frame = receive(2);
    assert_eq!(frame["result"]["isError"], true, "{frame}");
    let refused = frame["result"]["content"][0]["text"].as_str().unwrap();
    // The sibling is named beside the copy; the directory prefix may be spelt differently.
    assert!(
        refused.starts_with("The CLI ")
            && refused.contains(&format!(
                "alcuin{} is missing beside",
                std::env::consts::EXE_SUFFIX
            )),
        "{refused}"
    );
    drop(input);
    assert!(child.wait().is_ok());
}
