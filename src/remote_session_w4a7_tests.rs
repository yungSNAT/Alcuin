//! A remote dispatch that the host completes finalises the receiver session.

use super::*;
use crate::remote_host::{HostOptions, ProducedRun, RemoteHost, RunContext, RunDriver};
use futures_util::future::BoxFuture;

const TOKEN: &str = "PUBLIC w4a7 token";

#[tokio::test]
async fn a_completed_remote_run_finalises_the_receiver_session_with_its_answer() {
    let home = tempfile::tempdir().unwrap();
    let driver: RunDriver = Arc::new(
        |context: RunContext| -> BoxFuture<'static, Result<ProducedRun>> {
            Box::pin(async move {
                let id = crate::remote_result::session_id(&context.run_id)?;
                context.store.create(
                    json!({"prompt":"PUBLIC remote fixture"}),
                    context.store.home(),
                    Some(&id),
                )?;
                context.store.update(&id, |_| Ok(Some(json!({"status":"running","browser":{"remoteDelivery":{"runId":context.run_id}}}))))?;
                // The receiver completes only a verified Latest (GPT-6) Pro selection.
                let result = json!({"answerText":"PUBLIC remote answer","answerMarkdown":"PUBLIC remote answer",
                    "effectiveModel":"gpt-6-pro","modelSelection":{"verified":true,"source":"chatgpt-model-picker","requestedModel":"Latest","resolvedLabel":"GPT-6"},
                    "thinkingSelection":{"verified":true,"strictFailClosed":true,"source":"chatgpt-thinking-picker","requestedLevel":"pro","resolvedLabel":"Pro"}});
                Ok(ProducedRun {
                    captured: result.clone(),
                    result,
                    artifacts: json!([]),
                })
            })
        },
    );
    let host = RemoteHost::start(
        SessionStore::new(home.path().join("producer")),
        HostOptions {
            address: "127.0.0.1:0".parse().unwrap(),
            token: TOKEN.into(),
            max_concurrent_runs: Some(1),
            max_queued_runs: Some(0),
            max_browser_tabs: 1,
        },
        driver,
    )
    .await
    .unwrap();
    let connection = Connection {
        host: host.address.to_string(),
        token: Some(TOKEN.into()),
    };
    let store = SessionStore::new(home.path().join("receiver"));
    // Notifications stay off, so completion reaches no desktop notifier.
    let mut request = crate::execution::resolve(
        &json!({"prompt":"PUBLIC w4a7 prompt","engine":"browser","model":"gpt-6-pro","notify":false}),
        &json!({}),
        &Environment::new(),
        home.path(),
    )
    .unwrap();
    request.options["browserConfig"] = request.browser.clone();
    let meta = prepare(&store, &request, home.path(), &connection).unwrap();
    let id = meta["id"].as_str().unwrap().to_owned();
    let identity = ProcessIdentity::current().unwrap();
    crate::execution::start_owner(&store, &id, &identity, false).unwrap();
    let finished = execute(
        &store,
        &id,
        &connection,
        &identity,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(finished["status"], "completed", "{finished}");
    assert_eq!(store.require(&id).unwrap()["status"], "completed");
    assert!(store.log(&id).unwrap().contains("PUBLIC remote answer"));
    host.shutdown().await.unwrap();
}
