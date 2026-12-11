//! Local service configuration keeps browser authority on the host.
use crate::{
    config::Environment,
    remote_driver::BrowserDriver,
    remote_host::{HostOptions, RemoteHost},
    sessions::SessionStore,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub fn access_token() -> String {
    let mut entropy = Vec::with_capacity(32);
    for _ in 0..2 {
        entropy.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    crate::artifacts::sha256(&entropy)[..32].into()
}
/// Reads a serve token file: one trailing line ending is allowed, nothing else may break a line.
pub fn read_token_file(path: &Path) -> Result<String> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read token file {}", path.display()))?;
    let token = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(&raw);
    ensure!(
        !token.contains(['\r', '\n']),
        "Token file {} must hold the token on one line",
        path.display()
    );
    ensure!(
        !crate::policy::trim(token).is_empty(),
        "Token file {} is empty",
        path.display()
    );
    Ok(token.into())
}
pub(crate) fn endpoint(value: &Value) -> Result<Value> {
    let converted;
    let value = if value.is_object() {
        let host = value["host"]
            .as_str()
            .context("Configured Remote Chrome host is missing")?;
        let port = value["port"]
            .as_u64()
            .filter(|port| *port > 0 && *port <= 65535)
            .context("Configured Remote Chrome port must be between 1 and 65535")?;
        let host = crate::policy::trim(host);
        ensure!(!host.is_empty(), "Configured Remote Chrome host is missing");
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.into()
        };
        converted = json!(format!("{host}:{port}"));
        &converted
    } else {
        value
    };
    let Some(raw) = value
        .as_str()
        .map(crate::policy::trim)
        .filter(|value| !value.is_empty())
    else {
        ensure!(value.is_null(), "Remote Chrome target must use host:port");
        return Ok(Value::Null);
    };
    let (hostname, segment) = raw
        .rsplit_once(':')
        .context("Remote Chrome requires host:port")?;
    let segment = segment.trim();
    let port = crate::bridge::parse_port(segment)
        .context("Remote Chrome requires a port between 1 and 65535")?;
    ensure!(
        !hostname.starts_with('[') || segment.bytes().all(|byte| byte.is_ascii_digit()),
        "Bracketed Remote Chrome targets require an integer port"
    );
    let url = reqwest::Url::parse(&format!("http://{}:{port}", hostname.trim()))?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "Remote Chrome target must use host:port"
    );
    let host = url
        .host_str()
        .context("Remote Chrome host is missing")?
        .trim_matches(['[', ']']);
    Ok(json!({"host":host,"port":port}))
}
pub fn browser_config(
    config: &Value,
    flags: &Value,
    env: &Environment,
    cwd: &Path,
) -> Result<Value> {
    let config = &config["browser"];
    let attach = flags
        .get("attachRunning")
        .or(config.get("attachRunning"))
        .cloned()
        .unwrap_or(json!(false));
    ensure!(
        attach.is_boolean(),
        "Host browser attachRunning must be a boolean"
    );
    let remote = endpoint(
        flags
            .get("remoteChrome")
            .or(config.get("remoteChrome"))
            .unwrap_or(&Value::Null),
    )?;
    let wait = if let Some(raw) = flags["approvalWait"]
        .as_str()
        .or_else(|| env.get("ORACLE_BROWSER_APPROVAL_WAIT").map(String::as_str))
        .map(crate::policy::trim)
        .filter(|value| !value.is_empty())
    {
        crate::followup::attachment_timeout(raw)
            .context("Invalid browser approval wait duration")?
    } else {
        match &config["approvalWaitMs"] {
            Value::Null => 20000.0,
            Value::Number(value) => value
                .as_f64()
                .context("Invalid configured browser approval wait")?,
            Value::String(value) if crate::policy::trim(value).is_empty() => 20000.0,
            Value::String(value) => crate::followup::attachment_timeout(value)
                .context("Invalid configured browser approval wait")?,
            _ => anyhow::bail!("Invalid configured browser approval wait"),
        }
    };
    ensure!(
        wait.is_finite() && wait.fract() == 0.0 && wait > 0.0 && wait <= i32::MAX as f64,
        "Browser approval wait must be a positive integer no greater than 2147483647ms"
    );
    let attached = attach == true || remote.is_object();
    let user_home = env
        .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .context("Service has no user home")?;
    let profile = cwd.join(crate::config::manual_login_profile_dir(
        [flags["manualLoginProfileDir"].as_str()],
        env,
        user_home,
    )?);
    let manual =
        !attached && (flags["manualLogin"] == true || flags["cookieSync"] != true || cfg!(windows));
    let mut browser = json!({"attachRunning":attach,"remoteChrome":remote,"approvalWaitMs":wait as u64,
        "manualLogin":manual,"manualLoginProfileDir":profile,"keepBrowser":true,"cookieSync":!attached && !manual && flags["cookieSync"]==true});
    if browser["cookieSync"] == true {
        // Ordinary service runs read the host's literal Default profile into a fresh
        // owned profile per run. Clients choose neither the source nor its batch.
        browser["manualLoginProfileDir"] = Value::Null;
        browser["chromeProfile"] = json!("Default");
        if let Some(fields) = browser.as_object_mut() {
            fields.remove("keepBrowser");
        }
    }
    Ok(browser)
}
/// Installs the interrupt and termination handlers when called, not when first polled, so a
/// signal sent before the caller awaits the result still ends it instead of killing the process.
/// Tokio keeps the handlers for the rest of the process.
pub(crate) fn shutdown_signal() -> impl Future<Output = Result<()>> {
    #[cfg(unix)]
    let handlers = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        )
    };
    #[cfg(not(unix))]
    let interrupt = tokio::signal::windows::ctrl_c();
    async move {
        #[cfg(unix)]
        {
            let (terminate, interrupt) = handlers;
            let mut terminate = terminate?;
            let mut interrupt = interrupt.context("Service interrupt signal failed")?;
            tokio::select! {_=interrupt.recv()=>Ok(()),signal=terminate.recv()=>signal.context("Service termination signal handler closed")}
        }
        #[cfg(not(unix))]
        {
            interrupt
                .context("Service interrupt signal failed")?
                .recv()
                .await;
            Ok(())
        }
    }
}
/// Returns false when the service must not start because ordinary sync found no session.
pub(crate) async fn bootstrap(
    browser: &Value,
    environment: &Environment,
    cwd: &Path,
    cancel: &CancellationToken,
) -> Result<bool> {
    ensure!(
        !cancel.is_cancelled(),
        "Browser bootstrap cancelled before startup"
    );
    if browser["attachRunning"] == true || browser["remoteChrome"].is_object() {
        println!("Using the host browser attachment; skipping local Chrome login/bootstrap.");
        return Ok(true);
    }
    if crate::browser_auth::ordinary_sync(browser) {
        println!(
            "Warning: Chrome cookie copying can invalidate an active ChatGPT session when tokens rotate. Prefer the default dedicated manual-login profile when possible."
        );
        println!("Loading ChatGPT cookies from this host's Chrome profile...");
        // The warm-up batch is discarded; each owned run reads its own fresh batch.
        return match Box::pin(crate::browser_auth::warm_up(environment, cwd, cancel)).await {
            Ok(count) => {
                println!(
                    "Detected {count} ChatGPT cookies on this host; runs will reuse this session."
                );
                Ok(true)
            }
            Err(error) => {
                ensure!(
                    !cancel.is_cancelled(),
                    "Browser bootstrap cancelled during cookie warm-up"
                );
                println!("Unable to load local ChatGPT cookies on this host: {error:#}");
                println!("No ChatGPT cookies detected on this host.");
                println!(
                    "Please open https://chatgpt.com/ in this host's browser and sign in; then rerun."
                );
                Ok(false)
            }
        };
    }
    ensure!(
        browser["manualLogin"] == true && browser["cookieSync"] != true,
        "Service cookie bootstrap remains gated; use the dedicated manual-login profile or a host browser attachment"
    );
    let path = browser["manualLoginProfileDir"]
        .as_str()
        .context("Service manual-login profile directory is missing")?;
    // Reference order: the guidance precedes the manual-login launch.
    println!("No ChatGPT cookies detected on this host.");
    println!(
        "Cookie extraction is unavailable on this platform. Using manual-login Chrome profile at {}. Remote runs will reuse this profile; sign in once when the browser opens.",
        cwd.join(path).components().collect::<PathBuf>().display()
    );
    let executable = crate::browser_detect::chrome(environment).context(
        "No Chrome installation detected; set trusted CHROME_PATH for service bootstrap",
    )?;
    let profile = crate::browser_profile::ProfileRegistry::open(&cwd.join(path))?;
    let connection = crate::browser_chrome::ChromeConnection::launch_manual_login(
        profile,
        crate::browser_chrome::ChromeLaunch {
            executable,
            cwd: cwd.into(),
            environment: environment.clone(),
            debug_port: None,
            timeout: Duration::from_millis(browser["approvalWaitMs"].as_u64().unwrap_or(20_000)),
            keep_browser: true,
            headless: false,
            hide_window: false,
            keep_window_behind: false,
            borrow_profile_owner: false,
        },
        cancel,
    )
    .await?;
    connection.leave_open(Duration::from_secs(1)).await?;
    Ok(true)
}
pub async fn serve(
    store: SessionStore,
    options: HostOptions,
    token_generated: bool,
    browser_config: Value,
    environment: Environment,
    cwd: PathBuf,
    cancel: &CancellationToken,
) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "Service cancelled before startup");
    if !bootstrap(&browser_config, &environment, &cwd, cancel).await? {
        return Ok(());
    }
    let token = options.token.clone();
    let sessions = store.clone();
    let driver = BrowserDriver {
        environment,
        cwd,
        browser_config,
    };
    if let Some(requested) = options.max_concurrent_runs
        && options.max_browser_tabs < requested
    {
        println!(
            "[serve] Admitting {} concurrent run(s): the host tab cap is lower than the requested {requested}.",
            options.max_browser_tabs
        );
    }
    let host = RemoteHost::start(store, options, driver.driver()).await?;
    println!("Listening at {}", host.address);
    if token_generated {
        println!("Access token: {token}");
    } else {
        println!("Access token: supplied (not printed)");
    }
    println!("Leave this terminal running; press Ctrl+C to stop alcuin serve.");
    let stopped = tokio::select! {_=cancel.cancelled()=>Ok(()),signal=shutdown_signal()=>signal};
    let shutdown = host.shutdown().await;
    // Unacknowledged runs keep their answer tab, so their fresh Chrome stays retained.
    Box::pin(crate::browser_runner::settle_deferred_fresh(
        &sessions, None,
    ))
    .await;
    crate::session_attach::with_cleanup(stopped, shutdown, None, "Service shutdown also failed")
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn borrowed_bootstrap_needs_no_local_browser_or_profile_and_cancellation_precedes_it() {
        let home = tempfile::tempdir().unwrap();
        for browser in [
            json!({"attachRunning":true}),
            json!({"remoteChrome":{"host":"127.0.0.1","port":1}}),
        ] {
            bootstrap(
                &browser,
                &Environment::new(),
                home.path(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(std::fs::read_dir(home.path()).unwrap().next().is_none());
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            assert!(
                bootstrap(&browser, &Environment::new(), home.path(), &cancelled)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("cancelled")
            );
        }
    }
    #[tokio::test]
    async fn cookie_warm_up_without_a_host_session_declines_startup_before_profile_state() {
        let home = tempfile::tempdir().unwrap();
        // No home or Chrome root is supplied, so no real profile can be selected.
        let browser = json!({"manualLogin":false,"cookieSync":true,"manualLoginProfileDir":home.path().join("profile")});
        assert!(
            !bootstrap(
                &browser,
                &Environment::new(),
                home.path(),
                &CancellationToken::new()
            )
            .await
            .unwrap()
        );
        assert!(std::fs::read_dir(home.path()).unwrap().next().is_none());
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            bootstrap(&browser, &Environment::new(), home.path(), &cancelled)
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn serve_declines_to_listen_when_cookie_warm_up_finds_no_host_session() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join("sessions"));
        let browser = json!({"manualLogin":false,"cookieSync":true,"manualLoginProfileDir":home.path().join("profile")});
        let options = HostOptions {
            address: "127.0.0.1:0".parse().unwrap(),
            token: "PUBLIC-token".into(),
            max_concurrent_runs: None,
            max_queued_runs: None,
            max_browser_tabs: 1,
        };
        serve(
            store,
            options,
            false,
            browser,
            Environment::new(),
            home.path().into(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        // Neither the session store nor the profile was created.
        assert!(std::fs::read_dir(home.path()).unwrap().next().is_none());
    }
    #[test]
    fn a_refused_default_profile_needs_an_explicit_service_profile() {
        let env = Environment::from_iter([
            ("HOME".into(), "PUBLIC-home".into()),
            ("USERPROFILE".into(), "PUBLIC-home".into()),
            (crate::config::REFUSE_DEFAULT_PROFILE_ENV.into(), "1".into()),
        ]);
        let error =
            browser_config(&json!({}), &json!({}), &env, Path::new("PUBLIC-cwd")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("refuses the default signed-in browser profile"),
            "{error:#}"
        );
        let browser = browser_config(
            &json!({}),
            &json!({"manualLoginProfileDir":"PUBLIC-profile"}),
            &env,
            Path::new("PUBLIC-cwd"),
        )
        .unwrap();
        assert!(
            browser["manualLoginProfileDir"]
                .as_str()
                .is_some_and(|dir| dir.ends_with("PUBLIC-profile")),
            "{browser}"
        );
    }
    #[test]
    fn ordinary_service_sync_uses_only_the_host_default_profile_and_a_fresh_destination() {
        let env = Environment::from_iter([
            ("HOME".into(), "PUBLIC-home".into()),
            ("USERPROFILE".into(), "PUBLIC-home".into()),
        ]);
        let config = json!({"browser":{"chromeProfile":"PUBLIC-other","chromeCookiePath":"PUBLIC-path","keepBrowser":true}});
        let browser = browser_config(
            &config,
            &json!({"cookieSync":true}),
            &env,
            Path::new("PUBLIC-cwd"),
        )
        .unwrap();
        #[cfg(windows)]
        {
            assert_eq!(browser["manualLogin"], true);
            assert_eq!(browser["cookieSync"], false);
            assert_eq!(browser["keepBrowser"], true);
        }
        #[cfg(not(windows))]
        {
            assert_eq!(browser["manualLogin"], false);
            assert!(crate::browser_auth::ordinary_sync(&browser));
            assert_eq!(browser["chromeProfile"], "Default");
            assert!(browser["manualLoginProfileDir"].is_null());
            assert!(
                browser.get("keepBrowser").is_none() && browser.get("chromeCookiePath").is_none()
            );
        }
        let manual = browser_config(
            &config,
            &json!({"cookieSync":true,"manualLogin":true}),
            &env,
            Path::new("PUBLIC-cwd"),
        )
        .unwrap();
        assert!(!crate::browser_auth::ordinary_sync(&manual) && manual["keepBrowser"] == true);
    }
    #[test]
    fn host_configuration_filters_client_settings_and_preserves_route_precedence() {
        let env = Environment::from_iter([
            ("HOME".into(), "PUBLIC-home".into()),
            ("USERPROFILE".into(), "PUBLIC-home".into()),
            ("ORACLE_BROWSER_APPROVAL_WAIT".into(), "35s".into()),
        ]);
        let config = json!({"browser":{"attachRunning":true,"remoteChrome":{"host":"localhost","port":9222},"approvalWaitMs":40000,"desiredModel":"PUBLIC ignored model","remoteToken":"PUBLIC ignored token","chromePath":"PUBLIC ignored executable","resumeConversationUrl":"PUBLIC ignored conversation"}});
        let browser = browser_config(&config, &json!({}), &env, Path::new("PUBLIC-cwd")).unwrap();
        assert_eq!(
            browser["remoteChrome"],
            json!({"host":"localhost","port":9222})
        );
        assert_eq!(browser["approvalWaitMs"], 35000);
        assert_eq!(browser["cookieSync"], false);
        assert_eq!(browser["manualLogin"], false);
        for key in [
            "desiredModel",
            "remoteToken",
            "chromePath",
            "resumeConversationUrl",
        ] {
            assert!(browser.get(key).is_none());
        }
        let browser=browser_config(&config,&json!({"attachRunning":false,"remoteChrome":"[::1]:1234","approvalWait":"5s","cookieSync":true}),&env,Path::new("PUBLIC-cwd")).unwrap();
        assert_eq!(browser["remoteChrome"], json!({"host":"::1","port":1234}));
        assert_eq!(browser["approvalWaitMs"], 5000);
        assert_eq!(browser["cookieSync"], false);
        for endpoint in [
            "localhost",
            "http://localhost:9222",
            "user:token@localhost:9222",
            "localhost:65536",
        ] {
            assert!(
                browser_config(
                    &json!({}),
                    &json!({"remoteChrome":endpoint}),
                    &env,
                    Path::new("PUBLIC-cwd")
                )
                .is_err(),
                "{endpoint}"
            );
        }
        for (target, port) in [("localhost:80", 80), ("localhost:9222/private", 9222)] {
            assert_eq!(
                browser_config(
                    &json!({}),
                    &json!({"remoteChrome":target}),
                    &env,
                    Path::new("PUBLIC-cwd")
                )
                .unwrap()["remoteChrome"]["port"],
                port
            );
        }
        for wait in ["0", "-1", "0.5ms", "2147483648"] {
            assert!(
                browser_config(
                    &json!({}),
                    &json!({"approvalWait":wait}),
                    &env,
                    Path::new("PUBLIC-cwd")
                )
                .is_err()
            );
        }
        let token = access_token();
        assert_eq!(token.len(), 32);
        assert!(
            token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        assert_ne!(token, access_token());
    }
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "subprocess-only early termination fixture"]
    async fn early_termination_fixture() {
        let shutdown = shutdown_signal();
        // SAFETY: signals only this fixture process.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        tokio::time::timeout(Duration::from_secs(5), shutdown)
            .await
            .unwrap()
            .unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn shutdown_signal_ends_on_a_termination_sent_before_it_is_awaited() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "remote_service::tests::early_termination_fixture",
                "--ignored",
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{}\n{stdout}", output.status);
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn manual_login_bootstrap_launches_and_leaves_chrome_open() {
        use std::os::unix::fs::PermissionsExt;
        struct KillPidFile(PathBuf);
        impl Drop for KillPidFile {
            fn drop(&mut self) {
                let pid = std::fs::read_to_string(&self.0).unwrap_or_default();
                let _ = std::process::Command::new("kill")
                    .args(["-9", pid.trim()])
                    .status();
            }
        }
        let home = tempfile::tempdir().unwrap();
        let pid_file = home.path().join("chrome.pid");
        let _guard = KillPidFile(pid_file.clone());
        let profile_dir = home.path().join("manual-profile");
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use futures_util::{SinkExt, StreamExt};
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio_tungstenite::tungstenite::Message;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut peek = [0u8; 64];
                let n = socket.peek(&mut peek).await.unwrap_or(0);
                if peek[..n].windows(13).any(|w| w == b"/json/version") {
                    let mut request = [0u8; 1024];
                    let _ = socket.read(&mut request).await;
                    let body = format!(
                        r#"{{"webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/test-manual-login"}}"#
                    );
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                } else {
                    tokio::spawn(async move {
                        if let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await {
                            while let Some(Ok(frame)) = ws.next().await {
                                if let Message::Text(text) = frame
                                    && let Ok(val) = serde_json::from_str::<Value>(&text)
                                    && let Some(id) = val.get("id")
                                {
                                    let _ = ws
                                        .send(Message::Text(
                                            json!({"id": id, "result": {}}).to_string().into(),
                                        ))
                                        .await;
                                }
                            }
                        }
                    });
                }
            }
        });
        let wrapper = home.path().join("chromium");
        let script = format!(
            "#!/bin/sh\necho $$ > '{}'\nprintf '{}\\n/devtools/browser/test-manual-login\\n' > '{}/DevToolsActivePort'\nexec sleep 30\n",
            pid_file.display(),
            port,
            profile_dir.display()
        );
        std::fs::write(&wrapper, script).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Environment::from([
            ("CHROME_PATH".into(), wrapper.display().to_string()),
            ("ORACLE_HOME_DIR".into(), home.path().display().to_string()),
        ]);
        let browser = json!({
            "manualLogin": true,
            "cookieSync": false,
            "manualLoginProfileDir": profile_dir.display().to_string(),
            "approvalWaitMs": 10_000,
        });
        let started = bootstrap(&browser, &env, home.path(), &CancellationToken::new())
            .await
            .unwrap();
        server.abort();
        assert!(started);
    }
}
#[cfg(test)]
#[path = "remote_service_coverage2_tests.rs"]
mod coverage2_tests;
#[cfg(test)]
#[path = "remote_service_coverage_tests.rs"]
mod coverage_tests;
