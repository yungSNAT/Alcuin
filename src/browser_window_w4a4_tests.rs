use super::*;
use crate::cdp::fake::{Reply, peer};

const HIDE: &str = "Browser.setWindowBounds";

/// Runs the macOS arm of `configure_on` against a scripted window peer. `window` answers
/// `Browser.getWindowForTarget` and `observed` answers `Browser.getWindowBounds`.
async fn run_macos(
    profile: &ProfileRegistry,
    config: Value,
    window: Value,
    observed: Value,
) -> (Result<()>, Vec<Value>) {
    let (page, task) = peer(Duration::from_secs(1), move |request| {
        match request.method.as_str() {
            "Browser.getWindowForTarget" => Reply::Result(window.clone()),
            "Browser.getWindowBounds" => Reply::Result(json!({"bounds": observed.clone()})),
            "Browser.setWindowBounds" => Reply::ok(),
            _ => Reply::Error("PUBLIC-unexpected".into()),
        }
    })
    .await;
    let result = configure_on(
        &page,
        profile,
        &config,
        true,
        Duration::from_secs(1),
        &CancellationToken::new(),
    )
    .await;
    page.disconnect_and_wait(Duration::from_secs(1))
        .await
        .unwrap();
    let trace = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    let calls = trace
        .iter()
        .map(|message| json!([message["method"], message["params"]]))
        .collect();
    (result, calls)
}

fn saved_file(home: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(home.join(SAVED_STATE)).unwrap()).unwrap()
}

#[tokio::test]
async fn macos_hiding_saves_the_observed_placement_then_moves_the_window_off_screen() {
    let home = tempfile::tempdir().unwrap();
    let profile = ProfileRegistry::open(home.path()).unwrap();
    let (result, calls) = run_macos(
        &profile,
        json!({"hideWindow": true, "windowBounds": {"left": 1}}),
        json!({"windowId": 7}),
        json!({"left": 120, "top": 200, "width": 1280, "height": 720, "windowState": "normal"}),
    )
    .await;
    result.unwrap();
    assert_eq!(
        Value::Array(calls),
        json!([
            ["Browser.getWindowForTarget", {}],
            ["Browser.getWindowBounds", {"windowId": 7}],
            [HIDE, {"windowId": 7, "bounds": {"left": -32000, "top": -32000, "windowState": "normal"}}]
        ])
    );
    assert_eq!(
        saved_file(home.path()),
        json!({"version": 1, "bounds": {"left": 120, "top": 200, "width": 1280, "height": 720, "windowState": "normal"}})
    );
}

#[tokio::test]
async fn macos_hiding_keeps_an_existing_saved_placement() {
    let home = tempfile::tempdir().unwrap();
    let profile = ProfileRegistry::open(home.path()).unwrap();
    save(
        &profile,
        &Bounds {
            window_state: "maximized".into(),
            ..Bounds::default()
        },
    )
    .unwrap();
    let (result, calls) = run_macos(
        &profile,
        json!({"hideWindow": true}),
        json!({"windowId": 7}),
        json!({"left": 1, "top": 1, "width": 1, "height": 1}),
    )
    .await;
    result.unwrap();
    assert_eq!(
        Value::Array(calls),
        json!([
            ["Browser.getWindowForTarget", {}],
            [HIDE, {"windowId": 7, "bounds": {"left": -32000, "top": -32000, "windowState": "normal"}}]
        ])
    );
    assert_eq!(
        saved_file(home.path()),
        json!({"version": 1, "bounds": {"windowState": "maximized"}})
    );
}

#[tokio::test]
async fn macos_visible_launch_restores_the_saved_placement_and_forgets_it() {
    let home = tempfile::tempdir().unwrap();
    let profile = ProfileRegistry::open(home.path()).unwrap();
    save(
        &profile,
        &Bounds {
            left: Some(120),
            top: Some(200),
            width: Some(1280),
            height: Some(720),
            window_state: normal(),
        },
    )
    .unwrap();
    let (result, calls) = run_macos(&profile, json!({}), json!({"windowId": 7}), json!({})).await;
    result.unwrap();
    assert_eq!(
        Value::Array(calls),
        json!([
            ["Browser.getWindowForTarget", {}],
            [HIDE, {"windowId": 7, "bounds": {"left": 120, "top": 200, "width": 1280, "height": 720, "windowState": "normal"}}]
        ])
    );
    assert!(!home.path().join(SAVED_STATE).exists());
    assert!(saved(&profile).is_none());
}

#[tokio::test]
async fn macos_visible_launch_without_saved_placement_sends_nothing() {
    let home = tempfile::tempdir().unwrap();
    let profile = ProfileRegistry::open(home.path()).unwrap();
    let (result, calls) = run_macos(&profile, json!({}), json!({"windowId": 7}), json!({})).await;
    result.unwrap();
    assert!(calls.is_empty(), "{calls:?}");
}

#[tokio::test]
async fn macos_hiding_fails_without_a_target_window_or_valid_bounds() {
    let home = tempfile::tempdir().unwrap();
    let profile = ProfileRegistry::open(home.path()).unwrap();
    let (result, calls) =
        run_macos(&profile, json!({"hideWindow": true}), json!({}), json!({})).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Chrome has no target window"
    );
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (result, calls) = run_macos(
        &profile,
        json!({"hideWindow": true}),
        json!({"windowId": 7}),
        json!({"left": 0}),
    )
    .await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Chrome returned invalid pre-hide bounds"
    );
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(!home.path().join(SAVED_STATE).exists());
}
