//! A run with `--output-schema` is checked however it ends: `restart` is checked and refused like the first run.
use alcuin::sessions::SessionStore;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SCHEMA: &str =
    r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string"}}}"#;
const PROMPT: &str = "PUBLIC restart prompt";
const PROMPT_GOOD: &str = "PUBLIC good prompt";

/// Answers one streamed Responses request per entry, then returns the request bodies.
async fn serve(listener: tokio::net::TcpListener, answers: Vec<&'static str>) -> Vec<String> {
    let mut bodies = vec![];
    for answer in answers {
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(60), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut request = vec![];
        let mut buffer = [0; 65536];
        let body = loop {
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&buffer[..count]);
            if let Some(end) = request.windows(4).position(|b| b == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0usize);
                if request.len() >= end + 4 + length {
                    break String::from_utf8_lossy(&request[end + 4..end + 4 + length])
                        .into_owned();
                }
            }
        };
        bodies.push(body);
        let response = [
            json!({"type":"response.created","response":{"id":"resp_PUBLIC","status":"in_progress","model":"gpt-6-astra","reasoning":{"mode":"pro"},"output":[]}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_PUBLIC","content":[]}}),
            json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_PUBLIC","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
            json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_PUBLIC","content_index":0,"delta":answer}),
            json!({"type":"response.completed","response":{"id":"resp_PUBLIC","status":"completed","model":"gpt-6-astra","reasoning":{"mode":"pro"},"output":[{"type":"message","id":"msg_PUBLIC","content":[{"type":"output_text","text":answer,"annotations":[]}]}],"usage":{}}}),
        ]
        .into_iter()
        .map(|event| format!("data: {event}\r\n\r\n"))
        .collect::<String>();
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.len()
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    }
    bodies
}
async fn alcuin(home: &Path, args: &[&str]) -> std::process::Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_alcuin"));
    command
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .env("ORACLE_DISABLE_NOTIFICATIONS", "1");
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    tokio::time::timeout(
        Duration::from_secs(90),
        command
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("ORACLE_HOME_DIR", home)
            .env("AZURE_OPENAI_API_KEY", "PUBLIC-synthetic-key")
            .current_dir(home)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap()
}
/// The sessions that ran this test's prompt, oldest first.
fn sessions(store: &SessionStore) -> Vec<Value> {
    let mut found: Vec<Value> = store
        .list(false)
        .unwrap()
        .into_iter()
        .filter(|entry| entry["options"]["prompt"] == PROMPT)
        .collect();
    found.sort_by_key(|entry| entry["createdAt"].as_str().unwrap_or("").to_owned());
    found
        .iter()
        .map(|entry| store.require(entry["id"].as_str().unwrap()).unwrap())
        .collect()
}
fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}
fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test]
async fn a_restart_checks_its_answer_and_refuses_a_run_that_does_not_wait() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("s.json"), SCHEMA).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(serve(listener, vec![r#"{"name":"ok"}"#, "not json at all"]));
    let first = alcuin(
        home.path(),
        &[
            "--prompt",
            PROMPT,
            "--no-background",
            "--wait",
            "--azure-endpoint",
            &url,
            "--azure-deployment",
            "PUBLIC-deployment",
            "--output-schema",
            "s.json",
        ],
    )
    .await;
    assert_eq!(
        first.status.code(),
        Some(0),
        "{}{}",
        stdout(&first),
        stderr(&first)
    );
    let store = SessionStore::new(home.path().to_path_buf());
    let id = sessions(&store)[0]["id"].as_str().unwrap().to_owned();

    let refused = alcuin(home.path(), &["restart", &id, "--no-wait"]).await;
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("needs a run that waits"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(
        sessions(&store).len(),
        1,
        "a refused restart creates no session"
    );

    let restarted = alcuin(home.path(), &["restart", &id, "--wait"]).await;
    assert_eq!(restarted.status.code(), Some(3), "{}", stderr(&restarted));
    assert!(
        stderr(&restarted)
            .contains("Answer does not match the output schema: the answer is not valid JSON"),
        "{}",
        stderr(&restarted)
    );
    let all = sessions(&store);
    assert_eq!(all.len(), 2);
    assert_eq!(all[1]["outputSchema"]["valid"], false, "{}", all[1]);
    assert_eq!(
        all[0]["outputSchema"]["valid"], true,
        "the original is untouched"
    );
    let bodies = server.await.unwrap();
    let sent: Value = serde_json::from_str(&bodies[1]).unwrap();
    assert_eq!(sent["text"]["format"]["type"], "json_schema", "{sent}");
}

/// `alcuin session <id>` prints the saved answer, so it checks it too.
#[tokio::test]
async fn reattaching_to_a_session_checks_the_answer_it_prints() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("s.json"), SCHEMA).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(serve(listener, vec![r#"{"other":1}"#, r#"{"name":"ok"}"#]));
    let store = SessionStore::new(home.path().to_path_buf());
    for (prompt, code) in [(PROMPT, 3), (PROMPT_GOOD, 0)] {
        let run = alcuin(
            home.path(),
            &[
                "--prompt",
                prompt,
                "--no-background",
                "--wait",
                "--azure-endpoint",
                &url,
                "--azure-deployment",
                "PUBLIC-deployment",
                "--output-schema",
                "s.json",
            ],
        )
        .await;
        assert_eq!(run.status.code(), Some(code), "{}", stderr(&run));
    }
    server.await.unwrap();
    let all = store.list(false).unwrap();
    let id_of = |prompt: &str| {
        all.iter()
            .find(|entry| entry["options"]["prompt"] == prompt)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (bad, good) = (id_of(PROMPT), id_of(PROMPT_GOOD));
    let shown = alcuin(home.path(), &["session", &bad]).await;
    assert_eq!(shown.status.code(), Some(3), "{}", stderr(&shown));
    assert!(
        stderr(&shown).contains("Answer does not match the output schema"),
        "{}",
        stderr(&shown)
    );
    let alias = alcuin(home.path(), &["--session", &bad]).await;
    assert_eq!(alias.status.code(), Some(3), "{}", stderr(&alias));
    let shown = alcuin(home.path(), &["session", &good]).await;
    assert_eq!(shown.status.code(), Some(0), "{}", stderr(&shown));

    // A session nothing checked (a detached worker that finished later) is checked on viewing.
    let meta = store.directory(&bad).unwrap().join("meta.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    saved.as_object_mut().unwrap().remove("outputSchema");
    fs::write(&meta, saved.to_string()).unwrap();
    assert!(store.require(&bad).unwrap().get("outputSchema").is_none());
    let shown = alcuin(home.path(), &["session", &bad]).await;
    assert_eq!(shown.status.code(), Some(3), "{}", stderr(&shown));
    assert_eq!(store.require(&bad).unwrap()["outputSchema"]["valid"], false);
}
