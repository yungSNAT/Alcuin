use super::*;

fn server(home: &std::path::Path, env: Environment) -> AlcuinMcp {
    AlcuinMcp {
        store: SessionStore::new(home),
        cwd: home.to_path_buf(),
        env,
    }
}

#[test]
fn the_tool_fixture_lists_exactly_the_dispatched_tools() {
    // `invoke` routes every fixture name other than these four to project_sources.
    let mut names: Vec<String> = AlcuinMcp::tools()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["consult", "ground", "project_sources", "sessions", "wait"]
    );
}

#[tokio::test]
async fn an_azure_endpoint_without_a_deployment_refuses_dry_and_real_api_consults() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().to_string_lossy().into_owned();
    let server = server(
        home.path(),
        Environment::from([
            ("HOME".into(), path.clone()),
            ("USERPROFILE".into(), path),
            ("AZURE_OPENAI_ENDPOINT".into(), "http://127.0.0.1:9".into()),
            ("ORACLE_DISABLE_NOTIFICATIONS".into(), "1".into()),
        ]),
    );
    for dry_run in [true, false] {
        let error = server
            .invoke(
                "consult",
                json!({"prompt":"PUBLIC synthetic consultation prompt","engine":"api","dryRun":dry_run}),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            providers::AZURE_DEPLOYMENT_REQUIRED,
            "dry run {dry_run}"
        );
    }
    // Neither run created a session.
    assert!(
        server
            .store
            .list_created_since(true, None)
            .unwrap()
            .is_empty()
    );
}
