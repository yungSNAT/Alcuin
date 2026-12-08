use super::*;
use crate::cdp::fake::{self, Reply};
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

fn test_env(root: &Path) -> Environment {
    Environment::from([
        ("HOME".into(), root.to_string_lossy().into_owned()),
        ("USERPROFILE".into(), root.to_string_lossy().into_owned()),
        (
            "ORACLE_HOME_DIR".into(),
            root.join(".oracle").to_string_lossy().into_owned(),
        ),
    ])
}

fn health_page_reply(
    req: &fake::Request,
    closed: &Arc<AtomicBool>,
    browser_closed: &Arc<AtomicBool>,
) -> Reply {
    match req.method.as_str() {
        "Browser.getVersion" => Reply::Result(json!({
            "product": "Chrome/132.0.6834.110",
            "protocolVersion": "1.3",
            "userAgent": "Mozilla/5.0"
        })),
        "SystemInfo.getProcessInfo" => Reply::Result(json!({
            "processInfo": [
                {"type": "browser", "id": 4242},
                {"type": "renderer", "id": 4243}
            ]
        })),
        "Browser.close" => {
            browser_closed.store(true, Ordering::SeqCst);
            Reply::ok()
        }
        "Target.createTarget" => Reply::Result(json!({"targetId": "REMOTE-HEALTH-TAB"})),
        "Target.attachToTarget" => Reply::Result(json!({"sessionId": "REMOTE-HEALTH-SESSION"})),
        "Target.getTargetInfo" => Reply::Result(json!({
            "targetInfo": {"targetId": "REMOTE-HEALTH-TAB", "type": "page", "url": "about:blank"}
        })),
        "Page.enable" | "Runtime.enable" => Reply::ok(),
        "Page.navigate" => Reply::Result(json!({"frameId": "PUBLIC-frame"})),
        "Runtime.evaluate" if req.expression() == "location.href" => {
            Reply::value(json!("https://chatgpt.com/?temporary-chat=true"))
        }
        "Runtime.evaluate" => {
            let cfg = req.arg();
            match req.dom() {
                Some("health-login") => Reply::value(json!({
                    "ok": false, "pageUrl": "https://chatgpt.com/", "domLoginCta": false,
                    "cfBlocked": false, "sessionResolved": true, "sessionAuthenticated": true
                })),
                Some("health-guard") => {
                    Reply::value(json!({"throttled": false, "modelsLoadFailed": false}))
                }
                Some("model") => Reply::value(json!({
                    "status": "already-selected", "label": "GPT-6",
                    "checkedCount": 1, "ownerKey": "PUBLIC-model"
                })),
                Some("thinking") => Reply::value(json!({
                    "status": "ready", "selectedLevel": "pro", "ownerKey": "PUBLIC-effort",
                    "basis": "slider-label-and-index", "capabilityKey": null
                })),
                Some("navigation") => Reply::value(json!({
                    "currentUrl": "https://chatgpt.com/?temporary-chat=true",
                    "workSelected": false, "modeUnverified": false
                })),
                Some("submission") => Reply::value(json!(true)),
                Some("inspection-prepare") => Reply::value(json!({
                    "token": cfg["token"],
                    "parentReservationId": cfg["owner"]["reservationId"],
                    "rendererId": "PUBLIC-renderer", "acknowledged": true
                })),
                Some("inspection-finish") => Reply::value(json!({
                    "token": cfg["token"],
                    "parentReservationId": cfg["owner"]["reservationId"],
                    "rendererId": cfg["rendererId"], "acknowledged": true, "cleanupComplete": true
                })),
                other => panic!("unexpected health script {other:?}"),
            }
        }
        "Target.getTargets" => {
            let mut rows = vec![json!({"targetId": "ACTIVE-REVIEW-TAB", "type": "page"})];
            if !closed.load(Ordering::SeqCst) {
                rows.insert(0, json!({"targetId": "REMOTE-HEALTH-TAB", "type": "page"}));
            }
            Reply::Result(json!({"targetInfos": rows}))
        }
        "Target.closeTarget" => {
            assert_eq!(req.params["targetId"], "REMOTE-HEALTH-TAB");
            closed.store(true, Ordering::SeqCst);
            Reply::Result(json!({"success": true}))
        }
        other => panic!("unexpected remote health CDP call {other}"),
    }
}

/// Minimal fake DevTools HTTP + WebSocket server whose `/json/version` advertises a real Chromium
/// product and protocol version matching `Browser.getVersion`.
async fn spawn_chromium_remote(
    closed: Arc<AtomicBool>,
    browser_closed: Arc<AtomicBool>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let closed = closed.clone();
            let browser_closed = browser_closed.clone();
            tokio::spawn(async move {
                let mut peek = [0u8; 512];
                let Ok(n) = stream.peek(&mut peek).await else {
                    return;
                };
                let head = String::from_utf8_lossy(&peek[..n]);
                if head.starts_with("GET /json/version ") {
                    let mut drain = [0u8; 1024];
                    let _ = stream.read(&mut drain).await;
                    let body = json!({
                        "Browser": "Chrome/132.0.6834.110",
                        "Protocol-Version": "1.3",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/REMOTE")
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    return;
                }
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Text(frame))) = ws.next().await {
                    let raw: Value = serde_json::from_str(&frame).unwrap();
                    let req = fake::Request {
                        method: raw["method"].as_str().unwrap().into(),
                        params: raw["params"].clone(),
                        session: raw["sessionId"].as_str().map(str::to_owned),
                    };
                    let reply = health_page_reply(&req, &closed, &browser_closed);
                    let payload = match reply {
                        Reply::Result(res) => json!({"id": raw["id"], "result": res}),
                        Reply::Error(msg) => json!({"id": raw["id"], "error": {"message": msg}}),
                        Reply::WithEvents(res, _) => json!({"id": raw["id"], "result": res}),
                        _ => break,
                    };
                    if ws
                        .send(Message::Text(payload.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    (port, task)
}

#[tokio::test]
async fn healthy_remote_chrome_connects_read_only_and_leaves_browser_alive() {
    let home = tempfile::tempdir().unwrap();
    let env = test_env(home.path());
    for use_ws in [false, true] {
        let closed = Arc::new(AtomicBool::new(false));
        let browser_closed = Arc::new(AtomicBool::new(false));
        let (port, server) = spawn_chromium_remote(closed.clone(), browser_closed.clone()).await;
        let mut input = json!({
            "manualLoginProfileDir": home.path(),
            "remoteChrome": {"host": "127.0.0.1", "port": port}
        });
        if use_ws {
            input["remoteChromeBrowserWSEndpoint"] =
                json!(format!("ws://127.0.0.1:{port}/devtools/browser/REMOTE"));
        }
        let result = TEST_DETECTED
            .scope(
                None,
                crate::browser_chrome::TEST_STARTUP_LOCK.scope(
                    home.path().join("startup.lock"),
                    inspect(
                        &input,
                        &env,
                        home.path(),
                        Duration::from_secs(5),
                        &CancellationToken::new(),
                    ),
                ),
            )
            .await
            .unwrap();
        assert_eq!(result["status"], "ready", "{result}");
        assert_eq!(result["observations"]["browserConnected"], true);
        assert_eq!(result["observations"]["authenticated"], true);
        assert_eq!(result["observations"]["modelVerified"], true);
        assert_eq!(result["observations"]["effortVerified"], true);
        assert_eq!(result["cleanupComplete"], true);
        assert!(closed.load(Ordering::SeqCst), "health tab should close");
        assert!(
            !browser_closed.load(Ordering::SeqCst),
            "remote browser must never be closed"
        );
        assert!(
            !home.path().join("oracle-browser-bringup.lock").exists(),
            "remote health must not create a local bringup lock"
        );
        // Remote browser stays reachable after health disconnects.
        let still_alive = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
        assert!(still_alive.is_ok(), "remote browser must remain alive");
        server.abort();
    }
}

#[tokio::test]
async fn unreachable_remote_chrome_fails_explicitly_without_local_fallback_or_launcher() {
    let home = tempfile::tempdir().unwrap();
    let env = test_env(home.path());
    let unused = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = unused.local_addr().unwrap().port();
    drop(unused);
    let launcher_marker = home.path().join("launcher-ran");
    let fake_launcher = home.path().join("fake-launcher");
    std::fs::write(&fake_launcher, "not executed").unwrap();
    let result = TEST_DETECTED
        .scope(
            Some(std::env::current_exe().unwrap()),
            crate::browser_chrome::TEST_STARTUP_LOCK.scope(
                home.path().join("startup.lock"),
                inspect(
                    &json!({
                        "manualLoginProfileDir": home.path(),
                        "remoteChrome": {"host": "127.0.0.1", "port": port},
                        "remoteChromeLauncher": fake_launcher
                    }),
                    &env,
                    home.path(),
                    Duration::from_secs(3),
                    &CancellationToken::new(),
                ),
            ),
        )
        .await
        .unwrap();
    assert_eq!(result["status"], "controls_broken");
    assert_eq!(result["reason"], "remote_chrome_unreachable");
    assert_eq!(result["observations"]["browserConnected"], false);
    assert_eq!(result["cleanupComplete"], true);
    assert!(!launcher_marker.exists());
    let formatted = format(&result);
    assert!(
        formatted.contains("remote_chrome_unreachable"),
        "{formatted}"
    );
    assert!(
        formatted.contains("configured remote Chrome endpoint"),
        "{formatted}"
    );
    assert_eq!(
        RemoteChromeUnreachable("refused".into()).to_string(),
        "Remote Chrome endpoint is unreachable: refused"
    );
}

#[tokio::test]
async fn remote_chrome_with_wrong_identity_fails_closed() {
    let home = tempfile::tempdir().unwrap();
    let env = test_env(home.path());
    for case in [
        "non-chromium-product",
        "empty-protocol",
        "version-mismatch",
        "no-process-array",
        "malformed-process-row",
        "two-browsers",
        "get-version-error",
    ] {
        let remote = fake::browser(json!([]), move |req| match req.method.as_str() {
            "Browser.getVersion" => match case {
                "non-chromium-product" => {
                    Reply::Result(json!({"product": "node.js/v22.0.0", "protocolVersion": "1.3"}))
                }
                "empty-protocol" => {
                    Reply::Result(json!({"product": "Chrome/132.0.0.0", "protocolVersion": " "}))
                }
                "get-version-error" => Reply::Error("unsupported".into()),
                _ => {
                    Reply::Result(json!({"product": "Chrome/132.0.0.0", "protocolVersion": "1.3"}))
                }
            },
            "SystemInfo.getProcessInfo" => match case {
                "no-process-array" => Reply::Result(json!({})),
                "malformed-process-row" => {
                    Reply::Result(json!({"processInfo": [{"type": "browser", "id": 0}]}))
                }
                "two-browsers" => Reply::Result(json!({
                    "processInfo": [
                        {"type": "browser", "id": 1},
                        {"type": "browser", "id": 2}
                    ]
                })),
                _ => Reply::Result(json!({"processInfo": [{"type": "browser", "id": 7}]})),
            },
            _ => Reply::ok(),
        })
        .await;
        let mut input = json!({
            "manualLoginProfileDir": home.path(),
            "remoteChrome": {"host": "127.0.0.1", "port": remote.port}
        });
        // For `version-mismatch`, use `/json/version` discovery where fake::browser advertises
        // `"Browser": "PUBLIC"` whilst `Browser.getVersion` returns `"Chrome/132.0.0.0"`.
        if case != "version-mismatch" {
            input["remoteChromeBrowserWSEndpoint"] = json!(remote.browser_ws());
        }
        let result = crate::browser_chrome::TEST_STARTUP_LOCK
            .scope(
                home.path().join("startup.lock"),
                inspect(
                    &input,
                    &env,
                    home.path(),
                    Duration::from_secs(3),
                    &CancellationToken::new(),
                ),
            )
            .await
            .unwrap();
        assert_eq!(result["status"], "controls_broken", "{case}: {result}");
        assert_eq!(
            result["reason"], "browser_identity_unverified",
            "{case}: {result}"
        );
        assert_eq!(result["observations"]["browserConnected"], false, "{case}");
        assert_eq!(result["cleanupComplete"], true, "{case}");
    }
}

#[tokio::test]
async fn remote_chrome_rejects_invalid_config_and_local_path_stays_unchanged() {
    let home = tempfile::tempdir().unwrap();
    let env = test_env(home.path());
    let cancel = CancellationToken::new();
    for bad_remote in [
        json!({"host": "", "port": 9333}),
        json!({"host": "127.0.0.1/bad", "port": 9333}),
        json!({"host": "127.0.0.1", "port": 0}),
        json!({"host": "::1", "port": 1}),
    ] {
        let result = inspect(
            &json!({"manualLoginProfileDir": home.path(), "remoteChrome": bad_remote}),
            &env,
            home.path(),
            Duration::from_secs(2),
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(result["status"], "controls_broken", "{bad_remote}");
        assert_eq!(result["observations"]["browserConnected"], false);
        assert_eq!(result["cleanupComplete"], true);
    }
    // Non-remote local path remains unchanged: missing Chrome still reports `browser_missing`.
    let local = TEST_DETECTED
        .scope(
            None,
            inspect(
                &json!({"manualLoginProfileDir": home.path()}),
                &env,
                home.path(),
                Duration::from_secs(2),
                &cancel,
            ),
        )
        .await
        .unwrap();
    assert_eq!(local["status"], "browser_missing");
    assert_eq!(local["observations"]["browserConnected"], false);
    assert_eq!(local["cleanupComplete"], true);
}
