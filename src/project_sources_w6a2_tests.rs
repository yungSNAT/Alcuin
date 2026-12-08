//! The MCP `project_sources` tool's browser run, on the in-memory Sources page.
use super::tests::{fake_devtools, sources_browser};
use super::*;

const PROJECT: &str = "https://chatgpt.com/g/g-p-public/project?tab=sources";

#[tokio::test]
async fn the_mcp_tool_lists_a_project_in_the_browser_and_reports_its_sources() {
    let home = tempfile::tempdir().unwrap();
    let (browser, commands, peer) = fake_devtools(sources_browser("")).await;
    let configured = crate::browser_chrome::ConfiguredChrome {
        profile: crate::browser_profile::ProfileRegistry::open(&home.path().join("PUBLIC-profile"))
            .unwrap(),
        connection: ChromeConnection::fixture(
            crate::browser_chrome::AttachmentEndpoint {
                host: "127.0.0.1".into(),
                port: 9,
                browser_ws_endpoint: "ws://127.0.0.1:9/devtools/browser/PUBLIC".into(),
            },
            browser,
            None,
            None,
        ),
        source_profile: None,
        notes: vec![],
    };
    let mut env = Environment::new();
    env.insert("HOME".into(), home.path().to_string_lossy().into_owned());
    env.insert(
        "ORACLE_HOME_DIR".into(),
        home.path().join(".oracle").to_string_lossy().into_owned(),
    );
    let server = crate::mcp::AlcuinMcp {
        store: crate::sessions::SessionStore::new(home.path()),
        cwd: home.path().to_path_buf(),
        env,
    };
    let result = TEST_CHROME
        .scope(
            std::cell::RefCell::new(Some(configured)),
            server.project_sources(
                &json!({"operation":"list","chatgptUrl":PROJECT}),
                &json!({"manualLogin":true,"keepBrowser":true}),
                &CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
    peer.await.unwrap();

    let result = serde_json::to_value(result).unwrap();
    assert_eq!(
        result["content"][0]["text"],
        "Project Sources list completed: 1 source(s)."
    );
    let value = &result["structuredContent"];
    assert_eq!(value["status"], "ok");
    assert_eq!(value["operation"], "list");
    assert_eq!(value["projectUrl"], PROJECT);
    assert_eq!(value["dryRun"], false);
    assert_eq!(
        value["sourcesAfter"],
        json!([{"name":"PUBLIC-notes.txt","index":0,"status":"unknown"}])
    );
    // Only the run's own tab is opened on the project and closed.
    let commands = commands.lock().unwrap();
    let navigated = commands
        .iter()
        .filter(|command| command["method"] == "Page.navigate")
        .map(|command| command["params"]["url"].clone())
        .collect::<Vec<_>>();
    assert_eq!(navigated, [json!("https://chatgpt.com/"), json!(PROJECT)]);
    assert_eq!(
        commands
            .iter()
            .filter(|command| command["method"] == "Target.closeTarget")
            .count(),
        1
    );
}
