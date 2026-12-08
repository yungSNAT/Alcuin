use super::*;
use crate::sessions::SessionStore;
use tokio_util::sync::CancellationToken;

const RUN_ID: &str = "45678901-1234-1234-1234-123456789abc";
const PROMPT: &str = "PUBLIC-original prompt for remote delivery";

fn fixture() -> (tempfile::TempDir, BrowserDriver, RunContext) {
    let home = tempfile::tempdir().unwrap();
    let driver = BrowserDriver {
        environment: Environment::new(),
        cwd: home.path().to_path_buf(),
        browser_config: json!({}),
    };
    let context = RunContext::fixture(
        RUN_ID,
        json!({"prompt": PROMPT, "options": {}}),
        SessionStore::new(home.path().join(".oracle")),
    );
    (home, driver, context)
}

#[test]
fn an_unwritten_browser_request_leaves_the_delivery_unmarked() {
    let (_home, driver, context) = fixture();
    let error = driver
        .prepare_with(&context, |path, request| {
            assert_eq!(path.file_name().unwrap(), "browser-request.json");
            assert_eq!(request.prompt, PROMPT);
            anyhow::bail!("PUBLIC-request write refused")
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "PUBLIC-request write refused");
    let id = remote_result::session_id(RUN_ID).unwrap();
    let metadata = context.store.require(&id).unwrap();
    assert_eq!(metadata["status"], "pending");
    assert!(
        metadata["browser"]["remoteDelivery"].is_null(),
        "{metadata}"
    );
    assert!(
        !context
            .store
            .directory(&id)
            .unwrap()
            .join("browser-request.json")
            .exists()
    );
}

#[test]
fn a_saved_capture_is_delivered_once_with_its_registration_warning() {
    let (home, driver, context) = fixture();
    let id = driver.prepare(&context).unwrap();
    let store = &context.store;
    let answer = "PUBLIC captured answer";
    let receipt = artifacts::capture(
        store,
        &id,
        "PUBLIC-answer.md",
        answer.as_bytes(),
        &CancellationToken::new(),
    )
    .unwrap();
    store
        .update(&id, |current| {
            Ok(Some(json!({
                "status": "running",
                "browser": merge_object(&current["browser"], &json!({
                    "capturedAnswer": receipt,
                    "runtime": {"acceptedObservation": {"providerText": answer}}
                }))
            })))
        })
        .unwrap();
    let mut native = remote_protocol::captured(store, &id).unwrap();
    native["savedFiles"] =
        json!([{"kind": "file", "path": home.path().join("PUBLIC-missing.txt")}]);

    let hook = capture_hook(&context);
    hook(native.clone()).unwrap();
    assert_eq!(
        hook(native).unwrap_err().to_string(),
        "Remote capture was already saved"
    );

    let produced = finish(&context, &id).unwrap();
    assert_eq!(produced.captured["answerText"], answer);
    assert_eq!(
        produced.captured["savedFiles"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(produced.result["answerText"], answer);
    let warnings = produced.result["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["code"], "remote-artifact-registration-failed");
    assert_eq!(produced.artifacts, json!([]));

    store
        .update(&id, |current| {
            Ok(Some(json!({
                "browser": merge_object(&current["browser"], &json!({
                    "remoteDelivery": {"runId": "PUBLIC-other run"}
                }))
            })))
        })
        .unwrap();
    assert_eq!(
        finish(&context, &id).err().unwrap().to_string(),
        "Remote producer changed before final delivery"
    );
    context.cancel.cancel();
    assert_eq!(
        finish(&context, &id).err().unwrap().to_string(),
        "Browser run cancelled after capture"
    );
}

#[tokio::test]
async fn run_with_delivers_captured_output_through_finish() {
    let (_home, driver, context) = fixture();
    let answer = "PUBLIC run_with delivered answer";
    let produced = driver
        .run_with(context, |store, id, _, _, cancel, hook| async move {
            let receipt =
                artifacts::capture(&store, &id, "PUBLIC-answer.md", answer.as_bytes(), &cancel)?;
            store.update(&id, |current| {
                Ok(Some(json!({
                    "browser": merge_object(&current["browser"], &json!({
                        "capturedAnswer": receipt,
                        "runtime": {"acceptedObservation": {"providerText": answer}}
                    }))
                })))
            })?;
            let native = remote_protocol::captured(&store, &id)?;
            hook(native)?;
            Ok(json!({}))
        })
        .await
        .unwrap();
    assert_eq!(produced.result["answerText"], answer);
}
