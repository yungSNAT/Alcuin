use super::*;
use crate::cdp::fake::{self, Reply};

const URL: &str = "https://chatgpt.com/c/public-conversation";

async fn run_own_tab_harvest(
    write_output: bool,
) -> (
    tempfile::TempDir,
    SessionStore,
    String,
    fake::Browser,
    std::path::PathBuf,
    i32,
) {
    let page = json!({"targetId":"PUBLIC-own","type":"page","url":URL});
    let listed = json!([page.clone()]);
    let browser = fake::browser(listed, move |request| match request.method.as_str() {
        "Target.getTargets" => Reply::Result(json!({"targetInfos":[page.clone()]})),
        "Target.attachToTarget" => Reply::Result(json!({"sessionId":"PUBLIC-observation"})),
        "Runtime.evaluate" => Reply::value(json!({"url":URL,"assistantCount":1,
            "assistantFollowsLatestUser":true,"lastAssistantText":"PUBLIC answer",
            "assistantSnapshot":{"text":"PUBLIC answer"},"lastUserText":"PUBLIC prompt",
            "promptReady":true,"stopExists":false,"completionVisible":true})),
        _ => Reply::ok(),
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let meta = store
        .create(
            json!({"prompt":"PUBLIC prompt","model":"gpt-6-pro","mode":"browser"}),
            home.path(),
            None,
        )
        .unwrap();
    let id = meta["id"].as_str().unwrap().to_owned();
    let ws = browser.browser_ws();
    store.update(&id,|_|Ok(Some(json!({"status":"error","mode":"browser","browser":{"config":{"inputTimeoutMs":10_000},"runtime":{
        "chromeHost":"127.0.0.1","chromePort":browser.port,"chromeBrowserWSEndpoint":ws,
        "chromeTargetId":"PUBLIC-own","conversationId":"public-conversation","tabUrl":URL}}})))).unwrap();
    let output = home.path().join("answer.md");
    let mut args = vec!["alcuin", "session", &id, "--harvest"];
    if write_output {
        args.push("--write-output");
        args.push(output.to_str().unwrap());
    }
    let root = parser().try_get_matches_from(args).unwrap();
    let m = root.subcommand_matches("session").unwrap();
    let code = inspect_session(&store, &id, &root, m, &Environment::new())
        .await
        .unwrap();
    (home, store, id, browser, output, code)
}

/// `session <id> --harvest --write-output <file>` on the session's own tab writes the answer
/// once the completion gate holds, then hands the tab to the failed-run close. No consultation
/// owns this tab, so that close leaves it open.
#[tokio::test]
async fn a_harvest_that_writes_its_own_tab_answer_reaches_the_tab_close() {
    let (_home, store, id, browser, output, code) = run_own_tab_harvest(true).await;
    assert_eq!(code, 0);
    assert_eq!(
        std::fs::read_to_string(&output).unwrap().trim_end(),
        "PUBLIC answer"
    );
    let saved = store.require(&id).unwrap();
    assert_eq!(
        saved["browser"]["harvest"]["integrity"]["status"],
        "matched"
    );
    assert!(
        !browser
            .methods()
            .iter()
            .any(|method| method == "Target.closeTarget"),
        "{:?}",
        browser.methods()
    );
}

/// Without `--write-output`, `--harvest` prints the answer and skips the failed-run close.
#[tokio::test]
async fn a_harvest_without_write_output_skips_the_tab_close() {
    let (_home, store, id, browser, output, code) = run_own_tab_harvest(false).await;
    assert_eq!(code, 0);
    assert!(!output.exists());
    let saved = store.require(&id).unwrap();
    assert_eq!(
        saved["browser"]["harvest"]["integrity"]["status"],
        "matched"
    );
    assert!(
        !browser
            .methods()
            .iter()
            .any(|method| method == "Target.closeTarget"),
        "{:?}",
        browser.methods()
    );
}
