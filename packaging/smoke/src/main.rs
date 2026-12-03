//! Runs a packaged `alcuin` and `alcuin-mcp` in a scratch home: the version, an offline dry run
//! and the MCP handshake with its tool list.
//!
//! Usage: `alcuin-smoke <folder holding both> <version> [mcp]`

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, ExitStatus, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static NEXT_SCRATCH_ID: AtomicU64 = AtomicU64::new(0);

const TOOLS: [&str; 5] = ["consult", "ground", "project_sources", "sessions", "wait"];
const MCP_TIMEOUT: Duration = Duration::from_secs(60);
const MCP_INPUT: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    "\n",
);

fn main() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let (dir, version, mcp) = match args.as_slice() {
        [dir, version] => (dir.as_str(), version.as_str(), None),
        [dir, version, mcp] => (
            dir.as_str(),
            version.as_str(),
            Some(Path::new(mcp.as_str())),
        ),
        _ => {
            eprintln!("Usage: alcuin-smoke <folder holding alcuin and alcuin-mcp> <version> [mcp]");
            return ExitCode::from(2);
        }
    };
    match smoke(Path::new(dir), version, mcp) {
        Ok(()) => {
            println!("smoke test passed: {dir}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("smoke test failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn smoke(dir: &Path, version: &str, mcp: Option<&Path>) -> Result<(), String> {
    let dir = fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let exe = if dir.join("alcuin.exe").is_file() {
        ".exe"
    } else {
        ""
    };
    let cli = dir.join(format!("alcuin{exe}"));
    let mcp = match mcp {
        Some(path) => fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?,
        None => dir.join(format!("alcuin-mcp{exe}")),
    };
    let home = scratch_home()?;
    let command = |program: &Path| {
        let mut command = Command::new(program);
        command
            .current_dir(&home)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("ORACLE_HOME_DIR", home.join(".oracle"))
            .env("ORACLE_DISABLE_NOTIFICATIONS", "1");
        command
    };

    let reported = stdout(&run(command(&cli).arg("--version"))?).replace('\r', "");
    let reported = reported.trim_end_matches('\n');
    if reported != version {
        return Err(format!(
            "alcuin --version printed {reported:?}, not {version:?}"
        ));
    }

    fs::write(home.join("smoke.rs"), "pub fn smoke() {}\n").map_err(|e| e.to_string())?;
    let dry_run = stdout(&run(command(&cli).args([
        "--dry-run",
        "summary",
        "--files-report",
        "-p",
        "Smoke test",
        "--file",
        "smoke.rs",
    ]))?);
    print!("{dry_run}");
    for expected in [format!("Alcuin ({version})"), "smoke.rs".to_owned()] {
        if !dry_run.contains(&expected) {
            return Err(format!("the dry run does not mention {expected:?}"));
        }
    }

    let replies = handshake(command(&mcp), &home.join("mcp.jsonl"))?;
    let server = format!(r#""serverInfo":{{"name":"alcuin-mcp","version":"{version}"}}"#);
    if !replies.contains(&server) {
        return Err(format!("alcuin-mcp did not answer with {server}"));
    }
    for tool in TOOLS {
        if !replies.contains(&format!(r#"{{"name":"{tool}""#)) {
            return Err(format!("alcuin-mcp does not list the {tool} tool"));
        }
    }
    // Kept on failure for inspection, as the error says nothing about its contents.
    let _ = fs::remove_dir_all(&home);
    Ok(())
}

/// A new, empty folder under the system temporary folder.
fn scratch_home() -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let seq = NEXT_SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
    let home =
        std::env::temp_dir().join(format!("alcuin-smoke-{}-{nanos}-{seq}", std::process::id()));
    fs::create_dir(&home).map_err(|e| format!("{}: {e}", home.display()))?;
    Ok(home)
}

/// Runs `command` to completion and fails unless it exits 0, printing what it wrote to stdout
/// first so a failure shows it.
fn run(command: &mut Command) -> Result<Output, String> {
    let output = command
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("{:?}: {e}", command.get_program()))?;
    if !output.status.success() {
        print!("{}", stdout(&output));
        return Err(format!(
            "{:?} {:?} exited with {}",
            command.get_program(),
            command.get_args().collect::<Vec<_>>(),
            output.status
        ));
    }
    Ok(output)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Sends the MCP handshake and tool listing, closes stdin and returns what the server wrote to
/// `out` before it exited. Its stdout goes to that file, not a pipe, so a process it leaves
/// running cannot hold the step open. A server still running after `MCP_TIMEOUT` is killed and
/// fails.
fn handshake(mut command: Command, out: &Path) -> Result<String, String> {
    let file = fs::File::create(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(file)
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("alcuin-mcp: {e}"))?;
    let deadline = Instant::now() + MCP_TIMEOUT;
    // The input is far smaller than a pipe's buffer, so this write cannot wait on the server.
    let written = child
        .stdin
        .take()
        .ok_or("alcuin-mcp has no stdin")?
        .write_all(MCP_INPUT.as_bytes());
    let status = wait_for_server(&mut child, deadline)?;
    written.map_err(|e| format!("writing to alcuin-mcp: {e}"))?;
    if !status.success() {
        return Err(format!("alcuin-mcp exited with {status}"));
    }
    fs::read_to_string(out).map_err(|e| format!("{}: {e}", out.display()))
}

fn wait_for_server(child: &mut Child, deadline: Instant) -> Result<ExitStatus, String> {
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "alcuin-mcp still running after {} s",
                MCP_TIMEOUT.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tool_list {
    /// Tool names from a pretty-printed list whose entries start `<indent>"name": "`.
    fn names(text: &str, indent: &str) -> Vec<String> {
        let prefix = format!("{indent}\"name\": \"");
        let mut names = text
            .lines()
            .filter_map(|line| line.strip_prefix(&prefix)?.split('"').next())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    /// The smoke test checks every tool the server lists and the bundle declares, so a new tool
    /// cannot ship without its check.
    #[test]
    fn checks_every_tool_the_server_lists_and_the_bundle_declares() {
        let mut checked = super::TOOLS.map(str::to_owned).to_vec();
        checked.sort();
        let fixture = include_str!("../../../fixtures/mcp-tools.json");
        let manifest = include_str!("../../mcpb/manifest.json");
        let listed = names(fixture, "      ");
        let declared = names(manifest, "    { ");
        // Every tool has one input schema and one manifest entry, so an entry laid out
        // differently from the rest cannot drop out of the comparison unnoticed.
        assert_eq!(listed.len(), fixture.matches("\"inputSchema\"").count());
        let entries = manifest
            .lines()
            .filter(|line| line.contains("{ \"name\"") && line.contains("\"description\""))
            .count();
        assert_eq!(declared.len(), entries);
        assert_eq!(checked, listed, "fixtures/mcp-tools.json");
        assert_eq!(checked, declared, "packaging/mcpb/manifest.json");
    }

    #[test]
    fn bundle_manifest_and_launcher_declare_all_platforms() {
        let manifest = include_str!("../../mcpb/manifest.json");
        for expected in [
            r#""entry_point": "server/alcuin-mcp""#,
            r#""command": "${__dirname}/server/alcuin-mcp""#,
            r#""darwin": { "command": "${__dirname}/server/alcuin-mcp" }"#,
            r#""win32": { "command": "${__dirname}/server/win32-x64/alcuin-mcp.exe" }"#,
            r#""platforms": ["win32", "linux", "darwin"]"#,
        ] {
            assert!(
                manifest.contains(expected),
                "packaging/mcpb/manifest.json missing {expected}"
            );
        }
        let launcher = include_str!("../../mcpb/server/alcuin-mcp");
        assert!(launcher.starts_with("#!/bin/sh\n"));
        assert!(!launcher.contains('\r'), "bundle launcher must use LF");
    }

    #[test]
    fn scratch_home_creates_distinct_directories() {
        let first = super::scratch_home().unwrap();
        let second = super::scratch_home().unwrap();
        assert_ne!(first, second);
        assert!(first.is_dir());
        assert!(second.is_dir());
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // A concurrent spawn can inherit a writable fixture descriptor and make its exec fail with ETXTBSY.
    fn process_fixture() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_script(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A server that answers and exits, leaving a process that holds its stdout, still passes
    /// at once, as the Bash version did with `timeout 60 alcuin-mcp > mcp.jsonl`. A handshake
    /// that waited for the stdout to close would take the 3 s the leftover process sleeps.
    #[test]
    fn a_process_the_server_leaves_running_does_not_hold_the_handshake() {
        let _fixture = process_fixture();
        let home = scratch_home().unwrap();
        let server = home.join("PUBLIC-mcp");
        write_script(
            &server,
            "#!/bin/sh\ncat > /dev/null\necho PUBLIC-replies\nsleep 3 2> /dev/null &\nexit 0\n",
        );
        let started = Instant::now();
        let replies = handshake(Command::new(&server), &home.join("mcp.jsonl")).unwrap();
        assert_eq!(replies, "PUBLIC-replies\n");
        assert!(
            started.elapsed() < Duration::from_millis(1_500),
            "{:?}",
            started.elapsed()
        );
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_server_still_running_at_the_deadline_is_killed_and_reaped() {
        use std::os::unix::process::ExitStatusExt;

        let _fixture = process_fixture();
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let outcome = wait_for_server(&mut child, Instant::now());
        let still_exists = Command::new("kill")
            .args(["-0", &child.id().to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        let status = child.wait().unwrap();
        assert_eq!(outcome.unwrap_err(), "alcuin-mcp still running after 60 s");
        assert!(!still_exists, "server still present after the timeout");
        assert_eq!(status.signal(), Some(9));
    }

    #[test]
    fn bundle_launcher_selects_binary_by_os_and_arch_and_fails_closed() {
        let _fixture = process_fixture();
        let root = scratch_home().unwrap();
        let bin = root.join("bin");
        write_script(
            &bin.join("uname"),
            "#!/bin/sh\ncase \"$1\" in\n-s) printf '%s\\n' \"$TEST_UNAME_S\" ;;\n-m) printf '%s\\n' \"$TEST_UNAME_M\" ;;\n*) exit 2 ;;\nesac\n",
        );
        let server_dir = root.join("with spaces").join("server");
        let launcher = server_dir.join("alcuin-mcp");
        write_script(&launcher, include_str!("../../mcpb/server/alcuin-mcp"));
        for target in ["linux-x64", "linux-arm64", "darwin-arm64"] {
            write_script(
                &server_dir.join(target).join("alcuin-mcp"),
                &format!("#!/bin/sh\nprintf '{target}|%s|%s\\n' \"${{1:-}}\" \"${{2:-}}\"\n"),
            );
        }

        let run_case = |os: &str, arch: &str, args: &[&str]| {
            Command::new(&launcher)
                .env_clear()
                .env("PATH", &bin)
                .env("TEST_UNAME_S", os)
                .env("TEST_UNAME_M", arch)
                .args(args)
                .output()
                .unwrap()
        };

        for (os, arch, target) in [
            ("Linux", "x86_64", "linux-x64"),
            ("Linux", "amd64", "linux-x64"),
            ("Linux", "aarch64", "linux-arm64"),
            ("Linux", "arm64", "linux-arm64"),
            ("Darwin", "arm64", "darwin-arm64"),
            ("Darwin", "aarch64", "darwin-arm64"),
        ] {
            let output = run_case(os, arch, &["--flag", "two words"]);
            assert!(output.status.success(), "{os} {arch}: {:?}", output.stderr);
            assert_eq!(stdout(&output), format!("{target}|--flag|two words\n"));
        }

        let zero_args = run_case("Darwin", "arm64", &[]);
        assert!(zero_args.status.success());
        assert_eq!(stdout(&zero_args), "darwin-arm64||\n");

        for (os, arch, expected) in [
            ("Darwin", "x86_64", "Apple silicon only"),
            ("Darwin", "amd64", "Apple silicon only"),
            ("Linux", "armv7l", "unsupported processor: armv7l"),
            ("FreeBSD", "x86_64", "unsupported operating system: FreeBSD"),
        ] {
            let output = run_case(os, arch, &[]);
            assert_eq!(output.status.code(), Some(1), "{os} {arch}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(expected), "{os} {arch}: {stderr}");
        }

        fs::remove_file(server_dir.join("linux-arm64").join("alcuin-mcp")).unwrap();
        let missing = run_case("Linux", "aarch64", &[]);
        assert_eq!(missing.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&missing.stderr).contains("missing server binary"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn smoke_runs_an_explicit_mcp_launcher_outside_the_cli_folder() {
        let _fixture = process_fixture();
        let root = scratch_home().unwrap();
        let cli_dir = root.join("linux-arm64");
        write_script(
            &cli_dir.join("alcuin"),
            "#!/bin/sh\ncase \"$1\" in\n--version) echo 9.8.7 ;;\n*) echo 'Alcuin (9.8.7) smoke.rs' ;;\nesac\n",
        );
        let launcher = root.join("server").join("alcuin-mcp");
        write_script(
            &launcher,
            "#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"serverInfo\":{\"name\":\"alcuin-mcp\",\"version\":\"9.8.7\"}}}' '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"consult\"},{\"name\":\"ground\"},{\"name\":\"project_sources\"},{\"name\":\"sessions\"},{\"name\":\"wait\"}]}}'\n",
        );
        smoke(&cli_dir, "9.8.7", Some(&launcher)).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }
}
