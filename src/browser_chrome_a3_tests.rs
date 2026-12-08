#![cfg(target_os = "linux")]

use super::*;
use crate::cdp::fake::{self, Reply};
use serde_json::json;
use std::io::BufRead;
use std::os::unix::fs::{PermissionsExt, symlink};

// A hang guard only: no test here waits for it to expire.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

fn environment(home: &Path, tmp: &Path) -> Environment {
    Environment::from([
        ("HOME".into(), home.to_string_lossy().into_owned()),
        ("TMPDIR".into(), tmp.to_string_lossy().into_owned()),
    ])
}

fn launch_options(root: &Path) -> ChromeLaunch {
    ChromeLaunch {
        executable: std::env::current_exe().unwrap(),
        cwd: root.to_owned(),
        environment: environment(root, root),
        debug_port: None,
        timeout: IO_TIMEOUT,
        keep_browser: false,
        headless: false,
        hide_window: false,
        keep_window_behind: false,
        borrow_profile_owner: false,
    }
}

fn closed_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

/// A copied shell named `chrome` that names `profile` on its command line until stdin closes.
fn fake_owner(root: &Path, profile: &Path) -> std::process::Child {
    let chrome = root.join("chrome");
    fs::copy("/bin/bash", &chrome).unwrap();
    let mut owner = Command::new(&chrome)
        .arg("-c")
        .arg("echo ready; read -r _")
        .arg(format!("--user-data-dir={}", profile.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    std::io::BufReader::new(owner.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    owner
}

fn end_owner(mut owner: std::process::Child) {
    drop(owner.stdin.take());
    owner.wait().unwrap();
}

fn launch_record(profile: &Path, process: ProcessIdentity) -> LaunchRecord {
    let executable = std::env::current_exe().unwrap();
    LaunchRecord {
        version: 1,
        process_identity: process,
        profile_identity: NativeEntry::open(profile, true).unwrap().identity,
        executable_identity: NativeEntry::open(&executable, false).unwrap().identity,
        executable,
        headless: false,
        endpoint: None,
        extra: serde_json::Map::new(),
    }
}

async fn launch_remote_in(
    lock: &Path,
    config: Value,
    port: u16,
    deadline: Instant,
) -> anyhow::Error {
    let cancel = CancellationToken::new();
    TEST_STARTUP_LOCK
        .scope(lock.to_owned(), async move {
            launch_remote(
                &config,
                "127.0.0.1",
                port,
                anyhow::anyhow!("PUBLIC unreachable"),
                deadline,
                &cancel,
            )
            .await
        })
        .await
        .expect_err("A launcher with no DevTools endpoint attached")
}

#[tokio::test]
async fn a_launcher_that_cannot_start_reports_the_spawn_failure() {
    let root = tempfile::tempdir().unwrap();
    let launcher = root.path().join("PUBLIC-launch.sh");
    fs::write(&launcher, "#!/bin/sh\nexit 0\n").unwrap();
    // No execute bit: the file passes the absolute-file check but cannot be spawned.
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o600)).unwrap();
    let (_reserved, port) = closed_port();
    let error = launch_remote_in(
        &root.path().join("PUBLIC-startup.lock"),
        json!({"remoteChromeLauncher": launcher}),
        port,
        Instant::now() + IO_TIMEOUT,
    )
    .await;
    assert_eq!(
        error.to_string(),
        format!(
            "Unable to start remoteChromeLauncher {}",
            launcher.display()
        )
    );
    assert_eq!(
        error
            .root_cause()
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
}

#[tokio::test]
async fn a_launcher_that_never_opens_devtools_fails_at_the_deadline() {
    let root = tempfile::tempdir().unwrap();
    let launcher = root.path().join("PUBLIC-launch.sh");
    fs::write(&launcher, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let (_reserved, port) = closed_port();
    let started = std::time::Instant::now();
    let error = launch_remote_in(
        &root.path().join("PUBLIC-startup.lock"),
        json!({"remoteChromeLauncher": launcher}),
        port,
        // Long enough that the startup lock, probe and spawn finish before it on a loaded host.
        Instant::now() + Duration::from_secs(5),
    )
    .await;
    assert!(
        error.to_string().starts_with(&format!(
            "remoteChromeLauncher {} did not open DevTools on 127.0.0.1:{port}; one possible cause",
            launcher.display()
        )),
        "{error:#}"
    );
    assert!(
        started.elapsed() < IO_TIMEOUT,
        "The launcher wait outlived its deadline"
    );
}

#[test]
fn an_unplaced_profile_explains_that_occupancy_is_unknown() {
    let error = anyhow::Error::from(ProfileUnplaced);
    assert!(error.is::<ProfileUnplaced>());
    assert_eq!(
        error.to_string(),
        "A Chromium browser's profile cannot be established; profile occupancy is unknown"
    );
}

#[tokio::test]
async fn a_fresh_profile_under_a_home_dot_directory_moves_to_the_system_tmp() {
    let root = tempfile::tempdir().unwrap();
    // The configured base cannot hold a directory, so only the /tmp fallback reaches the launch.
    fs::write(root.path().join(".cache"), "PUBLIC-not-a-directory").unwrap();
    let env = environment(root.path(), &root.path().join(".cache/tmp"));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let config = json!({"chromePath": root.path().join("PUBLIC-missing-executable")});
    let error = ChromeConnection::configured(&config, &env, root.path(), IO_TIMEOUT, &cancel)
        .await
        .err()
        .expect("A cancelled fresh launch succeeded");
    assert_eq!(error.to_string(), "Chrome launch cancelled before bring-up");
    assert!(root.path().join(".cache").is_file());
}

#[tokio::test]
async fn a_manual_login_without_a_profile_directory_honours_the_refusal_switch() {
    let root = tempfile::tempdir().unwrap();
    let mut env = environment(root.path(), root.path());
    env.insert(crate::config::REFUSE_DEFAULT_PROFILE_ENV.into(), "1".into());
    let config = json!({"manualLogin": true});
    let error = ChromeConnection::configured(
        &config,
        &env,
        root.path(),
        IO_TIMEOUT,
        &CancellationToken::new(),
    )
    .await
    .err()
    .expect("The refused default profile was opened");
    assert_eq!(
        error.to_string(),
        format!(
            "{}=1 refuses the default signed-in browser profile; pass an explicit profile directory.",
            crate::config::REFUSE_DEFAULT_PROFILE_ENV
        )
    );
    assert!(!root.path().join(".oracle").exists());
}

#[tokio::test]
async fn attach_running_configuration_borrows_the_probed_browser() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("PUBLIC-attach-profile");
    let env = environment(root.path(), root.path());
    let cancel = CancellationToken::new();
    let remote = fake::browser(json!([]), |_| Reply::ok()).await;
    let config = json!({
        "attachRunning": true,
        "manualLoginProfileDir": profile,
        "remoteChrome": {"host": "127.0.0.1", "port": remote.port}
    });
    let configured = TEST_STARTUP_LOCK
        .scope(root.path().join("PUBLIC-startup.lock"), async {
            ChromeConnection::configured(&config, &env, root.path(), IO_TIMEOUT, &cancel).await
        })
        .await
        .unwrap();
    assert_eq!(
        configured.profile.path(),
        fs::canonicalize(&profile).unwrap()
    );
    assert!(configured.source_profile.is_none());
    assert_eq!(
        configured.notes,
        vec![format!(
            "Using explicit attach-running target 127.0.0.1:{}.",
            remote.port
        )]
    );
    let connection = configured.connection;
    assert!(connection.borrowed());
    assert!(!connection.owns_process());
    assert_eq!(connection.endpoint.port, remote.port);
    assert_eq!(connection.endpoint.browser_ws_endpoint, remote.browser_ws());
}

#[tokio::test]
async fn a_record_whose_owner_liveness_is_unknown_preserves_the_profile() {
    let root = tempfile::tempdir().unwrap();
    let profile = ProfileRegistry::open(&root.path().join("PUBLIC-profile")).unwrap();
    let mut unknown = ProcessIdentity::current().unwrap();
    unknown.pid = 0;
    assert_eq!(unknown.liveness(), Liveness::Unknown);
    let record_path = profile.path().join("oracle-chrome-native.json");
    atomic_json(&record_path, &launch_record(profile.path(), unknown)).unwrap();
    let error = ChromeConnection::launch_or_reuse(
        profile,
        launch_options(root.path()),
        &CancellationToken::new(),
    )
    .await
    .err()
    .expect("A record of unknown liveness was replaced");
    assert!(
        error.downcast_ref::<ChromeIdentityRefusal>().is_some(),
        "{error:#}"
    );
    assert_eq!(
        error.to_string(),
        "Chrome native process identity is unknown; preserving profile"
    );
    assert!(record_path.exists());
}

#[tokio::test]
async fn an_unrecorded_foreign_owner_needs_an_explicit_borrowed_attachment() {
    let root = tempfile::tempdir().unwrap();
    let profile = ProfileRegistry::open(&root.path().join("PUBLIC-profile")).unwrap();
    let owner = fake_owner(root.path(), profile.path());
    let result = ChromeConnection::launch_or_reuse(
        profile.clone(),
        launch_options(root.path()),
        &CancellationToken::new(),
    )
    .await;
    end_owner(owner);
    let error = result.err().expect("Launched over a foreign profile owner");
    assert!(
        error.downcast_ref::<ChromeIdentityRefusal>().is_some(),
        "{error:#}"
    );
    assert_eq!(
        error.to_string(),
        "A foreign Chrome process occupies this profile; use an explicit borrowed attachment"
    );
    assert!(!profile.path().join("oracle-chrome-native.json").exists());
}

#[test]
fn a_failed_fresh_profile_with_a_live_occupant_is_retained() {
    let root = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(root.path()).unwrap();
    let mut fresh = TemporaryProfile::create(&base).unwrap();
    fresh.launched();
    let path = fresh.path().to_owned();
    let mut dead = ProcessIdentity::current().unwrap();
    dead.pid = u32::MAX;
    dead.started_at_ms = 1.0;
    assert_eq!(dead.liveness(), Liveness::Dead);
    atomic_json(
        &path.join("oracle-chrome-native.json"),
        &launch_record(&path, dead),
    )
    .unwrap();
    let owner = fake_owner(&base, &path);
    let disposed = dispose_failed_fresh(fresh);
    end_owner(owner);
    assert!(!disposed, "A profile with a live occupant was disposed");
    assert!(path.join("oracle-chrome-native.json").exists());
}

#[test]
fn ending_an_already_exited_child_needs_no_kill() {
    let mut child = Command::new("/bin/true").spawn().unwrap();
    assert!(child.wait().unwrap().success());
    end_child(&mut child, Duration::from_secs(1)).unwrap();
    assert!(child.try_wait().unwrap().unwrap().success());
}

#[test]
fn an_unresolvable_relative_profile_argument_leaves_occupancy_unknown() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("PUBLIC-profile");
    fs::create_dir(&profile).unwrap();
    let process = root.path().join("PUBLIC-proc/14");
    fs::create_dir_all(&process).unwrap();
    symlink(root.path().join("chrome"), process.join("exe")).unwrap();
    fs::write(
        process.join("cmdline"),
        "chrome\0--user-data-dir=PUBLIC-a3-missing-relative-profile\0",
    )
    .unwrap();
    let error = profile_processes_at(&profile, &root.path().join("PUBLIC-proc")).unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[tokio::test]
async fn health_identity_with_the_running_image_still_needs_the_browser_to_own_its_profile() {
    let root = tempfile::tempdir().unwrap();
    let identity = ProcessIdentity::current().unwrap();
    let pid = identity.pid;
    let (browser, _peer) = fake::peer(IO_TIMEOUT, move |request| {
        assert_eq!(request.method, "SystemInfo.getProcessInfo");
        Reply::Result(json!({"processInfo": [{"type": "browser", "id": pid}]}))
    })
    .await;
    let endpoint = AttachmentEndpoint {
        host: "127.0.0.1".into(),
        port: 1,
        browser_ws_endpoint: "ws://127.0.0.1:1/devtools/browser/PUBLIC-unused".into(),
    };
    let mut connection = ChromeConnection::fixture(endpoint, browser, None, None);
    connection.identity = Some(identity);
    connection.profile = Some(ProfileRegistry::open(root.path()).unwrap());
    // The reported pid and running image match, so only the empty owner scan refuses.
    assert!(
        !connection
            .verify_health_identity(
                Some(&std::env::current_exe().unwrap()),
                IO_TIMEOUT,
                &CancellationToken::new()
            )
            .await
            .unwrap()
    );
}
