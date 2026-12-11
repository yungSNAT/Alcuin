//! Local bridge hosting, credential handoff and owned reverse SSH tunnel lifecycle.
use crate::{
    bridge,
    config::Environment,
    policy,
    remote_host::{HostOptions, RemoteHost},
    sessions::SessionStore,
    storage,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub fn token(explicit: Option<&str>, respawn: bool, path: &Path) -> String {
    if let Some(value) = policy::nonempty(explicit) {
        return if value == "auto" {
            crate::remote_service::access_token()
        } else {
            value.into()
        };
    }
    if respawn
        && let Ok(value) = std::fs::read(path).and_then(|bytes| {
            serde_json::from_slice::<Value>(&bytes).map_err(std::io::Error::other)
        })
        && let Some(token) = policy::nonempty(value["remoteToken"].as_str())
    {
        return token.into();
    }
    crate::remote_service::access_token()
}
fn write_connection(path: &Path, mut value: Value) -> Result<Value> {
    let now = crate::sessions::timestamp();
    let previous = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    value["createdAt"] = json!(
        previous
            .as_ref()
            .and_then(|value| value["createdAt"].as_str())
            .filter(|value| !policy::trim(value).is_empty())
            .unwrap_or(&now)
    );
    value["updatedAt"] = json!(now);
    storage::private_dir(path.parent().context("Connection artifact has no parent")?)?;
    let mut bytes = serde_json::to_vec_pretty(&value)?;
    bytes.push(b'\n');
    storage::atomic_bytes(path, &bytes)?;
    Ok(value)
}
fn split_args(raw: &str) -> Vec<String> {
    let mut args = vec![];
    let mut current = String::new();
    let mut quote = None;
    for character in raw.chars() {
        if let Some(expected) = quote {
            if character == expected {
                quote = None;
            } else {
                current.push(character);
            }
        } else if matches!(character, '\'' | '"') {
            quote = Some(character);
        } else if character.is_whitespace() {
            if !policy::trim(&current).is_empty() {
                args.push(policy::trim(&current).to_owned());
            }
            current.clear();
        } else {
            current.push(character);
        }
    }
    if !policy::trim(&current).is_empty() {
        args.push(policy::trim(&current).to_owned());
    }
    args
}
fn ssh_executable(env: &Environment) -> Result<PathBuf> {
    #[cfg(not(windows))]
    {
        let _ = env;
        Ok(PathBuf::from("ssh"))
    }
    #[cfg(windows)]
    {
        for entry in env.get("PATH").map(String::as_str).unwrap_or("").split(';') {
            let directory = PathBuf::from(
                entry
                    .strip_prefix('"')
                    .and_then(|entry| entry.strip_suffix('"'))
                    .unwrap_or(entry),
            );
            if !directory.is_absolute() {
                continue;
            }
            for name in ["ssh.com", "ssh.exe"] {
                let candidate = directory.join(name);
                if std::fs::symlink_metadata(&candidate).is_ok_and(|metadata| !metadata.is_dir()) {
                    return Ok(candidate);
                }
            }
        }
        anyhow::bail!("--ssh requires ssh on an absolute PATH entry")
    }
}
fn ssh_args(options: &Value, remote: u16, local: u16) -> Vec<String> {
    let mut args = vec![
        "-N".into(),
        "-R".into(),
        format!("{remote}:127.0.0.1:{local}"),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-o".into(),
        "ServerAliveInterval=30".into(),
        "-o".into(),
        "ServerAliveCountMax=3".into(),
    ];
    if let Some(path) = policy::nonempty(options["ssh-identity"].as_str()) {
        args.extend(["-i".into(), path.into()]);
    }
    if let Some(raw) = policy::nonempty(options["ssh-extra-args"].as_str()) {
        args.extend(split_args(raw));
    }
    args.push(policy::nonempty(options["ssh"].as_str()).unwrap().into());
    args
}
async fn reverse_tunnel(
    executable: PathBuf,
    args: Vec<String>,
    env: Environment,
    cwd: PathBuf,
    cancel: CancellationToken,
) -> Result<()> {
    let mut delay = 1;
    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let mut command = std::process::Command::new(&executable);
        command
            .args(&args)
            .env_clear()
            .envs(&env)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Each attempt owns its process group, including OpenSSH proxy helpers.
            unsafe {
                command.pre_exec(|| check_setsid(libc::setsid()));
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000 | 0x00000004);
        }
        #[cfg(windows)]
        let job = startup_job::Job::new()?;
        #[cfg(windows)]
        let child = startup_job::spawn(&mut command)?;
        #[cfg(not(windows))]
        let child = command
            .spawn()
            .context("Failed to start reverse SSH tunnel")?;
        let mut owner = StartingHost {
            child: Some(child),
            armed: true,
            #[cfg(windows)]
            job,
        };
        let pid = owner.child.as_ref().unwrap().id();
        let identity = crate::process::ProcessIdentity::read(pid)?;
        #[cfg(windows)]
        let identity = Some(identity.context("Suspended SSH attempt has no native identity")?);
        #[cfg(windows)]
        {
            owner.job.assign(owner.child.as_ref().unwrap())?;
            startup_job::resume(owner.child.as_ref().unwrap(), identity.as_ref().unwrap())?;
        }
        println!("[bridge host] ssh tunnel started (pid {pid})");
        while let Some(identity) = identity.as_ref() {
            if cancel.is_cancelled() || identity.liveness() == crate::process::Liveness::Dead {
                break;
            }
            ensure!(
                identity.liveness() != crate::process::Liveness::Unknown,
                "Reverse SSH identity became unknown"
            );
            tokio::select! {biased; _=cancel.cancelled()=>break,_=tokio::time::sleep(Duration::from_millis(25))=>{}}
        }
        // Keep the root unreaped until every process in its attempt group/job has been stopped.
        owner.kill_tree()?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = owner.child.as_mut().unwrap().try_wait()? {
                break status;
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "Reverse SSH attempt did not exit"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        #[cfg(windows)]
        owner.job.wait_empty()?;
        if cancel.is_cancelled() {
            return Ok(());
        }
        println!(
            "[bridge host] ssh tunnel exited ({status}); restarting in {}ms",
            delay * 1000
        );
        tokio::select! {biased; _=cancel.cancelled()=>return Ok(()),_=tokio::time::sleep(Duration::from_secs(delay))=>{}}
        delay = (delay * 2).min(30);
    }
}
fn child_environment(env: &Environment) -> Environment {
    env.iter()
        .filter(|(name, _)| {
            matches!(
                name.as_str(),
                "HOME"
                    | "USERPROFILE"
                    | "PATH"
                    | "SystemRoot"
                    | "TEMP"
                    | "TMP"
                    | "ProgramFiles"
                    | "ProgramFiles(x86)"
                    | "LOCALAPPDATA"
                    | "CHROME_PATH"
                    | "LIGHTHOUSE_CHROMIUM_PATH"
                    | "ORACLE_HOME_DIR"
                    | "ORACLE_BROWSER_PROFILE_DIR"
                    | "ORACLE_BROWSER_APPROVAL_WAIT"
                    | "DISPLAY"
                    | "WAYLAND_DISPLAY"
                    | "XDG_RUNTIME_DIR"
                    | "DBUS_SESSION_BUS_ADDRESS"
                    | "SSH_AUTH_SOCK"
            )
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}
#[cfg(windows)]
pub(crate) mod startup_job {
    use super::*;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::JobObjects::*,
    };
    pub fn resume(
        child: &std::process::Child,
        identity: &crate::process::ProcessIdentity,
    ) -> Result<()> {
        use windows_sys::Win32::{
            Foundation::INVALID_HANDLE_VALUE,
            System::{
                Diagnostics::ToolHelp::{
                    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                    Thread32Next,
                },
                Threading::{
                    GetProcessIdOfThread, OpenThread, ResumeThread,
                    THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
                },
            },
        };
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        ensure!(
            snapshot != INVALID_HANDLE_VALUE,
            "Cannot inspect suspended SSH thread"
        );
        let result = (|| {
            let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
            entry.dwSize = std::mem::size_of_val(&entry) as u32;
            let mut found = unsafe { Thread32First(snapshot, &mut entry) };
            while found != 0 {
                if entry.th32OwnerProcessID == child.id() {
                    let thread = unsafe {
                        OpenThread(
                            THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                            0,
                            entry.th32ThreadID,
                        )
                    };
                    ensure!(!thread.is_null(), "Cannot open suspended SSH thread");
                    let result = (|| {
                        ensure!(
                            unsafe { GetProcessIdOfThread(thread) } == child.id()
                                && identity.liveness() == crate::process::Liveness::Alive,
                            "Suspended SSH thread identity changed"
                        );
                        ensure!(
                            unsafe { ResumeThread(thread) } == 1,
                            "SSH primary thread was not suspended exactly once"
                        );
                        Ok(())
                    })();
                    unsafe {
                        CloseHandle(thread);
                    }
                    return result;
                }
                found = unsafe { Thread32Next(snapshot, &mut entry) };
            }
            anyhow::bail!("Suspended SSH primary thread was not found")
        })();
        unsafe {
            CloseHandle(snapshot);
        }
        result
    }
    pub fn spawn(command: &mut std::process::Command) -> Result<std::process::Child> {
        static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _serial = SPAWN
            .lock()
            .map_err(|_| anyhow::anyhow!("Background stream inheritance lock was poisoned"))?;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{
            GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        struct Restore(Vec<(HANDLE, u32)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (handle, flags) in &self.0 {
                    unsafe {
                        SetHandleInformation(*handle, HANDLE_FLAG_INHERIT, *flags);
                    }
                }
            }
        }
        let mut restore = Restore(vec![]);
        // A detached child must not inherit the launcher's redirected input/output pipe handles.
        for handle in [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ] {
            let handle = handle as HANDLE;
            if handle.is_null()
                || handle == INVALID_HANDLE_VALUE
                || restore.0.iter().any(|(existing, _)| *existing == handle)
            {
                continue;
            }
            let mut flags = 0;
            ensure!(
                unsafe { GetHandleInformation(handle, &mut flags) } != 0,
                "Cannot inspect launcher stream inheritance: {}",
                std::io::Error::last_os_error()
            );
            if flags & HANDLE_FLAG_INHERIT != 0 {
                restore.0.push((handle, flags));
                ensure!(
                    unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } != 0,
                    "Cannot isolate background streams: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        Ok(command.spawn()?)
    }
    pub struct Job {
        handle: HANDLE,
        armed: bool,
    }
    // The unnamed kernel handle has one owner and may move between runtime threads.
    unsafe impl Send for Job {}
    impl Job {
        pub fn new() -> Result<Self> {
            // SAFETY: the unnamed handle has one owner and all native buffers are valid.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            ensure!(
                !handle.is_null(),
                "Cannot create background startup job: {}",
                std::io::Error::last_os_error()
            );
            let job = Self {
                handle,
                armed: true,
            };
            job.limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
            Ok(job)
        }
        fn limits(&self, flags: u32) -> Result<()> {
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = flags;
            ensure!(
                unsafe {
                    SetInformationJobObject(
                        self.handle,
                        JobObjectExtendedLimitInformation,
                        (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                        std::mem::size_of_val(&limits) as u32,
                    )
                } != 0,
                "Cannot set background job limits: {}",
                std::io::Error::last_os_error()
            );
            Ok(())
        }
        pub fn assign(&self, child: &std::process::Child) -> Result<()> {
            use std::os::windows::io::AsRawHandle;
            ensure!(
                unsafe { AssignProcessToJobObject(self.handle, child.as_raw_handle().cast()) } != 0,
                "Cannot assign background startup job: {}",
                std::io::Error::last_os_error()
            );
            Ok(())
        }
        pub fn terminate(&self) -> Result<()> {
            ensure!(
                unsafe { TerminateJobObject(self.handle, 1) } != 0,
                "Cannot terminate background job: {}",
                std::io::Error::last_os_error()
            );
            Ok(())
        }
        pub fn release(&mut self) -> Result<()> {
            self.limits(0)?;
            self.armed = false;
            Ok(())
        }
        /// The disposable owner has already waited against its own deadline.
        /// Keep kill-on-close armed in the kernel without starting another wait.
        pub fn close_without_wait(mut self) {
            self.armed = false;
        }
        pub fn wait_empty(&self) -> Result<()> {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if self.is_empty()? {
                    return Ok(());
                }
                ensure!(
                    std::time::Instant::now() < deadline,
                    "Background job descendants did not exit"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        pub fn is_empty(&self) -> Result<bool> {
            let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION =
                unsafe { std::mem::zeroed() };
            ensure!(
                unsafe {
                    QueryInformationJobObject(
                        self.handle,
                        JobObjectBasicAccountingInformation,
                        (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                        std::mem::size_of_val(&accounting) as u32,
                        std::ptr::null_mut(),
                    )
                } != 0,
                "Cannot inspect owned process job: {}",
                std::io::Error::last_os_error()
            );
            Ok(accounting.ActiveProcesses == 0)
        }
    }
    impl Drop for Job {
        fn drop(&mut self) {
            if self.armed {
                let _ = self.terminate();
                let _ = self.wait_empty();
            }
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}
struct StartingHost {
    child: Option<std::process::Child>,
    armed: bool,
    #[cfg(windows)]
    job: startup_job::Job,
}
impl StartingHost {
    fn kill_tree(&mut self) -> Result<()> {
        if !self.armed {
            return Ok(());
        }
        self.armed = false;
        let child = self
            .child
            .as_mut()
            .context("Background startup child is missing")?;
        #[cfg(unix)]
        {
            // The setsid root remains unreaped until its owned process group has been signalled.
            let status = unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            if status != 0 {
                let error = std::io::Error::last_os_error();
                // BSD kill answers EPERM for a group whose members are all zombies.
                #[cfg(target_os = "macos")]
                let zombie_group =
                    error.raw_os_error() == Some(libc::EPERM) && zombie_group(child.id());
                #[cfg(not(target_os = "macos"))]
                let zombie_group = false;
                let _ = child.kill();
                check_kill_group_error(error, zombie_group)?;
            }
        }
        #[cfg(windows)]
        {
            let result = self.job.terminate();
            let _ = child.kill();
            result?;
        }
        Ok(())
    }
}
impl Drop for StartingHost {
    fn drop(&mut self) {
        let _ = self.kill_tree();
        if let Some(child) = self.child.as_mut() {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while child.try_wait().is_ok_and(|status| status.is_none())
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}
#[allow(clippy::too_many_arguments)]
async fn background(
    options: &Value,
    store: &SessionStore,
    cwd: &Path,
    env: &Environment,
    path: &Path,
    connection: &Value,
    browser: &Value,
    cancel: &CancellationToken,
) -> Result<()> {
    background_with_exe(
        &std::env::current_exe()?,
        options,
        store,
        cwd,
        env,
        path,
        connection,
        browser,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn background_with_exe(
    exe: &Path,
    options: &Value,
    store: &SessionStore,
    cwd: &Path,
    env: &Environment,
    path: &Path,
    connection: &Value,
    browser: &Value,
    cancel: &CancellationToken,
) -> Result<()> {
    use std::fs::OpenOptions;
    use std::io::Write;
    let bind = policy::nonempty(options["bind"].as_str()).unwrap_or("127.0.0.1:9473");
    let log_path = store.home().join("bridge-host.log");
    let pid_path = store.home().join("bridge-host.pid");
    storage::private_dir(store.home())?;
    let mut log = OpenOptions::new();
    log.create(true).append(true);
    crate::native_fs::no_follow(&mut log, false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        log.mode(0o600);
    }
    let log = log.open(&log_path)?; // NOSONAR: brief local file access
    let mut command = std::process::Command::new(exe);
    command
        .args([
            "bridge",
            "host",
            "--foreground",
            "--respawn",
            "--bind",
            bind,
            "--write-connection",
        ])
        .arg(path);
    for key in ["ssh", "ssh-remote-port", "ssh-identity", "ssh-extra-args"] {
        if let Some(value) = options[key].as_str() {
            command.arg(format!("--{key}")).arg(value);
        }
    }
    command
        .current_dir(cwd)
        .env_clear()
        .envs(child_environment(env))
        .env("ORACLE_BRIDGE_START_GATE", "1")
        .stdin(Stdio::piped())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no parent memory.
        unsafe {
            command.pre_exec(|| check_setsid(libc::setsid()));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x00000200 | 0x08000000);
    }
    #[cfg(windows)]
    let job = startup_job::Job::new()?;
    #[cfg(windows)]
    let spawned = startup_job::spawn(&mut command)?;
    #[cfg(not(windows))]
    let spawned = command.spawn()?;
    let mut child = StartingHost {
        child: Some(spawned),
        armed: true,
        #[cfg(windows)]
        job,
    };
    let pid = child.child.as_ref().unwrap().id();
    let mut gate = child
        .child
        .as_mut()
        .unwrap()
        .stdin
        .take()
        .context("Background host has no start gate")?;
    let identity = crate::process::ProcessIdentity::read(pid)?
        .context("Background host has no native identity")?;
    let result = async {
        #[cfg(windows)]
        child.job.assign(child.child.as_ref().unwrap())?;
        let mut bytes = serde_json::to_vec(&identity)?;
        bytes.push(b'\n');
        gate.write_all(&bytes)?;
        let (local_host, local_port) = bridge::parse_host_port(bind)?;
        let local_host = bridge::normalise_host_port(
            if matches!(local_host.as_str(), "0.0.0.0" | "::") {
                "127.0.0.1"
            } else {
                &local_host
            },
            local_port,
        );
        let client = crate::remote_client::RemoteClient::new(
            &local_host,
            connection["remoteToken"].as_str().map(str::to_owned),
            store.clone(),
        )?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            ensure!(
                !cancel.is_cancelled(),
                "Background bridge startup cancelled"
            );
            ensure!(
                identity.liveness() == crate::process::Liveness::Alive,
                "Background bridge host exited before readiness"
            );
            let owner_path = store.home().join("bridge-host-owner.json");
            let started = tokio::task::spawn_blocking(move || std::fs::read(owner_path))
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|value| {
                    serde_json::from_value::<crate::process::ProcessIdentity>(
                        value["processIdentity"].clone(),
                    )
                    .ok()
                    .as_ref()
                        == Some(&identity)
                });
            if started
                && tokio::time::timeout(Duration::from_millis(500), client.health(cancel))
                    .await
                    .is_ok_and(|health| health.is_ok_and(|health| health["ok"] == true))
            {
                break;
            }
            wait_health_poll(deadline, cancel, Duration::from_millis(50)).await?;
        }
        storage::atomic_bytes(&pid_path, format!("{pid}\n").as_bytes())?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        let tree_cleanup = child.kill_tree();
        let cleanup = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = child.child.as_mut().unwrap().try_wait()? {
                    return Ok::<_, std::io::Error>(status);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        #[cfg(windows)]
        let tree_cleanup = tree_cleanup.and_then(|()| child.job.wait_empty());
        return Err(finish_startup_failure_cleanup(error, tree_cleanup, cleanup));
    }
    #[cfg(windows)]
    child.job.release()?;
    gate.write_all(b"commit\n")?;
    drop(gate);
    child.armed = false;
    let child = child.child.take().unwrap();
    tokio::spawn(reap_background_child(child, Duration::from_millis(250)));
    let deadline = tokio::time::Instant::now()
        + Duration::from_millis(browser["approvalWaitMs"].as_u64().unwrap_or(20_000) * 2 + 35_000);
    let log_display = log_path.display();
    loop {
        ensure!(
            !cancel.is_cancelled(),
            "Background bridge startup cancelled after handoff; preserve the published native owner"
        );
        ensure!(
            identity.liveness() == crate::process::Liveness::Alive,
            "Background bridge host exited during browser bootstrap; inspect {log_display}"
        );
        let ready = std::fs::read(store.home().join("bridge-host-ready.json")) // NOSONAR: brief local file access
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|value| {
                value["connectionArtifact"] == json!(path)
                    && serde_json::from_value::<crate::process::ProcessIdentity>(
                        value["processIdentity"].clone(),
                    )
                    .ok()
                    .as_ref()
                        == Some(&identity)
            });
        if ready {
            break;
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "Background browser bootstrap deadline expired; preserve the published native owner and inspect {log_display}"
        );
        tokio::select! {biased; _=cancel.cancelled()=>anyhow::bail!("Background bridge startup cancelled after handoff; preserve the published native owner"),_=tokio::time::sleep(Duration::from_millis(50))=>{}}
    }
    println!(
        "Bridge host running in background (pid {pid})\n- Log: {log_display}\n- PID: {}",
        pid_path.display()
    );
    Ok(())
}
pub async fn run(
    options: &Value,
    store: SessionStore,
    cwd: PathBuf,
    env: Environment,
    cancel: &CancellationToken,
) -> Result<()> {
    run_with_listener(
        options,
        store,
        cwd,
        env,
        cancel,
        #[cfg(all(test, target_os = "linux"))]
        None,
    )
    .await
}
async fn run_with_listener(
    options: &Value,
    store: SessionStore,
    cwd: PathBuf,
    env: Environment,
    cancel: &CancellationToken,
    #[cfg(all(test, target_os = "linux"))] listener: Option<tokio::net::TcpListener>,
) -> Result<()> {
    ensure!(
        !cancel.is_cancelled(),
        "Bridge host cancelled before startup"
    );
    let mut startup_gate = None;
    if env
        .get("ORACLE_BRIDGE_START_GATE")
        .is_some_and(|value| value == "1")
    {
        use std::io::{BufRead, Read};
        ensure!(
            options["respawn"] == true,
            "Background bridge start gate requires internal respawn"
        );
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut bytes = Vec::new();
        (&mut reader).take(8193).read_until(b'\n', &mut bytes)?;
        ensure!(
            bytes.len() <= 8192
                && serde_json::from_slice::<crate::process::ProcessIdentity>(&bytes)?
                    == crate::process::ProcessIdentity::current()?,
            "Background bridge start gate identity mismatch"
        );
        startup_gate = Some(reader);
    }
    let bind = policy::nonempty(options["bind"].as_str()).unwrap_or("127.0.0.1:9473");
    let (hostname, port) = bridge::parse_host_port(bind)?;
    let path = cwd.join(
        policy::nonempty(options["write-connection"].as_str())
            .map(PathBuf::from)
            .unwrap_or_else(|| store.home().join("bridge-connection.json")),
    );
    let token = token(options["token"].as_str(), options["respawn"] == true, &path);
    // Reference parseIntOption, then the 1-65535 range with the parsed value.
    let remote = match options["ssh-remote-port"].as_str() {
        Some(raw) => {
            let raw = raw.trim_start();
            let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
            let end = digits
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(digits.len());
            ensure!(end > 0, "Value must be an integer.");
            let value = digits[..end].parse::<i128>().unwrap_or(i128::MAX);
            let value = if raw.starts_with('-') { -value } else { value };
            u16::try_from(value)
                .ok()
                .filter(|port| *port > 0)
                .with_context(|| format!("Invalid --ssh-remote-port: {value}. Expected 1-65535."))?
        }
        None => port,
    };
    let ssh = policy::nonempty(options["ssh"].as_str());
    let executable = ssh.map(|_| ssh_executable(&env)).transpose()?;
    let client_host = if ssh.is_some() {
        bridge::normalise_host_port("127.0.0.1", remote)
    } else {
        bridge::normalise_host_port(
            if matches!(hostname.as_str(), "0.0.0.0" | "::") {
                "127.0.0.1"
            } else {
                &hostname
            },
            port,
        )
    };
    let mut connection = json!({"remoteHost":client_host,"remoteToken":token});
    if let Some(ssh) = ssh {
        connection["tunnel"] = json!({"ssh":ssh,"remotePort":remote,"localPort":port});
        for (source, target) in [
            ("ssh-identity", "identity"),
            ("ssh-extra-args", "extraArgs"),
        ] {
            if let Some(value) = policy::nonempty(options[source].as_str()) {
                connection["tunnel"][target] = json!(value);
            }
        }
    }
    let connection = write_connection(&path, connection)?;
    if options["print-token"] == true {
        println!("{token}");
    }
    if options["print"] == true {
        println!("{}", bridge::format_connection(&connection, true)?);
    }
    let loaded = crate::config::load(
        store.home(),
        &cwd,
        env.get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(Path::new),
        true,
    );
    let browser = crate::remote_service::browser_config(&loaded.config, &json!({}), &env, &cwd)?;
    if options["background"] == true {
        return background(
            options,
            &store,
            &cwd,
            &env,
            &path,
            &connection,
            &browser,
            cancel,
        )
        .await;
    }
    if startup_gate.is_none() {
        crate::remote_service::bootstrap(&browser, &env, &cwd, cancel).await?;
    }
    let address = tokio::net::lookup_host((hostname.as_str(), port))
        .await?
        .next()
        .context("Bridge bind host did not resolve")?;
    let driver = crate::remote_driver::BrowserDriver {
        environment: env.clone(),
        cwd: cwd.clone(),
        browser_config: browser.clone(),
    };
    let ready = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let driver = gated_driver(driver.driver(), ready.clone());
    // Install the shutdown handlers before clients may stop the host: an uninstalled SIGTERM kills
    // the process before `host.shutdown()`. A foreground host's clients act once it answers; a
    // background child's wait for its readiness file, so a signal during its handoff or bootstrap
    // still ends it at once.
    let shutdown = startup_gate
        .is_none()
        .then(crate::remote_service::shutdown_signal);
    let host_options = HostOptions {
        address,
        token,
        max_concurrent_runs: None,
        max_queued_runs: None,
        max_browser_tabs: crate::browser_profile::MAX_TABS,
    };
    #[cfg(all(test, target_os = "linux"))]
    let host = match listener {
        Some(listener) => {
            RemoteHost::start_with_listener(store.clone(), host_options, driver, listener).await?
        }
        None => RemoteHost::start(store.clone(), host_options, driver).await?,
    };
    #[cfg(not(all(test, target_os = "linux")))]
    let host = RemoteHost::start(store.clone(), host_options, driver).await?;
    let owner = (|| {
        storage::atomic_json(
            &store.home().join("bridge-host-owner.json"),
            &json!({"processIdentity":crate::process::ProcessIdentity::current()?,"connectionArtifact":path}),
        )
    })();
    if let Err(error) = owner {
        let cleanup = host.shutdown().await;
        return Err(error.context(format!(
            "Bridge owner publication failed; shutdown: {cleanup:?}"
        )));
    }
    println!(
        "Bridge host starting...\n- Local bind: {}\n- Connection artifact: {}\n- Client remoteHost: {}\nToken stored in connection artifact (not printed). Use --print or --print-token if needed.\nListening at {}",
        bridge::normalise_host_port(&hostname, port),
        path.display(),
        client_host,
        host.address
    );
    if let Some(mut reader) = startup_gate {
        let commit = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut bytes = Vec::new();
            (&mut reader).take(8).read_to_end(&mut bytes)?;
            ensure!(
                bytes == b"commit\n",
                "Background bridge handoff was not committed"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Background commit reader failed")
        .and_then(|result| result);
        if let Err(error) = commit {
            let cleanup = host.shutdown().await;
            return Err(error.context(format!("Background handoff failed; shutdown: {cleanup:?}")));
        }
        if let Err(error) = crate::remote_service::bootstrap(&browser, &env, &cwd, cancel).await {
            let cleanup = host.shutdown().await;
            return Err(error.context(format!(
                "Bridge browser bootstrap failed; shutdown: {cleanup:?}"
            )));
        }
    }
    let shutdown = shutdown.unwrap_or_else(crate::remote_service::shutdown_signal);
    let published = (|| {
        storage::atomic_json(
            &store.home().join("bridge-host-ready.json"),
            &json!({"processIdentity":crate::process::ProcessIdentity::current()?,"connectionArtifact":path}),
        )
    })();
    if let Err(error) = published {
        let cleanup = host.shutdown().await;
        return Err(error.context(format!(
            "Bridge readiness publication failed; shutdown: {cleanup:?}"
        )));
    }
    ready.add_permits(1);
    let stopped = cancel.child_token();
    let _stop_on_drop = stopped.clone().drop_guard();
    let mut tunnel = executable.map(|executable| {
        let task = tokio::spawn(reverse_tunnel(
            executable,
            ssh_args(options, remote, port),
            child_environment(&env),
            cwd,
            stopped.clone(),
        ));
        println!("Reverse SSH tunnel active (remote 127.0.0.1:{remote} -> local 127.0.0.1:{port})");
        task
    });
    let (result, tunnel_joined) = tokio::select! {
        biased; _=cancel.cancelled()=>(Ok(()),false),result=shutdown=>(result,false),
        result=async {match tunnel.as_mut(){Some(task)=>task.await.context("Reverse SSH task failed")?,None=>std::future::pending().await}}=>(result,true)
    };
    stopped.cancel();
    let tunnel_result = if let Some(task) = tunnel {
        if tunnel_joined {
            Ok(())
        } else {
            task.await
                .context("Reverse SSH task failed")
                .and_then(|result| result)
        }
    } else {
        Ok(())
    };
    let host_result = host.shutdown().await;
    let errors = [result, tunnel_result, host_result]
        .into_iter()
        .filter_map(Result::err)
        .map(|error| error.to_string())
        .collect::<Vec<_>>();
    ensure!(errors.is_empty(), "{}", errors.join("; "));
    Ok(())
}
/// Whether every process left in `group` is a zombie, so that EPERM from signalling it means
/// nothing is left to stop.
#[cfg(target_os = "macos")]
fn zombie_group(group: u32) -> bool {
    let Ok(group) = libc::pid_t::try_from(group) else {
        return false;
    };
    // SAFETY: a null buffer asks only for the number of members.
    let needed = unsafe { libc::proc_listpgrppids(group, std::ptr::null_mut(), 0) };
    let Ok(needed) = usize::try_from(needed) else {
        return false;
    };
    // Room for members that join between the two calls.
    let mut pids = vec![0 as libc::pid_t; needed + 16];
    let Ok(bytes) = libc::c_int::try_from(std::mem::size_of_val(pids.as_slice())) else {
        return false;
    };
    // SAFETY: the buffer holds `bytes` bytes of pid_t values.
    let count = unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), bytes) };
    // A full buffer may have left members out.
    let Ok(count) = usize::try_from(count) else {
        return false;
    };
    if count >= pids.len() {
        return false;
    }
    pids.truncate(count);
    pids.into_iter()
        .filter_map(|pid| u32::try_from(pid).ok().filter(|pid| *pid != 0))
        .all(|pid| {
            crate::process::ProcessIdentity::read(pid).is_ok_and(|identity| identity.is_none())
        })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ssh_arguments_keep_quoted_extra_args_and_trim_destination() {
        let options = json!({
            "ssh": " PUBLIC-USER@PUBLIC-HOST ",
            "ssh-identity": " PUBLIC identity.pem ",
            "ssh-extra-args": "  -o \"UserKnownHostsFile=PUBLIC known hosts\" -p 2222",
        });
        let expected: Vec<String> = [
            "-N",
            "-R",
            "9473:127.0.0.1:8123",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ServerAliveCountMax=3",
            "-i",
            "PUBLIC identity.pem",
            "-o",
            "UserKnownHostsFile=PUBLIC known hosts",
            "-p",
            "2222",
            "PUBLIC-USER@PUBLIC-HOST",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(ssh_args(&options, 9473, 8123), expected);
    }
    /// The fixture children run this test binary, so they record coverage only when the
    /// profile destination survives the tunnel's cleared environment.
    fn with_profile_output(mut env: Environment) -> Environment {
        if let Ok(profile) = std::env::var("LLVM_PROFILE_FILE") {
            env.insert("LLVM_PROFILE_FILE".into(), profile);
        }
        env
    }
    #[tokio::test]
    async fn a_tunnel_cancelled_before_its_first_attempt_starts_nothing() {
        let home = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        // A start would fail: the executable does not exist, so `unwrap` fails on any attempt.
        reverse_tunnel(
            home.path().join("PUBLIC-missing-ssh"),
            vec![],
            Environment::new(),
            home.path().into(),
            cancel,
        )
        .await
        .unwrap();
    }
    /// A host configured like the compiled contract tests: its browser is a remote attachment,
    /// so bootstrap never starts Chrome.
    #[cfg(unix)]
    fn bridge_home() -> (tempfile::TempDir, SessionStore, Environment, String) {
        let home = tempfile::tempdir().unwrap();
        let oracle = home.path().join("oracle");
        std::fs::create_dir_all(&oracle).unwrap();
        std::fs::write(
            oracle.join("config.json"),
            br#"{"browser":{"remoteChrome":{"host":"127.0.0.1","port":1}}}"#,
        )
        .unwrap();
        let env = Environment::from_iter([
            ("HOME".into(), home.path().to_string_lossy().into_owned()),
            (
                "USERPROFILE".into(),
                home.path().to_string_lossy().into_owned(),
            ),
        ]);
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        (
            home,
            SessionStore::new(oracle),
            env,
            format!("127.0.0.1:{port}"),
        )
    }
    #[cfg(unix)]
    async fn ready_file(store: &SessionStore) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(bytes) = std::fs::read(store.home().join("bridge-host-ready.json"))
                && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
            {
                return value;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Bridge host never published readiness"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_foreground_host_publishes_its_tunnel_and_runs_ssh_until_cancelled() {
        use std::os::unix::fs::PermissionsExt;
        let (home, store, mut env, bind) = bridge_home();
        let bin = home.path().join("PUBLIC-bin");
        std::fs::create_dir(&bin).unwrap();
        let recorded = home.path().join("ssh-arguments");
        // The only ssh on the tunnel's PATH records its arguments and waits to be stopped.
        std::fs::write(
            bin.join("ssh"),
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.partial'\n/bin/mv '{0}.partial' '{0}'\nexec /bin/sleep 30\n",
                recorded.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(bin.join("ssh"), std::fs::Permissions::from_mode(0o700)).unwrap();
        env.insert("PATH".into(), bin.to_string_lossy().into_owned());
        let port: u16 = bind.rsplit_once(':').unwrap().1.parse().unwrap();
        let options = json!({
            "bind": bind,
            "ssh": " PUBLIC-USER@PUBLIC-HOST ",
            "ssh-remote-port": "2222",
            "ssh-identity": "PUBLIC identity.pem",
            "ssh-extra-args": "-p 2222",
            "print": true,
            "print-token": true,
        });
        let cancel = CancellationToken::new();
        let host = run(&options, store.clone(), home.path().into(), env, &cancel);
        let watch = async {
            ready_file(&store).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            let arguments = loop {
                if let Ok(text) = std::fs::read_to_string(&recorded) {
                    break text;
                }
                assert!(tokio::time::Instant::now() < deadline, "ssh never started");
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            cancel.cancel();
            arguments
        };
        let (result, arguments) = tokio::join!(host, watch);
        result.unwrap();
        assert_eq!(
            arguments.lines().collect::<Vec<_>>(),
            ssh_args(&options, 2222, port)
        );
        let connection: Value = serde_json::from_slice(
            &std::fs::read(store.home().join("bridge-connection.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(connection["remoteHost"], "127.0.0.1:2222");
        assert_eq!(
            connection["tunnel"],
            json!({"ssh":"PUBLIC-USER@PUBLIC-HOST","remotePort":2222,"localPort":port,"identity":"PUBLIC identity.pem","extraArgs":"-p 2222"})
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_that_cannot_publish_its_owner_or_readiness_shuts_down() {
        for (file, message) in [
            ("bridge-host-owner.json", "Bridge owner publication failed"),
            (
                "bridge-host-ready.json",
                "Bridge readiness publication failed",
            ),
        ] {
            let (home, store, env, bind) = bridge_home();
            // A directory in the record's place makes its atomic replacement fail.
            std::fs::create_dir_all(store.home().join(file)).unwrap();
            let error = run(
                &json!({"bind":bind}),
                store.clone(),
                home.path().into(),
                env,
                &CancellationToken::new(),
            )
            .await
            .unwrap_err()
            .to_string();
            assert_eq!(error, format!("{message}; shutdown: Ok(())"));
            // The host was shut down: nothing listens on its port any more.
            assert!(std::net::TcpStream::connect(&bind).is_err(), "{file}");
        }
    }
    #[test]
    #[ignore = "subprocess-only start-gated bridge host fixture"]
    fn gated_host_fixture() {
        let home = PathBuf::from(std::env::var_os("ALCUIN_PUBLIC_BRIDGE_HOME").unwrap());
        let env = Environment::from_iter([
            ("HOME".into(), home.to_string_lossy().into_owned()),
            ("USERPROFILE".into(), home.to_string_lossy().into_owned()),
            ("ORACLE_BRIDGE_START_GATE".into(), "1".into()),
        ]);
        let options =
            json!({"respawn":true,"bind":std::env::var("ALCUIN_PUBLIC_BRIDGE_BIND").unwrap()});
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run(
                &options,
                SessionStore::new(home.join("oracle")),
                home,
                env,
                &CancellationToken::new(),
            ))
            .unwrap();
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_gated_host_publishes_readiness_only_after_its_parent_commits_the_handoff() {
        use tokio::io::AsyncWriteExt;
        for commit in [true, false] {
            let (home, store, _, bind) = bridge_home();
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "bridge_host::tests::gated_host_fixture",
                    "--ignored",
                    "--nocapture",
                ])
                .env_clear()
                .envs(with_profile_output(Environment::new()))
                .env("ALCUIN_PUBLIC_BRIDGE_HOME", home.path())
                .env("ALCUIN_PUBLIC_BRIDGE_BIND", &bind)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let identity = crate::process::ProcessIdentity::read(child.id().unwrap())
                .unwrap()
                .unwrap();
            let mut gate = serde_json::to_vec(&identity).unwrap();
            gate.push(b'\n');
            if commit {
                gate.extend_from_slice(b"commit\n");
            }
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(&gate).await.unwrap();
            drop(stdin);
            if commit {
                let ready = ready_file(&store).await;
                assert_eq!(ready["processIdentity"], json!(identity));
                unsafe {
                    assert_eq!(libc::kill(identity.pid as i32, libc::SIGTERM), 0);
                }
            }
            let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), commit, "{stderr}");
            let owner: Value = serde_json::from_slice(
                &std::fs::read(store.home().join("bridge-host-owner.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(owner["processIdentity"], json!(identity));
            if !commit {
                assert!(
                    stderr.contains("Background bridge handoff was not committed"),
                    "{stderr}"
                );
                assert!(!store.home().join("bridge-host-ready.json").exists());
            }
        }
    }
    /// A zombie leader with a live member is not a zombie group, so EPERM there still fails.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_group_with_a_live_member_is_not_a_zombie_group() {
        use std::os::unix::process::CommandExt;
        let mut leader = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 & exit 0"])
            .process_group(0)
            .spawn()
            .unwrap();
        let group = leader.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // The leader exits at once and stays a zombie until it is reaped; its sleep lives on.
        while crate::process::ProcessIdentity::read(group)
            .unwrap()
            .is_some()
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!zombie_group(group));
        // SAFETY: kill takes no pointers; the group is the one this test started.
        assert_eq!(unsafe { libc::kill(-(group as i32), libc::SIGKILL) }, 0);
        while !zombie_group(group) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        leader.wait().unwrap();
    }
    #[test]
    fn credentials_rotate_except_for_internal_respawn_and_artifacts_remain_private() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("nested/bridge.json");
        let first = token(None, false, &path);
        let connection = write_connection(
            &path,
            json!({"remoteHost":"127.0.0.1:9473","remoteToken":first}),
        )
        .unwrap();
        assert_eq!(token(None, true, &path), first);
        assert_ne!(token(None, false, &path), first);
        assert_ne!(token(Some("auto"), true, &path), first);
        assert_eq!(
            token(Some(" PUBLIC explicit "), false, &path),
            "PUBLIC explicit"
        );
        let second = write_connection(
            &path,
            json!({"remoteHost":"127.0.0.1:9474","remoteToken":"PUBLIC next"}),
        )
        .unwrap();
        assert_eq!(second["createdAt"], connection["createdAt"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            split_args(" -o 'PUBLIC value'  -p \"22\" "),
            ["-o", "PUBLIC value", "-p", "22"]
        );
        let env = Environment::from_iter([
            ("ORACLE_REMOTE_TOKEN".into(), "PUBLIC secret".into()),
            ("ORACLE_REMOTE_HOST".into(), "PUBLIC-host:123".into()),
            ("HOME".into(), "PUBLIC-home".into()),
            ("SSH_AUTH_SOCK".into(), "PUBLIC-agent-socket".into()),
            ("LIGHTHOUSE_CHROMIUM_PATH".into(), "PUBLIC-browser".into()),
        ]);
        assert_eq!(child_environment(&env).len(), 3);
        assert_eq!(
            child_environment(&env)["LIGHTHOUSE_CHROMIUM_PATH"],
            "PUBLIC-browser"
        );
        assert_eq!(
            child_environment(&env)["SSH_AUTH_SOCK"],
            "PUBLIC-agent-socket"
        );
    }
    #[test]
    #[ignore = "subprocess-only reverse tunnel lifecycle fixture"]
    fn tunnel_child_fixture() {
        if let Some(socket) = std::env::var_os("SSH_AUTH_SOCK") {
            std::fs::write(
                PathBuf::from(std::env::var_os("ALCUIN_PUBLIC_TUNNEL_MARKER").unwrap())
                    .with_extension("agent"),
                socket.to_string_lossy().as_bytes(),
            )
            .unwrap();
        }
        // Publish readiness only after every fixture marker is complete.
        storage::atomic_bytes(
            &PathBuf::from(std::env::var_os("ALCUIN_PUBLIC_TUNNEL_MARKER").unwrap()),
            std::process::id().to_string().as_bytes(),
        )
        .unwrap();
        use std::io::Write;
        let path = PathBuf::from(std::env::var_os("ALCUIN_PUBLIC_TUNNEL_MARKER").unwrap())
            .with_extension("attempts");
        let mut attempts = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(attempts, "{}", std::process::id()).unwrap();
        // An exiting attempt fails at once; any other runs until its tunnel stops it.
        let exiting = std::env::var_os("ALCUIN_PUBLIC_TUNNEL_EXIT").is_some();
        std::thread::sleep(Duration::from_secs(if exiting { 0 } else { 30 }));
        std::process::exit(7);
    }
    #[test]
    #[ignore = "subprocess-only SSH proxy and startup tree fixture"]
    fn tunnel_proxy_fixture() {
        use std::io::Read;
        // A startup owner closes this gate once the process is its own; a tunnel's is empty.
        std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
        let marker = PathBuf::from(std::env::var_os("ALCUIN_PUBLIC_TUNNEL_MARKER").unwrap());
        std::fs::write(
            marker.with_extension("root"),
            std::process::id().to_string(),
        )
        .unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "bridge_host::tests::tunnel_child_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
            .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
            .env("ALCUIN_PUBLIC_TUNNEL_MARKER", &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _descendant = command.spawn().unwrap();
        // A natural attempt exits whilst its descendant lives; any other runs until stopped.
        let natural = std::env::var_os("ALCUIN_PUBLIC_TUNNEL_NATURAL").is_some();
        std::thread::sleep(Duration::from_millis(if natural { 500 } else { 30_000 }));
        std::process::exit(7);
    }
    #[tokio::test]
    async fn tunnel_proxy_descendants_exit_on_cancellation_and_before_restart() {
        for natural in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let marker = home.path().join("proxy.pid");
            let mut env = with_profile_output(Environment::from_iter([(
                "ALCUIN_PUBLIC_TUNNEL_MARKER".into(),
                marker.to_string_lossy().into_owned(),
            )]));
            if natural {
                env.insert("ALCUIN_PUBLIC_TUNNEL_NATURAL".into(), "1".into());
            }
            env.extend(std::env::var("SystemRoot").map(|root| ("SystemRoot".to_owned(), root)));
            let cancel = CancellationToken::new();
            let _cancel_on_failure = cancel.clone().drop_guard();
            let task = tokio::spawn(reverse_tunnel(
                std::env::current_exe().unwrap(),
                vec![
                    "--exact".into(),
                    "bridge_host::tests::tunnel_proxy_fixture".into(),
                    "--ignored".into(),
                    "--nocapture".into(),
                ],
                env,
                home.path().into(),
                cancel.clone(),
            ));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let descendant = loop {
                if let Some(pid) = std::fs::read_to_string(&marker)
                    .ok()
                    .and_then(|text| text.parse().ok())
                    && let Some(identity) = crate::process::ProcessIdentity::read(pid).unwrap()
                {
                    break identity;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            if !natural {
                cancel.cancel();
            }
            while descendant.liveness() == crate::process::Liveness::Alive {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "SSH proxy survived its attempt"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(6), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(descendant.liveness(), crate::process::Liveness::Dead);
        }
    }
    #[tokio::test]
    async fn immediately_exiting_tunnel_attempts_back_off_and_restart() {
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join("fast.pid");
        let mut env = with_profile_output(Environment::from_iter([
            (
                "ALCUIN_PUBLIC_TUNNEL_MARKER".into(),
                marker.to_string_lossy().into_owned(),
            ),
            ("ALCUIN_PUBLIC_TUNNEL_EXIT".into(), "1".into()),
            ("SSH_AUTH_SOCK".into(), "PUBLIC-exiting-agent".into()),
        ]));
        env.extend(std::env::var("SystemRoot").map(|root| ("SystemRoot".to_owned(), root)));
        let cancel = CancellationToken::new();
        let _cancel_on_failure = cancel.clone().drop_guard();
        let task = tokio::spawn(reverse_tunnel(
            std::env::current_exe().unwrap(),
            vec![
                "--exact".into(),
                "bridge_host::tests::tunnel_child_fixture".into(),
                "--ignored".into(),
                "--nocapture".into(),
            ],
            env,
            home.path().into(),
            cancel.clone(),
        ));
        // Each attempt starts this whole test binary as the fake SSH child, so two attempts and
        // the 1 s backoff can take several seconds under a parallel suite. The bound only stops
        // a hang; the backoff itself is not timed here.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            // The second attempt records itself just before it exits, so cancel only once it
            // has exited: the tunnel's SIGKILL would otherwise land whilst the instrumented
            // child writes its coverage profile and leave a truncated .profraw that fails the
            // coverage report. The next attempt waits out a 2 s backoff, so nothing is running.
            if let Ok(text) = std::fs::read_to_string(marker.with_extension("attempts"))
                && let Some(second) = text
                    .split_inclusive('\n')
                    .nth(1)
                    .and_then(|line| line.strip_suffix('\n'))
                    .and_then(|pid| pid.parse().ok())
                && crate::process::ProcessIdentity::read(second)
                    .is_ok_and(|identity| identity.is_none())
            {
                break;
            }
            assert!(
                !task.is_finished(),
                "Fast SSH failure incorrectly stopped the host tunnel task"
            );
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(6), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // The last attempt saw the agent socket its environment named.
        assert_eq!(
            std::fs::read_to_string(marker.with_extension("agent")).unwrap(),
            "PUBLIC-exiting-agent"
        );
    }
    #[tokio::test]
    async fn failed_or_dropped_startup_reaps_the_owned_process_tree() {
        use std::io::Write;
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join("descendant.pid");
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "bridge_host::tests::tunnel_proxy_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
            .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
            .env("ALCUIN_PUBLIC_TUNNEL_MARKER", &marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Its own process group, as the background host's, without a pre-exec hook whose
        // coverage counters the exec discards.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        #[cfg(windows)]
        let job = startup_job::Job::new().unwrap();
        let mut owner = StartingHost {
            child: Some(command.spawn().unwrap()),
            armed: true,
            #[cfg(windows)]
            job,
        };
        let root = crate::process::ProcessIdentity::read(owner.child.as_ref().unwrap().id())
            .unwrap()
            .unwrap();
        #[cfg(windows)]
        owner.job.assign(owner.child.as_ref().unwrap()).unwrap();
        let mut gate = owner.child.as_mut().unwrap().stdin.take().unwrap();
        gate.write_all(b"ready").unwrap();
        drop(gate);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let descendant = loop {
            if let Some(pid) = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.parse().ok())
                && let Some(identity) = crate::process::ProcessIdentity::read(pid).unwrap()
            {
                break identity;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        drop(owner);
        assert_eq!(root.liveness(), crate::process::Liveness::Dead);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while descendant.liveness() == crate::process::Liveness::Alive {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(descendant.liveness(), crate::process::Liveness::Dead);
    }
    #[tokio::test]
    async fn tunnel_cancellation_reaps_its_exact_running_child() {
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join("child.pid");
        let mut env = Environment::from_iter([(
            "ALCUIN_PUBLIC_TUNNEL_MARKER".into(),
            marker.to_string_lossy().into_owned(),
        )]);
        env.insert("SSH_AUTH_SOCK".into(), "PUBLIC-agent-socket".into());
        env.extend(std::env::var("SystemRoot").map(|root| ("SystemRoot".to_owned(), root)));
        let cancel = CancellationToken::new();
        let task = tokio::spawn(reverse_tunnel(
            std::env::current_exe().unwrap(),
            vec![
                "--exact".into(),
                "bridge_host::tests::tunnel_child_fixture".into(),
                "--ignored".into(),
                "--nocapture".into(),
            ],
            env,
            home.path().into(),
            cancel.clone(),
        ));
        let _cancel_on_drop = cancel.clone().drop_guard();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let identity = loop {
            if let Some(pid) = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.parse().ok())
                && let Some(identity) = crate::process::ProcessIdentity::read(pid).unwrap()
            {
                break identity;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Tunnel child did not start"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(
            std::fs::read_to_string(marker.with_extension("agent")).unwrap(),
            "PUBLIC-agent-socket"
        );
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(6), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(identity.liveness(), crate::process::Liveness::Dead);
    }
    #[tokio::test]
    async fn bridge_host_helpers_cover_setsid_cleanup_polling_and_gated_driver() {
        #[cfg(unix)]
        {
            check_setsid(0).unwrap();
            assert!(check_setsid(-1).is_err());
            check_kill_group_error(std::io::Error::from_raw_os_error(libc::ESRCH), false).unwrap();
            check_kill_group_error(std::io::Error::from_raw_os_error(libc::EPERM), true).unwrap();
            assert!(
                check_kill_group_error(std::io::Error::from_raw_os_error(libc::EPERM), false)
                    .is_err()
            );
        }

        let cancel = CancellationToken::new();
        let expired = tokio::time::Instant::now() - Duration::from_secs(1);
        assert!(
            wait_health_poll(expired, &cancel, Duration::from_millis(1))
                .await
                .is_err()
        );
        let live = tokio::time::Instant::now() + Duration::from_secs(5);
        wait_health_poll(live, &cancel, Duration::from_millis(1))
            .await
            .unwrap();
        cancel.cancel();
        assert!(
            wait_health_poll(live, &cancel, Duration::from_millis(50))
                .await
                .is_err()
        );

        let err = finish_startup_failure_cleanup(
            anyhow::anyhow!("root"),
            Err(anyhow::anyhow!("tree")),
            Ok(Err(std::io::Error::other("io"))),
        );
        assert!(
            err.to_string()
                .contains("Background descendant cleanup failed")
        );
        let elapsed = tokio::time::timeout(
            Duration::ZERO,
            std::future::pending::<std::io::Result<std::process::ExitStatus>>(),
        )
        .await;
        let err = finish_startup_failure_cleanup(anyhow::anyhow!("root"), Ok(()), elapsed);
        assert!(err.to_string().contains("background cleanup failed"));

        #[cfg(unix)]
        let child = std::process::Command::new("sleep")
            .arg("0.05")
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let child = std::process::Command::new("cmd")
            .args(["/C", "ping -n 2 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            reap_background_child(child, Duration::from_millis(5)),
        )
        .await
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let (bg_home, bg_store, bg_env, bg_bind) = bridge_home();
            let sleeper = bg_home.path().join("slow-bridge");
            std::fs::write(&sleeper, "#!/bin/sh\nexec sleep 5\n").unwrap();
            std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o700)).unwrap();
            let bg_cancel = CancellationToken::new();
            let trigger = bg_cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                trigger.cancel();
            });
            let conn_path = bg_home.path().join("connection.json");
            let err = background_with_exe(
                &sleeper,
                &json!({"bind": bg_bind}),
                &bg_store,
                bg_home.path(),
                &bg_env,
                &conn_path,
                &json!({}),
                &json!({}),
                &bg_cancel,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("Background bridge startup cancelled"),
                "{err:#}"
            );
        }

        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let inner: crate::remote_host::RunDriver =
            std::sync::Arc::new(|_| Box::pin(async { anyhow::bail!("driver invoked") }));
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let gated = gated_driver(inner, sem.clone());
        let ctx = crate::remote_host::RunContext::fixture("r1", json!({}), store.clone());
        ctx.cancel.cancel();
        assert!(
            gated(ctx)
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("Bridge startup cancelled before run admission")
        );
        sem.add_permits(1);
        let ctx2 = crate::remote_host::RunContext::fixture("r2", json!({}), store.clone());
        assert!(
            gated(ctx2)
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("driver invoked")
        );

        let conn = home.path().join("connection.json");
        let err = background(
            &json!({"bind": "bad/host:9473"}),
            &store,
            home.path(),
            &Environment::default(),
            &conn,
            &json!({}),
            &json!({}),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Invalid remote host"), "{err:#}");

        let err = background(
            &json!({"bind": "0.0.0.0:9473"}),
            &store,
            home.path(),
            &Environment::default(),
            &conn,
            &json!({}),
            &json!({}),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Background bridge"), "{err:#}");
    }
}
#[cfg(unix)]
fn check_setsid(result: libc::c_int) -> std::io::Result<()> {
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}
#[cfg(unix)]
fn check_kill_group_error(error: std::io::Error, zombie_group: bool) -> Result<()> {
    if error.raw_os_error() != Some(libc::ESRCH) && !zombie_group {
        return Err(error).context("Cannot stop background process group");
    }
    Ok(())
}
async fn wait_health_poll(
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    interval: Duration,
) -> Result<()> {
    ensure!(
        tokio::time::Instant::now() < deadline,
        "Background bridge host did not become healthy"
    );
    tokio::select! {
        biased;
        _ = cancel.cancelled() => anyhow::bail!("Background bridge startup cancelled"),
        _ = tokio::time::sleep(interval) => Ok(()),
    }
}
fn finish_startup_failure_cleanup(
    error: anyhow::Error,
    tree_cleanup: Result<()>,
    cleanup: std::result::Result<
        std::io::Result<std::process::ExitStatus>,
        tokio::time::error::Elapsed,
    >,
) -> anyhow::Error {
    if let Err(cleanup) = tree_cleanup {
        return error.context(format!("Background descendant cleanup failed: {cleanup:#}"));
    }
    match cleanup {
        Ok(Ok(_)) => error,
        other => anyhow::anyhow!("{error}; background cleanup failed: {other:?}"),
    }
}
async fn reap_background_child(mut child: std::process::Child, interval: Duration) {
    while child.try_wait().is_ok_and(|status| status.is_none()) {
        tokio::time::sleep(interval).await;
    }
}
fn gated_driver(
    actual_driver: crate::remote_host::RunDriver,
    admission: std::sync::Arc<tokio::sync::Semaphore>,
) -> crate::remote_host::RunDriver {
    std::sync::Arc::new(move |context| {
        let actual_driver = actual_driver.clone();
        let admission = admission.clone();
        Box::pin(async move {
            let permit = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => anyhow::bail!("Bridge startup cancelled before run admission"),
                permit = admission.acquire_owned() => permit?,
            };
            drop(permit);
            actual_driver(context).await
        })
    })
}
#[cfg(test)]
#[path = "bridge_host_coverage2_tests.rs"]
mod coverage2_tests;
#[cfg(test)]
#[path = "bridge_host_coverage_tests.rs"]
mod coverage_tests;
