//! Native process identity. Unknown evidence never authorises cleanup.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Give detached children their own session so cleanup can address the whole group.
#[cfg(unix)]
pub(crate) fn detach_session(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the child only calls the async-signal-safe setsid and reads errno.
    unsafe {
        command.pre_exec(start_session);
    }
}

#[cfg(unix)]
fn start_session() -> std::io::Result<()> {
    // SAFETY: setsid takes no pointers and changes only the calling process.
    if unsafe { libc::setsid() } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Keeps this process's own standard handles out of every child it starts. Windows children
/// inherit all inheritable handles, so a detached worker or retained Chrome would otherwise hold
/// the caller's pipes open after this process exits; std duplicates inherited stdio per child.
/// Unix descriptors are already close-on-exec.
pub fn private_std_handles() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation},
            System::Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            },
        };
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: GetStdHandle borrows this process's handle; only its inherit flag changes.
            unsafe {
                let handle = GetStdHandle(id);
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessIdentity {
    pub pid: u32,
    pub started_at_ms: f64,
    #[serde(with = "native_ticks")]
    pub native_start: u64,
}

mod native_ticks {
    use serde::{
        Deserializer, Serializer,
        de::{Error, Visitor},
    };
    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        struct ExactStart;
        impl Visitor<'_> for ExactStart {
            type Value = u64;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a decimal native start string or a safe legacy integer")
            }
            fn visit_str<E: Error>(self, value: &str) -> Result<u64, E> {
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(E::custom("Invalid native process start identity"));
                }
                value.parse().map_err(E::custom)
            }
            fn visit_u64<E: Error>(self, value: u64) -> Result<u64, E> {
                if value > 9_007_199_254_740_991 {
                    return Err(E::custom(
                        "Numeric native identity is ambiguous across legacy readers",
                    ));
                }
                Ok(value)
            }
        }
        deserializer.deserialize_any(ExactStart)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Liveness {
    Alive,
    Dead,
    Unknown,
}

impl ProcessIdentity {
    pub fn current() -> Result<Self> {
        Self::read(std::process::id())?.context("Unable to establish current process identity")
    }
    pub fn liveness(&self) -> Liveness {
        self.liveness_with(Self::read)
    }
    fn liveness_with(&self, read: impl FnOnce(u32) -> Result<Option<Self>>) -> Liveness {
        if self.pid == 0
            || self.native_start == 0
            || !self.started_at_ms.is_finite()
            || self.started_at_ms <= 0.0
        {
            return Liveness::Unknown;
        }
        match read(self.pid) {
            Ok(Some(actual)) if actual.native_start == self.native_start => Liveness::Alive,
            Ok(_) => Liveness::Dead,
            Err(_) => Liveness::Unknown,
        }
    }
    #[cfg(target_os = "linux")]
    pub fn read(pid: u32) -> Result<Option<Self>> {
        Self::read_in(std::path::Path::new("/proc"), pid)
    }
    #[cfg(target_os = "linux")]
    fn read_in(proc: &std::path::Path, pid: u32) -> Result<Option<Self>> {
        use std::fs;
        let raw = match fs::read_to_string(proc.join(pid.to_string()).join("stat")) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // comm can contain spaces and parentheses. Fields following its last ')' start at 3.
        let tail = raw
            .rsplit_once(')')
            .context("Malformed native process record")?
            .1;
        let fields: Vec<_> = tail.split_whitespace().collect();
        let native_start: u64 = fields
            .get(19)
            .context("Missing process start time")?
            .parse()?;
        if matches!(fields.first().copied(), Some("Z" | "X")) {
            return Ok(None);
        }
        let boot: u64 = fs::read_to_string(proc.join("stat"))?
            .lines()
            .find_map(|line| line.strip_prefix("btime "))
            .context("Missing boot time")?
            .parse()?;
        // SAFETY: sysconf only reads the system clock tick constant, which glibc and musl
        // always report as positive.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        Ok(Some(Self {
            pid,
            native_start,
            // The maintained ps/Date.parse reader exposes whole seconds. Exact ticks
            // remain separate so new native owners still distinguish PID reuse.
            started_at_ms: (boot + native_start / ticks as u64) as f64 * 1000.0,
        }))
    }
    #[cfg(windows)]
    pub fn read(pid: u32) -> Result<Option<Self>> {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, FILETIME},
            System::Threading::{
                GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        };
        // SAFETY: the process handle is closed on every path; all output pointers are valid.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(87) {
                    return Ok(None);
                }
                return Err(error.into());
            }
            let mut code = 0;
            let mut creation: FILETIME = std::mem::zeroed();
            let mut exit: FILETIME = std::mem::zeroed();
            let mut kernel: FILETIME = std::mem::zeroed();
            let mut user: FILETIME = std::mem::zeroed();
            let ok = GetExitCodeProcess(handle, &mut code) != 0
                && GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0;
            let error = std::io::Error::last_os_error();
            CloseHandle(handle);
            if !ok {
                return Err(error.into());
            }
            if code != 259 {
                return Ok(None);
            }
            let native_start =
                (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
            Ok(Some(Self {
                pid,
                native_start,
                // Date.parse discards the sub-millisecond portion of the OS timestamp.
                started_at_ms: ((native_start - 116444736000000000) / 10000) as f64,
            }))
        }
    }
    #[cfg(target_os = "macos")]
    pub fn read(pid: u32) -> Result<Option<Self>> {
        let Ok(raw) = libc::c_int::try_from(pid) else {
            return Ok(None);
        };
        // SAFETY: proc_bsdinfo is plain old data, and the kernel writes at most `size` bytes.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let read = unsafe {
            libc::proc_pidinfo(raw, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        if read <= 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(None);
            }
            return Err(error.into());
        }
        anyhow::ensure!(read == size, "Malformed native process record");
        if info.pbi_status == libc::SZOMB {
            return Ok(None);
        }
        let native_start = info
            .pbi_start_tvsec
            .checked_mul(1_000_000)
            .and_then(|micros| micros.checked_add(info.pbi_start_tvusec))
            .context("Malformed process start time")?;
        Ok(Some(Self {
            pid,
            native_start,
            // Whole seconds, as on Linux; the microseconds stay in native_start.
            started_at_ms: info.pbi_start_tvsec as f64 * 1000.0,
        }))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn read(_pid: u32) -> Result<Option<Self>> {
        anyhow::bail!("Native process identity is not qualified on this platform")
    }
}

/// The CLI beside the running executable, so a renamed pair of binaries stays paired: a stem
/// ending in `-mcp` (any case) names its CLI sibling (`alcuin-mcp.exe` finds
/// `alcuin.exe`, `alcuin-mcp` finds `alcuin`); any other executable is the CLI itself.
/// PATH is never searched, so another installed build is never picked up.
pub fn cli_executable() -> Result<std::path::PathBuf> {
    let current = std::env::current_exe().context("The running executable is unknown")?;
    let cli = cli_sibling(&current);
    anyhow::ensure!(
        cli.is_file(),
        "The CLI {} is missing beside {}; install both binaries in one folder.",
        cli.display(),
        current.display()
    );
    Ok(cli)
}
fn cli_sibling(executable: &std::path::Path) -> std::path::PathBuf {
    let stem = executable.file_stem().and_then(|stem| stem.to_str());
    let Some(cli) = stem.and_then(|stem| {
        let at = stem.len().checked_sub(4).filter(|&at| at > 0)?;
        (stem.is_char_boundary(at) && stem[at..].eq_ignore_ascii_case("-mcp")).then(|| &stem[..at])
    }) else {
        return executable.to_owned();
    };
    let mut name = std::ffi::OsString::from(cli);
    if let Some(extension) = executable.extension() {
        name.push(".");
        name.push(extension);
    }
    executable.with_file_name(name)
}

#[cfg(all(test, target_os = "linux"))]
#[path = "process_w5a6_tests.rs"]
mod w5a6_tests;

#[cfg(test)]
mod tests {
    use super::cli_sibling;
    use std::path::{Path, PathBuf};

    #[cfg(unix)]
    #[test]
    #[ignore = "changes the session of the subprocess"]
    fn session_leader_fixture() {
        if std::env::var_os("PUBLIC_DETACH_BEFORE_EXEC").is_none() {
            super::start_session().unwrap();
        }
        // SAFETY: a zero argument queries the caller's own session.
        assert_eq!(unsafe { libc::getsid(0) }, std::process::id() as i32);
        assert_eq!(
            super::start_session().unwrap_err().raw_os_error(),
            Some(libc::EPERM)
        );
    }

    #[cfg(unix)]
    #[test]
    fn detached_child_leads_its_own_session_and_cannot_detach_twice() {
        for before_exec in [false, true] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args([
                "--exact",
                "process::tests::session_leader_fixture",
                "--ignored",
            ]);
            if before_exec {
                super::detach_session(&mut child);
                child.env("PUBLIC_DETACH_BEFORE_EXEC", "1");
            } else {
                child.env_remove("PUBLIC_DETACH_BEFORE_EXEC");
            }
            let result = child.output().unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "before_exec={before_exec}: {result:?}"
            );
        }
    }

    #[test]
    fn cli_sibling_strips_a_trailing_mcp_and_keeps_the_folder_and_extension() {
        for (executable, cli) in [
            ("dir/alcuin-mcp.exe", "dir/alcuin.exe"),
            ("dir/alcuin-mcp.exe", "dir/alcuin.exe"),
            ("dir/Alcuin-MCP.EXE", "dir/Alcuin.EXE"),
            ("dir/alcuin-mcp", "dir/alcuin"),
            ("dir/alcuin.exe", "dir/alcuin.exe"),
            ("dir/alcuin", "dir/alcuin"),
            ("dir/-mcp.exe", "dir/-mcp.exe"),
            ("dir/mcp.exe", "dir/mcp.exe"),
            ("dir/alcuin-mcp.v2.exe", "dir/alcuin-mcp.v2.exe"),
        ] {
            assert_eq!(
                cli_sibling(Path::new(executable)),
                PathBuf::from(cli),
                "{executable}"
            );
        }
    }
}
