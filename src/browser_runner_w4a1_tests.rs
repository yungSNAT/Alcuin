//! A selected tab run end to end through `run_native`: the worker attaches to a running browser
//! found by its `DevToolsActivePort` metadata, and the fixture exchange answers over loopback TCP.
use super::*;

/// The first attach-running metadata root `browser_attach_running` searches under `home`.
fn metadata_root(home: &std::path::Path) -> PathBuf {
    if cfg!(windows) {
        home.join("AppData/Local")
    } else if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        home.join(".config")
    }
}

/// A native worker environment confined to `home`, with the short stable-answer window the
/// fixture limits use.
fn worker_environment(home: &std::path::Path) -> Environment {
    let home_text = home.to_string_lossy().into_owned();
    Environment::from([
        ("HOME".into(), home_text.clone()),
        ("USERPROFILE".into(), home_text),
        (
            "LOCALAPPDATA".into(),
            metadata_root(home).to_string_lossy().into_owned(),
        ),
        ("ORACLE_TERMINAL_MIN_STABLE_MS".into(), "2".into()),
    ])
}

/// A prepared, owned selected-tab session attached to a running browser on `port`.
fn attached_session(
    home: &tempfile::TempDir,
    store: &SessionStore,
    fault: Fault,
    port: u16,
) -> (String, ProcessIdentity) {
    let input = fixture_input(home, fault, false, &json!({}));
    let mut resolved =
        crate::execution::resolve(&input, &json!({}), &Environment::new(), home.path()).unwrap();
    resolved.browser["browserTabRef"] = json!("TARGET-PUBLIC");
    resolved.browser["attachRunning"] = json!(true);
    resolved.browser["remoteChrome"] = json!({"host":"127.0.0.1","port":port});
    resolved.browser["cookieSync"] = json!(false);
    resolved.browser["manualLoginCookieSync"] = json!(false);
    resolved.browser["inputTimeoutMs"] = json!(5000);
    resolved.options["browserConfig"] = resolved.browser.clone();
    let meta = prepare_with_base(store, &resolved, home.path(), None).unwrap();
    let id = meta["id"].as_str().unwrap().to_owned();
    let identity = ProcessIdentity::current().unwrap();
    start_owner(store, &id, &identity).unwrap();
    (id, identity)
}

#[tokio::test]
async fn an_attached_running_browser_runs_the_selected_tab_and_records_its_profile_root() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let profile_root = metadata_root(home.path()).join("PUBLIC-attached");
    fs::create_dir_all(profile_root.join("Default")).unwrap();
    fs::write(
        profile_root.join("Default/DevToolsActivePort"),
        format!("{port}\n/devtools/browser/PUBLIC\n"),
    )
    .unwrap();
    let (id, identity) = attached_session(&home, &store, Fault::Borrowed, port);
    let sends = Arc::new(AtomicUsize::new(0));
    let closes = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(vec![]));
    let cancel = CancellationToken::new();
    let exchange = Exchange {
        fault: Fault::Borrowed,
        prompt: String::new(),
        url: "https://chatgpt.com/".into(),
        owner: Value::Null,
        commit: Value::Null,
        before: true,
        turns: vec![],
        sends: sends.clone(),
        closes: closes.clone(),
        closed: false,
        externally_closed: Arc::new(AtomicBool::new(false)),
        trace: trace.clone(),
        cancel: cancel.clone(),
        store: store.clone(),
        id: id.clone(),
        download_stage: None,
        result_reads: 0,
        recovery_observed: false,
        download_count: 0,
        delayed_image_visible: false,
        retirement_marker: None,
        pending_retirement_read: false,
        cleanup_lock: None,
    };
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        // One browser socket carries the whole run; any later connection is refused.
        drop(listener);
        let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        exchange.run(socket).await;
    });
    let meta = run_native(
        &store,
        &id,
        &worker_environment(home.path()),
        &identity,
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(meta["status"], "completed", "{meta}");
    assert_eq!(meta["recoveryRequired"], false, "{meta}");
    assert_eq!(sends.load(Ordering::SeqCst), 1);
    assert_eq!(closes.load(Ordering::SeqCst), 0);
    let saved = store.require(&id).unwrap();
    let runtime = &saved["browser"]["runtime"];
    assert_eq!(runtime["borrowedTarget"]["targetId"], "TARGET-PUBLIC");
    assert!(
        runtime["chromeProfileRoot"]
            .as_str()
            .is_some_and(|root| root.ends_with("PUBLIC-attached")),
        "{runtime}"
    );
    let log = store.log(&id).unwrap();
    assert!(
        log.contains(&format!(
            "Using explicit attach-running target 127.0.0.1:{port}."
        )),
        "{log}"
    );
    assert!(
        log.contains("Selected attach-running browser metadata from"),
        "{log}"
    );
    // The worker disconnects its browser socket when it settles; the peer then ends.
    peer.await.unwrap();
    let methods: Vec<String> = trace
        .lock()
        .unwrap()
        .iter()
        .map(|request| request["method"].as_str().unwrap_or("").to_owned())
        .collect();
    assert!(
        !methods
            .iter()
            .any(|m| m == "Target.createTarget" || m == "Target.closeTarget"),
        "{methods:?}"
    );
}

#[tokio::test]
async fn a_saved_resume_url_on_a_selected_tab_is_refused_before_any_send() {
    let f = fixture(Fault::Borrowed, false).await;
    f.store
        .update(&f.id, |meta| {
            let mut config = meta["browser"]["config"].clone();
            config["resumeConversationUrl"] = json!("https://chatgpt.com/c/consult-public");
            Ok(Some(
                json!({"browser":{"config":config,"runtime":meta["browser"]["runtime"]}}),
            ))
        })
        .unwrap();
    let error = run(&f).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("Temporary Chat cannot be reopened by URL"),
        "{error:#}"
    );
    assert_eq!(f.sends.load(Ordering::SeqCst), 0);
    assert_eq!(f.closes.load(Ordering::SeqCst), 0);
    assert!(!methods(&f).iter().any(|m| m == "Page.navigate"));
    stop(f).await;
}

#[tokio::test]
async fn explicit_cookie_bootstrap_refuses_an_attached_running_browser_before_connecting() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let (id, identity) = attached_session(&home, &store, Fault::CookieBootstrap, port);
    let batch = crate::browser_auth::CookieBootstrap::resolve_explicit(
        &json!({"browserInlineCookies":r#"[{"name":"PUBLIC-cookie","value":"PUBLIC-cookie-sentinel"}]"#}),
        &json!({}),
        &Environment::new(),
        home.path(),
    )
    .unwrap()
    .unwrap();
    let error = run_native_authenticated(
        &store,
        &id,
        &worker_environment(home.path()),
        &identity,
        &CancellationToken::new(),
        Some(&batch),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("Explicit cookie bootstrap cannot seed a borrowed browser attachment"),
        "{error:#}"
    );
    let meta = store.require(&id).unwrap();
    assert_eq!(meta["status"], "error", "{meta}");
    assert!(!meta.to_string().contains("PUBLIC-cookie-sentinel"));
    // The refusal precedes any browser connection.
    assert!(listener.accept().is_err());
}
