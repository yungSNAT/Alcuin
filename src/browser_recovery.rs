//! Fresh observation targets never replace the original saved execution or retirement identity.
use crate::{
    artifacts::sha256,
    browser_chrome::{AttachmentEndpoint, ChromeConnection, ChromeLaunch},
    browser_profile::{LeaseHeartbeat, ProfileRegistry},
    browser_sessions::{recovery_profile, recovery_url},
    browser_target::{AllocationState, OwnedTarget, TargetAcquisition},
    config::Environment,
    sessions::SessionStore,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

pub struct RecoveredConversation {
    pub endpoint: AttachmentEndpoint,
    pub reference: String,
    url: String,
    target: OwnedTarget,
    connection: ChromeConnection,
    _heartbeat: LeaseHeartbeat,
}
impl RecoveredConversation {
    pub async fn finish(mut self, close: bool) -> Result<()> {
        let result = if close {
            self.target
                .close_observation(&self.url, Duration::from_millis(750))
                .await
        } else {
            self.target
                .handover_open_observation(
                    &self.url,
                    Duration::from_millis(750),
                    &CancellationToken::new(),
                )
                .await
                .map(|_| ())
        };
        let disconnected = self.connection.leave_open(Duration::from_millis(500)).await;
        result?;
        disconnected
    }
}
fn remaining(deadline: Instant) -> Result<Duration> {
    let time = deadline.saturating_duration_since(Instant::now());
    ensure!(!time.is_zero(), "Conversation reopening deadline reached");
    Ok(time)
}
pub async fn reopen(
    store: &SessionStore,
    id: &str,
    existing: Option<&AttachmentEndpoint>,
    environment: &Environment,
    cancel: &CancellationToken,
) -> Result<RecoveredConversation> {
    reopen_within(store, id, existing, environment, cancel, Duration::MAX).await
}
pub(crate) async fn reopen_within(
    store: &SessionStore,
    id: &str,
    existing: Option<&AttachmentEndpoint>,
    environment: &Environment,
    cancel: &CancellationToken,
    budget: Duration,
) -> Result<RecoveredConversation> {
    let metadata = store.require(id)?;
    let config = &metadata["browser"]["config"];
    let timeout = Duration::from_millis(
        config["inputTimeoutMs"]
            .as_u64()
            .filter(|n| *n > 0)
            .unwrap_or(60_000),
    )
    .min(budget);
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("Invalid reopening deadline")?;
    let operation_cancel = cancel.child_token();
    let operation = reopen_inner(
        store,
        id,
        &metadata,
        existing,
        environment,
        deadline,
        &operation_cancel,
    );
    tokio::pin!(operation);
    tokio::select! {biased;
        result=&mut operation=>result,
        _=tokio::time::sleep(timeout)=>{
            operation_cancel.cancel();
            settle_timed_out_reopen(operation.await).await
        }
    }
}
#[allow(clippy::too_many_arguments)] // The deadline belongs to the whole reopen, including fallback and admission.
async fn reopen_inner(
    store: &SessionStore,
    id: &str,
    metadata: &Value,
    existing: Option<&AttachmentEndpoint>,
    environment: &Environment,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<RecoveredConversation> {
    let url = recovery_url(metadata)
        .context("Cannot recover conversation: no saved stable provider conversation URL")?;
    let config = &metadata["browser"]["config"];
    ensure!(!cancel.is_cancelled(), "Conversation reopening cancelled");
    if let Some(endpoint) = existing {
        if let Ok(connection) =
            ChromeConnection::attach(endpoint.clone(), remaining(deadline)?, cancel).await
        {
            // Endpoint-only observation has its own admission; it gains no original profile lease.
            let admission = store
                .home()
                .join("observation-admission")
                .join(sha256(endpoint.browser_ws_endpoint.as_bytes()));
            let (connection, profile) =
                open_admission_or_leave_open(connection, &admission).await?;
            return open_on_connection(
                connection,
                profile,
                store.home(),
                id,
                &url,
                config,
                deadline,
                cancel,
            )
            .await;
        }
        ensure!(!cancel.is_cancelled(), "Conversation reopening cancelled");
    }
    remaining(deadline)?;
    let path = recovery_profile(metadata)?;
    let profile = ProfileRegistry::open(path)?;
    let executable = config["chromePath"]
        .as_str()
        .filter(|s| !crate::policy::trim(s).is_empty())
        .map(Into::into)
        .or_else(|| crate::browser_detect::chrome(environment))
        .context("No Chrome installation detected for recorded-profile recovery")?;
    let cwd = Path::new(
        metadata["cwd"]
            .as_str()
            .context("Saved browser working directory is missing")?,
    );
    let mut connection = ChromeConnection::launch_or_reuse(
        profile.clone(),
        ChromeLaunch {
            executable,
            cwd: cwd.into(),
            environment: environment.clone(),
            debug_port: None,
            timeout: remaining(deadline)?,
            keep_browser: true,
            headless: config["headless"] == true,
            hide_window: config["hideWindow"] == true,
            keep_window_behind: config["keepWindowBehind"] == true,
            borrow_profile_owner: false,
        },
        cancel,
    )
    .await?;
    connection.detach_kept_process()?;
    open_on_connection(
        connection,
        profile,
        store.home(),
        id,
        &url,
        config,
        deadline,
        cancel,
    )
    .await
}
#[allow(clippy::too_many_arguments)] // One observation keeps its connection, admission and saved URL together.
async fn open_on_connection(
    connection: ChromeConnection,
    profile: Arc<ProfileRegistry>,
    home: &Path,
    id: &str,
    url: &str,
    config: &Value,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<RecoveredConversation> {
    let acquired = async {
        profile
            .acquire_with_limit(
                id,
                crate::browser_health::tab_limit(&config["maxConcurrentTabs"]),
                remaining(deadline)?,
                cancel,
            )
            .await
    }
    .await;
    let lease = match acquired {
        Ok(lease) => Arc::new(lease),
        Err(error) => {
            connection.leave_open(Duration::from_millis(500)).await?;
            return Err(error);
        }
    };
    let heartbeat = lease.heartbeat();
    let endpoint = connection.endpoint.clone();
    let acquisition = TargetAcquisition::for_browser(home, &endpoint.host, endpoint.port);
    let result = async {
        lease.update_until(&json!({"chromeHost":endpoint.host,"chromePort":endpoint.port,"browserWSEndpoint":endpoint.browser_ws_endpoint}),deadline)?;
        acquisition.acquire_observation(connection.browser.clone(), lease.clone(), url, cancel, remaining(deadline)?).await
    }.await;
    let mut target = match result {
        Ok(target) => target,
        Err(error) => {
            let state = acquisition.state().await;
            let error = attach_idle_lease_cleanup(error, &state, || {
                lease.release_before(Some(std::time::Instant::now() + Duration::from_millis(500)))
            });
            // An unacknowledged allocation retains its transport for the bounded late observer.
            leave_open_for_state(&state, connection).await?;
            return Err(error);
        }
    };
    let navigation = async {
        for method in ["Page.enable", "Runtime.enable"] {
            target
                .page()
                .call(method, json!({}), remaining(deadline)?, cancel)
                .await?;
        }
        let result = target
            .page()
            .call(
                "Page.navigate",
                json!({"url":url}),
                remaining(deadline)?,
                cancel,
            )
            .await?;
        ensure!(
            result.get("errorText").is_none(),
            "Recovered conversation navigation failed"
        );
        loop {
            let observed=target.require(remaining(deadline)?,cancel).await?;
            if observed["url"]==url {break;}
            // A fresh Chromium target can report an empty URL before its first commit.
            ensure!(matches!(observed["url"].as_str(),Some("" | "about:blank")), "Recovered conversation navigated to another URL; admission retained");
            tokio::select! {biased;_=cancel.cancelled()=>bail!("Conversation reopening cancelled"),_=tokio::time::sleep(Duration::from_millis(50))=>{}}
        }
        ensure!(!cancel.is_cancelled(), "Conversation reopening cancelled");
        remaining(deadline)?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = navigation {
        let cleanup = target
            .close_observation(url, Duration::from_millis(750))
            .await;
        connection.leave_open(Duration::from_millis(500)).await?;
        return Err(error.context(match cleanup {
            Ok(()) => "Fresh observation cleanup confirmed".into(),
            Err(cleanup) => {
                format!("Observation cleanup unconfirmed; exact admission retained: {cleanup:#}")
            }
        }));
    }
    Ok(RecoveredConversation {
        reference: target.id().to_owned(),
        endpoint,
        url: url.into(),
        target,
        connection,
        _heartbeat: heartbeat,
    })
}

async fn settle_timed_out_reopen(
    result: Result<RecoveredConversation>,
) -> Result<RecoveredConversation> {
    match result {
        Ok(resource) => {
            let cleanup = resource.finish(true).await;
            Err(timeout_cleanup_message(cleanup))
        }
        Err(error) => {
            Err(error.context("Conversation reopening timed out after observation cleanup"))
        }
    }
}
fn timeout_cleanup_message(cleanup: Result<()>) -> anyhow::Error {
    anyhow::anyhow!(
        "Conversation reopening timed out; late observation cleanup {}",
        if cleanup.is_ok() {
            "confirmed"
        } else {
            "unconfirmed; admission retained"
        }
    )
}
async fn open_admission_or_leave_open(
    connection: ChromeConnection,
    admission: &Path,
) -> Result<(ChromeConnection, Arc<ProfileRegistry>)> {
    match ProfileRegistry::open(admission) {
        Ok(profile) => Ok((connection, profile)),
        Err(error) => {
            connection.leave_open(Duration::from_millis(500)).await?;
            Err(error)
        }
    }
}
fn attach_idle_lease_cleanup<T>(
    error: anyhow::Error,
    state: &AllocationState,
    release: impl FnOnce() -> Result<T>,
) -> anyhow::Error {
    if *state == AllocationState::Idle
        && let Err(cleanup) = release()
    {
        return error.context(format!("Observation admission retained: {cleanup}"));
    }
    error
}
async fn leave_open_for_state(state: &AllocationState, connection: ChromeConnection) -> Result<()> {
    if matches!(state, AllocationState::Idle | AllocationState::Absent) {
        connection.leave_open(Duration::from_millis(500)).await?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod recovery_helper_tests {
    use super::*;
    use crate::cdp::fake::{Browser, Reply, browser, peer};

    fn fake_connection(cdp: crate::cdp::Cdp) -> ChromeConnection {
        let mut conn = ChromeConnection::fixture(
            crate::browser_chrome::AttachmentEndpoint {
                host: "127.0.0.1".into(),
                port: 9222,
                browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/1".into(),
            },
            cdp,
            None,
            None,
        );
        conn.retain_process().unwrap();
        conn
    }

    pub(crate) async fn test_recovered_conversation() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Browser,
        RecoveredConversation,
    ) {
        const URL: &str = "https://chatgpt.com/c/public-recovery-helper";
        const TARGET: &str = "PUBLIC-recovery-helper-target";
        const SESSION: &str = "PUBLIC-recovery-helper-session";
        let info = |navigated: bool| {
            json!({
                "targetId": TARGET,
                "type": "page",
                "title": "",
                "url": if navigated { URL } else { "about:blank" },
                "attached": true,
                "canAccessOpener": false,
                "browserContextId": "PUBLIC-context"
            })
        };
        let startup = tempfile::tempdir().unwrap();
        let profiles = tempfile::tempdir().unwrap();
        let profile_path = profiles.path().join("PUBLIC-profile");
        let (fake, recovered) = crate::browser_chrome::TEST_STARTUP_LOCK
            .scope(startup.path().join("startup.lock"), async {
                let mut created = false;
                let mut navigated = false;
                let fake = browser(json!([]), move |request| match request.method.as_str() {
                    "Target.getTargets" => {
                        let infos: Vec<_> = created.then(|| info(navigated)).into_iter().collect();
                        Reply::Result(json!({ "targetInfos": infos }))
                    }
                    "Target.createTarget" => {
                        created = true;
                        Reply::WithEvents(
                            json!({ "targetId": TARGET }),
                            vec![json!({
                                "method": "Target.targetCreated",
                                "params": { "targetInfo": info(false) }
                            })],
                        )
                    }
                    "Target.attachToTarget" => Reply::WithEvents(
                        json!({ "sessionId": SESSION }),
                        vec![json!({
                            "method": "Target.attachedToTarget",
                            "params": {
                                "sessionId": SESSION,
                                "targetInfo": info(false),
                                "waitingForDebugger": false
                            }
                        })],
                    ),
                    "Target.getTargetInfo" => {
                        Reply::Result(json!({ "targetInfo": info(navigated) }))
                    }
                    "Page.navigate" => {
                        navigated = true;
                        Reply::ok()
                    }
                    "Runtime.evaluate" => Reply::value(json!({ "url": URL, "unclaimed": true })),
                    _ => Reply::ok(),
                })
                .await;
                let cancel = CancellationToken::new();
                let endpoint = AttachmentEndpoint {
                    host: "127.0.0.1".into(),
                    port: fake.port,
                    browser_ws_endpoint: fake.browser_ws(),
                };
                let connection =
                    ChromeConnection::attach(endpoint, Duration::from_secs(2), &cancel)
                        .await
                        .unwrap();
                let profile = ProfileRegistry::open(&profile_path).unwrap();
                let recovered = open_on_connection(
                    connection,
                    profile,
                    profiles.path(),
                    "PUBLIC-session",
                    URL,
                    &json!({}),
                    Instant::now() + Duration::from_secs(3),
                    &cancel,
                )
                .await
                .unwrap();
                (fake, recovered)
            })
            .await;
        (startup, profiles, fake, recovered)
    }

    #[tokio::test]
    async fn recovery_helpers_cover_timeout_admission_and_idle_cleanup() {
        assert!(
            timeout_cleanup_message(Ok(()))
                .to_string()
                .contains("confirmed")
        );
        assert!(
            timeout_cleanup_message(Err(anyhow::anyhow!("busy")))
                .to_string()
                .contains("unconfirmed")
        );
        assert!(
            settle_timed_out_reopen(Err(anyhow::anyhow!("late")))
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("timed out")
        );
        let (_startup, _profiles, _fake, recovered) = test_recovered_conversation().await;
        assert!(
            settle_timed_out_reopen(Ok(recovered))
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("confirmed")
        );
        let fail_release = || Err::<bool, _>(anyhow::anyhow!("locked"));
        let err = attach_idle_lease_cleanup(
            anyhow::anyhow!("base"),
            &AllocationState::Idle,
            fail_release,
        );
        assert!(err.to_string().contains("Observation admission retained"));
        let err2 = attach_idle_lease_cleanup(
            anyhow::anyhow!("base"),
            &AllocationState::Pending,
            fail_release,
        );
        assert_eq!(err2.to_string(), "base");

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let (cdp, _peer) = peer(Duration::from_secs(2), |_| Reply::ok()).await;
        let conn = fake_connection(cdp);
        assert!(open_admission_or_leave_open(conn, &file).await.is_err());
        let (cdp2, _peer2) = peer(Duration::from_secs(2), |_| Reply::ok()).await;
        leave_open_for_state(&AllocationState::Idle, fake_connection(cdp2))
            .await
            .unwrap();

        let idle_dir = tempfile::tempdir().unwrap();
        let idle_profile = ProfileRegistry::open(&idle_dir.path().join("profile")).unwrap();
        let (cdp3, _peer3) = peer(Duration::from_secs(2), |_| Reply::ok()).await;
        assert!(
            open_on_connection(
                fake_connection(cdp3),
                idle_profile,
                idle_dir.path(),
                "PUBLIC-idle",
                "https://chatgpt.com/",
                &json!({}),
                Instant::now() + Duration::from_secs(2),
                &CancellationToken::new(),
            )
            .await
            .is_err()
        );
    }
}

#[cfg(test)]
#[path = "browser_recovery_coverage2_tests.rs"]
mod coverage2_tests;
#[cfg(test)]
#[path = "browser_recovery_coverage_tests.rs"]
mod coverage_tests;
#[cfg(test)]
#[path = "browser_recovery_tests.rs"]
mod tests;
