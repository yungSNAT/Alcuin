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

async fn run_failed_consultation_harvest(
    destination: &str,
) -> (
    tempfile::TempDir,
    SessionStore,
    String,
    String,
    fake::Browser,
    i32,
) {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let closed = Arc::new(AtomicBool::new(false));
    let closed_seen = closed.clone();
    let closed_for_close = closed.clone();
    let own = json!({"targetId":"PUBLIC-own","type":"page","url":URL});
    let user = json!({"targetId":"PUBLIC-user","type":"page","url":"https://chatgpt.com/"});
    let listed = json!([own.clone(), user.clone()]);
    let browser = fake::browser(listed, move |request| match request.method.as_str() {
        "Target.getTargets" => {
            let mut infos = vec![user.clone()];
            if !closed_seen.load(Ordering::SeqCst) {
                infos.insert(0, own.clone());
            }
            Reply::Result(json!({"targetInfos":infos}))
        }
        "Target.attachToTarget" => Reply::Result(json!({"sessionId":"PUBLIC-observation"})),
        "Runtime.evaluate" if request.expression().contains("alcuin-dom:failed-run-claim") => {
            Reply::value(json!({"claimed":true,"own":true,"url":URL,"stopExists":false,"submission":null,"inspection":null}))
        }
        "Runtime.evaluate" => Reply::value(json!({"url":URL,"assistantCount":1,
            "assistantFollowsLatestUser":true,"lastAssistantText":"PUBLIC answer",
            "assistantSnapshot":{"text":"PUBLIC answer"},"lastUserText":"PUBLIC prompt",
            "promptReady":true,"stopExists":false,"completionVisible":true})),
        "Target.closeTarget" => {
            if request.params["targetId"] == "PUBLIC-own" {
                closed_for_close.store(true, Ordering::SeqCst);
            }
            Reply::Result(json!({"success":true}))
        }
        _ => Reply::ok(),
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let id = store
        .create(
            json!({"prompt":"PUBLIC prompt","model":"gpt-6-pro","mode":"browser"}),
            home.path(),
            None,
        )
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws = browser.browser_ws();
    let journal = crate::browser_disposition::TargetJournal::open(&store).unwrap();
    let creator = journal
        .record_creation(
            &crate::browser_disposition::TargetCreation::allocated("PUBLIC-own"),
            &json!({"host":"127.0.0.1","port":browser.port,"browserWSEndpoint":ws,
                "targetId":"PUBLIC-own","claimId":uuid::Uuid::new_v4().to_string()}),
            &crate::process::ProcessIdentity::current().unwrap(),
            Some(&id),
            None,
        )
        .unwrap();
    let allocation = creator["allocationId"].as_str().unwrap().to_owned();
    store
        .update(&id, |_| {
            Ok(Some(json!({"status":"error","mode":"browser","browser":{
            "config":{"inputTimeoutMs":10_000},
            "runtime":{
                "chromeHost":"127.0.0.1","chromePort":browser.port,
                "chromeBrowserWSEndpoint":ws,"chromeTargetId":"PUBLIC-own",
                "conversationId":"public-conversation","tabUrl":URL,
                "ownedRecoveryTarget":{"creator":creator}
            }}})))
        })
        .unwrap();
    let path_string;
    let resolved_dest = if destination == "<temp>" {
        path_string = home.path().join("answer.md").to_string_lossy().into_owned();
        path_string.as_str()
    } else {
        destination
    };
    let args = vec![
        "alcuin",
        "session",
        &id,
        "--harvest",
        "--write-output",
        resolved_dest,
    ];
    let root = parser().try_get_matches_from(args).unwrap();
    let m = root.subcommand_matches("session").unwrap();
    let code = inspect_session(&store, &id, &root, m, &Environment::new())
        .await
        .unwrap();
    (home, store, id, allocation, browser, code)
}

#[tokio::test]
async fn a_harvest_on_a_failed_consultation_tab_writes_output_and_closes_its_tab() {
    let (home, store, child, allocation, browser, code) =
        run_failed_consultation_harvest("<temp>").await;
    assert_eq!(code, 0);
    assert_eq!(
        std::fs::read_to_string(home.path().join("answer.md"))
            .unwrap()
            .trim_end(),
        "PUBLIC answer"
    );
    let saved = store.require(&child).unwrap();
    assert_eq!(
        saved["browser"]["harvest"]["integrity"]["status"],
        "matched"
    );
    assert!(saved["browser"]["runtime"]["answerHarvestedAt"].is_string());
    assert_eq!(
        saved["browser"]["runtime"]["recoveryUnavailable"],
        crate::browser_retirement::FAILED_RUN_TARGET_CLOSED
    );
    assert_eq!(
        saved["browser"]["runtime"]["targetDispositionPending"],
        false
    );
    assert!(
        browser
            .methods()
            .iter()
            .any(|method| method == "Target.closeTarget"),
        "{:?}",
        browser.methods()
    );
    let record = crate::browser_disposition::TargetJournal::open(&store)
        .unwrap()
        .read(&json!(allocation))
        .unwrap();
    assert_eq!(record["disposition"]["decision"], "retired");
    assert_eq!(record["disposition"]["reason"], "failed-run-closed");
}

#[tokio::test]
async fn a_harvest_to_dev_stdout_returns_no_output_path_and_retains_the_tab() {
    let (home, store, child, allocation, browser, code) =
        run_failed_consultation_harvest("/dev/stdout").await;
    assert_eq!(code, 0);
    assert_eq!(
        crate::browser_sessions::write_output(
            &store,
            home.path(),
            "/dev/stdout",
            "PUBLIC answer",
            &CancellationToken::new(),
        )
        .unwrap(),
        None
    );
    let saved = store.require(&child).unwrap();
    assert_eq!(
        saved["browser"]["harvest"]["integrity"]["status"],
        "matched"
    );
    assert!(saved["browser"]["runtime"]["answerHarvestedAt"].is_null());
    assert!(
        !browser
            .methods()
            .iter()
            .any(|method| method == "Target.closeTarget")
    );
    let record = crate::browser_disposition::TargetJournal::open(&store)
        .unwrap()
        .read(&json!(allocation))
        .unwrap();
    assert_eq!(record["disposition"]["decision"], "retained");
}

/// `session <id> <args>` on a session whose run had an output schema, read from a fake tab that
/// shows `answer`. A tab that is not `confirmed` complete leaves the session unsaved. Returns
/// the exit code of `inspect_session` and the saved session.
async fn view_tab_under_schema(
    status: &str,
    args: &[&str],
    answer: &str,
    confirmed: bool,
) -> (i32, Value) {
    let page = json!({"targetId":"PUBLIC-own","type":"page","url":URL});
    let listed = json!([page.clone()]);
    let text = answer.to_owned();
    let browser = fake::browser(listed, move |request| match request.method.as_str() {
        "Target.getTargets" => Reply::Result(json!({"targetInfos":[page.clone()]})),
        "Target.attachToTarget" => Reply::Result(json!({"sessionId":"PUBLIC-observation"})),
        "Runtime.evaluate" => Reply::value(json!({"url":URL,"assistantCount":1,
            "assistantFollowsLatestUser":true,"lastAssistantText":text,
            "assistantSnapshot":{"text":text},"lastUserText":"PUBLIC prompt",
            "strongThinkingActive":!confirmed,
            "promptReady":true,"stopExists":false,"completionVisible":true})),
        _ => Reply::ok(),
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    let schema = json!({"type":"object","required":["x"]});
    let id = store
        .create(
            json!({"prompt":"PUBLIC prompt","model":"gpt-6-pro","mode":"browser","outputSchema":schema}),
            home.path(),
            None,
        )
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws = browser.browser_ws();
    store.update(&id,|_|Ok(Some(json!({"status":status,"mode":"browser","browser":{"config":{"inputTimeoutMs":10_000},"runtime":{
        "chromeHost":"127.0.0.1","chromePort":browser.port,"chromeBrowserWSEndpoint":ws,
        "chromeTargetId":"PUBLIC-own","conversationId":"public-conversation","tabUrl":URL}}})))).unwrap();
    let mut all = vec!["alcuin", "session", &id];
    all.extend_from_slice(args);
    let root = parser().try_get_matches_from(all).unwrap();
    let m = root.subcommand_matches("session").unwrap();
    let code = inspect_session(&store, &id, &root, m, &Environment::new())
        .await
        .unwrap();
    (code, store.require(&id).unwrap())
}

/// A harvest that does not save the tab's answer (the session ended in error and the tab is not
/// confirmed complete) still checks the answer it printed.
#[tokio::test]
async fn a_harvest_that_saves_nothing_still_checks_the_answer_it_printed() {
    let (code, saved) = view_tab_under_schema("error", &["--harvest"], r#"{"y":1}"#, false).await;
    assert_eq!(code, 3);
    assert!(saved.get("outputSchema").is_none(), "{saved}");
    let (code, _) = view_tab_under_schema("error", &["--harvest"], r#"{"x":1}"#, false).await;
    assert_eq!(code, 0);
}

/// `--browser-tab` names a tab the session never saved, and its answer is checked all the same.
#[tokio::test]
async fn a_harvest_of_a_named_tab_checks_the_answer_it_printed() {
    let args = ["--harvest", "--browser-tab", "PUBLIC-own"];
    let (code, _) = view_tab_under_schema("error", &args, r#"{"y":1}"#, false).await;
    assert_eq!(code, 3);
    let (code, _) = view_tab_under_schema("error", &args, r#"{"x":1}"#, false).await;
    assert_eq!(code, 0);
}

/// `--live` on a tab that completes checks the answer it printed whilst the run is still going.
#[tokio::test]
async fn a_live_tail_that_completes_checks_the_answer_it_printed() {
    let args = ["--live", "--browser-tab", "PUBLIC-own"];
    let (code, _) = view_tab_under_schema("running", &args, r#"{"y":1}"#, true).await;
    assert_eq!(code, 3);
    let (code, _) = view_tab_under_schema("running", &args, r#"{"x":1}"#, true).await;
    assert_eq!(code, 0);
}
