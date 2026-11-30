// src-tauri/tests/sandbox_probe.rs
//
// items.id=647 (decisions.id=984): the check that runs before CEF starts. These
// drive the real parent code (`check_user_namespaces`) against the real app
// binary in probe mode, and against small stand-ins for the failures a probe
// cannot show on demand. Linux only (Windows and macOS are items.id=648).
//
// What a test could not run is written to stderr past libtest's capture, so it
// shows in the CI log.
#![cfg(target_os = "linux")]

use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use quietrabbit_lib::cloud_chat_gpu_pane::sandbox::{
    check_user_namespaces, ProbeCommand, ProbeFailure, PROBE_ARG, PROBE_OK, PROBE_TIMEOUT,
};

const APP: &str = env!("CARGO_BIN_EXE_quietrabbit");

fn note(text: &str) {
    let _ = writeln!(std::io::stderr(), "sandbox_probe: {text}");
}

fn sh(script: &str) -> ProbeCommand {
    ProbeCommand {
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), script.into()],
    }
}

fn setting(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
}

/// The kernel settings (or uid 0) that are known to stop an unprivileged
/// process from using user namespaces. Empty on a host where the probe must
/// pass.
fn host_restrictions() -> Vec<&'static str> {
    let mut found = Vec::new();
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        found.push("running as root");
    }
    if setting("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").as_deref() == Some("1") {
        found.push("kernel.apparmor_restrict_unprivileged_userns=1");
    }
    if setting("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0") {
        found.push("kernel.unprivileged_userns_clone=0");
    }
    if setting("/proc/sys/user/max_user_namespaces").as_deref() == Some("0") {
        found.push("user.max_user_namespaces=0");
    }
    found
}

#[test]
fn the_app_binary_probe_passes_where_the_host_allows_user_namespaces() {
    let result = check_user_namespaces(&ProbeCommand::executable(APP.into()), PROBE_TIMEOUT);
    let restrictions = host_restrictions();
    if restrictions.is_empty() {
        assert_eq!(result, Ok(()));
        return;
    }
    // Still the real probe: it must end in a pass or in a named refusal.
    note(&format!(
        "PASS CASE NOT ASSERTED, host is restricted ({}); the probe returned {result:?}",
        restrictions.join(", ")
    ));
    assert!(
        matches!(result, Ok(()) | Err(ProbeFailure::Refused { .. })),
        "{result:?}"
    );
}

#[test]
fn the_app_binary_probe_refuses_where_user_namespaces_are_blocked() {
    // bwrap puts the probe where no further user namespace can be made.
    let block = ["--dev-bind", "/", "/", "--unshare-user", "--disable-userns"];
    let usable = Command::new("bwrap")
        .args(block)
        .arg("true")
        .output()
        .is_ok_and(|o| o.status.success());
    if !usable {
        note("FAIL CASE NOT RUN: no bwrap that can --disable-userns on this host");
        return;
    }
    let mut args: Vec<std::ffi::OsString> = block.iter().map(Into::into).collect();
    args.push(APP.into());
    args.push(PROBE_ARG.into());
    // The parent clears the environment, PATH included.
    let command = ProbeCommand {
        program: which("bwrap"),
        args,
    };
    match check_user_namespaces(&command, PROBE_TIMEOUT) {
        // 21: the first user namespace was refused.
        Err(ProbeFailure::Refused { code: 21, .. }) => {}
        other => panic!("expected the clone to be refused, got {other:?}"),
    }
}

fn which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
        .expect("found on PATH")
}

#[test]
fn exit_zero_without_the_report_is_not_a_pass() {
    assert_eq!(
        check_user_namespaces(&sh("exit 0"), PROBE_TIMEOUT),
        Err(ProbeFailure::NoReport)
    );
    assert_eq!(
        check_user_namespaces(&sh("echo something else"), PROBE_TIMEOUT),
        Err(ProbeFailure::NoReport)
    );
}

#[test]
fn the_report_with_a_failing_exit_is_not_a_pass() {
    let result = check_user_namespaces(&sh(&format!("echo {PROBE_OK}; exit 1")), PROBE_TIMEOUT);
    assert!(
        matches!(result, Err(ProbeFailure::Refused { code: 1, .. })),
        "{result:?}"
    );
}

#[test]
fn a_probe_killed_by_a_signal_is_a_failure() {
    assert_eq!(
        check_user_namespaces(&sh("kill -ABRT $$"), PROBE_TIMEOUT),
        Err(ProbeFailure::Signal(libc::SIGABRT))
    );
}

#[test]
fn a_probe_that_cannot_start_is_a_failure() {
    let command = ProbeCommand::executable("/nonexistent/quietrabbit".into());
    assert!(matches!(
        check_user_namespaces(&command, PROBE_TIMEOUT),
        Err(ProbeFailure::Run(_))
    ));
}

#[test]
fn a_hung_probe_times_out_with_its_children() {
    let started = Instant::now();
    // The second sleep is a child of the shell and holds the pipes open.
    assert_eq!(
        check_user_namespaces(&sh("sleep 30 & sleep 30"), Duration::from_millis(200)),
        Err(ProbeFailure::Timeout)
    );
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_leftover_child_does_not_hold_the_check_open() {
    let started = Instant::now();
    assert_eq!(
        check_user_namespaces(&sh(&format!("sleep 30 & echo {PROBE_OK}")), PROBE_TIMEOUT),
        Ok(())
    );
    assert!(started.elapsed() < Duration::from_secs(10));
}
