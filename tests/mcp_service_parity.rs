//! MCP service parity with the reference server: synthetic sessions, local stubs and no real
//! credentials or provider requests.
use alcuin::{
    config::Environment,
    execution,
    mcp::{AlcuinMcp, add_summaries, log_tail},
    sessions::SessionStore,
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

fn server(home: &Path, mut env: Environment) -> AlcuinMcp {
    // The user home bounds the project-config walk, so no real configuration is read.
    for key in ["HOME", "USERPROFILE"] {
        env.entry(key.into())
            .or_insert_with(|| home.to_string_lossy().into_owned());
    }
    AlcuinMcp {
        store: SessionStore::new(home),
        cwd: home.into(),
        env,
    }
}
fn text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}
async fn call(server: &AlcuinMcp, name: &str, input: Value) -> anyhow::Result<String> {
    server
        .invoke(name, input, &CancellationToken::new())
        .await
        .map(|result| text(&result))
}
/// An environment in which no Chrome installation can be found.
fn chromeless(home: &Path) -> Environment {
    let empty = home.join("PUBLIC-no-programs");
    std::fs::create_dir_all(&empty).unwrap();
    let path = empty.to_string_lossy().into_owned();
    Environment::from([
        ("ProgramFiles".into(), path.clone()),
        ("ProgramFiles(x86)".into(), path.clone()),
        ("LOCALAPPDATA".into(), path.clone()),
        ("HOME".into(), path.clone()),
        ("PATH".into(), path),
    ])
}
/// Serves canned HTTP replies, one per connection, and records each request.
fn stub(replies: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let record = seen.clone();
    std::thread::spawn(move || {
        for (status, body) in replies {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let mut request = vec![];
            let mut buffer = [0; 4096];
            loop {
                let count = socket.read(&mut buffer).unwrap_or(0);
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
                let text = String::from_utf8_lossy(&request);
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|n| n.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            record
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&request).into_owned());
            let _ = socket.write_all(
                format!(
                    "HTTP/1.1 {status} PUBLIC\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    (address, seen)
}
fn azure(endpoint: &str) -> Environment {
    Environment::from([
        ("AZURE_OPENAI_ENDPOINT".into(), endpoint.into()),
        ("AZURE_OPENAI_DEPLOYMENT".into(), "PUBLIC-deployment".into()),
        ("AZURE_OPENAI_API_KEY".into(), "PUBLIC-SYNTHETIC-KEY".into()),
        ("ORACLE_DISABLE_NOTIFICATIONS".into(), "1".into()),
    ])
}
const PROMPT: &str = "PUBLIC synthetic consultation prompt for parity";

#[test]
fn startup_failure_uses_the_reference_prefix_and_exit_code() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_alcuin-mcp"))
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("oracle-mcp exited with an error: "),
        "{stderr}"
    );
    assert_eq!(output.status.code(), Some(1));
}

#[tokio::test]
async fn dry_runs_print_the_reference_summary_resolved_lines_and_guidance() {
    let home = tempfile::tempdir().unwrap();
    let config = json!({"browser":{"manualLogin":true,"manualLoginProfileDir":"PUBLIC-profile","chatgptUrl":"https://chatgpt.com/g/g-p-PUBLIC/project"}});
    let input = json!({"prompt":PROMPT,"engine":"browser","browserFollowUps":["PUBLIC follow-up"]});
    let request = execution::resolve(&input, &config, &Environment::new(), home.path()).unwrap();
    let resolved = execution::dry_run_resolved(&request);
    let lines = execution::dry_run_lines(&resolved);
    for expected in [
        "  browser manual login: yes",
        "  browser profile: PUBLIC-profile",
        "  ChatGPT URL: https://chatgpt.com/g/g-p-PUBLIC/project",
        "  browser attachments: auto",
        "  browser bundle files: no",
        "  follow-ups: 1",
        "  guidance: Manual-login browser mode uses Alcuin's private Chrome profile at PUBLIC-profile, separate from your normal Chrome profile.",
        "  guidance: First-time setup: run alcuin --engine browser --browser-manual-login --browser-keep-browser --browser-manual-login-profile-dir \"PUBLIC-profile\" -p \"Reply with OK.\", sign into ChatGPT in that window, then retry the consult.",
        "  guidance: This ChatGPT project URL is persistent. Project Sources should be mutated only by the project_sources tool with confirmMutation:true.",
        "  guidance: This is a multi-turn browser consult; all follow-ups stay in one ChatGPT conversation.",
    ] {
        assert!(
            lines.iter().any(|line| line == expected),
            "{expected}\n{lines:#?}"
        );
    }
    let server = server(home.path(), Environment::new());
    let browser = call(
        &server,
        "consult",
        json!({"prompt":PROMPT,"engine":"browser","dryRun":true}),
    )
    .await
    .unwrap();
    assert!(
        browser.starts_with("[dry-run] Alcuin (")
            && browser.contains(") would launch browser mode ("),
        "{browser}"
    );
    assert!(browser.contains("\n[dry-run] No files attached.\n[dry-run] MCP resolved request:\n"));
    assert!(
        !browser.contains("[preview]") && !browser.contains(PROMPT),
        "{browser}"
    );
    let api = call(
        &server,
        "consult",
        json!({"prompt":PROMPT,"engine":"api","dryRun":true}),
    )
    .await
    .unwrap();
    assert!(
        api.starts_with("[dry-run] Alcuin (") && api.contains(" would call gpt-6-astra with ~"),
        "{api}"
    );
    assert!(api.contains("[dry-run] No files matched the provided --file patterns.\n[dry-run] MCP resolved request:\n"));
}

#[tokio::test]
async fn an_api_dry_run_refuses_a_base_url_the_run_refuses() {
    let home = tempfile::tempdir().unwrap();
    let server = server(
        home.path(),
        Environment::from([(
            "OPENAI_BASE_URL".into(),
            "https://gateway.invalid/v1".into(),
        )]),
    );
    let error = call(
        &server,
        "consult",
        json!({"prompt":PROMPT,"engine":"api","dryRun":true}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(
        error,
        "--reasoning-mode requires the OpenAI or Azure OpenAI Responses API; OpenRouter and custom --base-url routes use the Chat Completions adapter."
    );
}

#[tokio::test]
async fn a_config_file_that_fails_to_load_refuses_the_call() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    let server = server(home.path(), Environment::new());
    for (raw, reason) in [
        ("{ engine: ", "invalid JSON5 configuration"),
        ("[]", "config must be an object"),
    ] {
        std::fs::write(&path, raw).unwrap();
        for (tool, input) in [
            (
                "consult",
                json!({"prompt":PROMPT,"engine":"api","dryRun":true}),
            ),
            ("project_sources", json!({"operation":"list","dryRun":true})),
        ] {
            let error = call(&server, tool, input).await.unwrap_err().to_string();
            assert_eq!(
                error,
                format!(
                    "Failed to read {}: {reason}. Fix or remove that file, then retry.",
                    path.display()
                )
            );
        }
    }
}

#[tokio::test]
async fn validation_and_engine_texts_match_the_reference() {
    let home = tempfile::tempdir().unwrap();
    let server = server(home.path(), Environment::new());
    for (tool, input, expected) in [
        ("consult", json!({"prompt":""}), "Prompt is required."),
        (
            "chatgpt_image",
            json!({"prompt":PROMPT}),
            "Unknown MCP tool",
        ),
        ("wait", json!({"id":""}), "Session id is required."),
        (
            "consult",
            json!({"prompt":PROMPT,"PUBLIC":true}),
            "Unrecognized key(s) in object: 'PUBLIC'",
        ),
        (
            "project_sources",
            json!({"operation":"list","maxFileSizeBytes":1}),
            "Unrecognized key(s) in object: 'maxFileSizeBytes'",
        ),
        (
            "sessions",
            json!({"PUBLIC":true}),
            "Unrecognized key(s) in object: 'PUBLIC'",
        ),
        (
            "consult",
            json!({"prompt":PROMPT,"engine":"browser","generateImage":"generated/PUBLIC.png"}),
            "Unrecognized key(s) in object: 'generateImage'",
        ),
        (
            "consult",
            json!({"prompt":PROMPT,"models":["gpt-6-pro"]}),
            "Unrecognized key(s) in object: 'models'",
        ),
        // A direct provider is a CLI choice; MCP cannot reach a host that would drop it.
        (
            "consult",
            json!({"prompt":PROMPT,"engine":"browser","browserProvider":"gemini"}),
            "Unrecognized key(s) in object: 'browserProvider'",
        ),
        (
            "consult",
            json!({"prompt":PROMPT,"engine":"browser","browserResearchMode":"deep"}),
            "input.browserResearchMode: invalid enum value",
        ),
        (
            "consult",
            json!({"prompt":PROMPT,"engine":"browser","browserSlotWaitMs":0}),
            "input.browserSlotWaitMs: must be at least 1",
        ),
        // Deliberately stricter than the reference, which accepts `medium` and other tiers.
        (
            "consult",
            json!({"prompt":PROMPT,"engine":"browser","browserThinkingTime":"medium"}),
            "input.browserThinkingTime: invalid enum value",
        ),
        (
            "consult",
            json!({"prompt":PROMPT,"engine":"api","browserKeepBrowser":false,"dryRun":true}),
            "API execution cannot honour requested browserKeepBrowser; use engine browser.",
        ),
    ] {
        assert_eq!(
            call(&server, tool, input).await.unwrap_err().to_string(),
            expected
        );
    }
}

#[tokio::test]
async fn sessions_wait_and_resources_see_only_this_projects_sessions_unless_opted_in() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("PUBLIC-project");
    let elsewhere = home.path().join("PUBLIC-elsewhere");
    std::fs::create_dir_all(project.join("PUBLIC-sub")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let store = SessionStore::new(home.path());
    let create = |prompt: &str, cwd: &Path| {
        store
            .create(json!({"prompt":prompt,"model":"gpt-6-astra"}), cwd, None)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let inside = create("PUBLIC inside the project", &project.join("PUBLIC-sub"));
    let outside = create("PUBLIC in another project", &elsewhere);
    let listed = |server: &AlcuinMcp| {
        let server = server.clone();
        async move {
            let result = server
                .invoke("sessions", json!({}), &CancellationToken::new())
                .await
                .unwrap();
            let mut ids = result.structured_content.unwrap()["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            ids.sort();
            ids
        }
    };
    let mut scoped = server(home.path(), Environment::new());
    scoped.cwd = project.clone();
    assert_eq!(listed(&scoped).await, std::slice::from_ref(&inside));
    for (tool, input) in [
        ("sessions", json!({"id":outside,"detail":true})),
        ("wait", json!({"id":outside,"timeoutMs":0})),
    ] {
        let error = call(&scoped, tool, input).await.unwrap_err().to_string();
        assert!(error.contains("ORACLE_MCP_ALL_SESSIONS=1"), "{error}");
    }
    call(&scoped, "sessions", json!({"id":inside}))
        .await
        .unwrap();
    for kind in ["metadata", "log", "request"] {
        let error = scoped
            .resource(&format!("oracle-session://{outside}/{kind}"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("ORACLE_MCP_ALL_SESSIONS=1"),
            "{kind}: {error}"
        );
        scoped
            .resource(&format!("oracle-session://{inside}/{kind}"))
            .unwrap();
    }
    let mut everywhere = server(
        home.path(),
        Environment::from([("ORACLE_MCP_ALL_SESSIONS".into(), "1".into())]),
    );
    everywhere.cwd = project;
    let mut both = vec![inside, outside.clone()];
    both.sort();
    assert_eq!(listed(&everywhere).await, both);
    call(&everywhere, "sessions", json!({"id":outside}))
        .await
        .unwrap();
    everywhere
        .resource(&format!("oracle-session://{outside}/metadata"))
        .unwrap();
}

#[test]
fn tool_annotations_mark_which_tools_reach_chatgpt_and_which_only_read() {
    let hints = AlcuinMcp::tools()
        .into_iter()
        .map(|tool| {
            let hints = tool.annotations.unwrap();
            (
                tool.name.into_owned(),
                hints.read_only_hint,
                hints.destructive_hint,
                hints.open_world_hint,
            )
        })
        .collect::<Vec<_>>();
    let sends = (Some(false), Some(false), Some(true));
    let reads = (Some(true), None, Some(false));
    assert_eq!(
        hints,
        [
            ("consult", sends),
            ("project_sources", sends),
            ("sessions", reads),
            ("wait", reads),
            ("ground", reads),
        ]
        .map(|(name, (read_only, destructive, open_world))| (
            name.to_owned(),
            read_only,
            destructive,
            open_world
        ))
    );
}

#[tokio::test]
async fn browser_consult_without_chrome_fails_before_creating_a_session() {
    let home = tempfile::tempdir().unwrap();
    let environment = chromeless(home.path());
    // Linux discovery also checks fixed system paths (as chrome-launcher does), which no test
    // environment can hide, so a host with Chrome installed cannot exercise this refusal.
    if let Some(chrome) = alcuin::browser_detect::chrome(&environment) {
        eprintln!("skipped: Chrome is installed at {}", chrome.display());
        return;
    }
    let server = server(home.path(), environment);
    let error = call(
        &server,
        "consult",
        json!({"prompt":PROMPT,"engine":"browser"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Browser engine unavailable: no Chrome installation found and CHROME_PATH is unset."
    );
    assert!(server.store.list(true).unwrap().is_empty());
}

#[test]
fn warning_filenames_and_log_tails_follow_the_reference_units() {
    let mut out = json!({});
    add_summaries(
        &mut out,
        &json!({"browser":{"warnings":[{"code":"artifact-staging-cleanup-failed","severity":"warning","details":{"artifactKind":"file","origin":"local","filename":"C:\\PUBLIC\\My Report.PDF.crdownload"}},{"code":"artifact-staging-cleanup-failed","severity":"warning","details":{"artifactKind":"file","origin":"local","filename":""}}]}}),
    );
    assert_eq!(out["warnings"].as_array().unwrap().len(), 1);
    assert_eq!(out["warnings"][0]["details"]["filename"], "my-report.pdf");
    let astral = "🦀".repeat(4000);
    let tail = log_tail(&astral, 4000);
    assert_eq!(
        (tail.chars().count(), tail.encode_utf16().count()),
        (2000, 4000)
    );
    assert_eq!(log_tail("PUBLIC", 4000), "PUBLIC");
}

#[test]
fn a_pro_request_answered_at_extra_high_says_so_in_the_mcp_result() {
    let mut out = json!({});
    add_summaries(
        &mut out,
        &json!({"browser":{"warnings":[
            {"code":"browser-pro-unavailable-fallback","severity":"warning","message":"PUBLIC changed text","details":{"requestedLevel":"pro","appliedLevel":"extra-high","extra":"PUBLIC-private"}},
            {"code":"browser-pro-unavailable-fallback","severity":"info","details":{"requestedLevel":"pro","appliedLevel":"extra-high"}}
        ]}}),
    );
    // Only the fixed wording and levels cross the MCP boundary, once.
    assert_eq!(
        out["warnings"],
        json!([{"code":"browser-pro-unavailable-fallback","severity":"warning",
            "message":"ChatGPT showed Pro as unavailable on this account, so this answer ran at Extra High, not Pro.",
            "details":{"requestedLevel":"pro","appliedLevel":"extra-high"}}])
    );
}

#[tokio::test]
async fn inline_api_consults_log_the_reference_run_and_trace() {
    let home = tempfile::tempdir().unwrap();
    let completed = json!({"id":"resp_PUBLIC","status":"completed","output_text":["PUBLIC answer"],"reasoning":{"mode":"pro"},"usage":{"input_tokens":5,"output_tokens":3,"total_tokens":8}}).to_string();
    let (endpoint, seen) = stub(vec![(200, completed)]);
    let mut env = azure(&endpoint);
    env.insert("ORACLE_PERF_TRACE".into(), "PUBLIC-trace.json".into());
    let traced = server(home.path(), env);
    let result = traced
        .invoke(
            "consult",
            json!({"prompt":PROMPT,"engine":"api"}),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let reply = text(&result);
    let structured = result.structured_content.unwrap();
    let log = structured["log"].as_str().unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    let sent = seen.lock().unwrap()[0].clone();
    let body: Value = serde_json::from_str(sent.split_once("\r\n\r\n").unwrap().1).unwrap();
    // A background run on Azure OpenAI, which requires its response to be stored.
    assert_eq!(body["store"], true, "{body}");
    let id = reply
        .strip_prefix("Session ")
        .and_then(|rest| rest.split_once(' '))
        .unwrap()
        .0
        .to_owned();
    assert_eq!(reply, format!("Session {id} (completed)\nPUBLIC answer"));
    assert_eq!(structured["output"], "PUBLIC answer");
    assert!(
        log.contains("Calling gpt-6-astra (API: PUBLIC-deployment)"),
        "{log}"
    );
    assert!(log.contains("\nAnswer:\nPUBLIC answer\n"), "{log}");
    let traces = std::fs::read_dir(home.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("PUBLIC-trace.") && name.contains(&id))
        .collect::<Vec<_>>();
    assert_eq!(traces.len(), 1, "{traces:?}");

    let (endpoint, _) = stub(vec![(
        400,
        json!({"error":{"message":"PUBLIC rejected"}}).to_string(),
    )]);
    let server = server(home.path(), azure(&endpoint));
    let failed = server
        .invoke(
            "consult",
            json!({"prompt":format!("{PROMPT} again"),"engine":"api"}),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(failed.is_error, Some(true));
    let message = text(&failed);
    assert!(
        message.starts_with("Session ") && message.contains(" failed: "),
        "{message}"
    );
    let id = message["Session ".len()..].split_once(' ').unwrap().0;
    let log = server.store.log(id).unwrap();
    assert!(log.contains("Run failed: "), "{log}");
    // The process-wide trace the first consult left must not make this untraced server trace
    // too; when it did, a test running alongside took over the first consult's trace.
    let traces = std::fs::read_dir(home.path())
        .unwrap()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("PUBLIC-trace.")
        })
        .count();
    assert_eq!(traces, 1);
}

#[tokio::test]
async fn a_long_answer_comes_back_whole_with_the_log_apart() {
    let home = tempfile::tempdir().unwrap();
    let (opening, closing) = ("PUBLIC opening 🦀\n", "\nPUBLIC closing");
    let filler = 20_000 - opening.encode_utf16().count() - closing.encode_utf16().count();
    let answer = format!("{opening}{}{closing}", "x".repeat(filler));
    assert_eq!(answer.encode_utf16().count(), 20_000);
    let completed = json!({"id":"resp_PUBLIC","status":"completed","output_text":[answer],"reasoning":{"mode":"pro"},"usage":{"input_tokens":5,"output_tokens":3,"total_tokens":8}}).to_string();
    let (endpoint, _) = stub(vec![(200, completed)]);
    let server = server(home.path(), azure(&endpoint));
    let cancel = CancellationToken::new();
    let consult = server
        .invoke("consult", json!({"prompt":PROMPT,"engine":"api"}), &cancel)
        .await
        .unwrap();
    let reply = text(&consult);
    let structured = consult.structured_content.unwrap();
    let id = structured["sessionId"].as_str().unwrap();
    assert_eq!(structured["output"], answer);
    assert_eq!(reply, format!("Session {id} (completed)\n{answer}"));
    let log = structured["log"].as_str().unwrap();
    assert!(log.encode_utf16().count() <= 4000, "{}", log.len());
    assert!(log.contains("PUBLIC closing"), "{log}");
    assert!(!log.contains("PUBLIC opening"));
    let wait = server
        .invoke("wait", json!({"id":id}), &cancel)
        .await
        .unwrap();
    assert!(text(&wait).ends_with(&answer));
    let structured = wait.structured_content.unwrap();
    assert_eq!(structured["output"], answer);
    assert!(
        structured["log"]
            .as_str()
            .unwrap()
            .contains("PUBLIC closing")
    );
}

#[tokio::test]
async fn detached_launch_failure_names_the_session() {
    let home = tempfile::tempdir().unwrap();
    let mut server = server(home.path(), azure("http://127.0.0.1:9"));
    // A working directory that does not exist makes the worker spawn fail.
    server.cwd = home.path().join("PUBLIC-missing");
    let error = call(
        &server,
        "consult",
        json!({"prompt":PROMPT,"engine":"api","waitForCompletion":false}),
    )
    .await
    .unwrap_err()
    .to_string();
    let session = server.store.list(true).unwrap();
    let id = session[0]["id"].as_str().unwrap();
    assert!(
        error.starts_with(&format!("Unable to start detached session {id}: ")),
        "{error}"
    );
    assert_eq!(
        server.store.require(id).unwrap()["options"]["waitPreference"],
        false
    );
}

struct Child {
    child: std::process::Child,
    output: BufReader<std::process::ChildStdout>,
    frames: Vec<Value>,
}
impl Child {
    fn send(&mut self, message: Value) {
        let input = self.child.stdin.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    }
    fn receive(&mut self, id: i64) -> Value {
        loop {
            let mut line = String::new();
            assert_ne!(
                self.output.read_line(&mut line).unwrap(),
                0,
                "MCP child exited"
            );
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == id {
                return frame;
            }
            self.frames.push(frame);
        }
    }
}

/// Starts `alcuin-mcp` in `home` with an Azure API route to `endpoint`.
fn mcp_child(home: &Path, endpoint: &str) -> Child {
    mcp_child_with(home, endpoint, &[])
}
/// `mcp_child` with `extra` added to the server's environment.
fn mcp_child_with(home: &Path, endpoint: &str, extra: &[(&str, &str)]) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_alcuin-mcp"));
    command
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .env("ORACLE_DISABLE_NOTIFICATIONS", "1")
        .env("ORACLE_HOME_DIR", home)
        .env("USERPROFILE", home)
        .env("HOME", home);
    // Windows sockets fail to start without SystemRoot, so no provider request would connect.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    for (key, value) in azure(endpoint) {
        command.env(key, value);
    }
    command.envs(extra.iter().copied());
    let mut child = command
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    Child {
        child,
        output,
        frames: vec![],
    }
}

#[test]
fn stdio_serves_the_package_version_log_notifications_and_detached_hint() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mcp_child(home.path(), "http://127.0.0.1:9");
    child.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"PUBLIC","version":"0.0.0"}}}));
    assert_eq!(
        child.receive(1)["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    child.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    child.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":PROMPT,"engine":"api","dryRun":true}}}));
    let dry = child.receive(2);
    let logged = child
        .frames
        .iter()
        .filter(|frame| frame["method"] == "notifications/message")
        .map(|frame| frame["params"]["data"]["text"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        logged.join("\n"),
        dry["result"]["structuredContent"]["output"]
            .as_str()
            .unwrap()
    );
    child.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":PROMPT,"engine":"api","waitForCompletion":false}}}));
    let detached = child.receive(3);
    let id = detached["result"]["structuredContent"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        detached["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with(&format!(
                "; detached)\nUse the wait tool with id=\"{id}\" to wait without polling."
            )),
        "{detached}"
    );
    // The worker fails against the closed port; wait for it so the directory can be removed.
    child.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"wait","arguments":{"id":id,"timeoutMs":60000}}}));
    let _ = child.receive(4);
    drop(child.child.stdin.take());
    let _ = child.child.wait();
    std::thread::sleep(Duration::from_millis(200));
}

/// The consult schema has no `store`, so a client cannot ask for its API run to be kept.
#[test]
fn a_raw_consult_asking_to_keep_its_response_is_refused_before_dispatch() {
    let home = tempfile::tempdir().unwrap();
    let completed = json!({"id":"resp_PUBLIC","status":"completed","output_text":["PUBLIC answer"],"reasoning":{"mode":"pro"}}).to_string();
    let (endpoint, seen) = stub(vec![(200, completed)]);
    let mut child = mcp_child(home.path(), &endpoint);
    child.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"PUBLIC","version":"0.0.0"}}}));
    child.receive(1);
    child.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    child.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":PROMPT,"engine":"api","store":true}}}));
    let refused = child.receive(2);
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert_eq!(
        refused["result"]["content"][0]["text"],
        "Unrecognized key(s) in object: 'store'"
    );
    drop(child.child.stdin.take());
    let _ = child.child.wait();
    assert!(seen.lock().unwrap().is_empty());
    assert!(!home.path().join("sessions").exists());
}

/// A detached consult's trace is the server's ORACLE_PERF_TRACE with its own session ID, even
/// after an inline consult started the process-wide trace.
#[test]
fn a_detached_consult_after_a_traced_one_gets_its_own_trace() {
    let home = tempfile::tempdir().unwrap();
    let completed = json!({"id":"resp_PUBLIC","status":"completed","output_text":["PUBLIC answer"],"reasoning":{"mode":"pro"},"usage":{"input_tokens":5,"output_tokens":3,"total_tokens":8}}).to_string();
    let (endpoint, _) = stub(vec![(200, completed.clone()), (200, completed)]);
    let mut child = mcp_child_with(
        home.path(),
        &endpoint,
        &[("ORACLE_PERF_TRACE", "PUBLIC-trace.json")],
    );
    child.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"PUBLIC","version":"0.0.0"}}}));
    child.receive(1);
    child.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let mut ids = vec![];
    for (request, wait) in [(2, true), (3, false)] {
        child.send(json!({"jsonrpc":"2.0","id":request,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":format!("{PROMPT} {request}"),"engine":"api","waitForCompletion":wait}}}));
        let reply = child.receive(request);
        ids.push(
            reply["result"]["structuredContent"]["sessionId"]
                .as_str()
                .unwrap_or_else(|| panic!("{reply}"))
                .to_owned(),
        );
    }
    child.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"wait","arguments":{"id":ids[1],"timeoutMs":60000}}}));
    let _ = child.receive(4);
    drop(child.child.stdin.take());
    let _ = child.child.wait();
    let traces = || {
        let mut names = std::fs::read_dir(home.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            // A checkpoint's staging file (`<name>.<pid>.<uuid>.tmp`) can outlive a worker
            // that exits mid-write; it is not a trace.
            .filter(|name| name.starts_with("PUBLIC-trace.") && !name.ends_with(".tmp"))
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    // The worker writes its trace as it exits, which can follow the session's completion.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while traces().len() < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut expected = ids
        .iter()
        .map(|id| format!("PUBLIC-trace.{id}.json"))
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(traces(), expected);
}

impl Child {
    /// Polls `tasks/get` from request `id` upwards until the task leaves `working`, sending
    /// `meta` as each request's `_meta` unless it is null.
    fn settled(&mut self, task: &str, mut id: i64, meta: &Value) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut params = json!({"taskId":task});
        if !meta.is_null() {
            params["_meta"] = meta.clone();
        }
        loop {
            self.send(json!({"jsonrpc":"2.0","id":id,"method":"tasks/get","params":params}));
            let state = self.receive(id)["result"].clone();
            if state["status"] != "working" {
                return state;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "task still working: {state}"
            );
            std::thread::sleep(Duration::from_millis(100));
            id += 1;
        }
    }
}

#[test]
fn consult_runs_as_a_task_only_for_clients_that_declare_the_tasks_extension() {
    let home = tempfile::tempdir().unwrap();
    // Accepts connections and never answers, so a sent consult runs until it is cancelled.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut child = mcp_child(
        home.path(),
        &format!("http://{}", silent.local_addr().unwrap()),
    );
    child.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{"extensions":{"io.modelcontextprotocol/tasks":{}}},"clientInfo":{"name":"PUBLIC","version":"0.0.0"}}}));
    assert_eq!(
        child.receive(1)["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"],
        json!({})
    );
    child.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    // Only consult becomes a task.
    child.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sessions","arguments":{}}}));
    let sessions = child.receive(2);
    assert!(sessions["result"]["content"].is_array(), "{sessions}");
    assert!(sessions["result"].get("taskId").is_none(), "{sessions}");

    child.frames.clear();
    child.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":PROMPT,"engine":"api","dryRun":true}}}));
    let created = child.receive(3)["result"].clone();
    assert_eq!(created["resultType"], "task", "{created}");
    assert_eq!(created["status"], "working");
    // No TTL: rmcp fails a task whose TTL passes, and a consult has no upper bound.
    assert_eq!(created.get("ttlMs"), Some(&Value::Null), "{created}");
    let task = created["taskId"].as_str().unwrap().to_owned();
    let done = child.settled(&task, 1000, &Value::Null);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["result"]["structuredContent"]["status"], "dry-run");
    let output = done["result"]["structuredContent"]["output"].clone();
    assert_eq!(done["result"]["content"][0]["text"], output);
    // The task forwards the run's log lines, as the synchronous call does.
    let logged = child
        .frames
        .iter()
        .filter(|frame| frame["method"] == "notifications/message")
        .map(|frame| frame["params"]["data"]["text"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(logged.join("\n"), output.as_str().unwrap());

    child.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":PROMPT,"engine":"api"}}}));
    let running = child.receive(4)["result"]["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    // The request reaches the silent provider before the cancel.
    let _connection = provider_request(&silent);
    child.send(json!({"jsonrpc":"2.0","id":5,"method":"tasks/cancel","params":{"taskId":running}}));
    assert_eq!(child.receive(5)["result"]["resultType"], "complete");
    let cancelled = child.settled(&running, 2000, &Value::Null);
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    // The run's error survives the cancel, with its session and the dispatch warning.
    let message = cancelled["statusMessage"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("Session ")
            && message.contains("dispatch may have reached the provider"),
        "{cancelled}"
    );

    child.send(
        json!({"jsonrpc":"2.0","id":6,"method":"tasks/get","params":{"taskId":"PUBLIC-unknown"}}),
    );
    assert_eq!(child.receive(6)["error"]["code"], -32602);
    drop(child.child.stdin.take());
    let _ = child.child.wait();
}

/// Waits up to 30 seconds for the consult's request to reach the silent provider.
fn provider_request(silent: &TcpListener) -> std::net::TcpStream {
    silent.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        match silent.accept() {
            Ok((connection, _)) => return connection,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the consult sent no provider request"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => panic!("{error}"),
        }
    }
}

#[test]
fn closing_stdin_cancels_a_running_task_consult() {
    let home = tempfile::tempdir().unwrap();
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", silent.local_addr().unwrap());
    let mut child = mcp_child(home.path(), &endpoint);
    child.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{"extensions":{"io.modelcontextprotocol/tasks":{}}},"clientInfo":{"name":"PUBLIC","version":"0.0.0"}}}));
    let _ = child.receive(1);
    child.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    child.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":PROMPT,"engine":"api"}}}));
    assert_eq!(child.receive(2)["result"]["resultType"], "task");
    let _connection = provider_request(&silent);
    drop(child.child.stdin.take());
    let _ = child.child.wait();
    // A fresh server reads the session the closed one left.
    let mut reader = mcp_child(home.path(), &endpoint);
    reader.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"PUBLIC","version":"0.0.0"}}}));
    let _ = reader.receive(1);
    reader.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    reader.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sessions","arguments":{}}}));
    let listed = reader.receive(2);
    let entries = &listed["result"]["structuredContent"]["entries"];
    assert_eq!(entries.as_array().map(Vec::len), Some(1), "{listed}");
    assert_eq!(entries[0]["status"], "cancelled", "{listed}");
    drop(reader.child.stdin.take());
    let _ = reader.child.wait();
}

#[test]
fn consult_stays_synchronous_and_tasks_are_refused_without_the_extension() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mcp_child(home.path(), "http://127.0.0.1:9");
    child.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"PUBLIC","version":"0.0.0"}}}));
    let _ = child.receive(1);
    child.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    child.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":PROMPT,"engine":"api","dryRun":true}}}));
    let result = child.receive(2)["result"].clone();
    assert!(result.get("taskId").is_none(), "{result}");
    assert_eq!(result["structuredContent"]["status"], "dry-run");
    child.send(
        json!({"jsonrpc":"2.0","id":3,"method":"tasks/get","params":{"taskId":"PUBLIC-unknown"}}),
    );
    // -32021: missing required client capability.
    assert_eq!(child.receive(3)["error"]["code"], -32021);
    drop(child.child.stdin.take());
    let _ = child.child.wait();
}

#[test]
fn a_2026_request_decides_the_task_by_its_own_meta_capabilities() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mcp_child(home.path(), "http://127.0.0.1:9");
    // Claude Code's 2026-07-28 opener: per-request metadata and no `initialize`.
    let meta = |capabilities: Value| {
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name":"PUBLIC","version":"0.0.0"},
            "io.modelcontextprotocol/clientCapabilities": capabilities,
        })
    };
    let tasks = meta(json!({"extensions":{"io.modelcontextprotocol/tasks":{}}}));
    child.send(json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":tasks}}));
    let discovered = child.receive(1);
    assert_eq!(
        discovered["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"],
        json!({}),
        "{discovered}"
    );
    child.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":PROMPT,"engine":"api","dryRun":true},"_meta":meta(json!({}))}}));
    let plain = child.receive(2)["result"].clone();
    assert!(plain.get("taskId").is_none(), "{plain}");
    assert_eq!(plain["structuredContent"]["status"], "dry-run");
    child.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"consult","arguments":{"prompt":PROMPT,"engine":"api","dryRun":true},"_meta":tasks}}));
    let created = child.receive(3)["result"].clone();
    assert_eq!(created["resultType"], "task", "{created}");
    let task = created["taskId"].as_str().unwrap().to_owned();
    let done = child.settled(&task, 1000, &tasks);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["result"]["structuredContent"],
        plain["structuredContent"]
    );
    drop(child.child.stdin.take());
    let _ = child.child.wait();
}

#[tokio::test]
async fn missing_api_keys_use_the_reference_text() {
    let home = tempfile::tempdir().unwrap();
    let hint = " If you have a ChatGPT Pro subscription, retry with --engine browser (or MCP engine:\"browser\" / preset:\"chatgpt-pro-heavy\"); browser mode uses your signed-in ChatGPT session instead of an API key.";
    for (env, source) in [
        (Environment::new(), "OPENAI_API_KEY"),
        (
            Environment::from([
                (
                    "AZURE_OPENAI_ENDPOINT".into(),
                    "https://PUBLIC.invalid".into(),
                ),
                ("AZURE_OPENAI_DEPLOYMENT".into(), "PUBLIC".into()),
            ]),
            "AZURE_OPENAI_API_KEY (OPENAI_API_KEY is sent only to Microsoft-run Azure OpenAI hosts)",
        ),
    ] {
        let server = server(home.path(), env);
        assert_eq!(
            call(&server, "consult", json!({"prompt":PROMPT,"engine":"api"}))
                .await
                .unwrap_err()
                .to_string(),
            format!("Missing {source}. Set it via the environment.{hint}")
        );
    }
}

#[tokio::test]
async fn file_inputs_outside_the_working_directory_are_refused_unless_opted_in() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("PUBLIC-project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/PUBLIC.rs"), "fn main() {}\n").unwrap();
    let outside = home.path().join("PUBLIC-outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("credentials"), "PUBLIC synthetic secret\n").unwrap();
    let mut escapes = vec![
        outside.join("credentials").to_string_lossy().into_owned(),
        "../PUBLIC-outside/credentials".to_owned(),
        "src/../../PUBLIC-outside/credentials".to_owned(),
        "../PUBLIC-outside/*".to_owned(),
        // `..` after a wildcard climbs past the literal `src` once the pattern is normalised.
        "src/*/../../../PUBLIC-outside/*".to_owned(),
        "src/*/../../../PUBLIC-outside/credentials".to_owned(),
    ];
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(
            outside.join("credentials"),
            project.join("PUBLIC-file-link"),
        )
        .unwrap();
        symlink(&outside, project.join("PUBLIC-folder-link")).unwrap();
        symlink(&project, home.path().join("PUBLIC-alias")).unwrap();
        escapes.extend(
            [
                "PUBLIC-file-link",
                "PUBLIC-folder-link/credentials",
                "PUBLIC-folder-link/*",
            ]
            .map(str::to_owned),
        );
    }
    #[cfg(windows)]
    {
        // A junction needs no symlink privilege.
        let junction = |link: &Path, target: &Path| {
            let status = Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        };
        junction(&project.join("PUBLIC-folder-link"), &outside);
        junction(&home.path().join("PUBLIC-alias"), &project);
        // A file symlink needs Developer Mode or elevation.
        if std::os::windows::fs::symlink_file(
            outside.join("credentials"),
            project.join("PUBLIC-file-link"),
        )
        .is_ok()
        {
            escapes.push("PUBLIC-file-link".to_owned());
        }
        escapes
            .extend(["PUBLIC-folder-link/credentials", "PUBLIC-folder-link/*"].map(str::to_owned));
    }
    // A link outside that leads in could be repointed after the check, so it is refused too.
    escapes.push(
        home.path()
            .join("PUBLIC-alias")
            .join("src")
            .join("PUBLIC.rs")
            .to_string_lossy()
            .into_owned(),
    );
    let mut confined = server(home.path(), Environment::new());
    confined.cwd = project.clone();
    for escape in &escapes {
        for (tool, input) in [
            (
                "consult",
                json!({"prompt":PROMPT,"engine":"api","dryRun":true,"files":["src/PUBLIC.rs", escape]}),
            ),
            (
                "project_sources",
                json!({"operation":"add","dryRun":true,"chatgptUrl":"https://chatgpt.com/g/g-p-public/project","files":[escape]}),
            ),
        ] {
            let error = call(&confined, tool, input).await.unwrap_err().to_string();
            assert!(
                error.starts_with(&format!(
                    "MCP file \"{escape}\" is outside the working directory"
                )) && error.contains("ORACLE_MCP_ALLOW_EXTERNAL_INPUT=1"),
                "{tool} {escape}: {error}"
            );
        }
    }
    // An MCP input is never split at commas, so this stays one exclusion.
    let inside = call(
        &confined,
        "consult",
        json!({"prompt":PROMPT,"engine":"api","dryRun":true,"files":["src/*.rs", "!src/**,../PUBLIC-outside/credentials"]}),
    )
    .await
    .unwrap();
    assert!(
        inside.contains("src/PUBLIC.rs") && !inside.contains("PUBLIC-outside"),
        "{inside}"
    );
    // On Windows, letter case does not change which file a path names.
    #[cfg(windows)]
    {
        let upper = project.join("SRC").join("public.RS");
        let cased = upper.to_string_lossy().to_uppercase();
        call(
            &confined,
            "consult",
            json!({"prompt":PROMPT,"engine":"api","dryRun":true,"files":[cased]}),
        )
        .await
        .unwrap();
    }
    // Glob characters in the working directory's own path do not make an input a pattern.
    let parenthesised = home.path().join("PUBLIC-app (2026) [x86]");
    std::fs::create_dir_all(parenthesised.join("src")).unwrap();
    std::fs::write(parenthesised.join("src/PUBLIC.rs"), "fn main() {}\n").unwrap();
    let mut awkward = server(home.path(), Environment::new());
    awkward.cwd = parenthesised;
    call(
        &awkward,
        "consult",
        json!({"prompt":PROMPT,"engine":"api","dryRun":true,"files":["src/PUBLIC.rs"]}),
    )
    .await
    .unwrap();
    let mut opted_in = server(
        home.path(),
        Environment::from([("ORACLE_MCP_ALLOW_EXTERNAL_INPUT".into(), "1".into())]),
    );
    opted_in.cwd = project;
    let external = call(
        &opted_in,
        "consult",
        json!({"prompt":PROMPT,"engine":"api","dryRun":true,"files":["../PUBLIC-outside/credentials"]}),
    )
    .await
    .unwrap();
    assert!(
        external.contains("PUBLIC-outside/credentials"),
        "{external}"
    );
}

fn api_reply(answer: &str) -> String {
    json!({"id":"resp_PUBLIC","status":"completed","output_text":[answer],"reasoning":{"mode":"pro"}}).to_string()
}
const NAME_SCHEMA: &str =
    r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string"}}}"#;

#[tokio::test]
async fn a_consult_with_an_output_schema_sends_it_and_records_the_check() {
    let home = tempfile::tempdir().unwrap();
    let (endpoint, seen) = stub(vec![(200, api_reply(r#"{"name":"PUBLIC"}"#))]);
    let result = server(home.path(), azure(&endpoint))
        .invoke(
            "consult",
            json!({"prompt":PROMPT,"engine":"api","outputSchema":NAME_SCHEMA}),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["output"], r#"{"name":"PUBLIC"}"#);
    assert_eq!(structured["outputSchema"]["valid"], true, "{structured}");
    let sent = seen.lock().unwrap()[0].clone();
    let body: Value = serde_json::from_str(sent.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["text"]["format"]["type"], "json_schema", "{body}");
    assert_eq!(
        body["text"]["format"]["schema"]["required"],
        json!(["name"])
    );
}
#[tokio::test]
async fn a_consult_whose_answer_misses_its_schema_withholds_the_answer() {
    let home = tempfile::tempdir().unwrap();
    let (endpoint, _) = stub(vec![(200, api_reply(r#"{"other":1}"#))]);
    let result = server(home.path(), azure(&endpoint))
        .invoke(
            "consult",
            json!({"prompt":PROMPT,"engine":"api","outputSchema":NAME_SCHEMA}),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let reply = text(&result);
    assert!(
        reply.contains("does not match the output schema: $.name: required property is missing"),
        "{reply}"
    );
    assert!(!reply.contains("other"), "{reply}");
}
#[tokio::test]
async fn wait_withholds_an_answer_that_consult_withheld_and_records_a_match() {
    let home = tempfile::tempdir().unwrap();
    let (endpoint, _) = stub(vec![
        (200, api_reply(r#"{"other":1}"#)),
        (200, api_reply(r#"{"name":"PUBLIC"}"#)),
    ]);
    let server = server(home.path(), azure(&endpoint));
    let id_of = |reply: &str| {
        reply
            .strip_prefix("Session ")
            .and_then(|rest| rest.split([':', ' ']).next())
            .unwrap()
            .to_owned()
    };
    let input = |prompt: &str| json!({"prompt":prompt,"engine":"api","outputSchema":NAME_SCHEMA});
    let bad = server
        .invoke(
            "consult",
            input("PUBLIC bad answer"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let bad_id = id_of(&text(&bad));
    let waited = server
        .invoke("wait", json!({"id":bad_id}), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(waited.is_error, Some(true), "{}", text(&waited));
    let reply = text(&waited);
    assert!(
        reply.contains("does not match the output schema: $.name: required property is missing"),
        "{reply}"
    );
    assert!(!reply.contains("other"), "{reply}");
    let structured = waited.structured_content.unwrap();
    assert_eq!(structured["outputSchema"]["valid"], false, "{structured}");
    assert_eq!(structured["sessionId"], bad_id);

    let good = server
        .invoke(
            "consult",
            input("PUBLIC good answer"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let good_id = id_of(&text(&good));
    let waited = server
        .invoke("wait", json!({"id":good_id}), &CancellationToken::new())
        .await
        .unwrap();
    assert_ne!(waited.is_error, Some(true), "{}", text(&waited));
    let structured = waited.structured_content.unwrap();
    assert_eq!(structured["output"], r#"{"name":"PUBLIC"}"#);
    assert_eq!(structured["outputSchema"]["valid"], true, "{structured}");
}
#[tokio::test]
async fn wait_checks_a_partial_answer_too() {
    // A browser run can end `partial` with an answer saved; `check_session` is shared with
    // `consult`, which an API run cannot take to `partial`.
    let home = tempfile::tempdir().unwrap();
    let (endpoint, _) = stub(vec![
        (200, api_reply(r#"{"other":1}"#)),
        (200, api_reply(r#"{"name":"PUBLIC"}"#)),
    ]);
    let server = server(home.path(), azure(&endpoint));
    let cancel = CancellationToken::new();
    let mut ids = vec![];
    for prompt in ["PUBLIC partial bad", "PUBLIC partial good"] {
        let reply = server
            .invoke(
                "consult",
                json!({"prompt":prompt,"engine":"api","outputSchema":NAME_SCHEMA}),
                &cancel,
            )
            .await
            .unwrap();
        let id = server
            .store
            .list(false)
            .unwrap()
            .into_iter()
            .find(|entry| entry["options"]["prompt"] == prompt);
        let id = id.unwrap()["id"].as_str().unwrap().to_owned();
        server
            .store
            .update(&id, |_| {
                Ok(Some(json!({"status":"partial","outputSchema":null})))
            })
            .unwrap();
        assert_eq!(reply.is_error == Some(true), prompt.ends_with("bad"));
        ids.push(id);
    }
    let bad = server
        .invoke("wait", json!({"id":ids[0]}), &cancel)
        .await
        .unwrap();
    assert_eq!(bad.is_error, Some(true), "{}", text(&bad));
    assert!(!text(&bad).contains("other"), "{}", text(&bad));
    assert_eq!(
        bad.structured_content.unwrap()["outputSchema"]["valid"],
        false
    );
    let good = server
        .invoke("wait", json!({"id":ids[1]}), &cancel)
        .await
        .unwrap();
    assert_ne!(good.is_error, Some(true), "{}", text(&good));
    let structured = good.structured_content.unwrap();
    assert_eq!(structured["status"], "partial");
    assert_eq!(structured["outputSchema"]["valid"], true, "{structured}");
}
#[tokio::test]
async fn an_unusable_output_schema_is_refused_before_anything_is_sent() {
    let home = tempfile::tempdir().unwrap();
    let (endpoint, seen) = stub(vec![]);
    let server = server(home.path(), azure(&endpoint));
    for (schema, wait, reason) in [
        ("{", true, "not valid JSON"),
        (r##"{"$ref":"#"}"##, true, "keyword '$ref' is not supported"),
        (NAME_SCHEMA, false, "needs a run that waits"),
    ] {
        let error = call(
            &server,
            "consult",
            json!({"prompt":PROMPT,"engine":"api","outputSchema":schema,"waitForCompletion":wait}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains(reason), "{error}");
    }
    assert!(seen.lock().unwrap().is_empty());
    assert!(!home.path().join("sessions").exists());
}
