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

async fn spawn_remote_server<F>(
    version_body: impl Fn(u16) -> Value + Send + Sync + 'static,
    respond: F,
) -> (u16, tokio::task::JoinHandle<()>)
where
    F: Fn(&fake::Request) -> Option<Reply> + Send + Sync + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let version_body = Arc::new(version_body);
    let respond = Arc::new(respond);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let version_body = version_body.clone();
            let respond = respond.clone();
            tokio::spawn(async move {
                let mut peek = [0u8; 512];
                let Ok(n) = stream.peek(&mut peek).await else {
                    return;
                };
                if String::from_utf8_lossy(&peek[..n]).starts_with("GET /json/version ") {
                    let mut drain = [0u8; 1024];
                    let _ = stream.read(&mut drain).await;
                    let body = version_body(port).to_string();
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
                    let Some(reply) = respond(&req) else {
                        break;
                    };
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

fn default_version_body(port: u16) -> Value {
    json!({
        "Browser": "Chrome/132.0.6834.110",
        "Protocol-Version": "1.3",
        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/REMOTE")
    })
}

fn write_executable_launcher(dir: &Path, marker: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let script = dir.join("fake-launcher.cmd");
        std::fs::write(
            &script,
            format!("@echo off\r\necho ran>\"{}\"\r\n", marker.display()),
        )
        .unwrap();
        script
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-launcher.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho ran > \"{}\"\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }
}

#[tokio::test]
async fn healthy_remote_chrome_connects_non_destructively_and_leaves_browser_alive() {
    let home = tempfile::tempdir().unwrap();
    let env = test_env(home.path());
    for use_ws in [false, true] {
        let closed = Arc::new(AtomicBool::new(false));
        let browser_closed = Arc::new(AtomicBool::new(false));
        let c = closed.clone();
        let bc = browser_closed.clone();
        let (port, server) = spawn_remote_server(default_version_body, move |req| {
            Some(health_page_reply(req, &c, &bc))
        })
        .await;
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
        assert!(!browser_closed.load(Ordering::SeqCst));
        assert!(!home.path().join("oracle-browser-bringup.lock").exists());
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
        );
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
    let fake_launcher = write_executable_launcher(home.path(), &launcher_marker);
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
    assert!(!launcher_marker.exists(), "launcher must never be executed");
    let formatted = format(&result);
    assert!(
        formatted.contains("remote_chrome_unreachable"),
        "{formatted}"
    );
    assert!(formatted.contains("configured remote Chrome endpoint"));
    assert_eq!(
        RemoteChromeUnreachable("refused".into()).to_string(),
        "Remote Chrome endpoint is unreachable: refused"
    );
}

#[tokio::test]
async fn remote_chrome_with_wrong_identity_or_drop_fails_closed_without_opening_tabs() {
    let home = tempfile::tempdir().unwrap();
    let env = test_env(home.path());
    for (case, use_ws, expected_reason) in [
        ("missing-http-browser", false, "browser_identity_unverified"),
        ("missing-http-protocol", true, "browser_identity_unverified"),
        ("bare-http-product", false, "browser_identity_unverified"),
        ("non-chromium-product", false, "browser_identity_unverified"),
        ("bare-cdp-product", false, "browser_identity_unverified"),
        ("invalid-cdp-protocol", false, "browser_identity_unverified"),
        (
            "explicit-ws-product-mismatch",
            true,
            "browser_identity_unverified",
        ),
        ("protocol-mismatch", false, "browser_identity_unverified"),
        ("get-version-refused", false, "browser_identity_unverified"),
        ("process-info-refused", false, "browser_identity_unverified"),
        ("no-process-array", false, "browser_identity_unverified"),
        (
            "malformed-process-row",
            false,
            "browser_identity_unverified",
        ),
        ("two-browsers", false, "browser_identity_unverified"),
        ("transport-drop-version", false, "remote_chrome_unreachable"),
    ] {
        let (port, server) = spawn_remote_server(
            move |port| match case {
                "missing-http-browser" => json!({
                    "Protocol-Version": "1.3",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/REMOTE")
                }),
                "missing-http-protocol" => json!({
                    "Browser": "Chrome/132.0.6834.110",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/REMOTE")
                }),
                "bare-http-product" => json!({
                    "Browser": "Chrome/",
                    "Protocol-Version": "1.3",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/REMOTE")
                }),
                _ => default_version_body(port),
            },
            move |req| match req.method.as_str() {
                "Browser.getVersion" => match case {
                    "non-chromium-product" => Some(Reply::Result(
                        json!({"product": "node.js/v22.0.0", "protocolVersion": "1.3"}),
                    )),
                    "bare-cdp-product" => Some(Reply::Result(
                        json!({"product": "Chrome/", "protocolVersion": "1.3"}),
                    )),
                    "invalid-cdp-protocol" => Some(Reply::Result(
                        json!({"product": "Chrome/132.0.6834.110", "protocolVersion": "bad"}),
                    )),
                    "explicit-ws-product-mismatch" => Some(Reply::Result(
                        json!({"product": "Chrome/131.0.0.0", "protocolVersion": "1.3"}),
                    )),
                    "protocol-mismatch" => Some(Reply::Result(
                        json!({"product": "Chrome/132.0.6834.110", "protocolVersion": "1.2"}),
                    )),
                    "get-version-refused" => Some(Reply::Error("unsupported".into())),
                    "transport-drop-version" => None,
                    _ => Some(Reply::Result(
                        json!({"product": "Chrome/132.0.6834.110", "protocolVersion": "1.3"}),
                    )),
                },
                "SystemInfo.getProcessInfo" => match case {
                    "process-info-refused" => Some(Reply::Error("unsupported".into())),
                    "no-process-array" => Some(Reply::Result(json!({}))),
                    "malformed-process-row" => Some(Reply::Result(
                        json!({"processInfo": [{"type": "browser", "id": 0}]}),
                    )),
                    "two-browsers" => Some(Reply::Result(json!({
                        "processInfo": [
                            {"type": "browser", "id": 1},
                            {"type": "browser", "id": 2}
                        ]
                    }))),
                    _ => Some(Reply::Result(
                        json!({"processInfo": [{"type": "browser", "id": 7}]}),
                    )),
                },
                other => panic!("unexpected CDP method during negative case {case}: {other}"),
            },
        )
        .await;
        let mut input = json!({
            "manualLoginProfileDir": home.path(),
            "remoteChrome": {"host": "127.0.0.1", "port": port}
        });
        if use_ws {
            input["remoteChromeBrowserWSEndpoint"] =
                json!(format!("ws://127.0.0.1:{port}/devtools/browser/REMOTE"));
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
        assert_eq!(result["reason"], expected_reason, "{case}: {result}");
        assert_eq!(result["observations"]["browserConnected"], false, "{case}");
        assert_eq!(result["cleanupComplete"], true, "{case}");
        server.abort();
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
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(remote::classify_cdp_error(anyhow::anyhow!("cancelled"), &cancelled).is_err());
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
