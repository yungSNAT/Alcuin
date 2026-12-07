//! A created reply tab whose claim is verified commits its answer to the target journal.

use super::*;
use std::fs;

/// A Chrome endpoint whose only matching conversation tab is the one the reply creates, and whose
/// renderer answers the reply's inspection, export and claim. Other commands succeed empty.
async fn created_tab_browser() -> (AttachmentEndpoint, Arc<std::sync::Mutex<Vec<Value>>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(Message::Text(frame))) = socket.next().await {
                    let request: Value = serde_json::from_str(&frame).unwrap();
                    seen.lock().unwrap().push(request.clone());
                    let source = request["params"]["expression"].as_str().unwrap_or_default();
                    let result = match request["method"].as_str().unwrap() {
                        "Target.getTargets" => {
                            json!({"targetInfos":[{"type":"page","targetId":"PUBLIC-other","url":"https://chatgpt.com/c/PUBLIC-other"}]})
                        }
                        "Target.createTarget" => json!({"targetId":"PUBLIC-created"}),
                        "Target.attachToTarget" => json!({"sessionId":"PUBLIC-attachment"}),
                        "Target.getTargetInfo" => {
                            json!({"targetInfo":{"type":"page","targetId":"PUBLIC-created","url":"about:blank"}})
                        }
                        "Runtime.evaluate"
                            if source.contains("alcuin-dom:historical-inspection") =>
                        {
                            json!({"result":{"value":{"url":"https://chatgpt.com/c/PUBLIC-conversation","authenticated":true,"lastUserText":"ORACLE_REQUEST_LABEL: PUBLIC-label-1234 PUBLIC question","lastUserTextRaw":"ORACLE_REQUEST_LABEL: PUBLIC-label-1234\nPUBLIC question","lastUserMessageId":"PUBLIC-user","lastUserTurnIndex":0,"lastAssistantTurnIndex":1,"lastAssistantText":"PUBLIC full answer","assistantCount":1,"assistantFollowsLatestUser":true,"stopExists":false,"strongThinkingActive":false,"completionVisible":true,"assistantSnapshot":{"text":"PUBLIC full answer","turnIndex":1,"messageId":"PUBLIC-assistant","turnId":"PUBLIC-turn"}}}})
                        }
                        "Runtime.evaluate"
                            if source.contains("alcuin-dom:historical-copy-markdown") =>
                        {
                            json!({"result":{"value":{"prepared":true,"success":true,"markdown":"**PUBLIC full answer**"}}})
                        }
                        "Runtime.evaluate" if source.contains("alcuin-dom:native-reply-claim") => {
                            json!({"result":{"value":true}})
                        }
                        "Runtime.evaluate" => json!({"result":{"value":null}}),
                        _ => json!({}),
                    };
                    let reply = json!({"id":request["id"],"result":result}).to_string();
                    if socket.send(Message::Text(reply.into())).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    let endpoint = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port,
        browser_ws_endpoint: format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-w4a5"),
    };
    (endpoint, requests)
}

#[tokio::test]
async fn a_verified_created_tab_commits_the_saved_answer_to_its_journal() {
    let (endpoint, requests) = created_tab_browser().await;
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join("sessions"));
    let token = CancellationToken::new();
    let browser = endpoint.connect(COMMAND, &token).await.unwrap();
    let output = home.path().join("PUBLIC-answer.md");
    let request =
        Request::parse(&json!({"chatId":"PUBLIC-conversation","label":"PUBLIC-label-1234"}))
            .unwrap();
    let count = recover_connected(&store, &endpoint, &browser, &request, &output, &token)
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(&output).unwrap(),
        "**PUBLIC full answer**"
    );
    assert_eq!(count, "**PUBLIC full answer**".encode_utf16().count());
    let files: Vec<_> = fs::read_dir(store.home().join("target-dispositions"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    assert_eq!(files.len(), 1);
    let record: Value = serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(record["creator"]["target"]["targetId"], "PUBLIC-created");
    assert_eq!(record["commit"]["kind"], "native", "{record}");
    assert_eq!(record["commit"]["userMessageId"], "PUBLIC-user");
    assert_eq!(record["commit"]["assistantMessageId"], "PUBLIC-assistant");
    assert_eq!(record["commit"]["output"]["file"], json!(output));
    assert!(requests.lock().unwrap().iter().any(|r| {
        r["params"]["expression"]
            .as_str()
            .is_some_and(|s| s.contains("alcuin-dom:native-reply-claim"))
    }));
    browser
        .disconnect_and_wait(Duration::from_secs(1))
        .await
        .unwrap();
}
