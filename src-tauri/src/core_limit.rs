// src-tauri/src/core_limit.rs
//
// items.id=1012 U2: no core file is stored for a release build of the app or
// the processes it starts.
//
// A core dump of the process that renders QR's UI holds readable UI text
// (verified in items.id=1012: a marker string from the login screen was found
// in a WebKitWebProcess dump). The main process keeps the data key in memory
// for the session; whether a dump of it holds the key was not checked. A
// systemd-coredump or abrt store keeps such a file where other local accounts
// with the right to read dumps can open it.
//
// RLIMIT_CORE is set to 0, soft AND hard, so nothing started later can raise
// it, and it is inherited by every child: CEF's helpers, WebKit's processes
// and the sidecar. main.rs calls this ONLY in release builds
// (cfg(not(debug_assertions))): dev runs keep their cores, which hold the
// backtrace coredumpctl shows, and CI test runs keep theirs (items.id=800).
// The pattern is doc_parse.rs's set_limit.
//
// What the limit does NOT do: hide a crash. The kernel still hands the crash
// to the system's handler. Verified on Garuda with systemd-coredump: it logs
// "Resource limits disable core dumping" and coredumpctl lists the signal with
// COREFILE none (no backtrace). NOT verified: apport, abrt, or a plain
// core_pattern file (a plain file is not written at limit 0).

use std::io;

/// Sets RLIMIT_CORE to 0 (soft and hard) for this process and every process it
/// starts afterwards.
#[cfg(unix)]
pub fn disable_core_dumps() -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: setrlimit reads one initialized struct.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Windows has no RLIMIT_CORE and writes no core file, so there is nothing to
/// turn off. Crash dumps from Windows Error Reporting are a separate setting,
/// not handled here (items.id=798).
#[cfg(not(unix))]
pub fn disable_core_dumps() -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    /// The limit is applied in a child between fork and exec, so the test
    /// process keeps its own limit (CI captures test cores, items.id=800).
    #[test]
    fn the_soft_and_the_hard_limit_are_both_zero() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo soft=$(ulimit -Sc) hard=$(ulimit -Hc)"]);
        // SAFETY: the closure calls setrlimit only, which is async-signal-safe.
        unsafe {
            command.pre_exec(disable_core_dumps);
        }
        let output = command.output().expect("run sh");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "soft=0 hard=0"
        );
    }
}
