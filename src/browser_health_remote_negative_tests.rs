use super::{RemoteRecorder, WsAction, default_version_body, spawn_remote_server, test_env};
use crate::{browser_health::inspect, cdp::fake::Reply};
use serde_json::json;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

async fn wait_for_ws_close(rec: &RemoteRecorder) -> usize {
    let deadline = Instant::now() + Duration::from_millis(500);
    while rec.closed_count() == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    rec.closed_count()
}

#[tokio::test]
async fn remote_chrome_http_metadata_failures_open_no_websocket() {
    let home = tempfile::tempdir().unwrap();
    let env = test_env(home.path());
    for (case, use_ws) in [
        ("missing-browser", false),
        ("missing-protocol", true),
        ("null-browser", false),
        ("null-protocol", false),
        ("non-string-browser", false),
        ("non-string-protocol", false),
        ("bare-product", false),
        ("bad-protocol", false),
    ] {
        let (port, rec, server) = spawn_remote_server(
            move |port| {
                let ws = format!("ws://127.0.0.1:{port}/devtools/browser/REMOTE");
                match case {
                    "missing-browser" => {
                        json!({"Protocol-Version": "1.3", "webSocketDebuggerUrl": ws})
                    }
                    "missing-protocol" => {
                        json!({"Browser": "Chrome/132.0.0.0", "webSocketDebuggerUrl": ws})
                    }
                    "null-browser" => {
                        json!({"Browser": null, "Protocol-Version": "1.3", "webSocketDebuggerUrl": ws})
                    }
                    "null-protocol" => {
                        json!({"Browser": "Chrome/132.0.0.0", "Protocol-Version": null, "webSocketDebuggerUrl": ws})
                    }
                    "non-string-browser" => {
                        json!({"Browser": 132, "Protocol-Version": "1.3", "webSocketDebuggerUrl": ws})
                    }
                    "non-string-protocol" => {
                        json!({"Browser": "Chrome/132.0.0.0", "Protocol-Version": true, "webSocketDebuggerUrl": ws})
                    }
                    "bare-product" => {
                        json!({"Browser": "Chrome/", "Protocol-Version": "1.3", "webSocketDebuggerUrl": ws})
                    }
                    _ => {
                        json!({"Browser": "Chrome/132.0.0.0", "Protocol-Version": "bad", "webSocketDebuggerUrl": ws})
                    }
                }
            },
            |_| WsAction::Unexpected,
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
        assert_eq!(result["status"], "controls_broken", "{case}");
        assert_eq!(result["reason"], "browser_identity_unverified", "{case}");
        assert_eq!(result["observations"]["browserConnected"], false, "{case}");
        assert_eq!(result["cleanupComplete"], true, "{case}");
        assert_eq!(rec.handshakes(), 0, "{case}: must not open WS");
        assert!(rec.methods().is_empty(), "{case}: {:?}", rec.methods());
        server.abort();
    }
}

#[tokio::test]
async fn remote_chrome_cdp_identity_failures_have_no_side_effects() {
    let home = tempfile::tempdir().unwrap();
    let env = test_env(home.path());
    for (case, use_ws, expected_reason, expected_methods) in [
        (
            "non-chromium-product",
            false,
            "browser_identity_unverified",
            vec!["Browser.getVersion"],
        ),
        (
            "bare-cdp-product",
            false,
            "browser_identity_unverified",
            vec!["Browser.getVersion"],
        ),
        (
            "invalid-cdp-protocol",
            false,
            "browser_identity_unverified",
            vec!["Browser.getVersion"],
        ),
        (
            "explicit-ws-mismatch",
            true,
            "browser_identity_unverified",
            vec!["Browser.getVersion"],
        ),
        (
            "protocol-mismatch",
            false,
            "browser_identity_unverified",
            vec!["Browser.getVersion"],
        ),
        (
            "get-version-refused",
            false,
            "browser_identity_unverified",
            vec!["Browser.getVersion"],
        ),
        (
            "transport-drop-version",
            false,
            "remote_chrome_unreachable",
            vec!["Browser.getVersion"],
        ),
        (
            "process-info-refused",
            false,
            "browser_identity_unverified",
            vec!["Browser.getVersion", "SystemInfo.getProcessInfo"],
        ),
        (
            "no-process-array",
            false,
            "browser_identity_unverified",
            vec!["Browser.getVersion", "SystemInfo.getProcessInfo"],
        ),
        (
            "malformed-process-row",
            false,
            "browser_identity_unverified",
            vec!["Browser.getVersion", "SystemInfo.getProcessInfo"],
        ),
        (
            "two-browsers",
            false,
            "browser_identity_unverified",
            vec!["Browser.getVersion", "SystemInfo.getProcessInfo"],
        ),
    ] {
        let (port, rec, server) = spawn_remote_server(default_version_body, move |req| {
            match req.method.as_str() {
                "Browser.getVersion" => match case {
                    "non-chromium-product" => WsAction::Reply(Reply::Result(
                        json!({"product": "node.js/v22.0.0", "protocolVersion": "1.3"}),
                    )),
                    "bare-cdp-product" => WsAction::Reply(Reply::Result(
                        json!({"product": "Chrome/", "protocolVersion": "1.3"}),
                    )),
                    "invalid-cdp-protocol" => WsAction::Reply(Reply::Result(
                        json!({"product": "Chrome/132.0.6834.110", "protocolVersion": "bad"}),
                    )),
                    "explicit-ws-mismatch" => WsAction::Reply(Reply::Result(
                        json!({"product": "Chrome/131.0.0.0", "protocolVersion": "1.3"}),
                    )),
                    "protocol-mismatch" => WsAction::Reply(Reply::Result(
                        json!({"product": "Chrome/132.0.6834.110", "protocolVersion": "1.2"}),
                    )),
                    "get-version-refused" => WsAction::Reply(Reply::Error("unsupported".into())),
                    "transport-drop-version" => WsAction::Drop,
                    _ => WsAction::Reply(Reply::Result(
                        json!({"product": "Chrome/132.0.6834.110", "protocolVersion": "1.3"}),
                    )),
                },
                "SystemInfo.getProcessInfo" => match case {
                    "process-info-refused" => WsAction::Reply(Reply::Error("unsupported".into())),
                    "no-process-array" => WsAction::Reply(Reply::Result(json!({}))),
                    "malformed-process-row" => WsAction::Reply(Reply::Result(
                        json!({"processInfo": [{"type": "browser", "id": 0}]}),
                    )),
                    "two-browsers" => WsAction::Reply(Reply::Result(
                        json!({"processInfo": [{"type": "browser", "id": 1}, {"type": "browser", "id": 2}]}),
                    )),
                    _ => WsAction::Reply(Reply::Result(
                        json!({"processInfo": [{"type": "browser", "id": 7}]}),
                    )),
                },
                _ => WsAction::Unexpected,
            }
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
        assert_eq!(rec.handshakes(), 1, "{case}");
        assert_eq!(rec.methods(), expected_methods, "{case}");
        assert!(
            rec.unexpected().is_empty(),
            "{case}: {:?}",
            rec.unexpected()
        );
        server.abort();
    }
}

#[tokio::test]
async fn remote_chrome_deadline_and_external_cancel_preserve_reason_and_cleanup() {
    let home = tempfile::tempdir().unwrap();
    let env = test_env(home.path());
    for stall_method in ["Browser.getVersion", "SystemInfo.getProcessInfo"] {
        let (port, rec, server) = spawn_remote_server(default_version_body, move |req| {
            if req.method == stall_method {
                WsAction::Stall
            } else if req.method == "Browser.getVersion" {
                WsAction::Reply(Reply::Result(
                    json!({"product": "Chrome/132.0.6834.110", "protocolVersion": "1.3"}),
                ))
            } else {
                WsAction::Unexpected
            }
        })
        .await;
        let input = json!({
            "manualLoginProfileDir": home.path(),
            "remoteChrome": {"host": "127.0.0.1", "port": port}
        });
        let result = crate::browser_chrome::TEST_STARTUP_LOCK
            .scope(
                home.path().join("startup.lock"),
                inspect(
                    &input,
                    &env,
                    home.path(),
                    Duration::from_millis(250),
                    &CancellationToken::new(),
                ),
            )
            .await
            .unwrap();
        assert_eq!(result["status"], "controls_broken", "{stall_method}");
        assert_eq!(
            result["reason"], "remote_chrome_unreachable",
            "{stall_method}: {result}"
        );
        assert_eq!(result["observations"]["browserConnected"], false);
        assert_eq!(result["cleanupComplete"], true, "{stall_method}");
        assert!(rec.unexpected().is_empty(), "{:?}", rec.unexpected());
        assert_eq!(
            wait_for_ws_close(&rec).await,
            1,
            "WS must close on deadline"
        );
        server.abort();

        let (port, rec, server) = spawn_remote_server(default_version_body, move |req| {
            if req.method == stall_method {
                WsAction::Stall
            } else if req.method == "Browser.getVersion" {
                WsAction::Reply(Reply::Result(
                    json!({"product": "Chrome/132.0.6834.110", "protocolVersion": "1.3"}),
                ))
            } else {
                WsAction::Unexpected
            }
        })
        .await;
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let wait_rec = rec.clone();
        tokio::spawn(async move {
            while !wait_rec.methods().iter().any(|m| m == stall_method) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            trigger.cancel();
        });
        let input = json!({
            "manualLoginProfileDir": home.path(),
            "remoteChrome": {"host": "127.0.0.1", "port": port}
        });
        let error = crate::browser_chrome::TEST_STARTUP_LOCK
            .scope(
                home.path().join("startup.lock"),
                inspect(&input, &env, home.path(), Duration::from_secs(5), &cancel),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Browser health cancelled"),
            "{error:#}"
        );
        assert!(rec.unexpected().is_empty(), "{:?}", rec.unexpected());
        assert_eq!(
            wait_for_ws_close(&rec).await,
            1,
            "WS must close on external cancel"
        );
        server.abort();
    }
}
