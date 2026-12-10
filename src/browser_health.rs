//! Advisory inspection in a fresh owned tab, without selecting or sending.
use crate::{
    browser_chrome::{ChromeConnection, ChromeLaunch},
    browser_profile::{MAX_TABS, ProfileRegistry},
    browser_renderer::RendererReservation,
    browser_target::{AllocationState, TargetAcquisition},
    cdp::Cdp,
    config::Environment,
    policy::{self, ThinkingTime},
    sessions::timestamp,
    storage::DirectoryLock,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
const LOGIN: &str = include_str!("../browser-scripts/health-login.js");
pub(crate) const GUARD: &str = include_str!("../browser-scripts/health-guard.js");
#[cfg(test)]
tokio::task_local! {
    static TEST_CHROME: std::cell::RefCell<Option<ChromeConnection>>;
    static TEST_DETECTED: Option<PathBuf>;
}
/// The installed browser, unless a test scope stands in for detection.
fn detect(environment: &Environment) -> Option<PathBuf> {
    #[cfg(test)]
    if let Ok(detected) = TEST_DETECTED.try_with(Clone::clone) {
        return detected;
    }
    crate::browser_detect::chrome(environment)
}
fn capture(result: &mut Value, status: &str, reason: Option<&str>) {
    result["status"] = json!(status);
    result["capturedAt"] = json!(timestamp());
    if let Some(reason) = reason {
        result["reason"] = json!(reason);
    } else {
        result.as_object_mut().unwrap().remove("reason");
    }
}
#[path = "browser_health_remote.rs"]
mod remote;
pub use remote::format;
#[cfg(test)]
use remote::version;
use remote::{RemoteChromeUnreachable, RemoteConnectOutcome, effort, latest, model};
pub(crate) fn tab_limit(value: &Value) -> usize {
    let number = match value {
        Value::String(s) => {
            let s = policy::trim(s);
            let end = s
                .char_indices()
                .find(|(i, c)| !c.is_ascii_digit() && !(*i == 0 && matches!(c, '+' | '-')))
                .map_or(s.len(), |(i, _)| i);
            s[..end].parse::<f64>().ok()
        }
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        _ => value.as_f64(),
    };
    number
        .filter(|n| n.is_finite() && *n > 0.0)
        .map_or(MAX_TABS, |n| (n as usize).max(1))
}
async fn pause(cancel: &CancellationToken) -> Result<()> {
    tokio::select! {biased;_=cancel.cancelled()=>anyhow::bail!("Browser health cancelled"),_=tokio::time::sleep(Duration::from_millis(200))=>Ok(())}
}
async fn guard(
    page: &Cdp,
    result: &mut Value,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<bool> {
    let value = page
        .evaluate_with_arguments(GUARD, &json!([{}]), timeout, cancel)
        .await?;
    ensure!(
        value["throttled"].is_boolean() && value["modelsLoadFailed"].is_boolean(),
        "Browser health guard failed"
    );
    if value["throttled"] == true {
        capture(result, "throttled", None);
        return Ok(false);
    }
    if value["modelsLoadFailed"] == true {
        capture(result, "controls_broken", None);
        return Ok(false);
    }
    Ok(true)
}
async fn access(
    page: &Cdp,
    result: &mut Value,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<bool> {
    loop {
        let value = page
            .evaluate_with_arguments(LOGIN, &json!([{"timeoutMs":2000}]), timeout, cancel)
            .await?;
        if !guard(page, result, timeout, cancel).await? {
            return Ok(false);
        }
        if value["pageUrl"] == "about:blank" {
            pause(cancel).await?;
            continue;
        }
        let origin = value["pageUrl"]
            .as_str()
            .and_then(|s| reqwest::Url::parse(s).ok())
            .map(|u| u.origin().ascii_serialization());
        if origin.as_deref() != Some("https://chatgpt.com") {
            capture(result, "controls_broken", None);
            return Ok(false);
        }
        if value["cfBlocked"] == true {
            capture(result, "controls_broken", Some("challenge_detected"));
            return Ok(false);
        }
        if value["domLoginCta"] == true && value["ok"] != true
            || value["onAuthPage"] == true
            || value["sessionResolved"] == true && value["sessionAuthenticated"] == false
        {
            result["observations"]["authenticated"] = json!(false);
            capture(result, "sign_in_required", None);
            return Ok(false);
        }
        if value["sessionResolved"] != true || value["sessionAuthenticated"] != true {
            capture(result, "controls_broken", None);
            return Ok(false);
        }
        result["observations"]["authenticated"] = json!(true);
        return Ok(true);
    }
}
pub(crate) async fn inspect_page(
    page: &Cdp,
    result: &mut Value,
    level: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<()> {
    for method in ["Page.enable", "Runtime.enable"] {
        page.call(method, json!({}), timeout, cancel).await?;
    }
    // Picker inspection is privacy-guarded, so health opens the Temporary Chat landing as runs do.
    let url = crate::browser_privacy::landing_url("https://chatgpt.com/")?;
    let expected = crate::browser_dom::navigation(&url)?;
    let navigation = page
        .call("Page.navigate", json!({"url":url}), timeout, cancel)
        .await?;
    ensure!(
        navigation.get("errorText").is_none(),
        "Browser health navigation failed"
    );
    if !access(page, result, timeout, cancel).await? {
        return Ok(());
    }
    let mut reservation =
        RendererReservation::acquire(page.clone(), Uuid::new_v4().to_string(), timeout, cancel)
            .await?;
    let outcome = async {
        crate::browser_dom::wait_initial_navigation(&reservation, &expected, timeout, cancel)
            .await?;
        loop {
            if !guard(page, result, timeout, cancel).await? {
                return Ok(());
            }
            let first_model = model(&reservation.inspect_current_model(timeout, cancel).await?);
            if first_model["status"] == "pending" {
                pause(cancel).await?;
                continue;
            }
            if !latest(&first_model, level) {
                capture(result, "selection_unknown", None);
                return Ok(());
            }
            let first_effort = effort(
                &reservation
                    .inspect_current_effort(level, timeout, cancel)
                    .await?,
            );
            if first_effort["status"] == "pending" {
                pause(cancel).await?;
                continue;
            }
            if !matches!(
                first_effort["status"].as_str(),
                Some("ready" | "capability_unavailable")
            ) {
                capture(result, first_effort["status"].as_str().unwrap(), None);
                return Ok(());
            }
            let final_model = model(&reservation.inspect_current_model(timeout, cancel).await?);
            let final_effort = effort(
                &reservation
                    .inspect_current_effort(level, timeout, cancel)
                    .await?,
            );
            if !access(page, result, timeout, cancel).await? {
                return Ok(());
            }
            if first_model != final_model
                || first_effort != final_effort
                || !latest(&final_model, level)
            {
                capture(result, "selection_unknown", None);
                return Ok(());
            }
            result["observations"]["modelVerified"] = json!(true);
            result["observations"]["effortVerified"] = json!(final_effort["status"] == "ready");
            capture(result, final_effort["status"].as_str().unwrap(), None);
            return Ok::<_, anyhow::Error>(());
        }
    }
    .await;
    let released = reservation
        .release_clean(crate::browser_renderer::CONTROL_ACK_TIMEOUT)
        .await;
    outcome?;
    released
}
pub async fn inspect(
    input: &Value,
    environment: &Environment,
    cwd: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Value> {
    ensure!(
        (Duration::from_millis(1)..=Duration::from_secs(300)).contains(&timeout),
        "Browser health timeout must be between 1ms and 5m."
    );
    policy::assert_model_allowed(input["desiredModel"].as_str())?;
    let level = serde_json::to_value(
        ThinkingTime::parse(ThinkingTime::setting(&input["thinkingTime"])?.unwrap_or("pro"))
            .context("Unknown browser thinking time")?,
    )
    .expect("a unit variant serialises");
    let home = environment
        .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .context("Browser health has no user home")?;
    let oracle_home = crate::config::oracle_home(environment)?;
    let profile_path = crate::config::manual_login_profile_dir(
        [input["manualLoginProfileDir"].as_str()],
        environment,
        home,
    )?;
    let started = Instant::now();
    let mut result = json!({"status":"controls_broken","capturedAt":timestamp(),"elapsedMs":0,"advisory":true,"cleanupComplete":false,"observations":{"browserConnected":false,"authenticated":false,"modelVerified":false,"effortVerified":false}});
    let mut phase = "admission";
    let mut lease = None;
    let mut heartbeat = None;
    let mut bringup = None;
    let mut connection = None;
    let mut target = None;
    let mut acquisition = TargetAcquisition::default();
    let external_cancel = cancel;
    let operation_cancel = cancel.child_token();
    let cancel = &operation_cancel;
    let mut timed_out = false;
    let outcome = {
        let operation = async {
            let profile = ProfileRegistry::open(&profile_path)?;
            let acquired = Arc::new(
                profile
                    .acquire_admission(
                        &format!("health-{}", Uuid::new_v4()),
                        tab_limit(&input["maxConcurrentTabs"]),
                        timeout,
                        cancel,
                        true,
                    )
                    .await?,
            );
            heartbeat = Some(acquired.heartbeat());
            lease = Some(acquired.clone());
            phase = "browser";
            #[cfg(test)]
            let injected = TEST_CHROME
                .try_with(|chrome| chrome.borrow_mut().take())
                .ok()
                .flatten();
            #[cfg(not(test))]
            let injected: Option<ChromeConnection> = None;
            let is_remote = input["remoteChrome"].is_object();
            let (chrome, verified) = match injected {
                Some(chrome) => (chrome, true),
                None if is_remote => {
                    match remote::connect_remote(
                        input,
                        input["remoteChrome"].as_object().unwrap(),
                        timeout.saturating_sub(started.elapsed()),
                        cancel,
                        external_cancel,
                    )
                    .await?
                    {
                        RemoteConnectOutcome::Verified(chrome) => (chrome, true),
                        RemoteConnectOutcome::Unverified(Some(chrome)) => (chrome, false),
                        RemoteConnectOutcome::Unverified(None) => {
                            capture(
                                &mut result,
                                "controls_broken",
                                Some("browser_identity_unverified"),
                            );
                            return Ok(());
                        }
                        RemoteConnectOutcome::Unreachable(chrome, detail) => {
                            connection = Some(chrome);
                            return Err(anyhow::Error::new(RemoteChromeUnreachable(detail)));
                        }
                        RemoteConnectOutcome::Cancelled(chrome, detail) => {
                            connection = Some(chrome);
                            anyhow::bail!("{detail}");
                        }
                    }
                }
                None => {
                    let Some(executable) = input["chromePath"]
                        .as_str()
                        .filter(|s| !policy::trim(s).is_empty())
                        .map(PathBuf::from)
                        .or_else(|| detect(environment))
                    else {
                        capture(&mut result, "browser_missing", None);
                        return Ok(());
                    };
                    let mut chrome = ChromeConnection::launch_health(
                        profile.clone(),
                        ChromeLaunch {
                            executable: executable.clone(),
                            cwd: cwd.into(),
                            environment: environment.clone(),
                            debug_port: None,
                            timeout: timeout.saturating_sub(started.elapsed()),
                            keep_browser: true,
                            headless: false,
                            hide_window: false,
                            keep_window_behind: cfg!(windows),
                            borrow_profile_owner: false,
                        },
                        input["chromePath"]
                            .as_str()
                            .is_some_and(|s| !policy::trim(s).is_empty()),
                        cancel,
                    )
                    .await?;
                    chrome.detach_kept_process()?;
                    let verified = chrome
                        .verify_health_identity(
                            input["chromePath"]
                                .as_str()
                                .filter(|s| !policy::trim(s).is_empty())
                                .map(|_| executable.as_path()),
                            timeout.saturating_sub(started.elapsed()),
                            cancel,
                        )
                        .await?;
                    (chrome, verified)
                }
            };
            if !verified {
                connection = Some(chrome);
                capture(
                    &mut result,
                    "controls_broken",
                    Some("browser_identity_unverified"),
                );
                return Ok(());
            }
            let browser = chrome.browser.clone();
            let endpoint = chrome.endpoint.clone();
            acquisition =
                TargetAcquisition::for_browser(&oracle_home, &endpoint.host, endpoint.port);
            connection = Some(chrome);
            result["observations"]["browserConnected"] = json!(true);
            if !is_remote {
                let lock = profile.path().join("oracle-browser-bringup.lock");
                bringup = Some(DirectoryLock::acquire_until(&lock, started + timeout)?);
            }
            let owned = acquisition
                .acquire(
                    browser,
                    acquired.clone(),
                    cancel,
                    timeout.saturating_sub(started.elapsed()),
                )
                .await?;
            target = Some(owned);
            acquired.update(&json!({"chromeHost":endpoint.host,"chromePort":endpoint.port}))?;
            phase = "page";
            inspect_page(
                target.as_ref().unwrap().page(),
                &mut result,
                level.as_str().unwrap(),
                timeout,
                cancel,
            )
            .await
        };
        tokio::pin!(operation);
        tokio::select! {biased;
            result=&mut operation=>result,
            _=tokio::time::sleep(timeout)=>{timed_out=true;operation_cancel.cancel();operation.await}
        }
    };
    match outcome {
        Ok(()) => {}
        Err(error) => {
            capture(
                &mut result,
                "controls_broken",
                if phase == "admission" && (timed_out || started.elapsed() >= timeout) {
                    Some("admission_deadline_exceeded")
                } else if phase == "browser"
                    && error.chain().any(|cause| {
                        cause
                            .downcast_ref::<crate::browser_chrome::ChromeIdentityRefusal>()
                            .is_some()
                    })
                {
                    Some("browser_identity_unverified")
                } else if phase == "browser"
                    && error
                        .chain()
                        .any(|cause| cause.downcast_ref::<RemoteChromeUnreachable>().is_some())
                {
                    Some("remote_chrome_unreachable")
                } else {
                    None
                },
            );
        }
    }
    let cleanup_deadline = Instant::now() + Duration::from_millis(750);
    let mut clean = if let Some(owned) = target.as_mut() {
        owned
            .close_preserving_browser(cleanup_deadline.saturating_duration_since(Instant::now()))
            .await
            .is_ok()
    } else {
        is_clean_without_target(&acquisition.state().await)
    };
    if clean
        && target.is_none()
        && acquisition.state().await == AllocationState::Idle
        && let Some(lease) = &lease
    {
        clean = lease.release_before(Some(cleanup_deadline)).is_ok();
    }
    if let Some(lock) = bringup {
        clean &= lock.release_until(cleanup_deadline).is_ok();
    }
    if let Some(chrome) = connection
        && can_disconnect_connection(&acquisition.state().await)
    {
        clean &= chrome
            .browser
            .disconnect_and_wait(
                Duration::from_millis(100)
                    .min(cleanup_deadline.saturating_duration_since(Instant::now())),
            )
            .await
            .is_ok();
    }
    drop(heartbeat);
    result["cleanupComplete"] = json!(phase != "admission" && clean);
    result["elapsedMs"] = json!(started.elapsed().as_millis() as u64);
    ensure!(!external_cancel.is_cancelled(), "Browser health cancelled");
    Ok(result)
}
fn is_clean_without_target(state: &AllocationState) -> bool {
    matches!(state, AllocationState::Idle | AllocationState::Absent)
}
fn can_disconnect_connection(state: &AllocationState) -> bool {
    matches!(
        state,
        AllocationState::Idle | AllocationState::Absent | AllocationState::Transferred(_)
    )
}
#[cfg(test)]
mod cleanup_state_tests {
    use super::*;

    #[test]
    fn cleanup_state_predicates_classify_all_allocation_states() {
        assert!(is_clean_without_target(&AllocationState::Idle));
        assert!(is_clean_without_target(&AllocationState::Absent));
        assert!(!is_clean_without_target(&AllocationState::Pending));
        assert!(!is_clean_without_target(&AllocationState::Transferred(
            "t1".into()
        )));
        assert!(!is_clean_without_target(&AllocationState::Unconfirmed(
            None
        )));
        assert!(can_disconnect_connection(&AllocationState::Idle));
        assert!(can_disconnect_connection(&AllocationState::Absent));
        assert!(can_disconnect_connection(&AllocationState::Transferred(
            "t1".into()
        )));
        assert!(!can_disconnect_connection(&AllocationState::Pending));
        assert!(!can_disconnect_connection(&AllocationState::Unconfirmed(
            None
        )));
    }
}
#[cfg(test)]
#[path = "browser_health_coverage_tests.rs"]
mod coverage_tests;
#[cfg(test)]
#[path = "browser_health_remote_tests.rs"]
mod remote_tests;
#[cfg(test)]
#[path = "browser_health_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "browser_health_w5a6_tests.rs"]
mod w5a6_tests;
