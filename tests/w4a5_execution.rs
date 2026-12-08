use alcuin::{
    config::Environment,
    execution,
    process::ProcessIdentity,
    providers::{
        ApiTransport, FailureReason, ProviderError, ResponseObserver, ResponseProvider, Route,
    },
    sessions::SessionStore,
};
#[cfg(target_os = "linux")]
use alcuin::{
    remote_host::{HostOptions, RemoteHost, RunDriver},
    remote_session::{self, Connection},
};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};
#[cfg(target_os = "linux")]
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const MODEL: &str = "gpt-6-astra";

fn route(base_url: &str) -> Route {
    Route {
        model: MODEL.into(),
        base_url: base_url.into(),
        provider_label: "synthetic".into(),
        key_source: "SYNTHETIC_KEY".into(),
        azure_deployment_name: None,
        transport: ApiTransport::Responses,
    }
}

fn completed() -> Value {
    json!({"id":"resp_public","status":"completed","model":MODEL,"output_text":["PUBLIC w4a5 answer"],"reasoning":{"mode":"pro"},"usage":{"input_tokens":17,"output_tokens":23,"total_tokens":40}})
}

/// Answers `create` with `response` at once. With `break_evidence`, the saved provider response
/// becomes a directory once the observer has written it.
struct Fake {
    route: Route,
    response: Value,
    break_evidence: Option<PathBuf>,
}
impl ResponseProvider for Fake {
    fn route(&self) -> &Route {
        &self.route
    }
    async fn create(&self, _: &Value, _: &CancellationToken) -> Result<Value> {
        Ok(self.response.clone())
    }
    async fn retrieve(&self, id: &str, _: &CancellationToken) -> Result<Value> {
        bail!("PUBLIC unexpected retrieval of {id}")
    }
    async fn create_observed(
        &self,
        body: &Value,
        cancel: &CancellationToken,
        observer: &dyn ResponseObserver,
    ) -> Result<Value> {
        let response = self.create(body, cancel).await?;
        observer.response(&response)?;
        if let Some(path) = &self.break_evidence {
            fs::remove_file(path)?;
            fs::create_dir_all(path.join("PUBLIC-keep"))?;
        }
        Ok(response)
    }
}

fn fixture(
    response: Value,
    extra: Value,
) -> (
    tempfile::TempDir,
    SessionStore,
    String,
    ProcessIdentity,
    Fake,
) {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    let mut input = json!({"prompt":"PUBLIC w4a5 consultation","engine":"api","notify":false});
    for (key, value) in extra.as_object().unwrap() {
        input[key] = value.clone();
    }
    let request = execution::resolve(&input, &json!({}), &Environment::new(), home.path()).unwrap();
    let route = route("https://synthetic.example/v1");
    let session = execution::prepare(&store, &request, home.path(), route.clone()).unwrap();
    let id = session["id"].as_str().unwrap().to_owned();
    let identity = ProcessIdentity::current().unwrap();
    execution::start_owner(&store, &id, &identity, false).unwrap();
    let provider = Fake {
        route,
        response,
        break_evidence: None,
    };
    (home, store, id, identity, provider)
}

fn evidence(store: &SessionStore, id: &str) -> PathBuf {
    store.directory(id).unwrap().join("provider-response.json")
}

#[tokio::test]
async fn polling_stops_once_the_overall_timeout_has_elapsed() {
    for (background, status, message) in [
        (
            true,
            "queued",
            "Timed out waiting for API background response to finish.",
        ),
        (
            false,
            "in_progress",
            "Timed out waiting for API response after ",
        ),
    ] {
        let (_home, store, id, identity, provider) = fixture(
            json!({"id":"resp_public","status":status}),
            // A nanosecond deadline has passed by the first poll, yet the ready create still dispatches.
            json!({"background":background,"store":true,"timeoutSeconds":1e-9}),
        );
        let error =
            execution::execute(&store, &id, &provider, &identity, &CancellationToken::new())
                .await
                .unwrap_err();
        let failure = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(failure.reason, FailureReason::ClientTimeout);
        assert!(failure.message.starts_with(message), "{}", failure.message);
        let meta = store.require(&id).unwrap();
        assert_eq!(meta["status"], "error");
        assert_eq!(meta["dispatch"]["responseId"], "resp_public");
        assert_eq!(meta["recoveryRequired"], true);
        let saved: Value =
            serde_json::from_slice(&fs::read(evidence(&store, &id)).unwrap()).unwrap();
        assert_eq!(saved["status"], status);
    }
}

#[tokio::test]
async fn an_unwritable_provider_response_stops_the_run_without_an_answer() {
    // Before the response is saved, then once it is saved and polling saves it again.
    for broken_before_send in [true, false] {
        let (_home, store, id, identity, mut provider) = fixture(completed(), json!({}));
        let path = evidence(&store, &id);
        if broken_before_send {
            fs::create_dir_all(path.join("PUBLIC-keep")).unwrap();
        } else {
            provider.break_evidence = Some(path.clone());
        }
        assert!(
            execution::execute(&store, &id, &provider, &identity, &CancellationToken::new())
                .await
                .is_err()
        );
        let meta = store.require(&id).unwrap();
        assert_eq!(meta["status"], "error", "{meta}");
        assert!(meta.get("capturedAnswer").is_none());
        assert!(path.join("PUBLIC-keep").is_dir());
    }
}

#[tokio::test]
async fn a_logged_run_whose_model_log_is_unwritable_does_not_complete() {
    let (_home, store, id, identity, provider) = fixture(completed(), json!({}));
    store.append_log(&id, Some(MODEL), "").unwrap();
    let models = store.directory(&id).unwrap().join("models");
    let logs: Vec<_> = fs::read_dir(&models)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
        .collect();
    assert_eq!(logs.len(), 1, "{logs:?}");
    fs::remove_file(&logs[0]).unwrap();
    fs::create_dir(&logs[0]).unwrap();
    assert!(
        execution::execute_logged(
            &store,
            &id,
            &provider,
            &identity,
            &CancellationToken::new(),
            None,
        )
        .await
        .is_err()
    );
    let meta = store.require(&id).unwrap();
    assert_ne!(meta["status"], "completed", "{meta}");
    assert!(logs[0].is_dir());
}

/// Serves one JSON `body` and records the request line.
#[cfg(target_os = "linux")]
fn stub(body: String) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let record = seen.clone();
    std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        let mut request = vec![];
        let mut buffer = [0; 4096];
        while let Ok(count) = socket.read(&mut buffer) {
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
        let text = String::from_utf8_lossy(&request);
        record
            .lock()
            .unwrap()
            .push(text.lines().next().unwrap_or("").to_owned());
        let _ = socket.write_all(
            format!(
                "HTTP/1.1 200 PUBLIC\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        );
        let _ = socket.write_all(body.as_bytes());
    });
    (address, seen)
}

/// A synthetic home for the compiled worker, keeping its coverage destination.
#[cfg(target_os = "linux")]
fn worker_environment(home: &std::path::Path) -> Environment {
    let mut environment = Environment::new();
    for key in ["HOME", "USERPROFILE"] {
        environment.insert(key.into(), home.to_string_lossy().into_owned());
    }
    environment.insert("ORACLE_DISABLE_NOTIFICATIONS".into(), "1".into());
    if let Ok(profile) = std::env::var("LLVM_PROFILE_FILE") {
        environment.insert("LLVM_PROFILE_FILE".into(), profile);
    }
    environment
}

/// Waits for the detached worker to finish the session.
#[cfg(target_os = "linux")]
async fn finished(store: &SessionStore, id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let meta = store.require(id).unwrap();
        if matches!(meta["status"].as_str(), Some("completed" | "error")) {
            return meta;
        }
        assert!(tokio::time::Instant::now() < deadline, "{meta}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_detached_api_worker_sends_the_saved_request_with_its_credential() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let (base, seen) = stub(completed().to_string());
    let mut environment = worker_environment(home.path());
    // The worker reads only named application variables, so the credential uses a real source name.
    environment.insert("OPENAI_API_KEY".into(), " PUBLIC-SYNTHETIC-KEY ".into());
    let request = execution::resolve(
        &json!({"prompt":"PUBLIC detached API worker","engine":"api","background":true,"store":true,"notify":false}),
        &json!({}),
        &environment,
        home.path(),
    )
    .unwrap();
    let named = Route {
        key_source: "OPENAI_API_KEY".into(),
        ..route(&base)
    };
    let session = execution::prepare(&store, &request, home.path(), named).unwrap();
    let id = session["id"].as_str().unwrap();
    let pid = execution::launch_detached(
        &store,
        id,
        std::path::Path::new(env!("CARGO_BIN_EXE_alcuin")),
        &environment,
    )
    .await
    .unwrap();
    let meta = finished(&store, id).await;
    assert_eq!(meta["status"], "completed", "{meta}");
    assert_eq!(meta["dispatch"]["state"], "completed");
    assert_eq!(*seen.lock().unwrap(), ["POST /v1/responses HTTP/1.1"]);
    let ack: Value = serde_json::from_slice(
        &fs::read(store.directory(id).unwrap().join("worker-started.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(ack["pid"], pid);
    assert_eq!(ack["sessionId"], id);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_detached_remote_worker_dispatches_once_to_its_saved_host() {
    let home = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let driver: RunDriver = Arc::new(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { anyhow::bail!("PUBLIC remote fixture producer failed") })
    });
    let token = "PUBLIC ephemeral test token";
    let host = RemoteHost::start(
        SessionStore::new(home.path().join("producer")),
        HostOptions {
            address: "127.0.0.1:0".parse().unwrap(),
            token: token.into(),
            max_concurrent_runs: Some(1),
            max_queued_runs: Some(0),
            max_browser_tabs: 1,
        },
        driver,
    )
    .await
    .unwrap();
    let store = SessionStore::new(home.path().join("receiver"));
    let mut environment = worker_environment(home.path());
    environment.insert("ORACLE_REMOTE_TOKEN".into(), token.into());
    let mut request = execution::resolve(
        &json!({"prompt":"PUBLIC detached remote worker","engine":"browser","model":"gpt-6-pro","notify":false}),
        &json!({}),
        &Environment::new(),
        home.path(),
    )
    .unwrap();
    request.options["browserConfig"] = request.browser.clone();
    let connection = Connection {
        host: host.address.to_string(),
        token: Some(token.into()),
    };
    let meta = remote_session::prepare(&store, &request, home.path(), &connection).unwrap();
    let id = meta["id"].as_str().unwrap();
    execution::launch_detached(
        &store,
        id,
        std::path::Path::new(env!("CARGO_BIN_EXE_alcuin")),
        &environment,
    )
    .await
    .unwrap();
    let meta = finished(&store, id).await;
    assert_eq!(meta["status"], "error", "{meta}");
    assert!(
        meta["errorMessage"]
            .as_str()
            .is_some_and(|message| message.contains("PUBLIC remote fixture producer failed")),
        "{meta}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
