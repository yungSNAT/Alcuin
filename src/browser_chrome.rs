//! Native visible Chrome lifecycle. CDP attachment is interchangeable; profiles are Chrome-owned.
use crate::{
    browser_profile::ProfileRegistry,
    browser_profile_copy::TemporaryProfile,
    cdp::{self, Cdp},
    config::Environment,
    native_fs::{NativeEntry, NativeIdentity},
    process::{Liveness, ProcessIdentity},
    storage::{DirectoryLock, atomic_json, private_file},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
#[path = "browser_chrome_fresh.rs"]
mod fresh_retirement;
#[path = "browser_chrome_idle.rs"]
mod idle_retirement;
#[path = "browser_chrome_idle_saved.rs"]
mod idle_saved;
pub(crate) use fresh_retirement::{record_fresh_survivor, retire_saved_fresh};
pub(crate) use idle_saved::{ExitPending, record_idle_survivor, retire_saved_idle};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentEndpoint {
    pub host: String,
    pub port: u16,
    pub browser_ws_endpoint: String,
}
impl AttachmentEndpoint {
    pub fn validate(&self) -> Result<()> {
        let url = reqwest::Url::parse(&self.browser_ws_endpoint)?;
        anyhow::ensure!(
            self.port > 0
                && matches!(url.scheme(), "ws" | "wss")
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url
                    .path()
                    .strip_prefix("/devtools/browser/")
                    .is_some_and(|s| !s.is_empty() && !s.contains('/'))
                && url
                    .host_str()
                    .is_some_and(|h| crate::browser::normalise_host(h)
                        == crate::browser::normalise_host(&self.host))
                && url.port_or_known_default() == Some(self.port),
            "CDP endpoint identity is invalid or conflicts with its host/port"
        );
        Ok(())
    }
    pub async fn connect(&self, timeout: Duration, cancel: &CancellationToken) -> Result<Cdp> {
        let started = Instant::now();
        let admission = startup_admission(timeout, cancel).await?;
        let remaining = timeout.saturating_sub(started.elapsed());
        anyhow::ensure!(
            !remaining.is_zero(),
            "Browser connection admission deadline expired"
        );
        let result = self.connect_admitted(remaining, cancel).await;
        admission.release()?;
        result
    }
    async fn connect_admitted(&self, timeout: Duration, cancel: &CancellationToken) -> Result<Cdp> {
        self.validate()?;
        Cdp::connect(&self.browser_ws_endpoint, timeout, cancel).await
    }
    pub async fn inspect(
        host: &str,
        port: u16,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let base = endpoint_base(host, port)?;
        let raw = cdp::endpoint_json(&base, "/json/version", timeout, cancel).await?;
        let endpoint = Self {
            host: host.into(),
            port,
            browser_ws_endpoint: raw["webSocketDebuggerUrl"]
                .as_str()
                .context("Browser version has no browser WebSocket endpoint")?
                .into(),
        };
        endpoint.validate()?;
        Ok(endpoint)
    }
}
/// Starts the user-config `remoteChromeLauncher` when a loopback `remoteChrome` endpoint is
/// unreachable, then waits for its DevTools endpoint until `deadline`. The launcher owns the
/// browser's flags and profile; it is never waited on or stopped. Each caller launches at most
/// once, and only if the port still refuses connections under the startup lock. Without a
/// launcher the error stands.
async fn launch_remote(
    config: &Value,
    host: &str,
    port: u16,
    unreachable: anyhow::Error,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<AttachmentEndpoint> {
    let Some(launcher) = config["remoteChromeLauncher"].as_str() else {
        return Err(unreachable);
    };
    let launcher = PathBuf::from(launcher);
    anyhow::ensure!(
        crate::browser::normalise_host(host) == "loopback"
            && launcher.is_absolute()
            && launcher.is_file(),
        "remoteChromeLauncher needs a loopback remoteChrome host and an absolute launcher file; {unreachable:#}"
    );
    let remaining = || deadline.saturating_duration_since(Instant::now());
    // Concurrent runs start the browser once: the first launches it, the rest find it open.
    let _admission = startup_admission(remaining(), cancel).await?;
    let unreachable = match AttachmentEndpoint::inspect(host, port, remaining(), cancel).await {
        Ok(endpoint) => return Ok(endpoint),
        Err(error) => error,
    };
    // A port that accepts connections but gives no DevTools endpoint belongs to something else.
    let address = (host.trim_start_matches('[').trim_end_matches(']'), port);
    let probe = tokio::net::TcpStream::connect(address);
    if let Ok(Ok(_)) = tokio::time::timeout(remaining().min(Duration::from_secs(1)), probe).await {
        bail!(
            "remoteChromeLauncher not started: {host}:{port} accepts connections but gives no DevTools endpoint; {unreachable:#}"
        );
    }
    // Checked last, just before the spawn, so neither the lock wait nor the probe outlasts it.
    anyhow::ensure!(
        !cancel.is_cancelled() && !remaining().is_zero(),
        "remoteChromeLauncher not started: the connection deadline passed; {unreachable:#}"
    );
    let mut command = Command::new(&launcher);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x00000200 | 0x08000000);
    let mut child = command.spawn().with_context(|| {
        format!(
            "Unable to start remoteChromeLauncher {}",
            launcher.display()
        )
    })?;
    // Reaped on its own thread; the browser it starts outlives it.
    std::thread::spawn(move || child.wait());
    eprintln!(
        "[browser] DevTools endpoint {host}:{port} was unreachable; started remoteChromeLauncher {}.",
        launcher.display()
    );
    loop {
        let wait = remaining();
        match AttachmentEndpoint::inspect(host, port, wait.min(Duration::from_secs(2)), cancel)
            .await
        {
            Ok(endpoint) => return Ok(endpoint),
            Err(error) if wait.is_zero() || cancel.is_cancelled() => {
                return Err(error.context(format!(
                    "remoteChromeLauncher {} did not open DevTools on {host}:{port}; one possible cause is a browser already running on its profile without DevTools, which ignores the launcher's flags: if so, close it and rerun",
                    launcher.display()
                )));
            }
            Err(_) => tokio::time::sleep(wait.min(Duration::from_millis(250))).await,
        }
    }
}
#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_STARTUP_LOCK: PathBuf;
}
async fn startup_admission(timeout: Duration, cancel: &CancellationToken) -> Result<DirectoryLock> {
    // shortcut: serialise startup across profiles so aliases cannot attach during cookie seeding.
    // A future endpoint registry can narrow this exclusion without weakening fresh-launch authority.
    #[cfg(not(test))]
    let path = startup_lock_path()?;
    #[cfg(test)]
    let path = TEST_STARTUP_LOCK
        .try_with(Clone::clone)
        .unwrap_or_else(|_| test_startup_lock_path());
    DirectoryLock::acquire_async(&path, timeout, cancel).await
}
/// Unit tests never take the user's machine-wide startup lock. Parallel tests (or a live
/// Alcuin) holding it would consume each other's fixed connection and cleanup budgets.
/// libtest runs each test on its own thread, and the tests use current-thread runtimes, so a
/// per-thread lock keeps each test's own contenders serialised against each other.
#[cfg(test)]
fn test_startup_lock_path() -> PathBuf {
    let thread: String = format!("{:?}", std::thread::current().id())
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    std::env::temp_dir().join(format!(
        "alcuin-test-startup-{}-{thread}.lock",
        std::process::id()
    ))
}
#[cfg(unix)]
#[cfg_attr(test, allow(dead_code))]
fn startup_lock_path() -> Result<PathBuf> {
    // SAFETY: geteuid has no memory or ownership preconditions.
    Ok(PathBuf::from(format!(
        "/tmp/alcuin-browser-startup-{}.lock",
        unsafe { libc::geteuid() }
    )))
}
#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
fn startup_lock_path() -> Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut path = [0u16; 260];
    // SAFETY: the fixed buffer meets SHGetFolderPathW's MAX_PATH contract; no token is supplied.
    let status = unsafe {
        windows_sys::Win32::UI::Shell::SHGetFolderPathW(
            std::ptr::null_mut(),
            0x001c,
            std::ptr::null_mut(),
            0,
            path.as_mut_ptr(),
        )
    };
    anyhow::ensure!(
        status >= 0,
        "Native browser startup directory is unavailable"
    );
    let end = path
        .iter()
        .position(|value| *value == 0)
        .context("Native browser startup directory is too long")?;
    anyhow::ensure!(end > 0, "Native browser startup directory is empty");
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&path[..end]))
        .join("Alcuin/browser-startup.lock"))
}
pub(crate) fn endpoint_base(host: &str, port: u16) -> Result<String> {
    anyhow::ensure!(
        port > 0
            && !host.is_empty()
            && !host
                .bytes()
                .any(|c| c.is_ascii_whitespace() || matches!(c, b'/' | b'?' | b'#' | b'@')),
        "Invalid CDP host/port"
    );
    let host = host.trim_start_matches('[').trim_end_matches(']');
    Ok(if host.contains(':') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    })
}
#[derive(Clone, Debug)]
pub struct ChromeLaunch {
    pub executable: PathBuf,
    pub cwd: PathBuf,
    pub environment: Environment,
    pub debug_port: Option<u16>,
    pub timeout: Duration,
    pub keep_browser: bool,
    pub headless: bool,
    pub hide_window: bool,
    pub keep_window_behind: bool,
    /// Borrow, without kill authority, a browser another launcher left on this profile.
    pub borrow_profile_owner: bool,
}
/// A launch refused because the profile's Chrome cannot be proven to be Alcuin's own
/// (reference `HealthChromeIdentityError`).
#[derive(Debug)]
pub(crate) struct ChromeIdentityRefusal(&'static str);
impl std::fmt::Display for ChromeIdentityRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ChromeIdentityRefusal {}
/// A Chromium whose profile cannot yet be placed: on Linux, one whose arguments cannot settle it
/// and which has opened no profile file that would, as when it is starting on another profile; on
/// macOS, one holding a file whose reported path no longer names it.
#[derive(Debug)]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
struct ProfileUnplaced;
impl std::fmt::Display for ProfileUnplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "A Chromium browser's profile cannot be established; profile occupancy is unknown",
        )
    }
}
impl std::error::Error for ProfileUnplaced {}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchRecord {
    version: u8,
    process_identity: ProcessIdentity,
    profile_identity: NativeIdentity,
    executable: PathBuf,
    executable_identity: NativeIdentity,
    #[serde(default)]
    headless: bool,
    #[serde(default)]
    endpoint: Option<AttachmentEndpoint>,
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}
pub struct ChromeConnection {
    pub endpoint: AttachmentEndpoint,
    pub browser: Cdp,
    profile: Option<Arc<ProfileRegistry>>,
    child: Option<Child>,
    identity: Option<ProcessIdentity>,
    keep_browser: bool,
    bootstrap_lock: Option<DirectoryLock>,
    bootstrap_admission: Option<DirectoryLock>,
    temporary_profile: Option<TemporaryProfile>,
    copied_group: Option<u32>,
    #[cfg(windows)]
    copied_job: Option<crate::bridge_host::startup_job::Job>,
    // Boxed: ChromeConnection is held by many futures polled on the Windows main stack.
    fresh: Option<Box<FreshProfile>>,
    idle_startup: Option<idle_retirement::IdleStartup>,
    // Borrowed attachment marker; the run releases it once it holds no admission.
    attachment: Option<crate::browser_profile::AttachMarker>,
}
/// An ordinary profile created for one launch. Proven disposal alone removes it; any
/// keep-browser request, recovery, foreign target or uncertainty keeps Chrome and the profile.
struct FreshProfile {
    profile: TemporaryProfile,
    startup_targets: std::collections::BTreeSet<String>,
}

struct DisposableLaunch {
    child: Option<Child>,
    profile: Option<TemporaryProfile>,
    group: Option<u32>,
    #[cfg(windows)]
    job: Option<crate::bridge_host::startup_job::Job>,
    attempted: bool,
    // A fresh launch that fails after spawn ends its exact child; nothing else may reuse it.
    kill_on_failure: bool,
}
struct CopiedLaunch {
    profile: TemporaryProfile,
    directory: String,
}
impl DisposableLaunch {
    fn new(mut profile: Option<TemporaryProfile>) -> Self {
        // All process/occupancy refusals now belong to this guard, even before spawn.
        if let Some(profile) = &mut profile {
            profile.launched();
        }
        Self {
            child: None,
            profile,
            group: None,
            #[cfg(windows)]
            job: None,
            attempted: false,
            kill_on_failure: false,
        }
    }
    fn spawn(&mut self, command: &mut Command) -> Result<ProcessIdentity> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(
                0x00000200
                    | 0x00000008
                    | 0x08000000
                    | if self.profile.is_some() {
                        0x00000004
                    } else {
                        0
                    },
            );
            if self.profile.is_some() {
                self.job = Some(crate::bridge_host::startup_job::Job::new()?);
            }
        }
        self.child = Some(command.spawn().context("Unable to launch native Chrome")?);
        if self.profile.is_some() {
            self.group = self.child.as_ref().map(Child::id);
        }
        let child = self.child.as_ref().unwrap();
        let identity = ProcessIdentity::read(child.id())?
            .context("Chrome launch did not establish an exact native process")?;
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.assign(child)?;
            crate::bridge_host::startup_job::resume(child, &identity)?;
        }
        Ok(identity)
    }
    fn cleanup(&mut self) -> Result<()> {
        self.attempted = true;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let Some(profile) = &mut self.profile else {
            return Ok(());
        };
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate()?;
        }
        if let Some(child) = &mut self.child {
            #[cfg(test)]
            println!("PUBLIC copied cleanup pid={}", child.id());
            if child.try_wait()?.is_none() {
                child.kill()?;
            }
            while child.try_wait()?.is_none() {
                anyhow::ensure!(
                    std::time::Instant::now() < deadline,
                    "Copied Chrome parent did not exit; profile retained"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        loop {
            #[cfg(windows)]
            let descendants_absent = match &self.job {
                Some(job) => job.is_empty()?,
                None => self.group.is_none(),
            };
            #[cfg(not(windows))]
            let descendants_absent = copied_group_absent(self.group)?;
            // Exiting processes can make one scan incomplete; only a complete empty scan deletes.
            if descendants_absent
                && profile_processes(profile.path()).is_ok_and(|owners| owners.is_empty())
            {
                break;
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "Copied Chrome descendants remain alive or occupancy is unknown; profile retained"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        profile.cleanup_until(deadline)?;
        self.profile = None;
        self.child = None;
        Ok(())
    }
}
#[cfg(not(windows))]
fn copied_group_absent(pid: Option<u32>) -> Result<bool> {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let group = i32::try_from(pid).context("Copied Chrome group identity is invalid")?;
        anyhow::ensure!(group > 0, "Copied Chrome group identity is missing");
        // SAFETY: signal zero only observes the session created by our setsid launch.
        // Reuse or surviving descendants can delay/refuse deletion, never grant kill authority.
        if unsafe { libc::kill(-group, 0) } == 0 {
            return Ok(false);
        }
        anyhow::ensure!(
            std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
            "Copied Chrome process group absence is unknown"
        );
    }
    #[cfg(not(unix))]
    anyhow::ensure!(
        pid.is_none(),
        "Copied Chrome descendant absence is unavailable"
    );
    Ok(true)
}
impl Drop for DisposableLaunch {
    fn drop(&mut self) {
        if !self.attempted
            && self.profile.is_some()
            && let Err(error) = self.cleanup()
        {
            eprintln!("Copied Chrome cleanup unconfirmed; profile retained: {error}");
        }
        // The owned Child pins this exact process (Windows handle, unreaped Unix PID).
        if self.kill_on_failure
            && let Some(child) = &mut self.child
        {
            log_end_child_failure(end_child(child, Duration::from_secs(5)));
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            job.close_without_wait();
        }
    }
}
impl Drop for ChromeConnection {
    fn drop(&mut self) {
        // Normal callers use dispose_copy off-thread. This bounded fallback also owns
        // cancellation that drops a future after the disposable browser was launched.
        if self.temporary_profile.is_some() {
            drop(DisposableLaunch {
                child: self.child.take(),
                profile: self.temporary_profile.take(),
                group: self.copied_group.take(),
                #[cfg(windows)]
                job: self.copied_job.take(),
                attempted: false,
                kill_on_failure: false,
            });
        }
    }
}
pub(crate) struct ConfiguredChrome {
    pub profile: Arc<ProfileRegistry>,
    pub connection: ChromeConnection,
    pub source_profile: Option<PathBuf>,
    /// Reference progress lines for the session log.
    pub notes: Vec<String>,
}
impl ChromeConnection {
    pub(crate) fn take_bootstrap_lock(&mut self) -> Option<DirectoryLock> {
        self.bootstrap_lock.take()
    }
    pub(crate) fn take_bootstrap_admission(&mut self) -> Option<DirectoryLock> {
        self.bootstrap_admission.take()
    }
    pub(crate) async fn configured(
        config: &Value,
        environment: &Environment,
        cwd: &Path,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ConfiguredChrome> {
        Self::configured_provider(config, environment, cwd, timeout, cancel, false).await
    }
    /// Grok may borrow the browser another launcher left on its separate profile.
    pub(crate) async fn configured_grok(
        config: &Value,
        environment: &Environment,
        cwd: &Path,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ConfiguredChrome> {
        crate::browser_grok::require_config(config)?;
        Self::configured_provider(config, environment, cwd, timeout, cancel, true).await
    }
    async fn configured_provider(
        config: &Value,
        environment: &Environment,
        cwd: &Path,
        timeout: Duration,
        cancel: &CancellationToken,
        borrow_profile_owner: bool,
    ) -> Result<ConfiguredChrome> {
        let copied = if let Some(source) = crate::browser_profile_copy::configured_source(config)? {
            let deadline = std::time::Instant::now()
                .checked_add(timeout)
                .context("Invalid Chrome profile copy deadline")?;
            let source = cwd.join(source);
            let selected = config["chromeProfile"].as_str().map(str::to_owned);
            let base = environment
                .get(if cfg!(windows) { "TEMP" } else { "TMPDIR" })
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let base = cwd.join(base);
            let token = cancel.child_token();
            let _cancel_on_drop = token.clone().drop_guard();
            Some(
                tokio::task::spawn_blocking(move || {
                    let profile = TemporaryProfile::create(&base)?;
                    let directory = crate::browser_profile_copy::copy_profile(
                        &source,
                        &profile,
                        selected.as_deref(),
                        deadline,
                        &token,
                    )?;
                    Ok::<_, anyhow::Error>(CopiedLaunch { profile, directory })
                })
                .await
                .context("Chrome profile copy worker failed")??,
            )
        } else {
            None
        };
        let user_home = environment
            .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .context("Native browser worker has no user home")?;
        // Ordinary non-manual Chrome never uses the persistent manual-login profile.
        let mut fresh = if copied.is_none()
            && config["manualLogin"] != true
            && config["attachRunning"] != true
            && !config["remoteChrome"].is_object()
        {
            let base = environment
                .get(if cfg!(windows) { "TEMP" } else { "TMPDIR" })
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let base = cwd.join(base);
            let system_tmp =
                prefer_system_tmp(cfg!(target_os = "linux"), &base, Path::new(user_home))
                    && fs::create_dir_all("/tmp").is_ok(); // NOSONAR: brief local file access
            let base = if system_tmp {
                PathBuf::from("/tmp")
            } else {
                base
            };
            let mut profile = tokio::task::spawn_blocking(move || TemporaryProfile::create(&base))
                .await
                .context("Fresh Chrome profile worker failed")??;
            // From here only a confirmed absent launch may delete it.
            profile.launched();
            Some(profile)
        } else {
            None
        };
        let profile_path = match copied
            .as_ref()
            .map(|copy| copy.profile.path().to_owned())
            .or_else(|| fresh.as_ref().map(|fresh| fresh.path().to_owned()))
        {
            Some(path) => path,
            None => crate::config::manual_login_profile_dir(
                [
                    config["manualLoginProfileDir"].as_str(),
                    environment
                        .get("ORACLE_BROWSER_PROFILE_DIR")
                        .map(String::as_str),
                ],
                environment,
                user_home,
            )?,
        };
        let profile = match ProfileRegistry::open(&cwd.join(profile_path)) {
            Ok(profile) => profile,
            Err(error) => {
                cleanup_fresh_on_open_error(fresh.take()).await;
                return Err(error);
            }
        };
        let mut source_profile = None;
        let mut notes = Vec::new();
        let connection = if config["attachRunning"] == true {
            let attachment =
                crate::browser_attach_running::resolve(config, environment, timeout, cancel)
                    .await?;
            source_profile = attachment.profile_root;
            notes = attachment.notes;
            Self::attach(attachment.endpoint, timeout, cancel).await?
        } else if let Some(remote) = config["remoteChrome"].as_object() {
            let host = remote
                .get("host")
                .and_then(Value::as_str)
                .context("Remote CDP host is required")?;
            let port = remote
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| *n > 0)
                .context("Remote CDP port is required")?;
            let endpoint = if let Some(ws) = config["remoteChromeBrowserWSEndpoint"].as_str() {
                AttachmentEndpoint {
                    host: host.into(),
                    port,
                    browser_ws_endpoint: ws.into(),
                }
            } else {
                let started = Instant::now();
                match AttachmentEndpoint::inspect(host, port, timeout, cancel).await {
                    Ok(endpoint) => endpoint,
                    Err(error) => {
                        launch_remote(config, host, port, error, started + timeout, cancel).await?
                    }
                }
            };
            Self::attach(endpoint, timeout, cancel).await?
        } else {
            if fresh.is_none()
                && config["keepBrowser"] != true
                && config["cookieBootstrapRequired"].is_null()
            {
                anyhow::ensure!(
                    manual_login_initialised(profile.path()),
                    "{}",
                    manual_login_not_initialised(profile.path())
                );
            }
            // Boxed so this wrapper never enlarges callers' futures or debug stack frames.
            let launched = Box::pin(async {
                let executable = config["chromePath"]
                    .as_str()
                    .map(PathBuf::from)
                    .or_else(|| crate::browser_detect::chrome(environment));
                let missing =
                    "No Chrome installation detected; supply trusted chromePath or CHROME_PATH";
                let executable = executable.context(missing)?;
                // Every owned headed persistent launch, ChatGPT and Grok alike, can exit once
                // idle. Fresh and copied profiles keep about:blank: their own disposal proves it.
                let startup_url = if fresh.is_none()
                    && copied.is_none()
                    && config["keepBrowser"] != true
                    && config["headless"] != true
                {
                    idle_retirement::startup_url()
                } else {
                    "about:blank".into()
                };
                Box::pin(Self::launch(
                    profile.clone(),
                    ChromeLaunch {
                        executable,
                        cwd: cwd.into(),
                        environment: environment.clone(),
                        debug_port: config["debugPort"]
                            .as_u64()
                            .and_then(|n| u16::try_from(n).ok())
                            .filter(|n| *n > 0),
                        timeout,
                        keep_browser: config["keepBrowser"] == true,
                        headless: config["headless"] == true,
                        hide_window: config["hideWindow"] == true,
                        keep_window_behind: config["keepWindowBehind"] == true,
                        borrow_profile_owner,
                    },
                    &startup_url,
                    true,
                    config["cookieBootstrapRequired"].is_object()
                        || fresh.is_some() && crate::browser_auth::ordinary_sync(config),
                    copied,
                    fresh.is_some(),
                    cancel,
                ))
                .await
            })
            .await;
            match (launched, fresh.take()) {
                (Ok(mut connection), Some(profile)) => {
                    let startup_targets = Box::pin(startup_pages(
                        &connection.browser,
                        timeout.min(Duration::from_secs(2)),
                    ))
                    .await;
                    connection.fresh = Some(Box::new(FreshProfile {
                        profile,
                        startup_targets,
                    }));
                    connection
                }
                (Ok(connection), None) => connection,
                (Err(error), Some(fresh)) => {
                    drop(profile);
                    let _ = tokio::task::spawn_blocking(move || dispose_failed_fresh(fresh)).await;
                    return Err(error);
                }
                (Err(error), None) => return Err(error),
            }
        };
        Ok(ConfiguredChrome {
            profile,
            connection,
            source_profile,
            notes,
        })
    }
    pub async fn attach(
        endpoint: AttachmentEndpoint,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let browser = endpoint.connect(timeout, cancel).await?;
        Ok(Self {
            endpoint,
            browser,
            profile: None,
            child: None,
            identity: None,
            keep_browser: true,
            bootstrap_lock: None,
            bootstrap_admission: None,
            temporary_profile: None,
            copied_group: None,
            #[cfg(windows)]
            copied_job: None,
            fresh: None,
            idle_startup: None,
            attachment: None,
        })
    }
    pub async fn launch_or_reuse(
        profile: Arc<ProfileRegistry>,
        options: ChromeLaunch,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::launch(
            profile,
            options,
            "about:blank",
            true,
            false,
            None,
            false,
            cancel,
        )
        .await
    }
    pub(crate) async fn launch_health(
        profile: Arc<ProfileRegistry>,
        options: ChromeLaunch,
        explicit_executable: bool,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::launch(
            profile,
            options,
            "about:blank",
            explicit_executable,
            false,
            None,
            false,
            cancel,
        )
        .await
    }
    pub(crate) async fn launch_manual_login(
        profile: Arc<ProfileRegistry>,
        mut options: ChromeLaunch,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        options.keep_browser = true;
        options.headless = false;
        options.hide_window = false;
        Self::launch(
            profile,
            options,
            "https://chatgpt.com/",
            true,
            false,
            None,
            false,
            cancel,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)] // A copied profile carries its own forced cleanup lifetime.
    async fn launch(
        profile: Arc<ProfileRegistry>,
        options: ChromeLaunch,
        startup_url: &str,
        require_executable: bool,
        bootstrap: bool,
        copied: Option<CopiedLaunch>,
        fresh: bool,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let wsl = std::env::var_os("WSL_DISTRO_NAME");
            let osrelease = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default(); // NOSONAR: brief local file access
            refuse_wsl(wsl.as_deref(), &osrelease)?;
        }
        let directory = copied.as_ref().map(|copy| copy.directory.clone());
        let mut disposable = DisposableLaunch::new(copied.map(|copy| copy.profile));
        disposable.kill_on_failure = fresh;
        anyhow::ensure!(
            !cancel.is_cancelled(),
            "Chrome launch cancelled before bring-up"
        );
        let admission = startup_admission(options.timeout, cancel).await?;
        profile.check()?;
        // Keep the native bring-up lock separate from each tab's renderer submission exclusion.
        let lock = DirectoryLock::acquire_async(
            &profile.path().join("oracle-browser-bringup.lock"),
            options.timeout.min(Duration::from_secs(30)),
            cancel,
        )
        .await?;
        anyhow::ensure!(
            !cancel.is_cancelled(),
            "Chrome launch cancelled after bring-up lock"
        );
        let executable = fs::canonicalize(&options.executable)?; // NOSONAR: brief local file access
        let profile_entry = NativeEntry::open(profile.path(), true)?;
        let record_path = profile.path().join("oracle-chrome-native.json");
        let raw = read_record(&record_path)?;
        let recorded = raw.is_some();
        let record = match raw {
            Some(raw) => Self::recorded_launch(
                raw,
                &profile_entry.identity,
                &executable,
                require_executable,
            )?,
            None => None,
        };
        if let Some(record) = record
            && record_requires_attach(record.process_identity.liveness())?
        {
            let (endpoint, browser) =
                Self::attach_recorded(&profile, &record, &options, bootstrap, cancel).await?;
            return Self::borrowed_process(
                profile,
                endpoint,
                browser,
                record.process_identity,
                lock,
                admission,
            )
            .await;
        }
        let owners = settled_owners(
            || profile_processes(profile.path()),
            options.timeout,
            cancel,
        )
        .await?;
        if options.borrow_profile_owner && !owners.is_empty() {
            return Self::borrow_profile_owner(
                profile, &owners, &options, bootstrap, lock, admission, cancel,
            )
            .await;
        }
        anyhow::ensure!(
            owners.is_empty(),
            ChromeIdentityRefusal(if recorded {
                "A foreign Chrome process occupies this profile; refusing launch"
            } else {
                "A foreign Chrome process occupies this profile; use an explicit borrowed attachment"
            })
        );
        profile.check()?;
        anyhow::ensure!(
            chrome_basename(
                executable
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
            ),
            "This profile lifecycle is qualified only for Chrome/Chromium executables; use the separate CDP attachment boundary for other browsers"
        );
        let executable_entry = NativeEntry::open(&executable, false)?;
        #[cfg(target_os = "macos")]
        maybe_prepare_hidden_launch(true, options.hide_window, options.headless, &profile)?;
        let mut command = Command::new(&executable);
        command.args(chrome_flags(
            options.debug_port,
            options.headless,
            options.hide_window,
            directory.is_some(),
            options
                .environment
                .get("ORACLE_CHROME_NO_SANDBOX")
                .is_some_and(|value| value == "1"),
        ));
        // Headless Chrome is not qualified to exit after its last page, so it never gains idle authority.
        let idle_launch = !fresh
            && disposable.profile.is_none()
            && !options.keep_browser
            && !options.headless
            && idle_retirement::is_startup_url(startup_url);
        if (fresh || idle_launch) && !options.keep_browser {
            // Let a disposable headed launch exit after its final window closes.
            // The launcher defaults already disable component background pages.
            command.arg("--disable-background-mode");
        }
        command
            .arg(user_data_dir_arg(profile.path())?)
            .arg(startup_url);
        if let Some(directory) = &directory {
            command.arg(format!("--profile-directory={directory}"));
        }
        command
            .current_dir(&options.cwd)
            .env_clear()
            .envs(chrome_environment(&options.environment));
        let stderr_file = private_file(&profile.path().join(STARTUP_STDERR), false)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid is async-signal-safe and only detaches the newly spawned child.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
        anyhow::ensure!(
            !cancel.is_cancelled(),
            "Chrome launch cancelled before process creation"
        );
        let identity = disposable.spawn(&mut command)?;
        let child = disposable.child.as_mut().unwrap();
        let mut record = LaunchRecord {
            version: 1,
            process_identity: identity.clone(),
            profile_identity: profile_entry.identity.clone(),
            executable,
            executable_identity: executable_entry.identity.clone(),
            headless: options.headless,
            endpoint: None,
            extra: serde_json::Map::new(),
        };
        if idle_launch {
            record.extra.insert(
                idle_retirement::STARTUP_KEY.into(),
                serde_json::json!(startup_url),
            );
        }
        atomic_json(&record_path, &record)?;
        // Observe startup without killing an acknowledged child when cancellation arrives.
        // A fresh profile has no recovery value, so its failed launch ends the exact child.
        let kept = if fresh {
            ""
        } else {
            "; launch record retained for recovery"
        };
        let deadline = Instant::now() + options.timeout;
        let stderr = profile.path().join(STARTUP_STDERR);
        let endpoint = loop {
            anyhow::ensure!(!cancel.is_cancelled(), "Chrome startup cancelled{kept}");
            anyhow::ensure!(
                Instant::now() < deadline,
                "Chrome startup deadline expired{kept}{}",
                startup_stderr(&stderr)
            );
            profile.check()?;
            if child.try_wait()?.is_some() {
                bail!(
                    "Native Chrome exited before its debugging endpoint was acknowledged{}",
                    startup_stderr(&stderr)
                );
            }
            if let Some(endpoint) = read_devtools_endpoint(profile.path())?
                && options.debug_port.is_none_or(|port| port == endpoint.port)
            {
                // Check the actual browser/version endpoint as well as Chrome's profile control file.
                if AttachmentEndpoint::inspect(
                    &endpoint.host,
                    endpoint.port,
                    Duration::from_secs(1),
                    cancel,
                )
                .await
                .is_ok_and(|actual| actual == endpoint)
                {
                    break endpoint;
                }
            }
            tokio::select! { biased; _ = cancel.cancelled() => bail!("Chrome startup cancelled{kept}"), _ = tokio::time::sleep(Duration::from_millis(100)) => {} }
        };
        anyhow::ensure!(
            identity.liveness() == Liveness::Alive,
            "Chrome process identity changed during startup"
        );
        record.endpoint = Some(endpoint.clone());
        profile.check()?;
        atomic_json(&record_path, &record)?;
        eprintln!(
            "Launched Chrome (pid {}) on port {}",
            identity.pid, endpoint.port
        );
        #[cfg(windows)]
        if !fresh && directory.is_none() {
            eprintln!(
                "[browser] Browser control: Windows Chrome lifecycle detached=true; windowsHide=true."
            );
        }
        // A new process replaces any earlier owner's browser; an idle owner records itself
        // once its session saves persistentBrowserOwner.
        log_clear_idle_owner(profile.clear_idle_owner());
        let browser = endpoint.connect_admitted(options.timeout, cancel).await?;
        let idle_startup = if idle_launch {
            let observed = idle_retirement::IdleStartup::observe(
                &browser,
                startup_url,
                options.timeout,
                cancel,
            )
            .await;
            Some(settle_idle_startup_observation(observed, startup_url))
        } else {
            None
        };
        #[cfg(windows)]
        if options.keep_window_behind
            && !options.headless
            && let Err(error) = crate::window_keeper::start(&profile, &identity).await
        {
            eprintln!("Could not start the Chrome window keeper: {error}");
        }
        let bootstrap_lock = if bootstrap {
            Some(lock)
        } else {
            lock.release()?;
            None
        };
        let bootstrap_admission = if bootstrap {
            Some(admission)
        } else {
            admission.release()?;
            None
        };
        Ok(Self {
            endpoint,
            browser,
            profile: Some(profile),
            child: disposable.child.take(),
            identity: Some(identity),
            keep_browser: options.keep_browser,
            bootstrap_lock,
            bootstrap_admission,
            temporary_profile: disposable.profile.take(),
            copied_group: disposable.group.take(),
            #[cfg(windows)]
            copied_job: disposable.job.take(),
            fresh: None,
            idle_startup,
            attachment: None,
        })
    }
    /// The profile's launch record, once its version and the profile and executable identities
    /// it names still match, or `None` once the process it names has exited. A browser update
    /// replaces the executable a stale record names, so its identities prove nothing; the
    /// occupancy scan that follows still refuses a separately launched owner.
    fn recorded_launch(
        raw: Value,
        profile_identity: &NativeIdentity,
        executable: &Path,
        require_executable: bool,
    ) -> Result<Option<LaunchRecord>> {
        let record: LaunchRecord = serde_json::from_value(raw)
            .context("Native Chrome ownership record is malformed; refusing launch")?;
        if record.version == 1 && record.process_identity.liveness() == Liveness::Dead {
            return Ok(None);
        }
        anyhow::ensure!(
            record.version == 1
                && record.profile_identity == *profile_identity
                && (!require_executable
                    || NativeEntry::open(executable, false)?.identity
                        == record.executable_identity)
                && NativeEntry::open(&record.executable, false)?.identity
                    == record.executable_identity,
            ChromeIdentityRefusal(
                "Chrome executable or native profile identity changed; refusing reuse"
            )
        );
        Ok(Some(record))
    }
    /// Attaches to the live Chrome process a launch record names, once its visibility mode and
    /// debugging endpoint still match. A cookie bootstrap refuses an existing process.
    async fn attach_recorded(
        profile: &ProfileRegistry,
        record: &LaunchRecord,
        options: &ChromeLaunch,
        bootstrap: bool,
        cancel: &CancellationToken,
    ) -> Result<(AttachmentEndpoint, Cdp)> {
        anyhow::ensure!(
            !bootstrap,
            "Explicit cookie bootstrap requires a newly owned Chrome process; close its existing browser or select a separate profile"
        );
        anyhow::ensure!(
            record.headless == options.headless,
            "Existing Chrome visibility mode differs; use a separate profile or close its owned browser before changing modes"
        );
        let endpoint = record
            .endpoint
            .clone()
            .context("Existing Chrome launch has no acknowledged endpoint; recovery is required")?;
        let actual = read_devtools_endpoint(profile.path())?.ok_or(ChromeIdentityRefusal(
            "Existing Chrome debugging identity is unavailable",
        ))?;
        anyhow::ensure!(
            actual == endpoint,
            ChromeIdentityRefusal("Chrome debugging endpoint changed; refusing reuse")
        );
        let browser = endpoint.connect_admitted(options.timeout, cancel).await?;
        profile.check()?;
        anyhow::ensure!(
            record.process_identity.liveness() == Liveness::Alive,
            ChromeIdentityRefusal("Chrome process identity changed during attachment")
        );
        #[cfg(windows)]
        if options.keep_window_behind
            && !options.headless
            && let Err(error) = crate::window_keeper::start(profile, &record.process_identity).await
        {
            eprintln!("Could not start the Chrome window keeper: {error}");
        }
        Ok((endpoint, browser))
    }
    /// Reusing a process this launch did not start is a borrowed-process attachment, not new
    /// kill authority. Idle cleanup takes the bring-up lock, so the attachment is marked first.
    async fn borrowed_process(
        profile: Arc<ProfileRegistry>,
        endpoint: AttachmentEndpoint,
        browser: Cdp,
        identity: ProcessIdentity,
        lock: DirectoryLock,
        admission: DirectoryLock,
    ) -> Result<Self> {
        let marker_profile = Arc::clone(&profile);
        let attachment = Some(
            tokio::task::spawn_blocking(move || {
                marker_profile.mark_attachment(std::time::Instant::now() + Duration::from_secs(5))
            })
            .await
            .context("Borrowed attachment marker worker failed")??,
        );
        lock.release()?;
        admission.release()?;
        Ok(Self {
            endpoint,
            browser,
            profile: Some(profile),
            child: None,
            identity: Some(identity),
            keep_browser: true,
            bootstrap_lock: None,
            bootstrap_admission: None,
            temporary_profile: None,
            copied_group: None,
            #[cfg(windows)]
            copied_job: None,
            fresh: None,
            idle_startup: None,
            attachment,
        })
    }
    /// Borrow the one live browser another launcher left on this profile, once the process
    /// list and the browser behind the profile's debugging record name the same process.
    async fn borrow_profile_owner(
        profile: Arc<ProfileRegistry>,
        owners: &[u32],
        options: &ChromeLaunch,
        bootstrap: bool,
        lock: DirectoryLock,
        admission: DirectoryLock,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        anyhow::ensure!(
            !bootstrap,
            "Explicit cookie bootstrap requires a newly owned Chrome process; close its existing browser or select a separate profile"
        );
        let &[pid] = owners else {
            bail!(ChromeIdentityRefusal(
                "Several browsers occupy this profile; refusing attachment"
            ));
        };
        let identity = ProcessIdentity::read(pid)?
            .filter(|identity| identity.liveness() == Liveness::Alive)
            .ok_or(ChromeIdentityRefusal(
                "The profile's browser exited before attachment",
            ))?;
        let endpoint = read_devtools_endpoint(profile.path())?.ok_or(ChromeIdentityRefusal(
            "The profile's browser has no debugging endpoint; refusing attachment",
        ))?;
        let browser = endpoint.connect_admitted(options.timeout, cancel).await?;
        // Any process could leave that record; the browser behind it must report the owner's PID.
        anyhow::ensure!(
            browser_pid(&browser, options.timeout, cancel).await? == Some(u64::from(pid)),
            ChromeIdentityRefusal("The profile's debugging endpoint belongs to another browser")
        );
        profile.check()?;
        let owners = settled_owners(
            || profile_processes(profile.path()),
            options.timeout,
            cancel,
        )
        .await?;
        require_unchanged_attached_browser(&owners, pid, identity.liveness())?;
        Self::borrowed_process(profile, endpoint, browser, identity, lock, admission).await
    }
    pub fn borrowed(&self) -> bool {
        self.child.is_none()
    }
    pub(crate) async fn verify_health_identity(
        &self,
        executable: Option<&Path>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let identity = self
            .identity
            .as_ref()
            .context("Health Chrome has no native identity")?;
        let profile = self
            .profile
            .as_ref()
            .context("Health Chrome has no native profile")?;
        profile.check()?;
        if browser_pid(&self.browser, timeout, cancel).await? != Some(u64::from(identity.pid))
            || identity.liveness() != Liveness::Alive
        {
            return Ok(false);
        }
        if !executable_matches_running(identity.pid, executable)? {
            return Ok(false);
        }
        let owners = settled_owners(|| profile_processes(profile.path()), timeout, cancel).await?;
        profile.check()?;
        Ok(owners == [identity.pid] && identity.liveness() == Liveness::Alive)
    }
    pub(crate) fn detach_kept_process(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.temporary_profile.is_none(),
            "Copied Chrome cannot be retained"
        );
        anyhow::ensure!(self.keep_browser, "Only persistent Chrome can be left open");
        if let Some(child) = self.child.take() {
            tokio::spawn(reap_persistent(child));
        }
        Ok(())
    }
    pub(crate) fn owns_process(&self) -> bool {
        self.child.is_some()
    }
    /// A connection over `browser`, owning `child` when one is given, on `copied` when given.
    #[cfg(test)]
    pub(crate) fn fixture(
        endpoint: AttachmentEndpoint,
        browser: Cdp,
        child: Option<Child>,
        copied: Option<TemporaryProfile>,
    ) -> Self {
        Self {
            endpoint,
            browser,
            profile: None,
            child,
            identity: None,
            keep_browser: false,
            bootstrap_lock: None,
            bootstrap_admission: None,
            temporary_profile: copied,
            copied_group: None,
            #[cfg(windows)]
            copied_job: None,
            fresh: None,
            idle_startup: None,
            attachment: None,
        }
    }
    /// A fixture connection that already holds the launch lock its seeding would keep.
    #[cfg(test)]
    pub(crate) fn with_bootstrap_lock(mut self, lock: DirectoryLock) -> Self {
        self.bootstrap_lock = Some(lock);
        self
    }
    /// A fixture connection marked as a disposable fresh profile without spawning Chrome.
    #[cfg(test)]
    pub(crate) fn with_fresh_profile(mut self, profile: TemporaryProfile) -> Self {
        self.fresh = Some(Box::new(FreshProfile {
            profile,
            startup_targets: Default::default(),
        }));
        self
    }
    pub(crate) fn is_copied(&self) -> bool {
        self.temporary_profile.is_some()
    }
    /// A consultation may need this copied browser after its attempt returns or its
    /// worker stops. Give it the same durable, exact retirement path as a fresh launch.
    pub(crate) async fn defer_copy_retirement(&mut self, timeout: Duration) -> Result<()> {
        if self.temporary_profile.is_none() {
            return Ok(());
        }
        anyhow::ensure!(
            self.fresh.is_none() && self.child.is_some() && !self.keep_browser,
            "Deferred copied Chrome requires its disposable owned launch"
        );
        // Disarm kill-on-close before any await or Send. Cancellation must preserve
        // an uncertain capture, including when dropping the original worker future.
        #[cfg(windows)]
        if let Some(job) = &mut self.copied_job {
            job.release()?;
        }
        self.fresh = Some(Box::new(FreshProfile {
            profile: self.temporary_profile.take().unwrap(),
            startup_targets: Default::default(),
        }));
        self.copied_group = None;
        #[cfg(windows)]
        {
            self.copied_job = None;
        }
        let startup_targets = startup_pages(&self.browser, timeout).await;
        self.fresh.as_mut().unwrap().startup_targets = startup_targets;
        Ok(())
    }
    pub(crate) fn retain_process(&mut self) -> Result<()> {
        if self.temporary_profile.is_some() {
            return Ok(());
        }
        self.keep_browser = true;
        self.detach_kept_process()
    }
    pub(crate) async fn leave_open(mut self, timeout: Duration) -> Result<()> {
        self.detach_kept_process()?;
        self.browser.disconnect_and_wait(timeout).await
    }
    pub(crate) async fn dispose_copy(&mut self) -> Result<bool> {
        if self.temporary_profile.is_none() {
            return Ok(false);
        }
        let mut owned = DisposableLaunch {
            child: self.child.take(),
            profile: self.temporary_profile.take(),
            group: self.copied_group.take(),
            #[cfg(windows)]
            job: self.copied_job.take(),
            attempted: false,
            kill_on_failure: false,
        };
        tokio::task::spawn_blocking(move || owned.cleanup())
            .await
            .context("Copied Chrome cleanup worker failed")??;
        Ok(true)
    }
    pub async fn terminate_owned(&mut self, timeout: Duration) -> Result<()> {
        anyhow::ensure!(
            !self.is_copied(),
            "Copied Chrome requires process-tree disposal"
        );
        let child = self
            .child
            .as_mut()
            .context("Borrowed Chrome process cannot be terminated")?;
        anyhow::ensure!(
            !self.keep_browser,
            "Persistent Chrome was requested to remain open"
        );
        let targets = self
            .browser
            .call(
                "Target.getTargets",
                serde_json::json!({}),
                timeout,
                &CancellationToken::new(),
            )
            .await?;
        anyhow::ensure!(
            targets["targetInfos"].as_array().is_some_and(Vec::is_empty),
            "Chrome still contains foreign or unretired targets; refusing process termination"
        );
        let profile = self
            .profile
            .as_ref()
            .context("Chrome has no owned native profile")?;
        profile.check()?;
        let identity = self
            .identity
            .as_ref()
            .context("Chrome process identity is unavailable")?;
        anyhow::ensure!(
            child.id() == identity.pid
                && identity.liveness() == Liveness::Alive
                && profile.records()?["leases"]
                    .as_array()
                    .is_some_and(Vec::is_empty),
            "Chrome still has leases/recovery or its exact process identity changed"
        );
        // Child retains the native Windows process handle and an unreaped Unix child PID.
        child.kill()?;
        child.wait()?;
        self.child = None;
        Ok(())
    }
    pub(crate) fn is_fresh(&self) -> bool {
        self.fresh.is_some()
    }
    /// Hand the exact launch to its saved disposal capability. Dropping directory pins
    /// lets recovery reopen the profile; the child reaper never terminates Chrome.
    pub(crate) fn release_fresh_for_saved_disposal(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.fresh.is_some() && !self.keep_browser && self.temporary_profile.is_none(),
            "Saved disposal requires a disposable fresh launch"
        );
        self.keep_browser = true;
        self.detach_kept_process()?;
        self.fresh = None;
        self.profile = None;
        Ok(())
    }
    /// Keep-browser leaves a fresh Chrome and its profile running. Otherwise Chrome is
    /// disposed only when it holds nothing but its own untouched startup pages.
    pub(crate) async fn settle_fresh(&mut self, timeout: Duration) -> Result<()> {
        if self.fresh.is_none() {
            return Ok(());
        }
        if self.keep_browser {
            return self.detach_kept_process();
        }
        let disposed = self.dispose_fresh(timeout).await;
        if disposed.is_err() && self.child.is_some() {
            // Retained Chrome keeps its profile, records and any recovery target.
            self.keep_browser = true;
            self.detach_kept_process()?;
            // The saved launch capability can retry later. Release these private
            // directory pins now so recovery can reopen them, including on Windows.
            self.fresh = None;
        }
        disposed
    }
    async fn dispose_fresh(&mut self, timeout: Duration) -> Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        let cancel = CancellationToken::new();
        // Use launch's global -> profile -> admission order, retaining bootstrap
        // exclusion if setup failed before it could hand those locks back.
        let startup = match self.bootstrap_admission.take() {
            Some(lock) => lock,
            None => {
                startup_admission(
                    deadline.saturating_duration_since(std::time::Instant::now()),
                    &cancel,
                )
                .await?
            }
        };
        let fresh = self.fresh.as_ref().context("Chrome has no fresh profile")?;
        let profile = self
            .profile
            .as_ref()
            .context("Fresh Chrome has no owned profile")?;
        profile.check()?;
        let bringup = match self.bootstrap_lock.take() {
            Some(lock) => lock,
            None => {
                DirectoryLock::acquire_async(
                    &profile.path().join("oracle-browser-bringup.lock"),
                    deadline.saturating_duration_since(std::time::Instant::now()),
                    &cancel,
                )
                .await?
            }
        };
        let admission = profile.empty_disposal_lock(deadline)?;
        let identity = self
            .identity
            .as_ref()
            .context("Fresh Chrome process identity is unavailable")?;
        let child = self
            .child
            .as_mut()
            .context("Fresh Chrome process is not owned by this worker")?;
        anyhow::ensure!(
            profile.path() == fresh.profile.path()
                && child.id() == identity.pid
                && child.try_wait()?.is_none()
                && identity.liveness() == Liveness::Alive,
            "Fresh Chrome still has leases/recovery or its exact process identity changed"
        );
        let observed =
            fresh_retirement::qualify_processes(&self.browser, profile.path(), identity, deadline)
                .await?;
        fresh_retirement::close_proven_blanks(
            &self.browser,
            &fresh.startup_targets,
            None,
            identity,
            deadline,
        )
        .await?;
        fresh_retirement::wait_native_exit(identity, deadline).await?;
        // Browser exit alone does not attest renderer/helper exit.
        wait_fresh_descendants(deadline, || {
            observed
                .iter()
                .all(|process| process.liveness() == Liveness::Dead)
                && profile_processes(profile.path()).is_ok_and(|owners| owners.is_empty())
        })
        .await?;
        profile.check()?;
        // Close admission before releasing its in-profile lock for directory removal.
        // This marker records in-memory disposal, never restart close authority.
        let marker = crate::browser_profile::fresh_disposal_marker(profile.path())
            .context("Fresh disposal profile path is invalid")?;
        anyhow::ensure!(
            !marker.try_exists()?,
            "Fresh profile already has disposal work"
        );
        let marker_payload = serde_json::json!({
            "version":1,"kind":"in-memory-fresh-disposal","processIdentity":identity
        });
        crate::storage::atomic_json_until(&marker, &marker_payload, deadline)?;
        let marker_entry = NativeEntry::open(&marker, false)?;
        #[cfg(test)]
        anyhow::ensure!(
            fresh_retirement::TEST_DISPOSAL_STOP
                .try_with(|stage| *stage != "after-pre-prompt-marker")
                .unwrap_or(true),
            "PUBLIC injected interruption after pre-prompt native exit marker"
        );
        admission.release_until(deadline)?;
        bringup.release_until(deadline)?;
        let mut child = self
            .child
            .take()
            .context("Fresh Chrome child disappeared")?;
        let mut fresh = self
            .fresh
            .take()
            .context("Fresh Chrome profile disappeared")?;
        self.profile = None;
        let result = tokio::task::spawn_blocking(move || {
            child.wait()?;
            fresh.profile.cleanup_until(deadline)?;
            crate::native_fs::remove_owned_file(&marker, &marker_entry)
        })
        .await
        .context("Fresh Chrome cleanup worker failed")?;
        merge_fresh_cleanup(result, startup.release_until(deadline))
    }
}
/// The exact Chrome a termination signal may end and the disposable profile it then removes
/// (reference registerTerminationHooks `chrome.kill()` and `rm(userDataDir)`).
pub(crate) struct SignalTarget {
    identity: Option<ProcessIdentity>,
    // A duplicate of the child's own handle: termination can never reach a reused PID.
    #[cfg(windows)]
    process: Option<std::os::windows::io::OwnedHandle>,
    profile: Option<crate::browser_profile_copy::ProfilePins>,
}
impl SignalTarget {
    /// Without an owned child or a disposable profile, nothing is ended or removed.
    pub(crate) fn new(child: Option<&Child>, profile: Option<&TemporaryProfile>) -> Self {
        Self {
            // The owned child pins its PID (Windows handle, unreaped Unix child).
            identity: child.and_then(|child| ProcessIdentity::read(child.id()).ok().flatten()),
            #[cfg(windows)]
            process: child.and_then(|child| {
                std::os::windows::io::AsHandle::as_handle(child)
                    .try_clone_to_owned()
                    .ok()
            }),
            profile: profile.and_then(TemporaryProfile::pins),
        }
    }
    pub(crate) fn terminate(&self) {
        self.terminate_with_deadline(std::time::Instant::now() + Duration::from_secs(5));
    }
    fn terminate_with_deadline(&self, deadline: std::time::Instant) {
        if let Some(identity) = &self.identity
            && identity.liveness() == Liveness::Alive
        {
            // SAFETY: Alcuin launched this exact process as a setsid group leader, and its
            // unreaped child still pins the PID.
            #[cfg(unix)]
            unsafe {
                libc::kill(-(identity.pid as i32), libc::SIGKILL);
            }
            // SAFETY: the handle is a live duplicate of Alcuin's own child process handle.
            #[cfg(windows)]
            if let Some(process) = &self.process {
                unsafe {
                    windows_sys::Win32::System::Threading::TerminateProcess(
                        std::os::windows::io::AsRawHandle::as_raw_handle(process),
                        1,
                    );
                }
            }
        }
        let Some(profile) = &self.profile else {
            return;
        };
        // Only a confirmed exit permits removal, as for every disposable profile.
        if !wait_disposable_exit_sync(deadline, || {
            self.identity
                .as_ref()
                .is_none_or(|identity| identity.liveness() == Liveness::Dead)
                && profile_processes(profile.path()).is_ok_and(|owners| owners.is_empty())
        }) {
            return;
        }
        remove_disposable_profile(profile, deadline);
    }
}
impl ChromeConnection {
    pub(crate) fn signal_target(&self) -> SignalTarget {
        SignalTarget::new(
            self.child.as_ref(),
            self.fresh
                .as_ref()
                .map(|fresh| &fresh.profile)
                .or(self.temporary_profile.as_ref()),
        )
    }
}
/// Fresh Chrome kept by a service until its remote answer tab is retired after acknowledgement.
static DEFERRED_FRESH: std::sync::Mutex<Vec<(String, ChromeConnection)>> =
    std::sync::Mutex::new(Vec::new());
pub(crate) fn defer_fresh(session: &str, connection: ChromeConnection) {
    DEFERRED_FRESH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((session.into(), connection));
}
/// Takes deferred connections for one session, or all of them at service shutdown.
pub(crate) fn take_deferred_fresh(session: Option<&str>) -> Vec<(String, ChromeConnection)> {
    let mut pending = DEFERRED_FRESH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (taken, kept) = std::mem::take(&mut *pending)
        .into_iter()
        .partition(|(id, _)| session.is_none_or(|session| session == id));
    *pending = kept;
    taken
}
/// Chrome's own UI and component/provider workers hold no user tab. Every page-like
/// target, and any other origin, still blocks fresh disposal.
fn browser_internal(row: &Value) -> bool {
    let url = row["url"].as_str().unwrap_or("");
    let internal = url.starts_with("chrome://") || url.starts_with("chrome-extension://");
    match row["type"].as_str() {
        Some("browser_ui") => internal,
        Some("background_page") => url.starts_with("chrome-extension://"),
        Some("service_worker" | "shared_worker" | "worker") => {
            internal || crate::browser::provider_url(url).is_some()
        }
        _ => false,
    }
}
/// Startup pages of a fresh launch are the only pages its disposal may treat as Alcuin's own.
async fn startup_pages(browser: &Cdp, timeout: Duration) -> std::collections::BTreeSet<String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if let Ok(rows) = browser
            .call(
                "Target.getTargets",
                serde_json::json!({}),
                remaining,
                &CancellationToken::new(),
            )
            .await
        {
            let pages = rows["targetInfos"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["type"] == "page" && row["url"] == "about:blank")
                .filter_map(|row| row["targetId"].as_str().map(str::to_owned))
                .collect::<std::collections::BTreeSet<_>>();
            if !pages.is_empty() {
                return pages;
            }
        }
        if std::time::Instant::now() + Duration::from_millis(50) >= deadline {
            return Default::default();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
async fn reap_persistent(mut child: Child) {
    while should_continue_reap(child.try_wait()) {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
#[cfg(target_os = "linux")]
fn native_executable(pid: u32) -> Result<PathBuf> {
    Ok(fs::read_link(format!("/proc/{pid}/exe"))?)
}
#[cfg(windows)]
fn native_executable(pid: u32) -> Result<PathBuf> {
    use std::os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    anyhow::ensure!(
        !handle.is_null(),
        "Health Chrome image handle is unavailable"
    );
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut buffer = vec![0u16; 32768];
    let mut length = buffer.len() as u32;
    anyhow::ensure!(
        unsafe {
            QueryFullProcessImageNameW(handle.as_raw_handle(), 0, buffer.as_mut_ptr(), &mut length)
        } != 0,
        "Health Chrome executable is unavailable"
    );
    Ok(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..length as usize],
    )))
}
#[cfg(target_os = "macos")]
fn native_executable(pid: u32) -> Result<PathBuf> {
    macos_process::executable(pid)?.context("Health Chrome executable is unavailable")
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn native_executable(_: u32) -> Result<PathBuf> {
    bail!("Native Chrome image verification is unqualified on this platform")
}
/// The reference WSL route (Windows Chrome reached through the WSL host address) is not
/// ported: refuse an owned launch under WSL, detected as the reference isWsl does.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn refuse_wsl(distro: Option<&std::ffi::OsStr>, release: &str) -> Result<()> {
    anyhow::ensure!(
        distro.is_none_or(|name| name.is_empty()) && !release.to_lowercase().contains("microsoft"),
        "Launching Chrome under WSL: this build does not support it. Run Alcuin on the Windows host instead."
    );
    Ok(())
}
/// The reference's `isManualLoginProfileInitialized`: Chrome has created a profile or Local State.
fn manual_login_initialised(profile: &Path) -> bool {
    fs::read_dir(profile).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name == "Default" || name == "Local State" || name.starts_with("Profile ")
        })
    })
}
/// The reference's `assertManualLoginProfileReadyForRun` refusal, with its setup command.
fn manual_login_not_initialised(profile: &Path) -> String {
    format!(
        "ChatGPT browser manual-login profile is not initialized. Browser mode is using Alcuin's private Chrome profile at {}, separate from your normal Chrome profile. Run first-time setup, sign in there, then retry: {}. If you want to reuse an already signed-in Chrome instead, use --browser-attach-running.",
        profile.display(),
        manual_login_setup_command(profile)
    )
}
/// The prompt the setup command sends once the user has signed in. It must pass the browser
/// runner's minimum prompt length, or the setup run is refused.
pub(crate) const MANUAL_LOGIN_SETUP_PROMPT: &str = "Reply with OK.";
/// The reference's `formatManualLoginSetupCommand`.
pub(crate) fn manual_login_setup_command(profile: &Path) -> String {
    format!(
        "alcuin --engine browser --browser-manual-login --browser-keep-browser --browser-manual-login-profile-dir {} -p \"{MANUAL_LOGIN_SETUP_PROMPT}\"",
        serde_json::Value::String(profile.display().to_string())
    )
}
/// The reference passes Chrome its whole environment. Chrome receives the variables it needs for
/// its display, locale, profile folders and desktop session, never Alcuin's credentials.
fn chrome_environment(environment: &Environment) -> impl Iterator<Item = (&String, &String)> {
    environment.iter().filter(|(key, _)| {
        matches!(
            key.as_str(),
            "HOME"
                | "USERPROFILE"
                | "PATH"
                | "SystemRoot"
                | "TEMP"
                | "TMP"
                | "LOCALAPPDATA"
                | "APPDATA"
                | "LANG"
                | "LC_ALL"
                | "DISPLAY"
                | "XAUTHORITY"
                | "WAYLAND_DISPLAY"
                | "XDG_RUNTIME_DIR"
                | "XDG_CONFIG_HOME"
                | "DBUS_SESSION_BUS_ADDRESS"
        )
    })
}
/// chrome-launcher 1.2.2 `DEFAULT_FLAGS`, which the reference launches with, in its order.
const LAUNCHER_DEFAULT_FLAGS: [&str; 23] = [
    "--disable-features=Translate,OptimizationHints,MediaRouter,DialMediaRouteProvider,CalculateNativeWinOcclusion,InterestFeedContentSuggestions,CertificateTransparencyComponentUpdater,AutofillServerCommunication,PrivacySandboxSettings4,RenderDocument",
    "--disable-extensions",
    "--disable-component-extensions-with-background-pages",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-client-side-phishing-detection",
    "--disable-sync",
    "--metrics-recording-only",
    "--disable-default-apps",
    "--mute-audio",
    "--no-default-browser-check",
    "--no-first-run",
    "--disable-backgrounding-occluded-windows",
    "--disable-renderer-backgrounding",
    "--disable-background-timer-throttling",
    "--disable-ipc-flooding-protection",
    "--password-store=basic",
    "--use-mock-keychain",
    "--force-fieldtrials=*BackgroundTracing/default/",
    "--disable-hang-monitor",
    "--disable-prompt-on-repost",
    "--disable-domain-reliability",
    "--propagate-iph-for-testing",
];
/// The reference's effective launch arguments: the launcher defaults, then Alcuin's own flags,
/// whose later `--disable-features` wins. A copied profile keeps its source's real keychain, so
/// both keychain overrides are dropped and the launcher adds no Linux setuid flag.
pub fn chrome_flags(
    debug_port: Option<u16>,
    headless: bool,
    hide_window: bool,
    copied_profile: bool,
    no_sandbox: bool,
) -> Vec<String> {
    let keychain =
        |flag: &&str| *flag != "--password-store=basic" && *flag != "--use-mock-keychain";
    let mut flags: Vec<String> = LAUNCHER_DEFAULT_FLAGS
        .iter()
        .filter(|flag| !copied_profile || keychain(flag))
        .map(|flag| (*flag).to_owned())
        .collect();
    if cfg!(target_os = "linux") && !copied_profile {
        flags.push("--disable-setuid-sandbox".into());
    }
    flags.extend(
        [
            "--disable-background-networking",
            "--disable-background-timer-throttling",
            "--disable-breakpad",
            "--disable-client-side-phishing-detection",
            "--disable-default-apps",
            "--disable-hang-monitor",
            "--disable-popup-blocking",
            "--disable-prompt-on-repost",
            "--disable-sync",
            "--disable-translate",
            "--metrics-recording-only",
            "--no-first-run",
            "--safebrowsing-disable-auto-update",
            "--disable-features=TranslateUI,AutomationControlled",
            "--mute-audio",
            "--window-size=1280,720",
            "--lang=en-US",
            "--accept-lang=en-US,en",
            // Software compositing cut the GPU process from 197-307 MB to 65-136 MB on live
            // logged-out ChatGPT and Grok pages (ram-live-2026-10-24); WebGL stays on the GPU.
            "--disable-gpu-compositing",
        ]
        .map(str::to_owned),
    );
    if cfg!(target_os = "linux") && !copied_profile {
        flags.extend([
            "--password-store=basic".into(),
            "--use-mock-keychain".into(),
        ]);
    }
    flags.push(format!(
        "--remote-debugging-port={}",
        debug_port.unwrap_or(0)
    ));
    push_visibility_flags(&mut flags, headless, hide_window, cfg!(target_os = "macos"));
    // Opt-in only, for container and CI Chromium that cannot use the sandbox.
    if no_sandbox {
        flags.extend(["--no-sandbox".into(), "--disable-dev-shm-usage".into()]);
    }
    flags
}
/// Chrome on Windows cannot read its Local State key through a verbatim `\\?\` profile path, so
/// copied cookies would not decrypt. It receives the ordinary spelling of the same directory;
/// occupancy scans compare filesystem identity, not spelling.
fn user_data_dir_arg(profile: &Path) -> Result<String> {
    Ok(format!(
        "--user-data-dir={}",
        crate::native_fs::canonical_wire_path(profile)?.display()
    ))
}
/// Ends an owned child and waits for it, bounded by `timeout`.
fn end_child(child: &mut Child, timeout: Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    if child.try_wait()?.is_none() {
        child.kill()?;
    }
    while child.try_wait()?.is_none() {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "Owned Chrome did not exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
/// Settles the profile of a fresh launch that failed. Without a launch record no process was
/// recorded; otherwise the profile goes only when its exact recorded process is dead and a
/// complete occupancy scan finds no owner. Anything uncertain keeps the profile.
fn dispose_failed_fresh(mut fresh: TemporaryProfile) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let path = fresh.path().to_owned();
    let disposed = match read_record(&path.join("oracle-chrome-native.json")) {
        Ok(None) => fresh.cleanup_until(deadline).is_ok(),
        Ok(Some(raw)) => {
            serde_json::from_value::<LaunchRecord>(raw)
                .is_ok_and(|record| record.process_identity.liveness() == Liveness::Dead)
                && loop {
                    // Exiting processes can make one scan incomplete; only an empty one counts.
                    if profile_processes(&path).is_ok_and(|owners| owners.is_empty()) {
                        break true;
                    }
                    if std::time::Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                && fresh.cleanup_until(deadline).is_ok()
        }
        Err(_) => false,
    };
    if !disposed {
        eprintln!("Failed fresh Chrome launch left an unproven profile; retained");
    }
    disposed
}
fn read_record(path: &Path) -> Result<Option<Value>> {
    let mut entry = match NativeEntry::open(path, false) {
        Ok(entry) => entry,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    anyhow::ensure!(
        entry.handle.metadata()?.len() <= 64 * 1024,
        "Chrome control record exceeds its limit"
    );
    let mut bytes = vec![];
    entry
        .handle
        .by_ref()
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= 64 * 1024,
        "Chrome control record exceeds its limit"
    );
    entry.require_matches(path)?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}
/// The browser process a DevTools connection reports, when it reports exactly one.
async fn browser_pid(
    browser: &Cdp,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Option<u64>> {
    let info = browser
        .call(
            "SystemInfo.getProcessInfo",
            serde_json::json!({}),
            timeout,
            cancel,
        )
        .await?;
    let rows = info["processInfo"]
        .as_array()
        .context("Browser process list is missing")?;
    anyhow::ensure!(
        rows.iter().all(|row| row["type"].is_string()
            && row["id"]
                .as_u64()
                .is_some_and(|id| id > 0 && id <= u32::MAX as u64)),
        "Browser process list is malformed"
    );
    let mut browsers = rows.iter().filter(|row| row["type"] == "browser");
    Ok(match (browsers.next(), browsers.next()) {
        (Some(row), None) => row["id"].as_u64(),
        _ => None,
    })
}
/// Where a launched Chrome's stderr goes, inside its profile.
const STARTUP_STDERR: &str = "oracle-chrome-stderr.log";
/// The last lines Chrome wrote to `log` before a failed startup, as '; Chrome stderr: ...', or
/// nothing when it wrote none. It names why Chrome never opened its debugging port.
fn startup_stderr(log: &Path) -> String {
    const TAIL: u64 = 2048;
    let Ok(mut file) = fs::File::open(log) else {
        return String::new();
    };
    let start = file
        .metadata()
        .map_or(0, |meta| meta.len().saturating_sub(TAIL));
    let mut bytes = Vec::new();
    if std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(start)).is_err()
        || file.read_to_end(&mut bytes).is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let tail = lines[lines.len().saturating_sub(5)..].join(" | ");
    if tail.is_empty() {
        tail
    } else {
        format!("; Chrome stderr: {tail}")
    }
}
pub fn read_devtools_endpoint(profile: &Path) -> Result<Option<AttachmentEndpoint>> {
    let directory = NativeEntry::open(profile, true)?;
    for path in [
        profile.join("DevToolsActivePort"),
        profile.join("Default/DevToolsActivePort"),
    ] {
        let mut entry = match NativeEntry::open(&path, false) {
            Ok(e) => e,
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut raw = String::new();
        entry.handle.by_ref().take(4097).read_to_string(&mut raw)?;
        anyhow::ensure!(
            raw.len() <= 4096,
            "Chrome debugging record exceeds its limit"
        );
        // Chrome creates the record before writing it, so an empty one is not written yet; an
        // older record at the other path does not stand in for it.
        if raw.is_empty() {
            return Ok(None);
        }
        entry.require_matches(&path)?;
        directory.require_matches(profile)?;
        let mut lines = raw.lines();
        let port: u16 = lines
            .next()
            .context("Missing Chrome debugging port")?
            .trim()
            .parse()?;
        let browser_path = lines
            .next()
            .context("Missing exact Chrome browser socket identity")?
            .trim();
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port,
            browser_ws_endpoint: format!("ws://127.0.0.1:{port}{browser_path}"),
        };
        endpoint.validate()?;
        return Ok(Some(endpoint));
    }
    Ok(None)
}
const CHROME_BASENAMES: &[&str] = &[
    "chrome",
    "chrome-wrapper",
    "chrome.exe",
    "chromium",
    "chromium.exe",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "chrome-headless-shell",
    "chrome-headless-shell.exe",
    // Brave is Chromium with the same profile and DevTools contract; the Grok profile is signed in there.
    "brave",
    "brave.exe",
    "brave-browser",
    // macOS app bundles: Contents/MacOS/<name>.
    "Google Chrome",
    "Google Chrome for Testing",
    "Google Chrome Beta",
    "Google Chrome Dev",
    "Google Chrome Canary",
    "Brave Browser",
];
fn chrome_basename(name: &str) -> bool {
    CHROME_BASENAMES
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}
#[cfg(target_os = "linux")]
fn denied_profile_candidate(
    pid: u32,
    comm: std::io::Result<Vec<u8>>,
    disappeared: impl FnOnce() -> std::io::Result<bool>,
) -> Result<()> {
    let raw = match comm {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && disappeared()? => {
            return Ok(());
        }
        Err(error) => {
            return Err(error).context(format!(
                "Profile occupancy is unknown for native process {pid}"
            ));
        }
    };
    let name = raw
        .strip_suffix(b"\n")
        .context("Native process name is incomplete; profile occupancy is unknown")?;
    anyhow::ensure!(
        !name.is_empty()
            && name.len() <= 127
            && name
                .iter()
                .all(|byte| byte.is_ascii_graphic() || *byte == b' '),
        "Native process name is malformed; profile occupancy is unknown"
    );
    anyhow::ensure!(
        !CHROME_BASENAMES
            .iter()
            .any(|candidate| name.eq_ignore_ascii_case(candidate.as_bytes())
                || name.eq_ignore_ascii_case(&candidate.as_bytes()[..candidate.len().min(15)])),
        "Profile occupancy is unknown for native process {pid}"
    );
    // shortcut: inaccessible browsers with arbitrarily renamed comm are unsupported; use an explicit borrowed endpoint.
    Ok(())
}
/// A profile's owners, scanned again whilst a Chromium cannot yet be placed
/// ([`ProfileUnplaced`]) until `wait`, at most [`STARTING_BROWSER_WAIT`], has passed.
async fn settled_owners(
    mut scan: impl FnMut() -> Result<Vec<u32>>,
    wait: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<u32>> {
    let deadline = Instant::now() + wait.min(STARTING_BROWSER_WAIT);
    loop {
        let error = match scan() {
            Err(error) if error.is::<ProfileUnplaced>() => error,
            owners => return owners,
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || cancel.is_cancelled() {
            return Err(error);
        }
        // One last scan at the deadline, but none once cancelled.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(error),
            _ = tokio::time::sleep(left.min(Duration::from_millis(25))) => {}
        }
    }
}
/// In testing, Chromium 158 starting on another profile left occupancy unknown for 51 to 102 ms
/// on an idle host; one still unplaced after this keeps it unknown.
const STARTING_BROWSER_WAIT: Duration = Duration::from_secs(5);
// Native argv avoids flattened shell quoting and never reads profile contents.
#[cfg(target_os = "linux")]
fn profile_processes(profile: &Path) -> Result<Vec<u32>> {
    profile_processes_at(profile, Path::new("/proc"))
}
#[cfg(target_os = "linux")]
fn profile_processes_at(profile: &Path, proc_root: &Path) -> Result<Vec<u32>> {
    let mut owners = Vec::new();
    for entry in fs::read_dir(proc_root)? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let executable = match fs::read_link(entry.path().join("exe")) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let comm = (|| {
                    let mut raw = vec![];
                    fs::File::open(entry.path().join("comm"))?
                        // Procfs also exposes extended kernel-worker names.
                        .take(129)
                        .read_to_end(&mut raw)?;
                    Ok(raw)
                })();
                denied_profile_candidate(pid, comm, || path_disappeared(&entry.path()))?;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let name = executable.file_name().unwrap_or_default().to_string_lossy();
        if !chrome_basename(&name) {
            continue;
        }
        let Some(raw) = read_proc_cmdline(&entry.path())? else {
            continue;
        };
        let args: Vec<_> = raw.split(|b| *b == 0).filter(|a| !a.is_empty()).collect();
        if let &[title] = args.as_slice()
            && title.contains(&b' ')
        {
            if title_names_profile(&entry.path(), title, profile)? {
                owners.push(pid);
            }
            continue;
        }
        if args.iter().any(|a| a.starts_with(b"--type=")) {
            continue;
        }
        for (index, arg) in args.iter().enumerate() {
            let value = arg.strip_prefix(b"--user-data-dir=").or_else(|| {
                (*arg == b"--user-data-dir")
                    .then(|| args.get(index + 1).copied())
                    .flatten()
            });
            if let Some(value) = value {
                use std::os::unix::ffi::OsStrExt;
                let path = Path::new(std::ffi::OsStr::from_bytes(value));
                let owns = match fs::canonicalize(path) {
                    Ok(reading) if reading == profile => true,
                    // The browser's profile was moved to the launched path and its old name then
                    // reused: the kernel reports the moved files under their new path.
                    Ok(_) => open_paths(&entry.path())?
                        .is_some_and(|open| open.iter().any(|(_, open)| open.starts_with(profile))),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound && path.is_absolute() =>
                    {
                        open_files_name_profile(&entry.path(), &[path.to_owned()], profile)?
                    }
                    Err(error) => return Err(error.into()),
                };
                if owns {
                    owners.push(pid);
                    break;
                }
            }
        }
    }
    Ok(owners)
}
/// Chromium on Linux replaces its argv with one space-joined process title, so a
/// `--user-data-dir=` value containing spaces spans several words and the title alone
/// cannot say where it ends. The files the browser holds open settle which reading it uses:
/// the kernel reports their canonical paths, and in testing Chromium 156 opened its first profile
/// file 45 to 111 ms after starting, before it wrote `DevToolsActivePort`. Absence needs that
/// positive evidence; without it the browser counts as an owner or occupancy is unknown.
#[cfg(target_os = "linux")]
fn title_names_profile(process: &Path, title: &[u8], profile: &Path) -> Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let words: Vec<_> = title.split(|b| *b == b' ').collect();
    // shortcut: a profile path containing " --type=" hides its browser; such paths are unsupported.
    if words.iter().any(|word| word.starts_with(b"--type=")) {
        return Ok(false);
    }
    let mut readings = vec![];
    let starts: Vec<_> = (0..words.len())
        .filter(|&start| words[start].starts_with(b"--user-data-dir="))
        .collect();
    if starts.is_empty() {
        return Ok(false);
    }
    for start in starts {
        for end in start..words.len() {
            let value = words[start..=end].join(&b' ');
            let path = std::ffi::OsStr::from_bytes(&value[b"--user-data-dir=".len()..]);
            // A profile is a directory; a file named by a shorter reading is no evidence.
            let reading = match fs::canonicalize(path) {
                Ok(reading) if reading.is_dir() => reading,
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && Path::new(path).is_absolute() =>
                {
                    path.into()
                }
                _ => continue,
            };
            if !readings.contains(&reading) {
                readings.push(reading);
            }
        }
    }
    open_files_name_profile(process, &readings, profile)
}
/// Whether a browser uses `profile`, given the profile paths its arguments can name. Chromium
/// outlives a removed profile and recreates it lazily, so an absolute reading that no longer
/// resolves is kept as written: the kernel still reports the files held open under it.
#[cfg(target_os = "linux")]
fn open_files_name_profile(process: &Path, readings: &[PathBuf], profile: &Path) -> Result<bool> {
    let Some(open) = open_paths(process)? else {
        return Ok(false);
    };
    let holds = |directory: &Path, from: u32| {
        open.iter()
            .any(|(descriptor, path)| *descriptor >= from && path.starts_with(directory))
    };
    if holds(profile, 0) {
        return Ok(true);
    }
    // Files the browser opened under another reading show that it uses that profile. Descriptors
    // 0 to 2 can be the launcher's redirected standard streams, so they show nothing.
    // shortcut: other descriptors a launcher leaks without close-on-exec are trusted the same way.
    if readings
        .iter()
        .any(|reading| reading != profile && holds(reading, 3))
    {
        return Ok(false);
    }
    // A browser that has not yet opened profile files counts for every reading.
    // shortcut: a profile renamed whilst open also counts for an existing reading of its old path.
    anyhow::ensure!(
        readings.iter().any(|reading| reading == profile),
        ProfileUnplaced
    );
    Ok(true)
}
/// The descriptors a Linux process holds open, with their paths, or `None` once it has exited;
/// descriptors closed during the scan are skipped.
#[cfg(target_os = "linux")]
fn open_paths(process: &Path) -> Result<Option<Vec<(u32, PathBuf)>>> {
    let scan = || -> std::io::Result<_> {
        let mut paths = vec![];
        for entry in fs::read_dir(process.join("fd"))? {
            let entry = entry?;
            let Ok(descriptor) = entry.file_name().to_string_lossy().parse() else {
                continue;
            };
            match fs::read_link(entry.path()) {
                Ok(path) => paths.push((descriptor, path)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(paths)
    };
    match scan() {
        Ok(paths) => Ok(Some(paths)),
        // Procfs answers a descriptor link of a process reaped mid-scan with permission denied.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) && !process.try_exists()? =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}
#[cfg(windows)]
fn profile_processes(profile: &Path) -> Result<Vec<u32>> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
    };
    // SAFETY: the snapshot handle and entry buffer remain valid and the handle is closed below.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().into());
        }
        let result = (|| {
            let mut record: PROCESSENTRY32W = std::mem::zeroed();
            record.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut record);
            let mut owners = vec![];
            while more != 0 {
                let length = record
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(record.szExeFile.len());
                let name = String::from_utf16(&record.szExeFile[..length])?.to_lowercase();
                if chrome_basename(&name)
                    && let Some(command) = windows_process_command(record.th32ProcessID)?
                {
                    let args = windows_arguments(&command)?;
                    if !args.iter().any(|arg| arg.starts_with("--type=")) {
                        for (index, arg) in args.iter().enumerate() {
                            let directory = arg.strip_prefix("--user-data-dir=").or_else(|| {
                                (arg == "--user-data-dir")
                                    .then(|| args.get(index + 1).map(String::as_str))
                                    .flatten()
                            });
                            if let Some(directory) = directory
                                && windows_directory_owns_profile(Path::new(directory), profile)?
                            {
                                owners.push(record.th32ProcessID);
                                break;
                            }
                        }
                    }
                }
                more = Process32NextW(snapshot, &mut record);
            }
            let error = std::io::Error::last_os_error();
            anyhow::ensure!(
                error.raw_os_error() == Some(18),
                "Native process enumeration is incomplete; profile occupancy is unknown"
            );
            Ok(owners)
        })();
        CloseHandle(snapshot);
        result
    }
}
/// Checks whether a Windows `--user-data-dir` path names `profile`, tolerating missing paths,
/// non-directory files and directory junctions or symlinks without aborting process scans.
#[cfg(windows)]
fn windows_directory_owns_profile(directory: &Path, profile: &Path) -> Result<bool> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let is_reparse = |meta: &fs::Metadata| {
        meta.is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    };
    let meta = match fs::symlink_metadata(directory) {
        Ok(meta) => meta,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    let resolved;
    let candidate = if is_reparse(&meta) {
        resolved = match fs::canonicalize(directory) {
            Ok(target) => target,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        let target_meta = match fs::symlink_metadata(&resolved) {
            Ok(meta) => meta,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        if !target_meta.is_dir() {
            return Ok(false);
        }
        if is_reparse(&target_meta) {
            return Ok(fs::canonicalize(profile).is_ok_and(|canonical| resolved == canonical));
        }
        resolved.as_path()
    } else if !meta.is_dir() {
        return Ok(false);
    } else {
        directory
    };
    match NativeEntry::open(candidate, true) {
        Ok(entry) => Ok(entry.matches(profile)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}
#[cfg(all(windows, test))]
type CommandQuery = Box<dyn FnOnce() -> Result<Option<String>>>;
#[cfg(all(windows, test))]
thread_local! {
    static TEST_COMMAND_QUERY: std::cell::RefCell<Option<CommandQuery>> = const { std::cell::RefCell::new(None) };
}
#[cfg(windows)]
fn windows_process_command(pid: u32) -> Result<Option<String>> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            handle: *mut std::ffi::c_void,
            class: u32,
            buffer: *mut std::ffi::c_void,
            length: u32,
            returned: *mut u32,
        ) -> i32;
    }
    // ProcessCommandLineInformation returns a counted UNICODE_STRING in the caller buffer.
    // SAFETY: every returned pointer is range-checked before constructing a slice. The process
    // handle is closed on all paths; no foreign memory is dereferenced directly.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(87) {
                return Ok(None);
            }
            return Err(error.into());
        }
        let result = (|| {
            #[cfg(test)]
            if let Some(query) = TEST_COMMAND_QUERY.with(|slot| slot.borrow_mut().take()) {
                return query();
            }
            let mut size = 0u32;
            let status = NtQueryInformationProcess(handle, 60, std::ptr::null_mut(), 0, &mut size);
            anyhow::ensure!(
                status == 0xc0000004u32 as i32
                    && size >= std::mem::size_of::<UnicodeString>() as u32
                    && size <= 1024 * 1024,
                "Native Chrome command identity is unavailable (status {status:#x}, bytes {size})"
            );
            let mut buffer = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
            let status =
                NtQueryInformationProcess(handle, 60, buffer.as_mut_ptr().cast(), size, &mut size);
            anyhow::ensure!(status >= 0, "Native Chrome command identity query failed");
            let value = &*buffer.as_ptr().cast::<UnicodeString>();
            let start = buffer.as_ptr() as usize;
            let end = start + buffer.len() * std::mem::size_of::<usize>();
            let pointer = value.buffer as usize;
            anyhow::ensure!(
                value.length % 2 == 0
                    && value.maximum_length >= value.length
                    && pointer >= start
                    && pointer.is_multiple_of(std::mem::align_of::<u16>())
                    && pointer
                        .checked_add(value.length as usize)
                        .is_some_and(|end_pointer| end_pointer <= end),
                "Native Chrome command identity buffer is malformed"
            );
            Ok(Some(String::from_utf16(std::slice::from_raw_parts(
                value.buffer,
                value.length as usize / 2,
            ))?))
        })();
        // Toolhelp may retain an entry after that exact process has exited. The open
        // handle cannot refer to a recycled PID; only proven exit permits skipping it.
        let mut exit_code = 259u32;
        let exited = GetExitCodeProcess(handle, &mut exit_code) != 0 && exit_code != 259;
        CloseHandle(handle);
        match result {
            Err(_) if exited => Ok(None),
            result => result,
        }
    }
}
#[cfg(any(windows, test))]
fn windows_arguments(command: &str) -> Result<Vec<String>> {
    let chars: Vec<_> = command.chars().collect();
    let mut index = 0;
    let mut args = vec![];
    while index < chars.len() {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index == chars.len() {
            break;
        }
        let mut value = String::new();
        let mut quoted = false;
        while index < chars.len() {
            if !quoted && chars[index].is_whitespace() {
                break;
            }
            let mut slashes = 0;
            while index < chars.len() && chars[index] == '\\' {
                slashes += 1;
                index += 1;
            }
            if index < chars.len() && chars[index] == '"' {
                value.extend(std::iter::repeat_n('\\', slashes / 2));
                if slashes % 2 == 1 {
                    value.push('"');
                } else if quoted && chars.get(index + 1) == Some(&'"') {
                    value.push('"');
                    index += 1;
                } else {
                    quoted = !quoted;
                }
                index += 1;
            } else {
                value.extend(std::iter::repeat_n('\\', slashes));
                if index < chars.len() {
                    if !quoted && chars[index].is_whitespace() {
                        break;
                    }
                    value.push(chars[index]);
                    index += 1;
                }
            }
        }
        anyhow::ensure!(
            !quoted,
            "Native Chrome command has unmatched quoting; profile occupancy is unknown"
        );
        args.push(value);
    }
    Ok(args)
}
// Native argv, as on Linux; macOS keeps each process's own argv, so no title is reassembled.
#[cfg(target_os = "macos")]
fn profile_processes(profile: &Path) -> Result<Vec<u32>> {
    use std::os::unix::ffi::OsStrExt;
    let mut owners = Vec::new();
    for pid in macos_process::all()? {
        let executable = match macos_process::executable(pid) {
            Ok(Some(path)) => path,
            Ok(None) => continue,
            Err(error) => {
                // Another account's process: its name still says whether it could be a browser.
                match macos_process::name(pid)? {
                    None => continue,
                    Some(name) => {
                        anyhow::ensure!(
                            !chrome_basename(&name),
                            "Profile occupancy is unknown for native process {pid}: {error}"
                        );
                        continue;
                    }
                }
            }
        };
        let name = executable.file_name().unwrap_or_default().to_string_lossy();
        if !chrome_basename(&name) {
            continue;
        }
        let Some(args) = macos_process::arguments(pid)
            .with_context(|| format!("Profile occupancy is unknown for native process {pid}"))?
        else {
            continue;
        };
        if args.iter().any(|a| a.starts_with(b"--type=")) {
            continue;
        }
        for (index, arg) in args.iter().enumerate() {
            let value = arg.strip_prefix(b"--user-data-dir=").or_else(|| {
                (arg.as_slice() == b"--user-data-dir")
                    .then(|| args.get(index + 1).map(Vec::as_slice))
                    .flatten()
            });
            let Some(value) = value else {
                continue;
            };
            // A profile moved to the launched path after its old name was reused, as on Linux.
            if macos_dir_owns_profile(
                Path::new(std::ffi::OsStr::from_bytes(value)),
                profile,
                || macos_process::open_paths(pid),
            )? {
                owners.push(pid);
                break;
            }
        }
    }
    Ok(owners)
}
/// Checks whether a macOS `--user-data-dir` path (or its open files) names `profile`. A missing
/// folder or broken link is placed by the browser's open files, as on Linux: files under
/// `profile` make it the owner, files under its own missing path rule it out, and with neither
/// its occupancy is unknown ([`ProfileUnplaced`]).
#[cfg(target_os = "macos")]
fn macos_dir_owns_profile(
    path: &Path,
    profile: &Path,
    open_paths: impl FnOnce() -> Result<Option<Vec<PathBuf>>>,
) -> Result<bool> {
    match fs::canonicalize(path) {
        Ok(reading) if reading == profile => Ok(true),
        Ok(_) => Ok(open_paths()?
            .is_some_and(|open| open.iter().any(|open_path| open_path.starts_with(profile)))),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            // A browser that has exited owns nothing.
            let Some(open) = open_paths()? else {
                return Ok(false);
            };
            if open.iter().any(|open_path| open_path.starts_with(profile)) {
                return Ok(true);
            }
            // libproc reports resolved paths (/var is /private/var), so the missing path is
            // compared as typed and with its longest existing ancestor resolved.
            let resolved = resolve_existing_ancestor(path);
            anyhow::ensure!(
                open.iter().any(
                    |open_path| open_path.starts_with(path) || open_path.starts_with(&resolved)
                ),
                ProfileUnplaced
            );
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}
/// `path` with its longest existing ancestor canonicalised and the missing rest appended.
#[cfg(target_os = "macos")]
fn resolve_existing_ancestor(path: &Path) -> PathBuf {
    let mut missing = vec![];
    let mut base = path;
    loop {
        if let Ok(mut resolved) = fs::canonicalize(base) {
            resolved.extend(missing.iter().rev());
            return resolved;
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                base = parent;
            }
            _ => return path.to_owned(),
        }
    }
}
/// macOS process records from libproc and `kern.procargs2`. A process that exits during a read
/// gives `None`.
#[cfg(target_os = "macos")]
mod macos_process {
    use anyhow::{Context, Result};
    use std::path::PathBuf;

    fn gone(error: &std::io::Error) -> bool {
        error.raw_os_error() == Some(libc::ESRCH)
    }
    pub(super) fn all() -> Result<Vec<u32>> {
        // SAFETY: a null buffer asks only for the size the list needs.
        let needed = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        anyhow::ensure!(needed > 0, "Native process list is unavailable");
        // Room for processes started between the two calls.
        let mut pids = vec![0 as libc::pid_t; needed as usize + 64];
        let bytes = libc::c_int::try_from(std::mem::size_of_val(pids.as_slice()))?;
        // SAFETY: the buffer holds `bytes` bytes of pid_t values.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        anyhow::ensure!(count > 0, "Native process list is unavailable");
        // A full buffer may have left processes out, so occupancy would be unknown.
        anyhow::ensure!(
            (count as usize) < pids.len(),
            "Native process list changed while it was read"
        );
        pids.truncate(count as usize);
        Ok(pids
            .into_iter()
            .filter_map(|pid| u32::try_from(pid).ok().filter(|pid| *pid != 0))
            .collect())
    }
    pub(super) fn executable(pid: u32) -> Result<Option<PathBuf>> {
        use std::os::unix::ffi::OsStringExt;
        let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the buffer holds PROC_PIDPATHINFO_MAXSIZE bytes.
        let length = unsafe {
            libc::proc_pidpath(
                libc::c_int::try_from(pid)?,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
            )
        };
        if length <= 0 {
            let error = std::io::Error::last_os_error();
            return if gone(&error) {
                Ok(None)
            } else {
                Err(error.into())
            };
        }
        buffer.truncate(length as usize);
        Ok(Some(PathBuf::from(std::ffi::OsString::from_vec(buffer))))
    }
    /// The kernel's short process name, readable for another account's process.
    pub(super) fn name(pid: u32) -> Result<Option<String>> {
        // SAFETY: proc_bsdshortinfo is plain old data, and the kernel writes at most `size` bytes.
        let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
        let read = unsafe {
            libc::proc_pidinfo(
                libc::c_int::try_from(pid)?,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if read <= 0 {
            let error = std::io::Error::last_os_error();
            return if gone(&error) {
                Ok(None)
            } else {
                Err(error).context("Native process name is unavailable")
            };
        }
        let name: Vec<u8> = info
            .pbsi_comm
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| *byte as u8)
            .collect();
        Ok(Some(String::from_utf8_lossy(&name).into_owned()))
    }
    /// The process's argv, without the executable path `kern.procargs2` puts first.
    pub(super) fn arguments(pid: u32) -> Result<Option<Vec<Vec<u8>>>> {
        let mut mib = [
            libc::CTL_KERN,
            libc::KERN_PROCARGS2,
            libc::c_int::try_from(pid)?,
        ];
        let mut size: libc::size_t = 0;
        // SAFETY: a null buffer asks only for the size.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            let error = std::io::Error::last_os_error();
            // The kernel answers EINVAL for a process that has exited.
            return if gone(&error) || error.raw_os_error() == Some(libc::EINVAL) {
                Ok(None)
            } else {
                Err(error.into())
            };
        }
        let mut raw = vec![0u8; size];
        // SAFETY: the buffer holds `size` bytes, and the kernel updates `size` to what it wrote.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                raw.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            let error = std::io::Error::last_os_error();
            return if gone(&error) || error.raw_os_error() == Some(libc::EINVAL) {
                Ok(None)
            } else {
                Err(error.into())
            };
        }
        raw.truncate(size);
        Ok(Some(super::procargs(&raw)?))
    }
    /// The current paths of the files the process holds open; descriptors closed during the
    /// read are skipped.
    pub(super) fn open_paths(pid: u32) -> Result<Option<Vec<PathBuf>>> {
        use std::os::unix::ffi::OsStrExt;
        // sys/proc_info.h `proc_fileinfo` and `vnode_fdinfowithpath`, which libc lacks.
        #[repr(C)]
        struct VnodeWithPath {
            // proc_fileinfo: 2 u32 flags, an i64 offset, an i32 type and u32 guard flags.
            _file: [u64; 3],
            vnode: libc::vnode_info_path,
        }
        const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
        let pid = libc::c_int::try_from(pid)?;
        let failed = |error: std::io::Error| -> Result<Option<Vec<PathBuf>>> {
            if gone(&error) {
                Ok(None)
            } else {
                Err(error).context("Native open files are unavailable")
            }
        };
        // SAFETY: a null buffer asks only for the size.
        let needed =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return failed(std::io::Error::last_os_error());
        }
        let entry = std::mem::size_of::<libc::proc_fdinfo>();
        // Room for descriptors opened between the two calls.
        // SAFETY: proc_fdinfo is plain old data.
        let mut descriptors =
            vec![unsafe { std::mem::zeroed::<libc::proc_fdinfo>() }; needed as usize / entry + 64];
        let bytes = libc::c_int::try_from(std::mem::size_of_val(descriptors.as_slice()))?;
        // SAFETY: the buffer holds `bytes` bytes of proc_fdinfo records.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                descriptors.as_mut_ptr().cast(),
                bytes,
            )
        };
        if read <= 0 {
            return failed(std::io::Error::last_os_error());
        }
        // A full buffer may have left descriptors out.
        anyhow::ensure!(
            (read as usize) < std::mem::size_of_val(descriptors.as_slice()),
            "Native open files changed while they were read"
        );
        descriptors.truncate(read as usize / entry);
        let size = libc::c_int::try_from(std::mem::size_of::<VnodeWithPath>())?;
        let mut paths = vec![];
        for descriptor in descriptors
            .iter()
            .filter(|descriptor| descriptor.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
        {
            // SAFETY: VnodeWithPath is plain old data.
            let mut info: VnodeWithPath = unsafe { std::mem::zeroed() };
            // SAFETY: the buffer holds `size` bytes, and the kernel writes at most that.
            let read = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    descriptor.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    (&raw mut info).cast(),
                    size,
                )
            };
            if read <= 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EBADF) {
                    continue;
                }
                return failed(error);
            }
            anyhow::ensure!(read == size, "Native open-file record is malformed");
            let stat = &info.vnode.vip_vi.vi_stat;
            // An unlinked file has no path to place it by.
            if stat.vst_nlink == 0 {
                continue;
            }
            let path: Vec<u8> = info
                .vnode
                .vip_path
                .as_flattened()
                .iter()
                .take_while(|byte| **byte != 0)
                .map(|byte| *byte as u8)
                .collect();
            let path = PathBuf::from(std::ffi::OsStr::from_bytes(&path));
            // The kernel returns a partial path, without an error, when the whole one does not fit.
            paths.push(
                super::held_file_path(&path, stat.vst_dev, stat.vst_ino)
                    .ok_or(super::ProfileUnplaced)?,
            );
        }
        Ok(Some(paths))
    }
}
/// The canonical path of a file a process holds open, given the path the kernel reported for it
/// and the file's device and inode, or `None` when that path no longer leads to the same file.
/// A partial path can lead back to the file through a symlink, so only its canonical form counts,
/// and a hard-linked file has other names it may be held under, so none of them does.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn held_file_path(reported: &Path, device: u32, inode: u64) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let real = fs::canonicalize(reported) // NOSONAR: brief local file access
        .ok()
        .filter(|_| reported.is_absolute())?;
    let found = fs::metadata(&real).ok()?;
    (found.dev() as u32 == device && found.ino() == inode && (found.is_dir() || found.nlink() == 1))
        .then_some(real)
}
/// Parses `kern.procargs2`: argc as a native int, the executable path, NUL padding, then argc
/// NUL-terminated arguments. Environment strings follow and are never read.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn procargs(raw: &[u8]) -> Result<Vec<Vec<u8>>> {
    let (count, rest) = raw
        .split_first_chunk::<4>()
        .context("Malformed native argument record")?;
    let count =
        usize::try_from(i32::from_ne_bytes(*count)).context("Malformed native argument record")?;
    // Each argument takes at least its terminating NUL.
    anyhow::ensure!(count <= rest.len(), "Malformed native argument record");
    let path_end = rest
        .iter()
        .position(|byte| *byte == 0)
        .context("Malformed native argument record")?;
    let mut rest = &rest[path_end..];
    while let [0, tail @ ..] = rest {
        rest = tail;
    }
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        let end = rest
            .iter()
            .position(|byte| *byte == 0)
            .context("Truncated native argument record")?;
        args.push(rest[..end].to_vec());
        rest = &rest[end + 1..];
    }
    Ok(args)
}
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn profile_processes(_profile: &Path) -> Result<Vec<u32>> {
    bail!(
        "Native Chrome profile occupancy enumeration is unqualified on this platform; launch remains gated"
    )
}

/// Reference shouldPreferSystemTmpDir: on Linux a temp base inside a home dot-directory
/// (such as a snap's ~/.cache tmp) gives way to /tmp.
fn prefer_system_tmp(linux: bool, tmp: &Path, home: &Path) -> bool {
    linux
        && !home.as_os_str().is_empty()
        && tmp.strip_prefix(home).is_ok_and(|relative| {
            relative
                .components()
                .next()
                .is_some_and(|first| first.as_os_str().to_string_lossy().starts_with('.'))
        })
}
fn log_end_child_failure(result: Result<()>) {
    if let Err(error) = result {
        eprintln!("Failed fresh Chrome launch did not exit; profile retained: {error}");
    }
}
async fn cleanup_fresh_on_open_error(fresh: Option<TemporaryProfile>) {
    if let Some(mut fresh) = fresh {
        let _ = tokio::task::spawn_blocking(move || fresh.cleanup()).await;
    }
}
fn record_requires_attach(liveness: Liveness) -> Result<bool> {
    match liveness {
        Liveness::Alive => Ok(true),
        Liveness::Unknown => bail!(ChromeIdentityRefusal(
            "Chrome native process identity is unknown; preserving profile"
        )),
        // The stale record alone cannot rule out a separately launched profile owner.
        Liveness::Dead => Ok(false),
    }
}
fn maybe_prepare_hidden_launch(
    is_macos: bool,
    hide_window: bool,
    headless: bool,
    profile: &ProfileRegistry,
) -> Result<()> {
    if is_macos && hide_window && !headless {
        crate::browser_window::prepare_hidden_launch(profile)?;
    }
    Ok(())
}
fn log_clear_idle_owner(result: Result<()>) {
    if let Err(error) = result {
        eprintln!("Earlier persistent idle owner hint was not cleared: {error:#}");
    }
}
fn settle_idle_startup_observation(
    result: Result<idle_retirement::IdleStartup>,
    startup_url: &str,
) -> idle_retirement::IdleStartup {
    match result {
        Ok(startup) => startup,
        Err(error) => {
            eprintln!("Persistent startup observation remains pending: {error:#}");
            idle_retirement::IdleStartup::pending(startup_url)
        }
    }
}
fn require_unchanged_attached_browser(owners: &[u32], pid: u32, liveness: Liveness) -> Result<()> {
    anyhow::ensure!(
        owners == [pid] && liveness == Liveness::Alive,
        ChromeIdentityRefusal("The profile's browser changed during attachment")
    );
    Ok(())
}
fn executable_matches_running(pid: u32, executable: Option<&Path>) -> Result<bool> {
    if let Some(executable) = executable {
        let actual = native_executable(pid)?;
        let running = NativeEntry::open(&actual, false)?.identity;
        let expected = fs::canonicalize(executable)?; // NOSONAR: brief local file access
        if running != NativeEntry::open(&expected, false)?.identity {
            return Ok(false);
        }
    }
    Ok(true)
}
async fn wait_fresh_descendants(
    deadline: std::time::Instant,
    mut done: impl FnMut() -> bool,
) -> Result<()> {
    while !done() {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "Fresh Chrome descendants remain alive or occupancy is unknown; profile retained"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Ok(())
}
fn merge_fresh_cleanup(result: Result<()>, release: Result<()>) -> Result<()> {
    match (result, release) {
        (Err(cleanup), Err(release)) => Err(cleanup.context(format!(
            "Fresh Chrome startup exclusion release also failed: {release:#}"
        ))),
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}
fn wait_disposable_exit_sync(deadline: std::time::Instant, mut gone: impl FnMut() -> bool) -> bool {
    while !gone() {
        if std::time::Instant::now() >= deadline {
            eprintln!("Chrome did not exit; profile retained");
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}
fn remove_disposable_profile(
    profile: &crate::browser_profile_copy::ProfilePins,
    deadline: std::time::Instant,
) {
    if let Err(error) = profile.remove(deadline) {
        eprintln!("Chrome profile retained: {error:#}");
    }
}
fn should_continue_reap(status: std::io::Result<Option<std::process::ExitStatus>>) -> bool {
    match status {
        Ok(Some(_)) => false,
        Ok(None) => true,
        Err(error) => {
            eprintln!("Persistent Chrome child reap failed: {error}");
            false
        }
    }
}
fn push_visibility_flags(
    flags: &mut Vec<String>,
    headless: bool,
    hide_window: bool,
    is_macos: bool,
) {
    if headless {
        flags.push("--headless=new".into());
    } else if hide_window && is_macos {
        flags.push("--window-position=-32000,-32000".into());
    }
}
#[cfg(target_os = "linux")]
fn path_disappeared(path: &Path) -> std::io::Result<bool> {
    path.try_exists().map(|exists| !exists)
}
#[cfg(target_os = "linux")]
fn read_proc_cmdline(dir: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(dir.join("cmdline")) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !dir.try_exists()? => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    /// Serves `/json/version` on `port` once `marker` exists, as a launched browser would.
    async fn devtools_after(marker: PathBuf, port: u16) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = socket.read(&mut request).await;
            let body = format!(
                r#"{{"webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/PUBLIC-launched"}}"#
            );
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    }
    #[tokio::test]
    async fn an_unreachable_loopback_endpoint_starts_the_configured_launcher_once() {
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join("launched");
        #[cfg(windows)]
        let (launcher, script) = (
            home.path().join("launch.cmd"),
            format!("@echo off\r\necho launched>>\"{}\"\r\n", marker.display()),
        );
        #[cfg(unix)]
        let (launcher, script) = (
            home.path().join("launch.sh"),
            format!("#!/bin/sh\necho launched >> '{}'\n", marker.display()),
        );
        fs::write(&launcher, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let config = serde_json::json!({"remoteChromeLauncher":launcher});
        let cancel = CancellationToken::new();
        let timeout = Duration::from_secs(10);
        let lock = home.path().join("startup.lock");
        let launch = |config: Value, host: &'static str, port: u16, deadline: Instant| {
            let cancel = cancel.clone();
            TEST_STARTUP_LOCK.scope(lock.clone(), async move {
                launch_remote(
                    &config,
                    host,
                    port,
                    anyhow::anyhow!("PUBLIC unreachable"),
                    deadline,
                    &cancel,
                )
                .await
            })
        };
        let soon = || Instant::now() + timeout;
        // Without a launcher, for a host that is not loopback, after the deadline, or for a
        // port another service answers, nothing starts.
        let kept = launch(serde_json::json!({}), "127.0.0.1", port, soon())
            .await
            .unwrap_err();
        assert_eq!(kept.to_string(), "PUBLIC unreachable");
        let refused = launch(config.clone(), "192.0.2.1", port, soon())
            .await
            .unwrap_err();
        assert!(format!("{refused:#}").contains("loopback"), "{refused:#}");
        let expired = launch(config.clone(), "127.0.0.1", port, Instant::now())
            .await
            .unwrap_err();
        assert!(format!("{expired:#}").contains("deadline"), "{expired:#}");
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = occupied.local_addr().unwrap().port();
        let foreign = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let (mut socket, _) = occupied.accept().await.unwrap();
                let _ = socket.read(&mut [0; 1024]).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
            }
        });
        let answered = launch(config.clone(), "127.0.0.1", other, soon())
            .await
            .unwrap_err();
        foreign.abort();
        assert!(
            format!("{answered:#}").contains("accepts connections"),
            "{answered:#}"
        );
        assert!(!marker.exists());
        let server = tokio::spawn(devtools_after(marker.clone(), port));
        let endpoint = launch(config.clone(), "127.0.0.1", port, soon())
            .await
            .unwrap();
        assert_eq!(
            endpoint.browser_ws_endpoint,
            format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-launched")
        );
        // An endpoint that is open by the time the lock is held is not launched again.
        launch(config, "127.0.0.1", port, soon()).await.unwrap();
        // A second launcher, had one started, has written its marker line by now.
        tokio::time::sleep(Duration::from_secs(2)).await;
        server.abort();
        assert_eq!(fs::read_to_string(&marker).unwrap().lines().count(), 1);
    }
    #[test]
    fn linux_dot_directory_temp_bases_prefer_the_system_tmp() {
        let home = Path::new("/home/public");
        assert!(prefer_system_tmp(true, &home.join(".cache/tmp"), home));
        assert!(!prefer_system_tmp(false, &home.join(".cache/tmp"), home));
        assert!(!prefer_system_tmp(true, &home.join("tmp"), home));
        assert!(!prefer_system_tmp(true, home, home));
        assert!(!prefer_system_tmp(true, Path::new("/tmp"), home));
    }
    #[tokio::test]
    async fn copied_attempt_conversion_survives_cancellation_and_connection_drop() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        for stage in ["unused", "converted", "cancelled-during-inventory"] {
            let home = tempfile::tempdir().unwrap();
            let profile = TemporaryProfile::create(home.path()).unwrap();
            let path = profile.path().to_owned();
            let mut owned = DisposableLaunch::new(Some(profile));
            #[cfg(unix)]
            let mut command = {
                let mut command = Command::new("/bin/sleep");
                command.arg("30");
                command
            };
            #[cfg(windows)]
            let mut command = {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "browser_chrome::tests::copied_job_descendant_fixture",
                        "--ignored",
                    ])
                    .env("ALCUIN_PUBLIC_COPY_FIXTURE", &path)
                    .env("ALCUIN_PUBLIC_COPY_LEAF", "1");
                command
            };
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let identity = owned.spawn(&mut command).unwrap();
            let (client, _server) = tokio::io::duplex(4096);
            let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
            let mut connection = ChromeConnection {
                endpoint: AttachmentEndpoint {
                    host: "127.0.0.1".into(),
                    port: 1,
                    browser_ws_endpoint: "ws://127.0.0.1:1/devtools/browser/PUBLIC-copy".into(),
                },
                browser: Cdp::from_socket(socket, Duration::from_secs(1)),
                profile: None,
                child: owned.child.take(),
                identity: Some(identity.clone()),
                keep_browser: false,
                bootstrap_lock: None,
                bootstrap_admission: None,
                temporary_profile: owned.profile.take(),
                copied_group: owned.group.take(),
                #[cfg(windows)]
                copied_job: owned.job.take(),
                fresh: None,
                idle_startup: None,
                attachment: None,
            };
            if stage == "converted" {
                connection
                    .defer_copy_retirement(Duration::from_millis(20))
                    .await
                    .unwrap();
            } else if stage == "cancelled-during-inventory" {
                assert!(
                    tokio::time::timeout(
                        Duration::from_millis(5),
                        connection.defer_copy_retirement(Duration::from_secs(1))
                    )
                    .await
                    .is_err()
                );
            }
            if stage == "unused" {
                let _ = connection
                    .browser
                    .disconnect_and_wait(Duration::from_millis(50))
                    .await;
                drop(connection);
                assert_eq!(identity.liveness(), Liveness::Dead);
                assert!(!path.exists());
            } else {
                assert!(!connection.is_copied() && connection.is_fresh());
                assert!(connection.copied_group.is_none());
                #[cfg(windows)]
                assert!(connection.copied_job.is_none());
                assert!(!connection.dispose_copy().await.unwrap());
                // Retain the test's Child for bounded teardown after dropping the connection.
                // An armed Windows job would still kill it even with that handle retained.
                let mut child = connection.child.take().unwrap();
                let _ = connection
                    .browser
                    .disconnect_and_wait(Duration::from_millis(50))
                    .await;
                drop(connection);
                let retained = identity.liveness() == Liveness::Alive && path.exists();
                end_child(&mut child, Duration::from_secs(5)).unwrap();
                assert!(retained, "{stage} disposed a recoverable copied attempt");
            }
        }
    }
    #[tokio::test(flavor = "current_thread")]
    async fn startup_contenders_leave_the_runtime_free_and_cancel_without_admission() {
        let cancel = CancellationToken::new();
        let held = startup_admission(Duration::from_secs(3), &cancel)
            .await
            .unwrap();
        let mut contenders = vec![];
        for _ in 0..4 {
            contenders.push(tokio::spawn(async {
                let admitted =
                    startup_admission(Duration::from_secs(3), &CancellationToken::new()).await?;
                admitted.release()
            }));
        }
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "Startup wait blocked the current-thread runtime"
        );
        assert!(contenders.iter().all(|task| !task.is_finished()));
        held.release().unwrap();
        for task in contenders {
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        let held = startup_admission(Duration::from_secs(3), &cancel)
            .await
            .unwrap();
        let waiting_cancel = CancellationToken::new();
        let token = waiting_cancel.clone();
        let waiter =
            tokio::spawn(async move { startup_admission(Duration::from_secs(3), &token).await });
        tokio::time::sleep(Duration::from_millis(25)).await;
        waiting_cancel.cancel();
        let error = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .unwrap()
            .unwrap()
            .err()
            .expect("Cancelled contender acquired startup authority");
        assert!(error.to_string().contains("cancelled"));
        held.release().unwrap();
    }
    #[test]
    fn owned_launch_refuses_wsl_like_the_reference_detection() {
        use std::ffi::OsStr;
        for (distro, release) in [
            (Some(OsStr::new("Ubuntu")), "6.6.0-generic"),
            (None, "5.15.167.4-microsoft-standard-WSL2"),
            (Some(OsStr::new("")), "4.4.0-19041-Microsoft"),
        ] {
            let error = refuse_wsl(distro, release).unwrap_err().to_string();
            assert_eq!(
                error,
                "Launching Chrome under WSL: this build does not support it. Run Alcuin on the Windows host instead."
            );
        }
        refuse_wsl(None, "6.6.0-generic").unwrap();
        refuse_wsl(Some(OsStr::new("")), "6.6.0-generic").unwrap();
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn copied_profile_cleanup_waits_for_descendants_that_can_recreate_the_directory() {
        use std::os::unix::process::CommandExt;
        let home = tempfile::tempdir().unwrap();
        let mut profile = TemporaryProfile::create(home.path()).unwrap();
        let path = profile.path().to_owned();
        let mut command = Command::new("/bin/sh");
        command.env_clear().args(["-c", "(: > \"$1/PUBLIC-descendant-started\"; /bin/sleep 0.2; /bin/mkdir -p -- \"$1\"; : > \"$1/PUBLIC-late\") & exit 0", "PUBLIC-copy-child"]).arg(&path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // Its own process group, as a launched browser's, without a pre-exec hook whose
        // coverage counters the exec discards.
        command.process_group(0);
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !path.join("PUBLIC-descendant-started").exists()
            || child.try_wait().unwrap().is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "Synthetic descendant did not reach its late-write boundary"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        profile.launched();
        let mut owned = DisposableLaunch {
            child: Some(child),
            profile: Some(profile),
            group: Some(pid),
            attempted: false,
            kill_on_failure: false,
        };
        owned.cleanup().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !path.exists(),
            "A surviving copied-browser descendant recreated the deleted profile"
        );
        assert!(copied_group_absent(Some(pid)).unwrap());
        println!("PUBLIC copy descendant group={pid} absent");
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "Bounded synthetic child fixture invoked by copied_job_tracks_children_without_profile_arguments"]
    #[allow(clippy::zombie_processes)] // The owned Windows job, tested by its parent, reaps this intentional descendant.
    fn copied_job_descendant_fixture() {
        let Some(path) = std::env::var_os("ALCUIN_PUBLIC_COPY_FIXTURE") else {
            return;
        };
        let path = PathBuf::from(path);
        if std::env::var_os("ALCUIN_PUBLIC_COPY_LEAF").is_some() {
            fs::write(path.join("PUBLIC-leaf-ready"), b"PUBLIC ready").unwrap();
            std::thread::sleep(Duration::from_secs(8));
            return;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "browser_chrome::tests::copied_job_descendant_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("ALCUIN_PUBLIC_COPY_FIXTURE", &path)
            .env("ALCUIN_PUBLIC_COPY_LEAF", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !path.join("PUBLIC-leaf-ready").exists() {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("Synthetic copied-browser child failed to start");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::write(path.join("PUBLIC-leaf-pid"), child.id().to_string()).unwrap();
        // This fixture deliberately exits before its child, which has no profile argument.
    }
    #[cfg(windows)]
    #[test]
    fn copied_job_tracks_children_without_profile_arguments() {
        let home = tempfile::tempdir().unwrap();
        let profile = TemporaryProfile::create(home.path()).unwrap();
        let path = profile.path().to_owned();
        let mut owned = DisposableLaunch::new(Some(profile));
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "browser_chrome::tests::copied_job_descendant_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("ALCUIN_PUBLIC_COPY_FIXTURE", &path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let parent = owned.spawn(&mut command).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while owned.child.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "Synthetic parent failed to exit"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let leaf = fs::read_to_string(path.join("PUBLIC-leaf-pid"))
            .unwrap()
            .parse::<u32>()
            .unwrap();
        assert!(!owned.job.as_ref().unwrap().is_empty().unwrap());
        // Sources may have reaped the root already; job ownership must remain independent.
        owned.child = None;
        owned.cleanup().unwrap();
        assert!(owned.job.as_ref().unwrap().is_empty().unwrap());
        assert!(!path.exists());
        assert!(ProcessIdentity::read(leaf).unwrap().is_none());
        println!(
            "PUBLIC copied Windows parent={} leaf={leaf} absent",
            parent.pid
        );
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "Uses only disposable synthetic profiles and installed Linux Chromium"]
    async fn copied_profile_reuses_synthetic_cookies_and_removes_only_its_owned_copy() {
        use crate::browser_target::TargetAcquisition;
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::Builder::new()
            .prefix("PUBLIC-copy-native-")
            .tempdir()
            .unwrap();
        let executable = home.path().join("chrome");
        fs::write(&executable,"#!/bin/sh\nexec /usr/lib/chromium/chromium '--host-resolver-rules=MAP * ~NOTFOUND' --password-store=basic --disable-component-update --renderer-process-limit=2 \"$@\"\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let copies = home.path().join("PUBLIC-copies");
        fs::create_dir(&copies).unwrap();
        let env = Environment::from([
            ("HOME".into(), home.path().to_string_lossy().into_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("TMPDIR".into(), copies.to_string_lossy().into_owned()),
        ]);
        let cancel = CancellationToken::new();
        let timeout = Duration::from_secs(10);
        let source_temp = TemporaryProfile::create(&home.path().join("PUBLIC-source")).unwrap();
        let source_path = source_temp.path().to_owned();
        let source_profile = ProfileRegistry::open(&source_path).unwrap();
        let mut source = ChromeConnection::launch(
            source_profile.clone(),
            ChromeLaunch {
                executable: executable.clone(),
                cwd: home.path().into(),
                environment: env.clone(),
                debug_port: None,
                timeout,
                keep_browser: false,
                headless: true,
                hide_window: false,
                keep_window_behind: false,
                borrow_profile_owner: false,
            },
            "about:blank",
            true,
            false,
            Some(CopiedLaunch {
                profile: source_temp,
                directory: "Default".into(),
            }),
            false,
            &cancel,
        )
        .await
        .unwrap();
        let source_identity = source.identity.clone().unwrap();
        println!("PUBLIC copy source pid={}", source_identity.pid);
        let source_lease = Arc::new(
            source_profile
                .acquire("PUBLIC-copy-source", timeout, &cancel)
                .await
                .unwrap(),
        );
        let source_target = TargetAcquisition::default()
            .acquire(source.browser.clone(), source_lease, &cancel, timeout)
            .await
            .unwrap();
        let stored = source_target.page().call("Network.setCookie",serde_json::json!({"name":"PUBLIC-copy-cookie","value":"PUBLIC-copy-cookie-value","url":"https://chatgpt.com/","httpOnly":true,"secure":true,"expires":2000000000}),timeout,&cancel).await.unwrap();
        assert_eq!(stored["success"], true);
        // SetCookie acknowledges the in-memory store; its SQLite commit is delayed.
        // Observe this unique public fixture row on disk before interrupting Chrome.
        let durable = Instant::now() + Duration::from_secs(40);
        loop {
            let persisted = [
                "Default/Cookies",
                "Default/Cookies-wal",
                "Default/Network/Cookies",
                "Default/Network/Cookies-wal",
            ]
            .into_iter()
            .any(|name| {
                fs::read(source_path.join(name)).is_ok_and(|bytes| {
                    bytes
                        .windows(b"PUBLIC-copy-cookie".len())
                        .any(|part| part == b"PUBLIC-copy-cookie")
                })
            });
            if persisted {
                break;
            }
            assert!(
                Instant::now() < durable,
                "Synthetic cookie was never committed to disk"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Stop and reap the owned source before copying its synthetic database.
        // SAFETY: the test retains this exact unreaped child; its PID cannot be reused.
        assert_eq!(
            unsafe { libc::kill(source_identity.pid as i32, libc::SIGTERM) },
            0
        );
        let stopped = Instant::now() + Duration::from_secs(5);
        while source.child.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < stopped,
                "Synthetic source Chrome did not stop gracefully"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        source.child.take().unwrap().wait().unwrap();
        // Each pass sleeps before it checks, so every line runs however soon the descendants
        // exit and the coverage figure does not depend on timing.
        let mut absent = false;
        while !absent {
            tokio::time::sleep(Duration::from_millis(25)).await;
            absent = copied_group_absent(Some(source_identity.pid)).unwrap();
            assert!(
                absent || Instant::now() < stopped,
                "Synthetic source Chrome descendants remain alive"
            );
        }
        let _ = source
            .browser
            .disconnect_and_wait(Duration::from_secs(1))
            .await;
        assert_eq!(source_identity.liveness(), Liveness::Dead);
        let database = ["Default/Cookies", "Default/Network/Cookies"]
            .into_iter()
            .map(|name| source_path.join(name))
            .find(|path| path.exists())
            .unwrap();
        let original = fs::read(&database).unwrap();
        let config = serde_json::json!({"manualLogin":false,"copyProfileSource":source_path,"chromeProfile":"Default","chromePath":executable,"headless":true,"cookieSync":false});
        for abandoned in [false, true] {
            let configured =
                ChromeConnection::configured(&config, &env, home.path(), timeout, &cancel)
                    .await
                    .unwrap();
            let copy_path = configured.profile.path().to_owned();
            assert!(copy_path.starts_with(&copies));
            let mut connection = configured.connection;
            let identity = connection.identity.clone().unwrap();
            println!(
                "PUBLIC copy owned pid={} abandoned={abandoned}",
                identity.pid
            );
            let lease = Arc::new(
                configured
                    .profile
                    .acquire("PUBLIC-copy-consumer", timeout, &cancel)
                    .await
                    .unwrap(),
            );
            let target = TargetAcquisition::default()
                .acquire(connection.browser.clone(), lease, &cancel, timeout)
                .await
                .unwrap();
            let cookies = target
                .page()
                .call(
                    "Network.getCookies",
                    serde_json::json!({"urls":["https://chatgpt.com/"]}),
                    timeout,
                    &cancel,
                )
                .await
                .unwrap();
            assert!(
                cookies["cookies"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|cookie| cookie["name"] == "PUBLIC-copy-cookie"
                        && cookie["value"] == "PUBLIC-copy-cookie-value")
            );
            if abandoned {
                drop(connection);
            } else {
                connection
                    .browser
                    .disconnect_and_wait(Duration::from_secs(1))
                    .await
                    .unwrap();
                assert!(connection.dispose_copy().await.unwrap());
            }
            assert!(!copy_path.exists());
            assert_eq!(identity.liveness(), Liveness::Dead);
            assert_eq!(fs::read(&database).unwrap(), original);
        }
        let bad_directory = home.path().join("PUBLIC-bad-launch");
        fs::create_dir(&bad_directory).unwrap();
        let bad = bad_directory.join("chrome");
        fs::write(&bad, "#!/bin/sh\nexit 77\n").unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o700)).unwrap();
        let mut failed = config.clone();
        failed["chromePath"] = serde_json::json!(bad);
        assert!(
            ChromeConnection::configured(&failed, &env, home.path(), timeout, &cancel)
                .await
                .is_err()
        );
        let remaining = fs::read_dir(&copies)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert!(
            remaining.is_empty(),
            "Disposable copy entries retained: {remaining:?}"
        );
        assert_eq!(fs::read(&database).unwrap(), original);
        source.dispose_copy().await.unwrap();
        assert!(!source_path.exists());
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "Uses only a disposable synthetic profile and installed Linux Chromium"]
    async fn explicit_cookie_bootstrap_holds_the_original_launch_lock_until_seeding() {
        verify_cookie_bootstrap_profile(false).await;
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "Uses only disposable home cookie files and installed Linux Chromium"]
    async fn home_cookie_bootstrap_holds_the_original_launch_lock_until_seeding() {
        verify_cookie_bootstrap_profile(true).await;
    }
    #[cfg(target_os = "linux")]
    async fn verify_cookie_bootstrap_profile(from_home: bool) {
        use crate::browser_target::TargetAcquisition;
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::Builder::new()
            .prefix("PUBLIC-cookie-native-")
            .tempdir()
            .unwrap();
        let executable = home.path().join("chrome");
        fs::write(&executable,"#!/bin/sh\nexec /usr/lib/chromium/chromium '--host-resolver-rules=MAP * ~NOTFOUND' --disable-component-update --renderer-process-limit=2 \"$@\"\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let mut env = Environment::from([
            ("HOME".into(), home.path().to_string_lossy().into_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]);
        let mut config = serde_json::json!({"manualLogin":true,"manualLoginProfileDir":home.path().join("PUBLIC-profile"),"chromePath":executable,"headless":true});
        let raw = r#"[{"name":"PUBLIC-cookie","value":"PUBLIC-cookie-value","domain":".chatgpt.com","httpOnly":true}]"#;
        let input = if from_home {
            let oracle = home.path().join("PUBLIC-oracle");
            fs::create_dir(&oracle).unwrap();
            fs::write(oracle.join("cookies.json"), raw).unwrap();
            env.insert(
                "ORACLE_HOME_DIR".into(),
                oracle.to_string_lossy().into_owned(),
            );
            serde_json::json!({})
        } else {
            serde_json::json!({"browserInlineCookies":raw})
        };
        let batch = crate::browser_auth::prepare_config(&input, &mut config, &env, home.path())
            .unwrap()
            .unwrap();
        assert_eq!(
            batch.requirement()["source"],
            if from_home {
                "home:cookies.json"
            } else {
                "inline-arg"
            }
        );
        let cancel = CancellationToken::new();
        let timeout = Duration::from_secs(10);
        let configured = ChromeConnection::configured(&config, &env, home.path(), timeout, &cancel)
            .await
            .unwrap();
        let mut connection = configured.connection;
        let identity = connection.identity.clone().unwrap();
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            anyhow::ensure!(
                connection.owns_process(),
                "Synthetic launch did not own its child"
            );
            let lock = connection
                .take_bootstrap_lock()
                .context("Bootstrap launch did not retain its original lock")?;
            let startup = connection
                .take_bootstrap_admission()
                .context("Bootstrap launch did not retain startup admission")?;
            anyhow::ensure!(
                DirectoryLock::acquire(
                    &configured
                        .profile
                        .path()
                        .join("oracle-browser-bringup.lock"),
                    Duration::from_millis(20)
                )
                .is_err(),
                "Competing controller entered during bootstrap"
            );
            anyhow::ensure!(
                connection
                    .endpoint
                    .connect(Duration::from_millis(20), &cancel)
                    .await
                    .is_err(),
                "Borrowed endpoint bypassed bootstrap using a different profile registry"
            );
            let lease = Arc::new(
                configured
                    .profile
                    .acquire_with_limit("PUBLIC-cookie-native", 2, timeout, &cancel)
                    .await?,
            );
            let acquisition = TargetAcquisition::default();
            let mut target = acquisition
                .acquire(connection.browser.clone(), lease, &cancel, timeout)
                .await?;
            anyhow::ensure!(
                target
                    .page()
                    .evaluate("location.href", timeout, &cancel)
                    .await?
                    == "about:blank",
                "Cookie target navigated before bootstrap"
            );
            anyhow::ensure!(
                batch
                    .apply(target.page(), "https://chatgpt.com/", timeout, &cancel)
                    .await?
                    == 1,
                "Native cookie was not applied"
            );
            let cookies = target
                .page()
                .call(
                    "Network.getCookies",
                    serde_json::json!({"urls":["https://chatgpt.com/"]}),
                    timeout,
                    &cancel,
                )
                .await?;
            anyhow::ensure!(
                cookies["cookies"]
                    .as_array()
                    .is_some_and(|cookies| cookies
                        .iter()
                        .any(|cookie| cookie["name"] == "PUBLIC-cookie"
                            && cookie["value"] == "PUBLIC-cookie-value"
                            && cookie["httpOnly"] == true)),
                "Native Chromium did not store the exact synthetic cookie"
            );
            anyhow::ensure!(
                target
                    .page()
                    .evaluate("location.href", timeout, &cancel)
                    .await?
                    == "about:blank",
                "Cookie bootstrap navigated the blank target"
            );
            target
                .page()
                .evaluate(
                    "document.body.textContent='PUBLIC retained blank'",
                    timeout,
                    &cancel,
                )
                .await?;
            anyhow::ensure!(
                target.retire_unclaimed_blank(timeout).await.is_err(),
                "Changed blank target was retired"
            );
            target.require(timeout, &cancel).await?;
            target.lease().require()?;
            target
                .page()
                .evaluate("document.body.textContent=''", timeout, &cancel)
                .await?;
            target.retire_unclaimed_blank(timeout).await?;
            lock.release()?;
            startup.release()?;
            let reused =
                ChromeConnection::configured(&config, &env, home.path(), timeout, &cancel).await;
            anyhow::ensure!(reused.is_err(), "Cookie bootstrap reused a live profile");
            Ok::<_, anyhow::Error>(())
        })
        .await;
        connection
            .browser
            .disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        if let Some(mut child) = connection.child.take() {
            // SAFETY: this unreaped fixture-owned child reserves the isolated process-group ID.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            child.wait().unwrap();
        }
        assert_eq!(identity.liveness(), Liveness::Dead);
        eprintln!("PUBLIC-cookie-owned-Chromium-{}=dead", identity.pid);
        result.unwrap().unwrap();
    }
    #[cfg(any(target_os = "linux", windows))]
    #[tokio::test]
    #[ignore = "Uses only disposable synthetic profiles and installed Chrome or Linux Chromium"]
    async fn fresh_ordinary_profile_is_seeded_privately_and_disposed_only_when_untouched() {
        use futures_util::FutureExt;
        let home = tempfile::Builder::new()
            .prefix("PUBLIC-fresh-native-")
            .tempdir()
            .unwrap();
        let (source, mut env) = crate::browser_cookie_loader::synthetic_source(home.path());
        #[cfg(windows)]
        let executable = {
            // The installed Chrome binary runs only against this disposable profile. Chrome
            // needs the real USERPROFILE to prove that profile is not its default directory.
            for key in [
                "SystemRoot",
                "PATH",
                "ProgramFiles",
                "ProgramFiles(x86)",
                "USERPROFILE",
            ] {
                if let Ok(value) = std::env::var(key) {
                    env.insert(key.into(), value);
                }
            }
            crate::browser_detect::chrome(&env).expect("installed Chrome")
        };
        #[cfg(target_os = "linux")]
        let executable = home.path().join("chrome");
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&executable,"#!/bin/sh\nexec /usr/lib/chromium/chromium '--host-resolver-rules=MAP * ~NOTFOUND' --password-store=basic --disable-component-update --renderer-process-limit=2 \"$@\"\n").unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            env.insert("HOME".into(), home.path().to_string_lossy().into_owned());
            env.insert("PATH".into(), "/usr/bin:/bin".into());
            env.insert(
                "DISPLAY".into(),
                std::env::var("DISPLAY").expect(
                    "Run the headed native disposal fixture under a disposable Xvfb display",
                ),
            );
        }
        let base = home.path().join("PUBLIC-snapshots");
        let cancel = CancellationToken::new();
        let timeout = Duration::from_secs(10);
        for case in [
            "clean",
            "queued-at-teardown",
            "keep",
            "foreign",
            "pre-prompt",
            "pre-prompt-marker",
            "late",
            "exit-retry",
            "partial-retry",
            "unreadable",
            "survivor",
            "headless",
            "missing-capability",
        ] {
            let config = serde_json::json!({"manualLogin":false,"cookieSync":true,"chromeCookiePath":source,"cookieNames":["PUBLIC-session"],"chromePath":executable,"headless":case=="headless","keepBrowser":case=="keep"});
            let batch = crate::browser_auth::read_ordinary_logged(
                &config,
                &env,
                home.path(),
                &cancel,
                &|_| {},
            )
            .await
            .unwrap();
            let mut attempts = 0;
            let configured = loop {
                match ChromeConnection::configured(&config, &env, home.path(), timeout, &cancel)
                    .await
                {
                    // The occupancy scan refuses while the previous case's renderers exit.
                    Err(error) if attempts < 10 && is_transient_occupancy_error(&error) => {
                        attempts += 1;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    result => break result.unwrap(),
                }
            };
            let mut connection = Some(configured.connection);
            let registry = configured.profile;
            let identity = connection.as_ref().unwrap().identity.clone().unwrap();
            let path = registry.path().to_owned();
            let disposal_store =
                crate::sessions::SessionStore::new(home.path().join("PUBLIC-disposal-state"));
            let mut queued_session = None;
            let run = async {
                queued_session = fresh_profile_case(
                    case,
                    connection.as_mut().unwrap(),
                    &registry,
                    &path,
                    &disposal_store,
                    &batch,
                    &home,
                    &base,
                    &cancel,
                    timeout,
                    &identity,
                )
                .await?;
                let Some(id) = queued_session.as_deref() else {
                    return Ok(());
                };
                let before = disposal_store.stored_for_update(id)?;
                let pending = || {
                    DEFERRED_FRESH
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .iter()
                        .any(|(session, _)| session == id)
                };
                defer_fresh(id, connection.take().unwrap());
                if case == "queued-at-teardown" {
                    anyhow::ensure!(
                        pending(),
                        "The fixture connection was not queued for teardown"
                    );
                    return Ok(());
                }
                crate::browser_runner::settle_deferred_fresh(
                    &disposal_store,
                    Some("PUBLIC-other-session"),
                )
                .await;
                let retained = pending()
                    && identity.liveness() == Liveness::Alive
                    && path.exists()
                    && disposal_store
                        .stored_for_update(id)
                        .is_ok_and(|current| current == before);
                crate::browser_runner::settle_deferred_fresh(&disposal_store, Some(id)).await;
                let saved = disposal_store.stored_for_update(id)?;
                anyhow::ensure!(
                    retained,
                    "An unrelated acknowledgement changed the pending disposal"
                );
                anyhow::ensure!(
                    !pending()
                        && identity.liveness() == Liveness::Dead
                        && !path.exists()
                        && saved["status"] == "completed"
                        && saved["browser"]["runtime"]["freshProfileDisposal"]["disposition"]
                            == "removed"
                        && saved["browser"]["capturedAnswer"]
                            == before["browser"]["capturedAnswer"]
                        && crate::browser_runner::captured(&disposal_store, id)?
                            == b"PUBLIC answer",
                    "Acknowledgement failed to dispose of its own profile and preserve the saved answer"
                );
                Ok(())
            };
            let result = tokio::time::timeout(
                Duration::from_secs(30),
                std::panic::AssertUnwindSafe(run).catch_unwind(),
            )
            .await
            .map(|caught| {
                caught.unwrap_or_else(|_| Err(anyhow::anyhow!("PUBLIC disposal fixture panicked")))
            });
            eprintln!(
                "PUBLIC-fresh-{case}-before-teardown native={:?} passed={}",
                identity.liveness(),
                result.as_ref().is_ok_and(|result| result.is_ok())
            );
            if let Some(id) = queued_session.as_deref() {
                let mut pending = DEFERRED_FRESH
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(index) = pending.iter().position(|(session, _)| session == id) {
                    connection = Some(pending.remove(index).1);
                }
            }
            let recovered = connection.is_some();
            if let Some(connection) = &connection {
                let _ = connection
                    .browser
                    .disconnect_and_wait(Duration::from_secs(1))
                    .await;
            }
            if identity.liveness() == Liveness::Alive {
                // SAFETY: the fixture launched this isolated process group with setsid.
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(identity.pid as i32), libc::SIGKILL);
                }
                #[cfg(windows)]
                let _ = std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &identity.pid.to_string()])
                    .output();
            }
            if let Some(mut child) = connection
                .as_mut()
                .and_then(|connection| connection.child.take())
            {
                let _ = child.wait();
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while identity.liveness() != Liveness::Dead && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(identity.liveness(), Liveness::Dead);
            eprintln!("PUBLIC-fresh-{case}-Chromium-{}=dead", identity.pid);
            result.unwrap().unwrap();
            if case == "queued-at-teardown" {
                assert!(
                    recovered,
                    "Teardown did not recover the queued fixture connection"
                );
            }
        }
    }
    /// One disposal case of a fresh ordinary profile: whether its disposal keeps, refuses or
    /// retires the profile and its process, as `case` names.
    #[cfg(any(target_os = "linux", windows))]
    #[allow(clippy::too_many_arguments)] // Each fixture handle the case reads stays explicit.
    async fn fresh_profile_case(
        case: &str,
        connection: &mut ChromeConnection,
        registry: &Arc<ProfileRegistry>,
        path: &Path,
        disposal_store: &crate::sessions::SessionStore,
        batch: &crate::browser_auth::CookieBootstrap,
        home: &tempfile::TempDir,
        base: &Path,
        cancel: &CancellationToken,
        timeout: Duration,
        identity: &ProcessIdentity,
    ) -> Result<Option<String>> {
        let deferred = matches!(case, "clean" | "queued-at-teardown");
        let disposal_id = if deferred
            || matches!(
                case,
                "late" | "exit-retry" | "partial-retry" | "headless" | "missing-capability"
            ) {
            Some(fresh_retirement::saved_disposal_fixture(
                connection,
                disposal_store,
            ))
        } else if case == "survivor" {
            let meta = disposal_store.create(serde_json::json!({"prompt":"PUBLIC source","model":"gpt-6-pro","engine":"browser"}),home.path(),None)?;
            Some(
                meta["id"]
                    .as_str()
                    .context("Missing live disposal fixture session")?
                    .to_owned(),
            )
        } else {
            None
        };
        anyhow::ensure!(
            connection.is_fresh() && connection.owns_process(),
            "Ordinary launch did not own a fresh profile"
        );
        anyhow::ensure!(
            path.starts_with(fs::canonicalize(base)?)
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("alcuin-browser-")),
            "Fresh profile is outside its private destination"
        );
        anyhow::ensure!(
            !home.path().join(".oracle").exists(),
            "Fresh run touched the persistent manual-login profile"
        );
        let lock = connection
            .take_bootstrap_lock()
            .context("Ordinary sync did not hold its bring-up lock until seeding")?;
        let startup = connection
            .take_bootstrap_admission()
            .context("Ordinary sync did not hold startup admission until seeding")?;
        let lease = Arc::new(
            registry
                .acquire_with_limit(
                    if case == "survivor" {
                        disposal_id.as_deref().unwrap()
                    } else {
                        "PUBLIC-fresh-native"
                    },
                    2,
                    timeout,
                    cancel,
                )
                .await?,
        );
        let mut target = crate::browser_target::TargetAcquisition::default()
            .acquire(connection.browser.clone(), lease, cancel, timeout)
            .await?;
        anyhow::ensure!(
            batch
                .apply(target.page(), "https://chatgpt.com/", timeout, cancel)
                .await?
                == 1,
            "Extracted cookie was not applied"
        );
        let cookies = target
            .page()
            .call(
                "Network.getCookies",
                serde_json::json!({"urls":["https://chatgpt.com/"]}),
                timeout,
                cancel,
            )
            .await?;
        anyhow::ensure!(
            cookies["cookies"].as_array().is_some_and(|cookies| cookies
                .iter()
                .any(|cookie| cookie["name"] == "PUBLIC-session"
                    && cookie["value"] == "PUBLIC-cookie-value")),
            "Fresh Chromium did not store the extracted synthetic cookie"
        );
        lock.release()?;
        startup.release()?;
        if case == "survivor" {
            fresh_retirement::retire_last_page_fixture(
                connection,
                disposal_store,
                disposal_id.as_deref().unwrap(),
                &target,
            )
            .await?;
        } else {
            target.retire_unclaimed_blank(timeout).await?;
        }
        drop(target);
        let rows = connection
            .browser
            .call("Target.getTargets", serde_json::json!({}), timeout, cancel)
            .await?;
        let startup = connection
            .fresh
            .as_ref()
            .map(|fresh| &fresh.startup_targets);
        eprintln!(
            "PUBLIC-fresh-{case}-targets={} startup={startup:?}",
            rows["targetInfos"],
        );
        let blocker = if matches!(case, "foreign" | "late") {
            Some(
                connection
                    .browser
                    .call(
                        "Target.createTarget",
                        serde_json::json!({"url":"about:blank"}),
                        timeout,
                        cancel,
                    )
                    .await?["targetId"]
                    .as_str()
                    .context("Fixture target is missing")?
                    .to_owned(),
            )
        } else {
            None
        };
        // Chrome may still be starting helpers, or the previous fixture's
        // processes may be exiting. Begin disposal from a complete scan. Each pass sleeps
        // before it scans, so every line runs however soon the inventory settles.
        let scan_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut scanned = false;
        while !scanned {
            tokio::time::sleep(Duration::from_millis(50)).await;
            scanned = profile_processes(path).is_ok_and(|pids| pids == [identity.pid]);
            anyhow::ensure!(
                scanned || std::time::Instant::now() < scan_deadline,
                "PUBLIC fixture process inventory never settled"
            );
        }
        let settled = if deferred {
            return Ok(disposal_id);
        } else if case == "pre-prompt-marker" {
            fresh_retirement::TEST_DISPOSAL_STOP
                .scope(
                    "after-pre-prompt-marker",
                    connection.settle_fresh(Duration::from_secs(5)),
                )
                .await
        } else if case == "unreadable" {
            anyhow::ensure!(
                crate::browser_runner::settle_completed_fresh(
                    disposal_store,
                    "PUBLIC-missing-record",
                    connection
                )
                .await
                    && identity.liveness() == Liveness::Alive
                    && path.join("oracle-chrome-native.json").exists(),
                "Unreadable completion evidence entered the old deletion path"
            );
            Ok(())
        } else if matches!(case, "exit-retry" | "partial-retry") {
            let id = disposal_id.as_deref().unwrap();
            let stage = if case == "exit-retry" {
                "after-browser-exit"
            } else {
                "after-launch-record-removal"
            };
            let routed = fresh_retirement::TEST_DISPOSAL_STOP
                .scope(
                    stage,
                    crate::browser_runner::settle_completed_fresh(disposal_store, id, connection),
                )
                .await;
            anyhow::ensure!(
                routed && identity.liveness() == Liveness::Dead && path.exists(),
                "Completed disposal did not reach its injected interruption"
            );
            let saved = disposal_store.stored_for_update(id)?;
            anyhow::ensure!(
                saved["status"] == "completed"
                    && saved["browser"]["runtime"]["freshProfileDisposal"]["disposition"]
                        == "retained"
                    && saved["browser"]["runtime"]["freshProfileDisposal"]["observedProcesses"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty()),
                "Interrupted disposal lost its completed answer or native exit evidence"
            );
            anyhow::ensure!(
                path.join("oracle-chrome-native.json").exists() == (case == "exit-retry")
                    && crate::browser_profile::fresh_disposal_marker(path)
                        .unwrap()
                        .exists()
                        == (case == "partial-retry"),
                "Injected interruption did not exercise its durable marker boundary"
            );
            // No DEFERRED_FRESH entry remains, as after a worker restart.
            crate::browser_runner::settle_deferred_fresh(disposal_store, Some(id)).await;
            let saved = disposal_store.stored_for_update(id)?;
            anyhow::ensure!(
                saved["browser"]["runtime"]["freshProfileDisposal"]["disposition"] == "removed"
                    && !path.exists()
                    && !crate::browser_profile::fresh_disposal_marker(path)
                        .unwrap()
                        .exists(),
                "Restarted deferred cleanup did not finish interrupted disposal"
            );
            Ok(())
        } else if let Some(id) = disposal_id.as_deref() {
            if case == "missing-capability" {
                disposal_store.update(id, |current| {
                    let mut browser = current["browser"].clone();
                    browser["runtime"]
                        .as_object_mut()
                        .unwrap()
                        .remove("freshProfileOwner");
                    Ok(Some(serde_json::json!({"browser":browser})))
                })?;
            }
            anyhow::ensure!(
                crate::browser_runner::settle_completed_fresh(disposal_store, id, connection).await,
                "Completed fresh launch bypassed durable disposal"
            );
            if case == "late" {
                Err(anyhow::anyhow!("PUBLIC retained target"))
            } else {
                Ok(())
            }
        } else {
            connection.settle_fresh(Duration::from_secs(5)).await
        };
        if case == "pre-prompt-marker" {
            anyhow::ensure!(
                settled.is_err()
                    && identity.liveness() == Liveness::Dead
                    && path.exists()
                    && crate::browser_profile::fresh_disposal_marker(path)
                        .unwrap()
                        .exists(),
                "Interrupted pre-prompt disposal did not retain its disk barrier after native exit"
            );
            anyhow::ensure!(
                registry
                    .acquire(
                        "PUBLIC-refused-after-disposal",
                        Duration::from_millis(200),
                        cancel
                    )
                    .await
                    .is_err(),
                "Interrupted disposal allowed a new profile admission"
            );
        } else if case == "late" {
            check_late_case(
                connection,
                registry,
                path,
                disposal_store,
                disposal_id.as_deref(),
                blocker.as_deref(),
                &settled,
                home,
                cancel,
                timeout,
                identity,
            )
            .await?;
        } else if case == "headless" {
            settled?;
            let saved = disposal_store.stored_for_update(disposal_id.as_deref().unwrap())?;
            let disposition = &saved["browser"]["runtime"]["freshProfileDisposal"]["disposition"];
            // Either Chrome exited and its profile was removed, or it lives on, retained.
            let liveness = identity.liveness();
            let alive = liveness == Liveness::Alive;
            let expected = if alive { "retained" } else { "removed" };
            anyhow::ensure!(
                liveness != Liveness::Unknown && path.exists() == alive && disposition == expected,
                "Headless natural exit was not observed or safely retained"
            );
            eprintln!("PUBLIC-headless-natural-exit-disposition={disposition}");
        } else if matches!(
            case,
            "exit-retry" | "partial-retry" | "survivor" | "pre-prompt"
        ) {
            settled?;
            anyhow::ensure!(
                identity.liveness() == Liveness::Dead && !path.exists(),
                "Untouched fresh Chrome or profile survived disposal"
            );
        } else {
            anyhow::ensure!(
                settled.is_err() == (case == "foreign")
                    && identity.liveness() == Liveness::Alive
                    && path.join("oracle-chrome-native.json").exists(),
                "Kept or foreign-tab fresh Chrome was not retained with its profile"
            );
        }
        Ok(None)
    }
    /// The late case: a retained tab keeps the browser through disposal and recovery, recovery
    /// refuses a changed saved owner, and once the tab is gone recovery reclaims the profile.
    #[cfg(any(target_os = "linux", windows))]
    #[allow(clippy::too_many_arguments)] // Each fixture handle the case reads stays explicit.
    async fn check_late_case(
        connection: &ChromeConnection,
        registry: &Arc<ProfileRegistry>,
        path: &Path,
        disposal_store: &crate::sessions::SessionStore,
        disposal_id: Option<&str>,
        blocker: Option<&str>,
        settled: &Result<()>,
        home: &tempfile::TempDir,
        cancel: &CancellationToken,
        timeout: Duration,
        identity: &ProcessIdentity,
    ) -> Result<()> {
        anyhow::ensure!(
            settled.is_err(),
            "First disposal must retain the unproven target"
        );
        let id = disposal_id.unwrap();
        anyhow::ensure!(
            retire_saved_fresh(disposal_store, id, Duration::from_secs(3))
                .await
                .is_err()
                && identity.liveness() == Liveness::Alive,
            "Recovery closed a browser with a retained target"
        );
        connection
            .browser
            .close_owned_target(blocker.unwrap(), Duration::from_secs(1), cancel)
            .await?;
        let absence_deadline = std::time::Instant::now() + timeout;
        // Each pass sleeps before it checks, so every line runs however soon the tab leaves.
        let mut absent = false;
        while !absent {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let inventory = connection
                .browser
                .call("Target.getTargets", serde_json::json!({}), timeout, cancel)
                .await?;
            absent = inventory["targetInfos"]
                .as_array()
                .context("Missing fixture inventory")?
                .iter()
                .all(|row| row["targetId"] != blocker.unwrap());
            anyhow::ensure!(
                absent || std::time::Instant::now() < absence_deadline,
                "Fixture blocker close was acknowledged but absence remains unconfirmed"
            );
        }
        let lease = registry
            .acquire("PUBLIC-concurrent-admission", timeout, cancel)
            .await?;
        anyhow::ensure!(
            retire_saved_fresh(disposal_store, id, Duration::from_secs(3))
                .await
                .is_err()
                && identity.liveness() == Liveness::Alive,
            "Recovery ignored concurrent admission"
        );
        lease.release()?;
        let saved = disposal_store.stored_for_update(id)?;
        for changed in ["keep", "profile", "process", "launch", "endpoint"] {
            let mut value = saved.clone();
            match changed {
                "keep" => value["browser"]["config"]["keepBrowser"] = serde_json::json!(true),
                "profile" => {
                    value["browser"]["runtime"]["freshProfileOwner"]["profile"] =
                        serde_json::json!(home.path())
                }
                "process" => {
                    value["browser"]["runtime"]["freshProfileOwner"]["processIdentity"] =
                        serde_json::json!(ProcessIdentity::current()?)
                }
                "launch" => {
                    value["browser"]["runtime"]["freshProfileOwner"]["launchSha256"] =
                        serde_json::json!("PUBLIC-changed")
                }
                _ => {
                    value["browser"]["runtime"]["freshProfileOwner"]["endpoint"]["port"] =
                        serde_json::json!(1)
                }
            }
            disposal_store.update(id, |_| Ok(Some(value)))?;
            anyhow::ensure!(
                retire_saved_fresh(disposal_store, id, Duration::from_secs(3))
                    .await
                    .is_err()
                    && identity.liveness() == Liveness::Alive,
                "Recovery ignored changed {changed}"
            );
            disposal_store.update(id, |_| Ok(Some(saved.clone())))?;
        }
        let outcome = retire_fresh_with_retry(|| {
            retire_saved_fresh(disposal_store, id, Duration::from_secs(5))
        })
        .await?;
        anyhow::ensure!(
            outcome
                .as_ref()
                .is_some_and(|value| value["disposition"] == "removed")
                && identity.liveness() == Liveness::Dead
                && !path.exists(),
            "Later recovery did not reclaim fresh Chrome and its profile: {outcome:?}"
        );
        Ok(())
    }
    /// A short-lived synthetic child, or a long-lived one when `linger` is set.
    pub(super) fn synthetic_child(home: &Path, linger: bool) -> Child {
        #[cfg(unix)]
        let mut command = {
            let mut command = Command::new("/bin/sleep");
            command.arg(if linger { "30" } else { "0" });
            command
        };
        #[cfg(windows)]
        let mut command = {
            // The bounded copied-job leaf fixture sleeps for eight seconds after writing readiness.
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "browser_chrome::tests::copied_job_descendant_fixture",
                    "--ignored",
                ])
                .env("ALCUIN_PUBLIC_COPY_FIXTURE", home);
            if linger {
                command.env("ALCUIN_PUBLIC_COPY_LEAF", "1");
            }
            command
        };
        let _ = home;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }
    /// Waits up to 5 seconds for `identity` to die. Each pass sleeps before it checks, so every
    /// line runs however soon the process dies and the coverage figure does not depend on timing.
    fn wait_until_dead(identity: &ProcessIdentity, what: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut dead = false;
        while !dead {
            std::thread::sleep(Duration::from_millis(10));
            dead = identity.liveness() == Liveness::Dead;
            assert!(dead || std::time::Instant::now() < deadline, "{what}");
        }
    }
    fn failed_fresh_profile(home: &Path, process: ProcessIdentity) -> TemporaryProfile {
        let mut fresh = TemporaryProfile::create(home).unwrap();
        fresh.launched();
        let executable = std::env::current_exe().unwrap();
        let record = LaunchRecord {
            version: 1,
            process_identity: process,
            profile_identity: NativeEntry::open(fresh.path(), true).unwrap().identity,
            executable_identity: NativeEntry::open(&executable, false).unwrap().identity,
            executable,
            headless: true,
            endpoint: None,
            extra: serde_json::Map::new(),
        };
        atomic_json(&fresh.path().join("oracle-chrome-native.json"), &record).unwrap();
        fresh
    }
    /// A launch record whose executable identity no longer matches, as after a browser update.
    fn record_after_browser_update(
        home: &Path,
        process: ProcessIdentity,
    ) -> (Value, NativeIdentity) {
        let replaced = home.join("replaced-browser");
        fs::write(&replaced, b"PUBLIC replaced").unwrap();
        let profile_identity = NativeEntry::open(home, true).unwrap().identity;
        let record = LaunchRecord {
            version: 1,
            process_identity: process,
            profile_identity: profile_identity.clone(),
            executable: std::env::current_exe().unwrap(),
            executable_identity: NativeEntry::open(&replaced, false).unwrap().identity,
            headless: false,
            endpoint: None,
            extra: serde_json::Map::new(),
        };
        (serde_json::to_value(record).unwrap(), profile_identity)
    }
    #[test]
    fn a_dead_owners_record_is_stale_after_a_browser_update() {
        let home = tempfile::tempdir().unwrap();
        let mut dead = ProcessIdentity::current().unwrap();
        dead.pid = u32::MAX;
        dead.started_at_ms = 1.0;
        assert_eq!(dead.liveness(), Liveness::Dead);
        let (raw, profile) = record_after_browser_update(home.path(), dead);
        let executable = std::env::current_exe().unwrap();
        assert!(
            ChromeConnection::recorded_launch(raw, &profile, &executable, true)
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn a_live_owners_changed_identity_still_refuses_reuse() {
        let home = tempfile::tempdir().unwrap();
        let live = ProcessIdentity::current().unwrap();
        assert_eq!(live.liveness(), Liveness::Alive);
        let (raw, profile) = record_after_browser_update(home.path(), live);
        let executable = std::env::current_exe().unwrap();
        let error = ChromeConnection::recorded_launch(raw, &profile, &executable, true)
            .err()
            .unwrap();
        assert!(
            error.downcast_ref::<ChromeIdentityRefusal>().is_some(),
            "{error:#}"
        );
    }
    /// Only a version 1 record whose owner is known dead is stale: a dead owner in another
    /// record version, or an owner of unknown liveness (pid 0), still refuses a changed identity.
    #[test]
    fn a_changed_identity_refuses_unless_a_version_1_owner_is_dead() {
        let home = tempfile::tempdir().unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut dead = ProcessIdentity::current().unwrap();
        dead.pid = u32::MAX;
        dead.started_at_ms = 1.0;
        let mut unknown = ProcessIdentity::current().unwrap();
        unknown.pid = 0;
        assert_eq!(unknown.liveness(), Liveness::Unknown);
        for (case, process, version) in [("version 2", dead, 2), ("pid 0", unknown, 1)] {
            let (mut raw, profile) = record_after_browser_update(home.path(), process);
            raw["version"] = serde_json::json!(version);
            let error = ChromeConnection::recorded_launch(raw, &profile, &executable, true)
                .err()
                .unwrap_or_else(|| panic!("{case}: a changed identity was reused"));
            assert!(
                error.downcast_ref::<ChromeIdentityRefusal>().is_some(),
                "{case}: {error:#}"
            );
        }
    }
    #[test]
    fn chrome_receives_an_ordinary_profile_path() {
        let home = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(home.path()).unwrap();
        let argument = user_data_dir_arg(&canonical).unwrap();
        let directory = argument.strip_prefix("--user-data-dir=").unwrap();
        assert!(!directory.starts_with(r"\\?\"), "{argument}");
        assert!(
            NativeEntry::open(Path::new(directory), true)
                .unwrap()
                .matches(&canonical)
        );
    }
    #[cfg(windows)]
    #[test]
    fn native_command_inventory_reads_live_child_and_skips_its_proven_exit() {
        let home = tempfile::tempdir().unwrap();
        let mut child = synthetic_child(home.path(), true);
        let live = windows_process_command(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(live.unwrap().is_some());
        assert_eq!(windows_process_command(child.id()).unwrap(), None);
    }
    #[cfg(windows)]
    #[test]
    fn failed_native_command_query_requires_exit_of_the_already_open_process() {
        let home = tempfile::tempdir().unwrap();
        let mut child = synthetic_child(home.path(), true);
        TEST_COMMAND_QUERY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|| bail!("PUBLIC injected native query failure")));
        });
        let live_error = windows_process_command(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            live_error.is_err(),
            "A live native handle was mistaken for exit"
        );

        let mut child = synthetic_child(home.path(), true);
        let pid = child.id();
        TEST_COMMAND_QUERY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                // The production function has opened its exact process handle.
                child.kill()?;
                child.wait()?;
                bail!("PUBLIC injected query failure after native exit")
            }));
        });
        assert_eq!(windows_process_command(pid).unwrap(), None);
    }
    #[test]
    fn failed_fresh_launch_disposes_only_a_profile_whose_recorded_process_is_dead() {
        let home = tempfile::tempdir().unwrap();
        let mut child = synthetic_child(home.path(), false);
        let identity = ProcessIdentity::read(child.id()).unwrap().unwrap();
        child.wait().unwrap();
        wait_until_dead(&identity, "Synthetic child survived");
        let dead = failed_fresh_profile(home.path(), identity);
        let path = dead.path().to_owned();
        assert!(dispose_failed_fresh(dead));
        assert!(!path.exists(), "Failed fresh profile survived disposal");
        // A live recorded process (this test) may still use the profile, so it is retained.
        let alive = failed_fresh_profile(home.path(), ProcessIdentity::current().unwrap());
        let path = alive.path().to_owned();
        assert!(!dispose_failed_fresh(alive));
        assert!(path.join("oracle-chrome-native.json").exists());
        // Without any launch record no process was recorded, so the empty profile goes.
        let mut unrecorded = TemporaryProfile::create(home.path()).unwrap();
        unrecorded.launched();
        let path = unrecorded.path().to_owned();
        assert!(dispose_failed_fresh(unrecorded));
        assert!(!path.exists());
    }
    #[test]
    fn failed_fresh_launch_ends_its_exact_child() {
        let home = tempfile::tempdir().unwrap();
        let mut child = synthetic_child(home.path(), true);
        #[cfg(windows)]
        {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !home.path().join("PUBLIC-leaf-ready").exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "Synthetic child did not start"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let identity = ProcessIdentity::read(child.id()).unwrap().unwrap();
        assert_eq!(identity.liveness(), Liveness::Alive);
        let mut owned = DisposableLaunch::new(None);
        owned.kill_on_failure = true;
        owned.child = Some(child);
        drop(owned);
        assert_eq!(identity.liveness(), Liveness::Dead);
        // An ordinary persistent launch keeps its acknowledged child for recovery.
        child = synthetic_child(home.path(), true);
        let identity = ProcessIdentity::read(child.id()).unwrap().unwrap();
        let mut kept = DisposableLaunch::new(None);
        kept.child = Some(child);
        drop(kept);
        assert_eq!(identity.liveness(), Liveness::Alive);
        #[cfg(windows)]
        const KILL: [&str; 3] = ["taskkill", "/F", "/PID"];
        #[cfg(not(windows))]
        const KILL: [&str; 2] = ["kill", "-9"];
        Command::new(KILL[0])
            .args(&KILL[1..])
            .arg(identity.pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        wait_until_dead(&identity, "Synthetic kept child survived");
    }
    #[test]
    fn fresh_disposal_tolerates_only_browser_internal_targets() {
        use serde_json::json;
        for (row, internal) in [
            (
                json!({"type":"browser_ui","url":"chrome://omnibox-popup.top-chrome/"}),
                true,
            ),
            (
                json!({"type":"background_page","url":"chrome-extension://PUBLIC/background.html"}),
                true,
            ),
            (
                json!({"type":"service_worker","url":"chrome-extension://PUBLIC/sw.js"}),
                true,
            ),
            (
                json!({"type":"service_worker","url":"https://chatgpt.com/PUBLIC-sw.js"}),
                true,
            ),
            (
                json!({"type":"service_worker","url":"https://example.com/PUBLIC-sw.js"}),
                false,
            ),
            (
                json!({"type":"browser_ui","url":"https://example.com/"}),
                false,
            ),
            (
                json!({"type":"background_page","url":"https://example.com/"}),
                false,
            ),
            (json!({"type":"page","url":"chrome://newtab/"}), false),
            (json!({"type":"page","url":"about:blank"}), false),
            (json!({"type":"webview","url":"about:blank"}), false),
            (json!({"type":"iframe","url":"https://chatgpt.com/"}), false),
            (
                json!({"type":"other","url":"devtools://devtools/PUBLIC"}),
                false,
            ),
            (json!({"url":"chrome://version/"}), false),
        ] {
            assert_eq!(browser_internal(&row), internal, "{row}");
        }
    }
    #[test]
    fn procargs_reads_argv_after_the_executable_path_and_its_padding() {
        let mut raw = 3i32.to_ne_bytes().to_vec();
        raw.extend_from_slice(b"/Applications/PUBLIC Chrome\0\0\0\0");
        raw.extend_from_slice(b"PUBLIC Chrome\0--user-data-dir=/tmp/PUBLIC profile\0\0");
        raw.extend_from_slice(b"PUBLIC_ENV=1\0");
        assert_eq!(
            procargs(&raw).unwrap(),
            [
                b"PUBLIC Chrome".to_vec(),
                b"--user-data-dir=/tmp/PUBLIC profile".to_vec(),
                Vec::new(),
            ]
        );
        let mut truncated = 2i32.to_ne_bytes().to_vec();
        truncated.extend_from_slice(b"/PUBLIC\0PUBLIC");
        assert!(procargs(&truncated).is_err());
        assert!(procargs(b"\x01\x00").is_err());
        assert!(procargs(&(-1i32).to_ne_bytes()).is_err());
        let mut huge = i32::MAX.to_ne_bytes().to_vec();
        huge.extend_from_slice(b"/PUBLIC\0");
        assert!(procargs(&huge).is_err());
    }
    #[test]
    fn launch_and_occupancy_share_exact_case_insensitive_browser_names() {
        for name in CHROME_BASENAMES {
            assert!(chrome_basename(name));
            assert!(chrome_basename(&name.to_ascii_uppercase()));
            assert!(!chrome_basename(&format!("{name}-foreign")));
        }
        assert!(!chrome_basename("not-chrome"));
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn inaccessible_process_names_only_exclude_unrelated_named_candidates() {
        let unrelated = || Ok(b"systemd\n".to_vec());
        assert!(
            denied_profile_candidate(1, unrelated(), || panic!("No disappearance probe needed"))
                .is_ok()
        );
        assert!(
            denied_profile_candidate(1, Ok(b"pool_workqueue_release\n".to_vec()), || panic!(
                "No disappearance probe needed"
            ))
            .is_ok()
        );
        for name in CHROME_BASENAMES {
            let prefix = &name.as_bytes()[..name.len().min(15)];
            for value in [prefix.to_vec(), prefix.to_ascii_uppercase()] {
                let mut value = value;
                value.push(b'\n');
                assert!(
                    denied_profile_candidate(2, Ok(value), || panic!(
                        "Candidate must remain unknown"
                    ))
                    .is_err(),
                    "{name}"
                );
            }
            assert!(
                denied_profile_candidate(2, Ok(format!("{name}\n").into_bytes()), || panic!(
                    "Candidate must remain unknown"
                ))
                .is_err()
            );
        }
        // A renamed inaccessible browser has the same observations as an unrelated process.
        assert!(
            denied_profile_candidate(3, unrelated(), || panic!("No disappearance probe needed"))
                .is_ok()
        );
        for raw in [
            b"".as_slice(),
            b"\n",
            b"chrome",
            b"chrome\nextra\n",
            b"bad\0name\n",
            b"non-ascii-\xff\n",
        ] {
            assert!(denied_profile_candidate(4, Ok(raw.to_vec()), || Ok(false)).is_err());
        }
        let mut oversized = vec![b'x'; 128];
        oversized.push(b'\n');
        assert!(denied_profile_candidate(4, Ok(oversized), || Ok(false)).is_err());
        use std::io::{Error, ErrorKind};
        assert!(
            denied_profile_candidate(5, Err(Error::from(ErrorKind::PermissionDenied)), || panic!(
                "Denied metadata cannot establish disappearance"
            ))
            .is_err()
        );
        assert!(
            denied_profile_candidate(6, Err(Error::from(ErrorKind::NotFound)), || Ok(true)).is_ok()
        );
        assert!(
            denied_profile_candidate(6, Err(Error::from(ErrorKind::NotFound)), || Ok(false))
                .is_err()
        );
        assert!(
            denied_profile_candidate(6, Err(Error::from(ErrorKind::NotFound)), || Err(
                Error::from(ErrorKind::PermissionDenied)
            ))
            .is_err()
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn readable_browser_executables_use_exact_profile_arguments_without_comm() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let profile = home.path().join("PUBLIC-profile");
        fs::create_dir(&profile).unwrap();
        let profile = fs::canonicalize(profile).unwrap();
        let proc_root = home.path().join("PUBLIC-proc");
        fs::create_dir(&proc_root).unwrap();
        for (pid, name, args) in [
            (
                10,
                "CHROME.EXE",
                format!("chrome\0--user-data-dir={}\0", profile.display()),
            ),
            (
                11,
                "chromium-browser",
                format!(
                    "chromium\0--user-data-dir\0{}\0--type=renderer\0",
                    profile.display()
                ),
            ),
            (
                12,
                "systemd",
                "PUBLIC unrelated executable; no command read".into(),
            ),
        ] {
            let directory = proc_root.join(pid.to_string());
            fs::create_dir(&directory).unwrap();
            symlink(home.path().join(name), directory.join("exe")).unwrap();
            if pid != 12 {
                fs::write(directory.join("cmdline"), args).unwrap();
            }
            fs::write(directory.join("comm"), "systemd\n").unwrap();
        }
        assert_eq!(
            profile_processes_at(&profile, &proc_root).unwrap(),
            vec![10]
        );
        let directory = proc_root.join("13");
        fs::create_dir(&directory).unwrap();
        symlink(home.path().join("chrome"), directory.join("exe")).unwrap();
        assert!(
            profile_processes_at(&profile, &proc_root).is_err(),
            "Missing command metadata on a present candidate cannot establish absence"
        );
    }
    #[cfg(target_os = "linux")]
    fn linux_dir(home: &Path, name: &str) -> PathBuf {
        let path = home.join(name);
        fs::create_dir(&path).unwrap();
        fs::canonicalize(path).unwrap()
    }
    #[cfg(target_os = "linux")]
    fn linux_fake_browser(
        home: &Path,
        root: &str,
        pid: &str,
        cmdline: &str,
        open: Option<PathBuf>,
    ) -> PathBuf {
        let process = home.join(root).join(pid);
        fs::create_dir_all(process.join("fd")).unwrap();
        std::os::unix::fs::symlink(home.join("chrome"), process.join("exe")).unwrap();
        fs::write(process.join("cmdline"), cmdline).unwrap();
        if let Some(open) = open {
            std::os::unix::fs::symlink(open, process.join("fd/3")).unwrap();
        }
        home.join(root)
    }
    #[cfg(target_os = "macos")]
    fn wait_ready(browser: &mut std::process::Child) {
        use std::io::BufRead;
        let mut ready = String::new();
        std::io::BufReader::new(browser.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn rewritten_chromium_titles_name_their_profile() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        // PUBLIC is a space-separated prefix of PUBLIC profile, so a title naming the longer one has 2 readings.
        let short = linux_dir(home.path(), "PUBLIC");
        let profile = linux_dir(home.path(), "PUBLIC profile");
        let moved = linux_dir(home.path(), "PUBLIC-moved");
        let removed = home.path().join("PUBLIC-removed");
        // Writes a rewritten title, as Chromium 156 leaves it, and optionally one open profile file.
        let browser = |root: &str, pid: u32, flags: &str, value: &Path, open: Option<&Path>| {
            let process = home.path().join(root).join(pid.to_string());
            fs::create_dir_all(process.join("fd")).unwrap();
            symlink(home.path().join("chromium"), process.join("exe")).unwrap();
            let title = format!(
                "/usr/lib/chromium/chromium{flags} --user-data-dir={} about:blank\0",
                value.display()
            );
            fs::write(process.join("cmdline"), title).unwrap();
            if let Some(open) = open {
                symlink(open.join("Default/History"), process.join("fd/3")).unwrap();
            }
            home.path().join(root)
        };
        let running = browser(
            "PUBLIC-proc",
            20,
            " --headless=new",
            &profile,
            Some(profile.as_path()),
        );
        browser(
            "PUBLIC-proc",
            21,
            " --type=renderer",
            &profile,
            Some(profile.as_path()),
        );
        browser("PUBLIC-proc", 22, "", &short, Some(short.as_path()));
        assert_eq!(profile_processes_at(&profile, &running).unwrap(), vec![20]);
        assert_eq!(profile_processes_at(&short, &running).unwrap(), vec![22]);
        let starting = browser("PUBLIC-starting", 30, "", &profile, None);
        assert_eq!(
            profile_processes_at(&short, &starting).unwrap(),
            vec![30],
            "Before it opens profile files, a browser counts for every reading"
        );
        assert_eq!(profile_processes_at(&profile, &starting).unwrap(), vec![30]);
        let unresolved = browser("PUBLIC-unresolved", 40, "", &removed, None);
        assert!(
            profile_processes_at(&profile, &unresolved).is_err(),
            "An unresolvable profile path cannot establish absence"
        );
        let renamed = browser("PUBLIC-renamed", 50, "", &removed, Some(moved.as_path()));
        assert_eq!(profile_processes_at(&moved, &renamed).unwrap(), vec![50]);
        assert!(profile_processes_at(&profile, &renamed).is_err());
        // Renamed away from a path whose space-separated prefix exists, with no files seen open.
        let away = home.path().join("PUBLIC renamed-away");
        let unseen = browser("PUBLIC-unseen", 60, "", &away, None);
        assert!(
            profile_processes_at(&moved, &unseen).is_err(),
            "Without open-file evidence, another reading cannot establish absence"
        );
        assert_eq!(profile_processes_at(&short, &unseen).unwrap(), vec![60]);
        // Whilst starting, a file named by a shorter reading shows nothing, even when held open.
        let log = home.path().join("PUBLIC-log");
        fs::write(&log, "").unwrap();
        let logged = linux_dir(home.path(), "PUBLIC-log profile");
        let leaked = browser("PUBLIC-leaked", 70, "", &logged, None);
        symlink(&log, leaked.join("70/fd/4")).unwrap();
        assert_eq!(profile_processes_at(&logged, &leaked).unwrap(), vec![70]);
        // Nor does a launcher's redirected stdout under a shorter directory reading.
        let redirected = browser("PUBLIC-redirected", 71, "", &profile, None);
        symlink(short.join("launcher.log"), redirected.join("71/fd/1")).unwrap();
        assert_eq!(
            profile_processes_at(&profile, &redirected).unwrap(),
            vec![71]
        );
    }
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "current_thread")]
    async fn launch_scans_wait_for_a_chromium_starting_on_another_profile() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let other = linux_dir(home.path(), "PUBLIC-other");
        let profile = linux_dir(home.path(), "PUBLIC-profile");
        // Chromium starting on the other profile has rewritten its title but opened no profile file.
        let proc_root = home.path().join("PUBLIC-proc");
        let process = proc_root.join("90");
        fs::create_dir_all(process.join("fd")).unwrap();
        symlink(home.path().join("chromium"), process.join("exe")).unwrap();
        let title = format!(
            "/usr/lib/chromium/chromium --user-data-dir={} --no-first-run about:blank\0",
            other.display()
        );
        fs::write(process.join("cmdline"), title).unwrap();
        let scan = || profile_processes_at(&profile, &proc_root);
        let cancel = CancellationToken::new();
        assert!(
            settled_owners(scan, Duration::from_millis(100), &cancel)
                .await
                .unwrap_err()
                .is::<ProfileUnplaced>(),
            "A browser that never opens a profile file leaves occupancy unknown"
        );
        // Its first profile file opens 50 ms into the scan.
        let (opened, file) = (process.join("fd/3"), other.join("Default/History"));
        let opener = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            symlink(file, opened).unwrap();
        });
        assert_eq!(
            settled_owners(scan, Duration::from_secs(5), &cancel)
                .await
                .unwrap(),
            Vec::<u32>::new()
        );
        opener.join().unwrap();
    }
    /// Each scan reads every process, so a stand-in browser one test leaves unplaced would
    /// fail another test's scan: the tests that start one take turns.
    #[cfg(target_os = "macos")]
    fn macos_scan_lock() -> std::sync::MutexGuard<'static, ()> {
        static SCANS: std::sync::Mutex<()> = std::sync::Mutex::new(());
        SCANS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// A copy of bash named `chrome`, holding open a file of the profile it was launched on, after
    /// that profile was moved to the launched path and its old name reused.
    #[cfg(target_os = "macos")]
    #[test]
    fn browsers_whose_profile_moved_into_the_launched_path_are_owners_on_macos() {
        let _scans = macos_scan_lock();
        let home = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(home.path()).unwrap();
        let old = home.join("PUBLIC-old");
        fs::create_dir_all(old.join("Default")).unwrap();
        fs::write(old.join("Default/History"), "").unwrap();
        let chrome = home.join("chrome");
        fs::copy("/bin/bash", &chrome).unwrap();
        let mut browser = Command::new(&chrome)
            .arg("-c")
            // Descriptor 4 is a file unlinked whilst open, which places the browser nowhere.
            .arg("exec 3<\"$1\" 4>\"$1-journal\"; rm \"$1-journal\" || exit 1; echo ready; read -r _")
            .arg(format!("--user-data-dir={}", old.display()))
            .arg(old.join("Default/History"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        wait_ready(&mut browser);
        let profile = home.join("PUBLIC-profile");
        fs::rename(&old, &profile).unwrap();
        fs::create_dir(&old).unwrap();
        let owners = profile_processes(&profile);
        let unrelated = home.join("PUBLIC-unrelated");
        fs::create_dir(&unrelated).unwrap();
        let elsewhere = profile_processes(&unrelated);
        browser.kill().unwrap();
        browser.wait().unwrap();
        assert!(owners.unwrap().contains(&browser.id()));
        assert!(!elsewhere.unwrap().contains(&browser.id()));
    }
    /// A browser on another profile holding a hard-linked file leaves occupancy unknown until
    /// the extra link goes.
    #[cfg(target_os = "macos")]
    #[test]
    fn hard_linked_open_files_leave_occupancy_unknown_on_macos() {
        use std::io::BufRead;
        let _scans = macos_scan_lock();
        let home = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(home.path()).unwrap();
        let other = home.join("PUBLIC-other");
        fs::create_dir_all(other.join("Default")).unwrap();
        let held = other.join("Default/History");
        fs::write(&held, "").unwrap();
        let link = home.join("PUBLIC-link");
        fs::hard_link(&held, &link).unwrap();
        let profile = home.join("PUBLIC-profile");
        fs::create_dir(&profile).unwrap();
        let chrome = home.join("chrome");
        fs::copy("/bin/bash", &chrome).unwrap();
        let mut browser = Command::new(&chrome)
            .arg("-c")
            .arg("exec 3<\"$1\"; echo ready; read -r _")
            .arg(format!("--user-data-dir={}", other.display()))
            .arg(&held)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        std::io::BufReader::new(browser.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let linked = profile_processes(&profile);
        fs::remove_file(&link).unwrap();
        // The kernel may still name the file by the link last looked up; look up the other.
        fs::metadata(&held).unwrap();
        let single = profile_processes(&profile);
        let listing = Command::new("lsof")
            .args(["+L", "-p", &browser.id().to_string()])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
        browser.kill().unwrap();
        browser.wait().unwrap();
        assert_eq!(ready, "ready\n");
        assert!(linked.unwrap_err().is::<ProfileUnplaced>());
        assert!(
            single
                .as_ref()
                .is_ok_and(|owners| !owners.contains(&browser.id())),
            "{single:?}; {listing:?}"
        );
    }
    /// A real Chrome on another profile, from startup to steady state, never makes a free
    /// profile look occupied, nor unknown once a launch would stop rescanning. CI's
    /// native-chrome-macos job runs it.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "Requires installed Chrome; reads a running browser's open files"]
    fn native_chrome_on_another_profile_leaves_a_macos_profile_free() {
        let home = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(home.path()).unwrap();
        let environment = ["CHROME_PATH", "PATH"]
            .into_iter()
            .filter_map(|key| std::env::var(key).ok().map(|value| (key.to_owned(), value)))
            .chain([("HOME".to_owned(), home.display().to_string())])
            .collect();
        let executable =
            crate::browser_detect::chrome(&environment).expect("Install Chrome to run this test");
        let profile = home.join("PUBLIC-profile");
        fs::create_dir(&profile).unwrap();
        for headless in [true, false] {
            // A fresh profile each time, so one run's DevToolsActivePort cannot vouch for the next.
            let other = home.join(format!("PUBLIC-other-{headless}"));
            fs::create_dir(&other).unwrap();
            let mut command = Command::new(&executable);
            command
                .arg(format!("--user-data-dir={}", other.display()))
                .args([
                    "--no-first-run",
                    "--use-mock-keychain",
                    "--remote-debugging-port=0",
                    "about:blank",
                ])
                .env("HOME", &home)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if headless {
                command.arg("--headless=new");
            }
            let mut browser = command.spawn().unwrap();
            let started = std::time::Instant::now();
            let (mut scans, mut failures) = (0, vec![]);
            // Startup, then steady state once DevTools is up.
            while started.elapsed() < Duration::from_secs(12) {
                match profile_processes(&profile) {
                    Ok(owners) if owners.is_empty() => {}
                    // A launch rescans an unplaced browser for up to STARTING_BROWSER_WAIT
                    // (`settled_owners`), so only one still unplaced after that fails.
                    Err(error)
                        if error.is::<ProfileUnplaced>()
                            && started.elapsed() < STARTING_BROWSER_WAIT => {}
                    outcome => {
                        failures.push(format!("{} ms: {outcome:?}", started.elapsed().as_millis()))
                    }
                }
                scans += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            let started_up = other.join("DevToolsActivePort").exists();
            let alive = browser.try_wait().unwrap().is_none();
            // The scan recognised the browser, so its descriptors were read every time.
            let recognised = profile_processes(&other).map(|owners| owners.contains(&browser.id()));
            let listing = Command::new("lsof")
                .args(["+L", "-p", &browser.id().to_string()])
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default();
            browser.kill().unwrap();
            browser.wait().unwrap();
            let linked: Vec<_> = listing
                .lines()
                .filter(|line| {
                    line.split_whitespace()
                        .nth(7)
                        .and_then(|links| links.parse::<u64>().ok())
                        .is_some_and(|links| links > 1)
                })
                .collect();
            println!(
                "headless={headless} scans={scans} failures={} started_up={started_up} \
                 browser descriptors with more than one link: {}",
                failures.len(),
                linked.len()
            );
            for line in &linked {
                println!("  {line}");
            }
            assert!(started_up, "Chrome never wrote DevToolsActivePort");
            assert!(alive, "Chrome exited before the scans ended");
            assert!(
                matches!(recognised, Ok(true)),
                "The scan never saw Chrome: {recognised:?}"
            );
            assert!(failures.is_empty(), "headless={headless}: {failures:#?}");
        }
    }
    /// As above, but the held file's path outgrows the 1,024 bytes libproc reports.
    #[cfg(target_os = "macos")]
    #[test]
    fn overlong_open_paths_never_hide_a_moved_profile_owner_on_macos() {
        let _scans = macos_scan_lock();
        let home = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(home.path()).unwrap();
        let old = home.join("PUBLIC-old");
        fs::create_dir(&old).unwrap();
        let chrome = home.join("chrome");
        fs::copy("/bin/bash", &chrome).unwrap();
        let mut browser = Command::new(&chrome)
            .arg("-c")
            .arg(
                "cd \"$1\" || exit 1; for _ in 1 2 3 4 5 6 7 8 9 10 11; do \
                 mkdir \"$2\" && cd \"$2\" || exit 1; done; exec 3>History; echo ready; read -r _",
            )
            .arg(format!("--user-data-dir={}", old.display()))
            .arg(&old)
            .arg("d".repeat(100))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        wait_ready(&mut browser);
        let profile = home.join("PUBLIC-profile");
        fs::rename(&old, &profile).unwrap();
        fs::create_dir(&old).unwrap();
        let owners = profile_processes(&profile);
        browser.kill().unwrap();
        browser.wait().unwrap();
        assert!(
            !matches!(&owners, Ok(found) if !found.contains(&browser.id())),
            "An unreadable open-file path must count as an owner or refuse: {owners:?}"
        );
    }
    #[cfg(unix)]
    #[test]
    fn held_files_are_placed_only_by_the_canonical_path_of_the_same_file() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let home = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(home.path()).unwrap();
        let profile = home.join("PUBLIC-profile");
        fs::create_dir_all(profile.join("Default")).unwrap();
        let file = profile.join("Default/History");
        fs::write(&file, "").unwrap();
        let found = fs::metadata(&file).unwrap();
        let (device, inode) = (found.dev() as u32, found.ino());
        assert_eq!(held_file_path(&file, device, inode), Some(file.clone()));
        // A partial path that leads back to the file through a symlink.
        symlink(profile.join("Default"), home.join("PUBLIC-alias")).unwrap();
        assert_eq!(
            held_file_path(&home.join("PUBLIC-alias/History"), device, inode),
            Some(file.clone()),
            "A path through a symlink is placed by its target"
        );
        let other = home.join("PUBLIC-other");
        fs::write(&other, "").unwrap();
        assert_eq!(held_file_path(&other, device, inode), None);
        assert_eq!(held_file_path(Path::new("History"), device, inode), None);
        // A partial path naming another hard link outside the profile cannot place the file.
        let linked = home.join("PUBLIC-linked");
        fs::hard_link(&file, &linked).unwrap();
        assert_eq!(held_file_path(&linked, device, inode), None);
        assert_eq!(held_file_path(&file, device, inode), None);
        // A directory's link count is no hard link.
        let directory = fs::metadata(&profile).unwrap();
        assert_eq!(
            held_file_path(&profile, directory.dev() as u32, directory.ino()),
            Some(profile.clone())
        );
    }
    #[tokio::test(flavor = "current_thread")]
    async fn settled_owners_rescans_only_a_starting_browser_until_cancelled() {
        let calls = std::cell::Cell::new(0);
        let scan = |answer: fn() -> Result<Vec<u32>>| {
            calls.set(calls.get() + 1);
            answer()
        };
        let (wait, cancel) = (Duration::from_secs(5), CancellationToken::new());
        assert_eq!(
            settled_owners(|| scan(|| Ok(vec![7])), wait, &cancel)
                .await
                .unwrap(),
            vec![7]
        );
        let failed = settled_owners(
            || scan(|| Err(anyhow::anyhow!("Native process list is unavailable"))),
            wait,
            &cancel,
        );
        assert!(!failed.await.unwrap_err().is::<ProfileUnplaced>());
        assert_eq!(calls.get(), 2, "Only a starting browser is scanned again");
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            stop.cancel();
        });
        let starting = settled_owners(|| scan(|| Err(ProfileUnplaced.into())), wait, &cancel);
        assert!(starting.await.unwrap_err().is::<ProfileUnplaced>());
        assert_eq!(
            calls.get(),
            3,
            "Cancellation during the pause stops the next scan"
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn browsers_outliving_a_removed_profile_are_placed_by_their_open_files() {
        let home = tempfile::tempdir().unwrap();
        let profile = home.path().join("PUBLIC-profile");
        fs::create_dir(&profile).unwrap();
        let profile = fs::canonicalize(profile).unwrap();
        // Chromium keeps running after its profile is removed and recreates it later.
        let removed = profile.with_file_name("PUBLIC-removed");
        // One browser per proc root: argv as launched or as a rewritten title, and one open file.
        let argv = format!(
            "chrome\0--user-data-dir={}\0about:blank\0",
            removed.display()
        );
        let title = format!(
            "/opt/google/chrome/chrome --user-data-dir={} about:blank\0",
            removed.display()
        );
        let deleted = PathBuf::from(format!("{}/Default/History (deleted)", removed.display()));
        for cmdline in [argv, title] {
            let elsewhere = linux_fake_browser(
                home.path(),
                "PUBLIC-elsewhere",
                "80",
                &cmdline,
                Some(deleted.clone()),
            );
            assert_eq!(
                profile_processes_at(&profile, &elsewhere).unwrap(),
                Vec::<u32>::new(),
                "{cmdline:?}"
            );
            let unseen = linux_fake_browser(home.path(), "PUBLIC-unseen", "80", &cmdline, None);
            assert!(
                profile_processes_at(&profile, &unseen).is_err(),
                "Without open files a removed profile cannot establish absence: {cmdline:?}"
            );
            let ours = linux_fake_browser(
                home.path(),
                "PUBLIC-ours",
                "80",
                &cmdline,
                Some(profile.join("Default/History")),
            );
            assert_eq!(
                profile_processes_at(&profile, &ours).unwrap(),
                vec![80],
                "{cmdline:?}"
            );
            for root in ["PUBLIC-elsewhere", "PUBLIC-unseen", "PUBLIC-ours"] {
                fs::remove_dir_all(home.path().join(root)).unwrap();
            }
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn browsers_whose_profile_moved_into_the_launched_path_are_placed_by_their_open_files() {
        let home = tempfile::tempdir().unwrap();
        // The browser started on PUBLIC-old; that folder then moved to PUBLIC-profile, the path
        // being launched, and a new PUBLIC-old took its name. The kernel reports the moved files.
        let profile = linux_dir(home.path(), "PUBLIC-profile");
        let reused = linux_dir(home.path(), "PUBLIC-old");
        let argv = format!(
            "chrome\0--user-data-dir={}\0about:blank\0",
            reused.display()
        );
        let title = format!(
            "/opt/google/chrome/chrome --user-data-dir={} about:blank\0",
            reused.display()
        );
        // Titles already placed such a browser by its open files; only the argv form was missed.
        for cmdline in [argv.clone(), title] {
            let moved = linux_fake_browser(
                home.path(),
                "PUBLIC-moved",
                "90",
                &cmdline,
                Some(profile.join("Default/History")),
            );
            assert_eq!(
                profile_processes_at(&profile, &moved).unwrap(),
                vec![90],
                "Files held under the launched path make the browser its owner: {cmdline:?}"
            );
            let unmoved = linux_fake_browser(
                home.path(),
                "PUBLIC-unmoved",
                "90",
                &cmdline,
                Some(reused.join("Default/History")),
            );
            assert_eq!(
                profile_processes_at(&profile, &unmoved).unwrap(),
                Vec::<u32>::new(),
                "{cmdline:?}"
            );
            for root in ["PUBLIC-moved", "PUBLIC-unmoved"] {
                fs::remove_dir_all(home.path().join(root)).unwrap();
            }
        }
        // Descriptors that cannot be read whilst the process is present establish nothing.
        let unreadable = linux_fake_browser(home.path(), "PUBLIC-unreadable", "90", &argv, None);
        fs::remove_dir(unreadable.join("90/fd")).unwrap();
        assert!(profile_processes_at(&profile, &unreadable).is_err());
        // A process gone before its descriptors are read holds none.
        assert_eq!(open_paths(&unreadable.join("91")).unwrap(), None);
    }
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "Uses only disposable synthetic profiles and installed Linux Chromium"]
    fn real_chromium_on_prefixed_profiles_owns_only_its_own() {
        let home = tempfile::Builder::new()
            .prefix("PUBLIC-prefixed-")
            .tempdir()
            .unwrap();
        let short = home.path().join("PUBLIC");
        let long = home.path().join("PUBLIC profile");
        fs::create_dir(&short).unwrap();
        fs::create_dir(&long).unwrap();
        let (short, long) = (
            fs::canonicalize(short).unwrap(),
            fs::canonicalize(long).unwrap(),
        );
        let mut browsers = [foreign_chromium(&short), foreign_chromium(&long)];
        let owners = [profile_processes(&short), profile_processes(&long)];
        for browser in &mut browsers {
            browser.kill().unwrap();
            browser.wait().unwrap();
        }
        assert_eq!(owners[0].as_ref().unwrap(), &[browsers[0].id()]);
        assert_eq!(owners[1].as_ref().unwrap(), &[browsers[1].id()]);
    }
    #[test]
    fn an_empty_devtools_record_is_not_written_yet() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("DevToolsActivePort"), "").unwrap();
        assert!(read_devtools_endpoint(home.path()).unwrap().is_none());
        fs::create_dir(home.path().join("Default")).unwrap();
        fs::write(
            home.path().join("Default/DevToolsActivePort"),
            "9222\n/devtools/browser/PUBLIC\n",
        )
        .unwrap();
        assert!(read_devtools_endpoint(home.path()).unwrap().is_none());
    }
    #[test]
    fn endpoint_identity_and_native_devtools_record_refuse_foreign_sockets() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("DevToolsActivePort"),
            "9222\n/devtools/browser/PUBLIC\n",
        )
        .unwrap();
        let endpoint = read_devtools_endpoint(home.path()).unwrap().unwrap();
        assert_eq!(endpoint.port, 9222);
        for path in [
            "/devtools/page/PUBLIC",
            "/devtools/browser/",
            "/devtools/browser/PUBLIC?token=private",
            "/devtools/browser/PUBLIC/foreign",
        ] {
            fs::write(
                home.path().join("DevToolsActivePort"),
                format!("9222\n{path}"),
            )
            .unwrap();
            assert!(read_devtools_endpoint(home.path()).is_err());
        }
        let mut bad = endpoint.clone();
        bad.host = "foreign.invalid".into();
        assert!(bad.validate().is_err());
        bad = endpoint;
        bad.port = 9223;
        assert!(bad.validate().is_err());
    }
    #[test]
    fn visible_launch_flags_do_not_disable_the_sandbox_or_request_headless() {
        let flags = chrome_flags(None, false, false, false, false);
        assert!(flags.contains(&"--remote-debugging-port=0".into()));
        assert!(
            !flags
                .iter()
                .any(|s| s.contains("headless") || s == "--no-sandbox")
        );
        assert!(flags.contains(&"--lang=en-US".into()));
        // Software compositing only: --disable-gpu would also move WebGL off the GPU.
        assert!(flags.contains(&"--disable-gpu-compositing".into()));
        assert!(!flags.contains(&"--disable-gpu".into()));
        let headless = chrome_flags(Some(9222), true, true, false, false);
        assert!(headless.contains(&"--disable-gpu-compositing".into()));
        assert!(headless.contains(&"--headless=new".into()));
        assert!(headless.contains(&"--remote-debugging-port=9222".into()));
        assert!(!headless.contains(&"--no-sandbox".into()));
        assert!(
            !headless
                .iter()
                .any(|flag| flag.starts_with("--window-position"))
        );
        let hidden = chrome_flags(None, false, true, false, false);
        assert_eq!(
            hidden.contains(&"--window-position=-32000,-32000".into()),
            cfg!(target_os = "macos")
        );
    }
    #[test]
    fn manual_login_profile_readiness_matches_the_reference() {
        let home = tempfile::tempdir().unwrap();
        assert!(!manual_login_initialised(home.path()));
        assert!(!manual_login_initialised(&home.path().join("missing")));
        fs::write(home.path().join("Profilex"), "").unwrap();
        assert!(!manual_login_initialised(home.path()));
        fs::create_dir(home.path().join("Profile 1")).unwrap();
        assert!(manual_login_initialised(home.path()));
        #[cfg(windows)]
        let (profile, quoted) = (
            Path::new(r"C:\PUBLIC\profile dir"),
            r#""C:\\PUBLIC\\profile dir""#,
        );
        #[cfg(not(windows))]
        let (profile, quoted) = (Path::new("/PUBLIC/profile dir"), r#""/PUBLIC/profile dir""#);
        assert_eq!(
            manual_login_not_initialised(profile),
            format!(
                "ChatGPT browser manual-login profile is not initialized. Browser mode is using Alcuin's private Chrome profile at {}, separate from your normal Chrome profile. Run first-time setup, sign in there, then retry: alcuin --engine browser --browser-manual-login --browser-keep-browser --browser-manual-login-profile-dir {quoted} -p \"Reply with OK.\". If you want to reuse an already signed-in Chrome instead, use --browser-attach-running.",
                profile.display()
            )
        );
    }
    #[test]
    fn chrome_receives_its_session_variables_but_not_alcuin_credentials() {
        let environment: Environment = [
            "PATH",
            "XAUTHORITY",
            "LANG",
            "LC_ALL",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
            "OPENAI_API_KEY",
            "ORACLE_REMOTE_TOKEN",
            "ORACLE_CHROME_NO_SANDBOX",
        ]
        .map(|key| (key.to_owned(), "PUBLIC-value".to_owned()))
        .into();
        let forwarded: Vec<&str> = chrome_environment(&environment)
            .map(|(key, _)| key.as_str())
            .collect();
        assert_eq!(
            forwarded,
            [
                "APPDATA",
                "LANG",
                "LC_ALL",
                "LOCALAPPDATA",
                "PATH",
                "XAUTHORITY",
                "XDG_CONFIG_HOME"
            ]
        );
    }
    #[test]
    fn launch_flags_follow_the_reference_launcher_defaults_copy_and_sandbox_policy() {
        let flags = chrome_flags(None, false, false, false, false);
        // Launcher defaults come first, so Alcuin's own --disable-features is the effective one.
        assert_eq!(flags[..23], LAUNCHER_DEFAULT_FLAGS.map(str::to_owned));
        assert_eq!(
            flags
                .iter()
                .rfind(|flag| flag.starts_with("--disable-features="))
                .unwrap(),
            "--disable-features=TranslateUI,AutomationControlled"
        );
        for flag in [
            "--disable-renderer-backgrounding",
            "--disable-backgrounding-occluded-windows",
            "--disable-ipc-flooding-protection",
            "--no-default-browser-check",
            "--disable-component-update",
            "--disable-extensions",
            "--password-store=basic",
            "--use-mock-keychain",
        ] {
            assert!(flags.contains(&flag.into()), "{flag}");
        }
        assert_eq!(
            flags.contains(&"--disable-setuid-sandbox".into()),
            cfg!(target_os = "linux")
        );
        // A copied profile decrypts its source's cookies with the real keychain.
        let copied = chrome_flags(None, false, false, true, false);
        assert!(!copied.iter().any(|flag| flag == "--password-store=basic"
            || flag == "--use-mock-keychain"
            || flag == "--disable-setuid-sandbox"));
        assert!(copied.contains(&"--disable-extensions".into()));
        assert!(
            !flags
                .iter()
                .any(|flag| flag == "--no-sandbox" || flag == "--disable-dev-shm-usage")
        );
        let sandboxless = chrome_flags(None, true, false, false, true);
        assert!(sandboxless.ends_with(&["--no-sandbox".into(), "--disable-dev-shm-usage".into()]));
    }
    /// A Chrome that never opens its debugging port, or exits first, has the last lines it
    /// printed named in the startup error (R0698).
    #[cfg(unix)]
    #[tokio::test]
    async fn failed_startup_names_what_chrome_printed() {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(startup_stderr(Path::new("PUBLIC-missing-log")), "");
        for (script, failure, line) in [
            (
                "echo 'PUBLIC first line' >&2\necho 'PUBLIC hang reason' >&2\nexec sleep 5\n",
                "Chrome startup deadline expired",
                "PUBLIC first line | PUBLIC hang reason",
            ),
            (
                // A recorded endpoint that refuses connections is polled again, never trusted.
                "printf '1\\n/devtools/browser/PUBLIC-refused\\n' > PUBLIC-profile/DevToolsActivePort\necho 'PUBLIC refused endpoint' >&2\nexec sleep 5\n",
                "Chrome startup deadline expired",
                "PUBLIC refused endpoint",
            ),
            (
                // The launch record confirms the parent has captured the child's native identity.
                r#"echo 'PUBLIC exit reason' >&2
attempt=0
while [ ! -f PUBLIC-profile/oracle-chrome-native.json ]; do
    [ "$attempt" -lt 80 ] || exit 4
    sleep 0.05
    attempt=$((attempt + 1))
done
exit 3
"#,
                "Native Chrome exited before its debugging endpoint was acknowledged",
                "PUBLIC exit reason",
            ),
        ] {
            let home = tempfile::tempdir().unwrap();
            let bin = home.path().join("PUBLIC-bin");
            fs::create_dir(&bin).unwrap();
            let executable = bin.join("chrome");
            fs::write(&executable, format!("#!/bin/sh\n{script}")).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            let profile = ProfileRegistry::open(&home.path().join("PUBLIC-profile")).unwrap();
            let error = ChromeConnection::launch_or_reuse(
                profile,
                ChromeLaunch {
                    executable,
                    cwd: home.path().into(),
                    environment: Environment::new(),
                    debug_port: None,
                    timeout: Duration::from_secs(2),
                    keep_browser: false,
                    headless: true,
                    hide_window: true,
                    keep_window_behind: false,
                    borrow_profile_owner: false,
                },
                &CancellationToken::new(),
            )
            .await
            .err()
            .expect("A fake Chrome must not start");
            let message = format!("{error:#}");
            assert!(message.contains(failure), "{message}");
            assert!(
                message.contains(&format!("; Chrome stderr: {line}")),
                "{message}"
            );
        }
    }
    #[tokio::test]
    async fn cancellation_while_waiting_for_bringup_lock_prevents_a_new_launch() {
        let home = tempfile::tempdir().unwrap();
        let profile = ProfileRegistry::open(home.path()).unwrap();
        let lock = DirectoryLock::acquire(
            &profile.path().join("oracle-browser-bringup.lock"),
            Duration::from_secs(1),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let pending_cancel = cancel.clone();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            pending_cancel.cancel();
            std::thread::sleep(Duration::from_millis(50));
            lock.release().unwrap();
        });
        let result = ChromeConnection::launch_manual_login(
            profile,
            ChromeLaunch {
                executable: home.path().join("PUBLIC-missing-chrome"),
                cwd: home.path().into(),
                environment: Environment::new(),
                debug_port: None,
                timeout: Duration::from_secs(2),
                keep_browser: true,
                headless: false,
                hide_window: false,
                keep_window_behind: false,
                borrow_profile_owner: false,
            },
            &cancel,
        )
        .await;
        release.join().unwrap();
        let error = result
            .err()
            .expect("Cancelled bring-up must not launch Chrome");
        assert!(cancel.is_cancelled());
        assert!(error.to_string().contains("cancelled"), "{error:#}");
        assert!(!home.path().join("oracle-chrome-native.json").exists());
    }
    /// Starts Chromium on `profile` as another launcher would, outside Alcuin's records.
    #[cfg(target_os = "linux")]
    fn foreign_chromium(profile: &Path) -> Child {
        let _ = fs::remove_file(profile.join("DevToolsActivePort"));
        let child = Command::new("/usr/lib/chromium/chromium")
            .args([
                "--headless=new",
                "--remote-debugging-port=0",
                "--no-first-run",
                "--password-store=basic",
                "--disable-component-update",
                "--host-resolver-rules=MAP * ~NOTFOUND",
            ])
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !read_devtools_endpoint(profile).is_ok_and(|endpoint| endpoint.is_some()) {
            assert!(
                std::time::Instant::now() < deadline,
                "Foreign Chromium wrote no debugging record"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        child
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "Uses only disposable synthetic profiles and installed Linux Chromium"]
    async fn grok_borrows_only_the_verified_browser_left_on_its_profile() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::Builder::new()
            .prefix("PUBLIC-grok-borrow-")
            .tempdir()
            .unwrap();
        let executable = home.path().join("chrome");
        fs::write(&executable,"#!/bin/sh\nexec /usr/lib/chromium/chromium '--host-resolver-rules=MAP * ~NOTFOUND' --password-store=basic --disable-component-update \"$@\"\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let grok = home.path().join("grok-browser-profile");
        fs::create_dir(&grok).unwrap();
        let env = Environment::from([
            ("HOME".into(), home.path().to_string_lossy().into_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("TMPDIR".into(), home.path().to_string_lossy().into_owned()),
        ]);
        let cancel = CancellationToken::new();
        let timeout = Duration::from_secs(10);
        // Alcuin's own earlier launch leaves a record whose process has since died.
        let mut earlier = ChromeConnection::launch_or_reuse(
            ProfileRegistry::open(&grok).unwrap(),
            ChromeLaunch {
                executable: executable.clone(),
                cwd: home.path().into(),
                environment: env.clone(),
                debug_port: None,
                timeout,
                keep_browser: true,
                headless: true,
                hide_window: false,
                keep_window_behind: false,
                borrow_profile_owner: false,
            },
            &cancel,
        )
        .await
        .unwrap();
        let identity = earlier.identity.clone().unwrap();
        let mut child = earlier.child.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        drop(earlier);
        wait_until_dead(&identity, "Earlier Chromium survived");
        assert!(grok.join("oracle-chrome-native.json").exists());
        // Another launcher then opens the profile, as the shared Grok browser was.
        let mut owner = foreign_chromium(&grok);
        let other = home.path().join("PUBLIC-other-profile");
        fs::create_dir(&other).unwrap();
        let decoy = foreign_chromium(&other);
        let config = serde_json::json!({"manualLogin":true,"manualLoginProfileDir":grok,"cookieSync":false,
            "manualLoginCookieSync":false,"headless":false,"fallbackProvider":"none","keepBrowser":false,
            "maxConcurrentTabs":1,"chromePath":executable});
        let refused = ChromeConnection::configured(&config, &env, home.path(), timeout, &cancel)
            .await
            .err()
            .expect("ChatGPT adopted a browser it did not launch");
        assert!(
            format!("{refused:#}").contains("A foreign Chrome process occupies this profile"),
            "{refused:#}"
        );
        let borrowed =
            ChromeConnection::configured_grok(&config, &env, home.path(), timeout, &cancel)
                .await
                .unwrap()
                .connection;
        assert!(borrowed.borrowed() && borrowed.keep_browser);
        assert_eq!(borrowed.identity.as_ref().unwrap().pid, owner.id());
        drop(borrowed);
        assert!(
            owner.try_wait().unwrap().is_none(),
            "Borrowing ended the profile's browser"
        );
        // A debugging record naming any other browser is refused.
        fs::copy(
            other.join("DevToolsActivePort"),
            grok.join("DevToolsActivePort"),
        )
        .unwrap();
        let mismatched =
            ChromeConnection::configured_grok(&config, &env, home.path(), timeout, &cancel)
                .await
                .err()
                .expect("Grok borrowed a browser outside its profile");
        assert!(
            format!("{mismatched:#}").contains("another browser"),
            "{mismatched:#}"
        );
        for mut child in [owner, decoy] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }
    #[tokio::test]
    async fn persistent_child_is_reaped_after_it_exits() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .arg("--list")
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
            .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = command.spawn().unwrap();
        tokio::time::timeout(Duration::from_secs(5), reap_persistent(child))
            .await
            .unwrap();
    }
    #[test]
    fn windows_native_arguments_preserve_profile_spaces_and_quoted_switches() {
        for command in [
            r#""C:\Program Files\Chrome\chrome.exe" --user-data-dir="C:\PUBLIC profile" about:blank"#,
            r#""C:\Program Files\Chrome\chrome.exe" "--user-data-dir=C:\PUBLIC profile" about:blank"#,
        ] {
            let args = windows_arguments(command).unwrap();
            assert_eq!(args[0], r"C:\Program Files\Chrome\chrome.exe");
            assert_eq!(args[1], r"--user-data-dir=C:\PUBLIC profile");
        }
        assert!(windows_arguments(r#"chrome.exe --user-data-dir="unclosed"#).is_err());
    }
    #[cfg(windows)]
    #[test]
    fn windows_directory_owns_profile_handles_missing_files_and_reparse_points() {
        let home = tempfile::tempdir().unwrap();
        let profile = home.path().join("PUBLIC-profile");
        let other = home.path().join("PUBLIC-other");
        let missing = home.path().join("PUBLIC-missing");
        let file = home.path().join("PUBLIC-file.txt");
        let broken_target = home.path().join("PUBLIC-broken-target");
        fs::create_dir(&profile).unwrap();
        fs::create_dir(&other).unwrap();
        fs::create_dir(&broken_target).unwrap();
        fs::write(&file, b"x").unwrap();
        let junction = |link: &Path, target: &Path| {
            let status = Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed: {status}");
        };
        let to_profile = home.path().join("PUBLIC-junction-profile");
        let to_other = home.path().join("PUBLIC-junction-other");
        let broken_junction = home.path().join("PUBLIC-junction-broken");
        junction(&to_profile, &profile);
        junction(&to_other, &other);
        junction(&broken_junction, &broken_target);
        fs::remove_dir(&broken_target).unwrap();

        assert!(windows_directory_owns_profile(&profile, &profile).unwrap());
        assert!(!windows_directory_owns_profile(&other, &profile).unwrap());
        assert!(!windows_directory_owns_profile(&missing, &profile).unwrap());
        assert!(!windows_directory_owns_profile(&file, &profile).unwrap());
        assert!(windows_directory_owns_profile(&to_profile, &profile).unwrap());
        assert!(!windows_directory_owns_profile(&to_other, &profile).unwrap());
        assert!(!windows_directory_owns_profile(&broken_junction, &profile).unwrap());
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_dir_owns_profile_handles_missing_and_symlinked_dirs() {
        let home = crate::native_fs::tempdir();
        let root = fs::canonicalize(home.path()).unwrap();
        let profile = root.join("PUBLIC-profile");
        let other = root.join("PUBLIC-other");
        let missing = root.join("PUBLIC-missing");
        fs::create_dir(&profile).unwrap();
        fs::create_dir(&other).unwrap();
        let to_profile = root.join("PUBLIC-link-profile");
        let to_other = root.join("PUBLIC-link-other");
        let broken = root.join("PUBLIC-link-broken");
        std::os::unix::fs::symlink(&profile, &to_profile).unwrap();
        std::os::unix::fs::symlink(&other, &to_other).unwrap();
        std::os::unix::fs::symlink(&missing, &broken).unwrap();

        assert!(macos_dir_owns_profile(&profile, &profile, || Ok(None)).unwrap());
        assert!(!macos_dir_owns_profile(&other, &profile, || Ok(Some(vec![]))).unwrap());
        // A missing folder with no files that place the browser leaves occupancy unknown.
        assert!(
            macos_dir_owns_profile(&missing, &profile, || Ok(Some(vec![])))
                .unwrap_err()
                .is::<ProfileUnplaced>()
        );
        assert!(
            !macos_dir_owns_profile(&missing, &profile, || {
                Ok(Some(vec![missing.join("Default/History")]))
            })
            .unwrap()
        );
        assert!(!macos_dir_owns_profile(&missing, &profile, || Ok(None)).unwrap());
        // macOS reports open files by resolved path: /tmp is /private/tmp.
        let linked = tempfile::Builder::new()
            .prefix("PUBLIC-")
            .tempdir_in("/tmp")
            .unwrap();
        let gone = linked.path().join("PUBLIC-gone");
        let reported = fs::canonicalize(linked.path())
            .unwrap()
            .join("PUBLIC-gone/Default/History");
        assert!(!reported.starts_with(linked.path()), "{reported:?}");
        assert!(!macos_dir_owns_profile(&gone, &profile, || Ok(Some(vec![reported]))).unwrap());
        assert!(
            macos_dir_owns_profile(&missing, &profile, || {
                Ok(Some(vec![profile.join("Default/History")]))
            })
            .unwrap()
        );
        assert!(macos_dir_owns_profile(&to_profile, &profile, || Ok(None)).unwrap());
        assert!(!macos_dir_owns_profile(&to_other, &profile, || Ok(Some(vec![]))).unwrap());
        assert!(
            macos_dir_owns_profile(&broken, &profile, || Ok(Some(vec![])))
                .unwrap_err()
                .is::<ProfileUnplaced>()
        );
        assert!(
            !macos_dir_owns_profile(&broken, &profile, || {
                Ok(Some(vec![broken.join("Default/History")]))
            })
            .unwrap()
        );
    }
    #[tokio::test]
    async fn browser_chrome_helpers_cover_launch_cleanup_reap_and_proc_branches() {
        log_end_child_failure(Ok(()));
        log_end_child_failure(Err(anyhow::anyhow!("still running")));
        log_clear_idle_owner(Ok(()));
        log_clear_idle_owner(Err(anyhow::anyhow!("busy")));

        let home = tempfile::tempdir().unwrap();
        let fresh = TemporaryProfile::create(home.path()).unwrap();
        let fresh_path = fresh.path().to_owned();
        cleanup_fresh_on_open_error(None).await;
        cleanup_fresh_on_open_error(Some(fresh)).await;
        assert!(!fresh_path.exists());

        assert!(record_requires_attach(Liveness::Alive).unwrap());
        assert!(!record_requires_attach(Liveness::Dead).unwrap());
        assert!(record_requires_attach(Liveness::Unknown).is_err());

        let profile = ProfileRegistry::open(home.path()).unwrap();
        maybe_prepare_hidden_launch(false, true, false, &profile).unwrap();
        maybe_prepare_hidden_launch(true, true, false, &profile).unwrap();
        let pending =
            settle_idle_startup_observation(Err(anyhow::anyhow!("timeout")), "about:blank");
        assert!(pending.target.is_none());

        require_unchanged_attached_browser(&[42], 42, Liveness::Alive).unwrap();
        assert!(require_unchanged_attached_browser(&[42], 42, Liveness::Dead).is_err());

        let self_pid = std::process::id();
        let self_exe = std::env::current_exe().unwrap();
        let other = home.path().join("other-exe");
        fs::write(&other, b"x").unwrap();
        assert!(executable_matches_running(self_pid, None).unwrap());
        assert!(executable_matches_running(self_pid, Some(&self_exe)).unwrap());
        assert!(!executable_matches_running(self_pid, Some(&other)).unwrap());

        let mut polls = 0usize;
        wait_fresh_descendants(std::time::Instant::now() + Duration::from_secs(2), || {
            polls += 1;
            polls >= 2
        })
        .await
        .unwrap();
        assert_eq!(polls, 2);
        assert!(
            wait_fresh_descendants(std::time::Instant::now(), || false)
                .await
                .is_err()
        );

        merge_fresh_cleanup(Ok(()), Ok(())).unwrap();
        assert!(merge_fresh_cleanup(Err(anyhow::anyhow!("a")), Err(anyhow::anyhow!("b"))).is_err());
        assert!(merge_fresh_cleanup(Err(anyhow::anyhow!("a")), Ok(())).is_err());
        assert!(merge_fresh_cleanup(Ok(()), Err(anyhow::anyhow!("b"))).is_err());

        drop(DisposableLaunch::new(None));
        let mut sync_polls = 0usize;
        assert!(wait_disposable_exit_sync(
            std::time::Instant::now() + Duration::from_secs(2),
            || {
                sync_polls += 1;
                sync_polls >= 2
            }
        ));
        assert!(!wait_disposable_exit_sync(
            std::time::Instant::now(),
            || false
        ));
        let bad_temp = TemporaryProfile::create(home.path()).unwrap();
        let bad_pins = bad_temp.pins().unwrap();
        remove_disposable_profile(&bad_pins, std::time::Instant::now());

        assert!(!should_continue_reap(Err(std::io::Error::other("echld"))));
        assert!(should_continue_reap(Ok(None)));

        let mut flags = Vec::new();
        push_visibility_flags(&mut flags, true, true, true);
        assert_eq!(flags, ["--headless=new"]);
        flags.clear();
        push_visibility_flags(&mut flags, false, true, true);
        assert_eq!(flags, ["--window-position=-32000,-32000"]);

        #[cfg(target_os = "linux")]
        {
            assert!(!path_disappeared(home.path()).unwrap());
            assert!(path_disappeared(&home.path().join("missing")).unwrap());
            let proc_dir = home.path().join("fake-proc");
            fs::create_dir(&proc_dir).unwrap();
            assert!(read_proc_cmdline(&proc_dir).is_err());
            fs::write(proc_dir.join("cmdline"), b"chrome\0").unwrap();
            assert_eq!(read_proc_cmdline(&proc_dir).unwrap().unwrap(), b"chrome\0");
            assert!(
                read_proc_cmdline(&home.path().join("gone-proc"))
                    .unwrap()
                    .is_none()
            );
        }

        assert!(is_transient_occupancy_error(&anyhow::anyhow!(
            "command identity is unavailable"
        )));
        assert!(!is_transient_occupancy_error(&anyhow::anyhow!("other")));
        let mut tries = 0usize;
        let retried = retire_fresh_with_retry(|| {
            tries += 1;
            let disp = if tries == 1 { "pending" } else { "removed" };
            async move { Ok(Some(serde_json::json!({"disposition": disp}))) }
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(tries, 2);
        assert_eq!(retried["disposition"], "removed");
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn signal_target_expired_terminate_and_missing_proc_cmdline_are_covered() {
        let dir = tempfile::tempdir().unwrap();
        let profile_dir = dir.path().join("profile");
        fs::create_dir(&profile_dir).unwrap();
        let fake_proc = dir.path().join("proc");
        let entry = fake_proc.join("123456");
        fs::create_dir_all(&entry).unwrap();
        std::os::unix::fs::symlink("/usr/bin/chromium", entry.join("exe")).unwrap();
        assert!(
            profile_processes_at(&profile_dir, &fake_proc)
                .unwrap()
                .is_empty()
        );

        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        let identity = ProcessIdentity::read(child.id()).unwrap().unwrap();
        let pins = crate::browser_profile_copy::ProfilePins::capture(&profile_dir).unwrap();
        let target = SignalTarget {
            identity: Some(identity),
            profile: Some(pins),
        };
        target.terminate_with_deadline(std::time::Instant::now() - Duration::from_secs(1));
        assert!(profile_dir.is_dir());
        let _ = child.kill();
        let _ = child.wait();
    }
    fn is_transient_occupancy_error(error: &anyhow::Error) -> bool {
        error
            .to_string()
            .contains("command identity is unavailable")
    }
    async fn retire_fresh_with_retry<F, Fut>(mut f: F) -> Result<Option<Value>>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>>>,
    {
        let mut outcome = f().await?;
        if outcome
            .as_ref()
            .is_some_and(|value| value["disposition"] != "removed")
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
            outcome = f().await?;
        }
        Ok(outcome)
    }
}
#[cfg(test)]
#[path = "browser_chrome_a3_tests.rs"]
mod a3_tests;
#[cfg(test)]
#[path = "browser_chrome_coverage2_tests.rs"]
mod coverage2_tests;
