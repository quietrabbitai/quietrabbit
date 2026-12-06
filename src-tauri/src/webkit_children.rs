// src-tauri/src/webkit_children.rs
//
// items.id=1012: stop WebKitGTK's helper processes before the app exits.
//
// wry starts WebKitNetworkProcess and WebKitWebProcess as children of the app.
// The exit handler ends with `_exit(0)`, which does not wait for them. When the
// app runs from a FUSE-mounted AppImage, the mount goes away with the app (or,
// when a systemd service launched it, the service's stop kills the FUSE server
// in the unit's cgroup) and a helper that still runs faults on its next file
// page and dies with SIGBUS, leaving a core dump. This module sends SIGTERM to
// those children, waits a bounded time, then SIGKILLs what is left.
//
// Children are found by parent pid and by the basename of /proc/<pid>/exe,
// never by command-line pattern (a `pgrep -f` pattern over 15 characters
// matches nothing on some systems, and comm is cut at 15 characters).
//
// The cause is probable, not proven; items.id=1012's Pass B is the proof.

/// Helper executables that WebKitGTK starts for a web view.
pub const WEBKIT_HELPERS: &[&str] = &[
    "WebKitWebProcess",
    "WebKitNetworkProcess",
    "WebKitGPUProcess",
];

/// How long SIGTERM gets before SIGKILL.
pub const TERM_GRACE_MS: u64 = 3000;
/// How long to wait after SIGKILL for the processes to be gone.
pub const KILL_GRACE_MS: u64 = 1000;

/// What `terminate_children` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Matching children seen at the start.
    pub found: usize,
    /// Of those, how many had to be sent SIGKILL.
    pub sigkilled: usize,
    /// Matching children still running at the end.
    pub still_running: usize,
}

/// Terminates the WebKit helpers that are children of this process. Called from
/// the exit handler after CEF's shutdown and before `_exit(0)`.
pub fn reap_before_exit() {
    let report = terminate_children(
        std::process::id(),
        WEBKIT_HELPERS,
        std::time::Duration::from_millis(TERM_GRACE_MS),
        std::time::Duration::from_millis(KILL_GRACE_MS),
    );
    log::info!(
        "webkit_children: found {}, sent SIGKILL to {}, still running {}",
        report.found,
        report.sigkilled,
        report.still_running
    );
}

#[cfg(not(target_os = "linux"))]
pub fn terminate_children(
    _parent: u32,
    _names: &[&str],
    _term_grace: std::time::Duration,
    _kill_grace: std::time::Duration,
) -> Report {
    Report::default()
}

/// SIGTERM to every child of `parent` whose executable's file name is in
/// `names`, a wait of up to `term_grace`, then SIGKILL to those left and a wait
/// of up to `kill_grace`. A zombie counts as gone.
#[cfg(target_os = "linux")]
pub fn terminate_children(
    parent: u32,
    names: &[&str],
    term_grace: std::time::Duration,
    kill_grace: std::time::Duration,
) -> Report {
    use std::time::Duration;

    let first = matching_children(parent, names);
    let mut report = Report {
        found: first.len(),
        ..Report::default()
    };
    if first.is_empty() {
        return report;
    }
    for pid in &first {
        send(*pid, libc::SIGTERM);
    }
    let poll = Duration::from_millis(25);
    let mut left = wait_until_gone(parent, names, term_grace, poll);
    if !left.is_empty() {
        report.sigkilled = left.len();
        for pid in &left {
            send(*pid, libc::SIGKILL);
        }
        left = wait_until_gone(parent, names, kill_grace, poll);
    }
    report.still_running = left.len();
    report
}

#[cfg(target_os = "linux")]
fn wait_until_gone(
    parent: u32,
    names: &[&str],
    grace: std::time::Duration,
    poll: std::time::Duration,
) -> Vec<u32> {
    let deadline = std::time::Instant::now() + grace;
    loop {
        let left = matching_children(parent, names);
        if left.is_empty() || std::time::Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(poll);
    }
}

#[cfg(target_os = "linux")]
fn send(pid: u32, signal: libc::c_int) {
    // SAFETY: kill takes two integers and touches no memory. A pid that has
    // gone and been reused in the few milliseconds since it was listed is the
    // accepted risk of any pid-based signal.
    unsafe {
        libc::kill(pid as libc::pid_t, signal);
    }
}

/// Live (not zombie) children of `parent` whose /proc/<pid>/exe has a file name
/// in `names`.
#[cfg(target_os = "linux")]
fn matching_children(parent: u32, names: &[&str]) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((state, ppid)) = parse_stat(&stat) else {
            continue;
        };
        if ppid != parent || state == 'Z' || state == 'X' {
            continue;
        }
        let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
            continue;
        };
        if let Some(name) = exe_name(&exe) {
            if names.contains(&name.as_str()) {
                found.push(pid);
            }
        }
    }
    found
}

/// The state letter and parent pid from /proc/<pid>/stat. The command name is
/// in parentheses and may hold spaces and parentheses, so the fields are read
/// after the LAST closing parenthesis.
#[cfg(target_os = "linux")]
fn parse_stat(stat: &str) -> Option<(char, u32)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse().ok()?;
    Some((state, ppid))
}

/// File name of an exe link, without the " (deleted)" suffix the kernel adds
/// when the file has been replaced or unmounted.
#[cfg(target_os = "linux")]
fn exe_name(exe: &std::path::Path) -> Option<String> {
    let text = exe.to_str()?;
    let text = text.strip_suffix(" (deleted)").unwrap_or(text);
    std::path::Path::new(text)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    /// A copy of `program` under `name` in `dir`, so /proc/<pid>/exe has that
    /// file name. Each test uses its own name: the tests run in parallel and
    /// all their children have this process as parent.
    fn copy_as(dir: &std::path::Path, program: &str, name: &str) -> std::path::PathBuf {
        let target = dir.join(name);
        std::fs::copy(program, &target).expect("copy program");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        target
    }

    fn spawn(path: &std::path::Path, args: &[&str]) -> Child {
        Command::new(path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn")
    }

    const SHORT: Duration = Duration::from_millis(1500);

    #[test]
    fn parse_stat_reads_fields_after_the_last_parenthesis() {
        assert_eq!(parse_stat("42 (a b) c) S 7 1 1"), Some(('S', 7)));
        assert_eq!(parse_stat("42 (sleep) Z 9 1 1"), Some(('Z', 9)));
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn exe_name_drops_the_deleted_suffix() {
        let path = std::path::Path::new("/tmp/x/WebKitWebProcess (deleted)");
        assert_eq!(exe_name(path).as_deref(), Some("WebKitWebProcess"));
        let path = std::path::Path::new("/usr/lib/WebKitNetworkProcess");
        assert_eq!(exe_name(path).as_deref(), Some("WebKitNetworkProcess"));
    }

    #[test]
    fn a_matching_child_is_terminated_and_another_child_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let target = copy_as(dir.path(), "/bin/sleep", "QrTestHelperTerm");
        let bystander_path = copy_as(dir.path(), "/bin/sleep", "QrTestBystander");
        let mut helper = spawn(&target, &["60"]);
        let mut bystander = spawn(&bystander_path, &["60"]);

        let report = terminate_children(std::process::id(), &["QrTestHelperTerm"], SHORT, SHORT);

        assert_eq!(report.found, 1);
        assert_eq!(report.sigkilled, 0);
        assert_eq!(report.still_running, 0);
        let status = helper.wait().unwrap();
        assert!(!status.success(), "SIGTERM ends sleep");
        assert!(bystander.try_wait().unwrap().is_none(), "bystander runs");
        bystander.kill().unwrap();
        let _ = bystander.wait();
    }

    #[test]
    fn a_child_that_ignores_sigterm_gets_sigkill() {
        let dir = tempfile::tempdir().unwrap();
        let target = copy_as(dir.path(), "/bin/sh", "QrTestHelperStubborn");
        let mut helper = spawn(&target, &["-c", "trap '' TERM; while :; do sleep 1; done"]);
        // Let the shell install the trap before SIGTERM arrives.
        std::thread::sleep(Duration::from_millis(300));

        let report = terminate_children(
            std::process::id(),
            &["QrTestHelperStubborn"],
            Duration::from_millis(400),
            SHORT,
        );

        assert_eq!(report.found, 1);
        assert_eq!(report.sigkilled, 1);
        assert_eq!(report.still_running, 0);
        let _ = helper.wait();
    }

    #[test]
    fn nothing_matching_is_a_quick_no_op() {
        let started = std::time::Instant::now();
        let report = terminate_children(std::process::id(), &["QrTestNoSuchHelper"], SHORT, SHORT);
        assert_eq!(report, Report::default());
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_process_that_is_not_our_child_is_not_touched() {
        let dir = tempfile::tempdir().unwrap();
        let target = copy_as(dir.path(), "/bin/sleep", "QrTestHelperOther");
        let mut helper = spawn(&target, &["60"]);
        // Parent pid 1 is not this process's child list for the helper.
        let report = terminate_children(1, &["QrTestHelperOther"], SHORT, SHORT);
        assert_eq!(report.found, 0);
        assert!(helper.try_wait().unwrap().is_none());
        helper.kill().unwrap();
        let _ = helper.wait();
    }
}
