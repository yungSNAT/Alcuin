use super::*;

#[tokio::test]
async fn an_unsafe_queue_capacity_is_refused_before_binding() {
    let home = tempfile::tempdir().unwrap();
    let driver: RunDriver = Arc::new(|_| Box::pin(async { anyhow::bail!("unused") }));
    let error = RemoteHost::start(
        SessionStore::new(home.path().join(".oracle")),
        HostOptions {
            address: "127.0.0.1:0".parse().unwrap(),
            token: "PUBLIC-w4a6 token".into(),
            max_concurrent_runs: Some(1),
            max_queued_runs: Some(usize::MAX),
            max_browser_tabs: 1,
        },
        driver,
    )
    .await
    .err()
    .expect("an unsafe queue capacity must be refused");
    assert_eq!(
        error.to_string(),
        "Run capacity must be a positive safe integer and queue capacity a nonnegative safe integer"
    );
}
