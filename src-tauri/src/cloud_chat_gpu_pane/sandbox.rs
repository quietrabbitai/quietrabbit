//! The checks that run before `cef::initialize` on Linux (items.id=647,
//! decisions.id=860 and 984). CEF runs with Chromium's user-namespace sandbox
//! only; no `chrome-sandbox` setuid helper is shipped or used.
//!
//! Chromium cannot report that it has no usable sandbox: it ABORTS the whole
//! process (`LOG(FATAL) "No usable sandbox!"`), and it calls `exit` for uid 0.
//! So QR finds out first and leaves CEF unavailable instead. Neither check
//! ever turns the sandbox off.
//!
//! 1. [`refused_switch`]: release builds keep accepting command-line arguments
//!    (decisions.id=935), so a switch that turns off or weakens a Chromium
//!    sandbox means CEF is not started.
//!
//!    [`refused_release_switch`] (items.id=1091, audit L-10) does the same in
//!    release builds, on every platform, for the switches that open remote
//!    debugging or turn off web security or certificate checks. Debug builds
//!    accept them: the rig scripts drive a pane over the debugging port.
//! 2. [`check_user_namespaces`]: this binary, run again in a hidden probe mode,
//!    repeats `Credentials::CanCreateProcessInNewUserNS`.
//!
//! **RE-COMPARE ON EVERY CEF BUMP** (decisions.id=935, 984). Both copy
//! Chromium's logic; compared with tag 158.0.8127.108:
//! `sandbox/linux/services/credentials.cc` (the probe sequence, `GetRESIds`),
//! `sandbox/linux/services/namespace_utils.cc` (the id map writes),
//! `content/browser/zygote_host/zygote_host_impl_linux.cc` (the selection
//! order), and `sandbox/policy/switches.cc` plus
//! `content/public/common/content_switches.cc` (the switch list).
//!
//! A passing probe is not proof that Chromium's zygote will start: its later
//! PID and network namespaces and seccomp filters are not tried here.

#[cfg(target_os = "linux")]
pub use linux::{
    check_user_namespaces, dispatch_probe_mode, ProbeCommand, ProbeFailure, PROBE_ARG, PROBE_OK,
    PROBE_TIMEOUT,
};

/// Switches that, whatever their value, turn off or weaken a Chromium sandbox
/// on Linux.
///
/// Left out, on purpose: `gpu-sandbox-allow-sysv-shm` (read only on the
/// ChromeOS and ARM Chromecast path), `disable-landlock-sandbox` (Android),
/// `disable-webnn-compiler-sandbox` (Windows and macOS),
/// `no-unsandboxed-zygote` (removes an unsandboxed process) and
/// `gpu-sandbox-start-early` (only moves when the sandbox starts).
const SANDBOX_SWITCHES: &[&str] = &[
    // Every sandbox, and the root and "no usable sandbox" checks with it.
    "no-sandbox",
    // The layers one at a time. QR does not use the setuid layer; it is refused
    // all the same, so no sandbox switch is accepted.
    "disable-namespace-sandbox",
    "disable-setuid-sandbox",
    "disable-seccomp-filter-sandbox",
    "disable-gpu-sandbox",
    "no-zygote-sandbox",
    // Exits the process without no-sandbox, so refused before it can.
    "no-zygote",
    // No separate (sandboxed) renderer or GPU process.
    "single-process",
    "in-process-gpu",
    // The value "none" leaves a utility process unsandboxed.
    "service-sandbox-type",
    "allow-sandbox-debugging",
    // Run a child through a command of the caller's choosing.
    "renderer-cmd-prefix",
    "utility-cmd-prefix",
    "zygote-cmd-prefix",
    "gpu-launcher",
    // Names the program every child starts from. QR sets it in
    // `CefSettings` (bootstrap.rs, items.id=1010); a caller may not.
    "browser-subprocess-path",
];

/// Refused only with this value: it makes a sandbox that fails to start
/// non-fatal, so the process runs on without it. Any other value is stricter.
const FAILURES_FATAL_SWITCH: &str = "gpu-sandbox-failures-fatal";
const FAILURES_FATAL_OFF: &[u8] = b"no";

/// What `base::TrimWhitespaceASCII` trims.
fn trim_chromium(mut s: &[u8]) -> &[u8] {
    let space = |c: &u8| *c == b' ' || (0x09..=0x0d).contains(c);
    while s.first().is_some_and(space) {
        s = &s[1..];
    }
    while s.last().is_some_and(space) {
        s = &s[..s.len() - 1];
    }
    s
}

/// Switches a release build refuses (items.id=1091). A debugging port is open
/// to every local user, not only the one who started the app, and gives full
/// control of a signed-in provider page; the pipe form gives the same to the
/// parent process. The others remove the checks that keep a provider page and
/// its connection honest.
const RELEASE_REFUSED_SWITCHES: &[&str] = &[
    "remote-debugging-port",
    "remote-debugging-pipe",
    "disable-web-security",
    "ignore-certificate-errors",
    "ignore-certificate-errors-spki-list",
];

/// Each switch after the program name as (name, value), parsed as
/// `base/command_line.cc` does: each argument trimmed; `--` or `-` prefix; the
/// name ends at the first `=`; nothing after a bare `--` is a switch. With
/// `windows`, `/` is a prefix too and the name is lowercased, as Chromium does
/// there; elsewhere the name is case-sensitive.
fn switches<I, S>(args: I, windows: bool) -> impl Iterator<Item = (Vec<u8>, Vec<u8>)>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    args.into_iter()
        .skip(1)
        .map(|arg| trim_chromium(arg.as_ref().as_encoded_bytes()).to_vec())
        .take_while(|arg| arg != b"--")
        .filter_map(move |arg| {
            let switch = arg
                .strip_prefix(b"--")
                .or_else(|| arg.strip_prefix(b"-"))
                .or_else(|| arg.strip_prefix(b"/").filter(|_| windows))?;
            let mut parts = switch.splitn(2, |c| *c == b'=');
            let mut name = parts.next().unwrap_or_default().to_vec();
            if windows {
                name.make_ascii_lowercase();
            }
            Some((name, parts.next().unwrap_or_default().to_vec()))
        })
}

/// The first argument (after the program name) that Chromium would read as a
/// sandbox-disabling switch, by name, parsed as on Linux.
pub fn refused_switch<I, S>(args: I) -> Option<&'static str>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    switches(args, false).find_map(|(name, value)| {
        if let Some(found) = SANDBOX_SWITCHES.iter().find(|s| s.as_bytes() == name) {
            return Some(*found);
        }
        (name == FAILURES_FATAL_SWITCH.as_bytes() && value == FAILURES_FATAL_OFF)
            .then_some(FAILURES_FATAL_SWITCH)
    })
}

/// In a release build, the first argument Chromium would read as one of
/// [`RELEASE_REFUSED_SWITCHES`]. Always None in a debug build.
pub fn refused_release_switch<I, S>(args: I, release: bool, windows: bool) -> Option<&'static str>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    if !release {
        return None;
    }
    switches(args, windows).find_map(|(name, _)| {
        RELEASE_REFUSED_SWITCHES
            .iter()
            .find(|s| s.as_bytes() == name)
            .copied()
    })
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CStr, OsString};
    use std::io::{Read, Write};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// argv[1] of a probe-mode invocation.
    pub const PROBE_ARG: &str = "--qr-probe-userns";
    /// What a probe that passed prints. Required beside exit status 0, so a
    /// program that never reached probe mode cannot pass by exiting cleanly.
    pub const PROBE_OK: &str = "qr-userns-ok";
    /// Generous: it covers loading this binary and libcef on a cold disk.
    pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

    const EXIT_OK: i32 = 0;
    const EXIT_IDS: i32 = 20;
    const EXIT_CLONE: i32 = 21;
    const EXIT_SETGROUPS: i32 = 22;
    const EXIT_GID_MAP: i32 = 23;
    const EXIT_UID_MAP: i32 = 24;
    const EXIT_CAPS: i32 = 25;
    const EXIT_UNSHARE: i32 = 26;
    const EXIT_WAIT: i32 = 27;
    const EXIT_OUTPUT: i32 = 28;

    fn step_name(code: i32) -> &'static str {
        match code {
            EXIT_IDS => "running as root, or with differing user or group ids",
            EXIT_CLONE => "creating a user namespace was refused",
            EXIT_SETGROUPS => "writing setgroups in the new namespace was refused",
            EXIT_GID_MAP => "writing gid_map in the new namespace was refused",
            EXIT_UID_MAP => "writing uid_map in the new namespace was refused",
            EXIT_CAPS => "dropping capabilities failed",
            EXIT_UNSHARE => "creating a nested user namespace was refused",
            EXIT_WAIT => "waiting for the test process failed",
            _ => "unknown step",
        }
    }

    /// If this process was started as the probe, runs it and exits. Otherwise
    /// returns at once. Call from `main()` before any thread, logger, CEF or
    /// runtime exists.
    pub fn dispatch_probe_mode() {
        if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(PROBE_ARG)) {
            return;
        }
        let mut code = run_probe();
        if code == EXIT_OK {
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{PROBE_OK}")
                .and_then(|()| out.flush())
                .is_err()
            {
                code = EXIT_OUTPUT;
            }
        }
        std::process::exit(code);
    }

    /// `Credentials::CanCreateProcessInNewUserNS`, plus the uid 0 refusal from
    /// `ZygoteHostImpl::Init`. Returns an `EXIT_*` code. The process must be
    /// single-threaded.
    fn run_probe() -> i32 {
        let (mut ruid, mut euid, mut suid) = (0, 0, 0);
        let (mut rgid, mut egid, mut sgid) = (0, 0, 0);
        // SAFETY: each call writes three integers we own.
        let got = unsafe {
            libc::getresuid(&mut ruid, &mut euid, &mut suid) == 0
                && libc::getresgid(&mut rgid, &mut egid, &mut sgid) == 0
        };
        if !got || ruid != euid || ruid != suid || rgid != egid || rgid != sgid || euid == 0 {
            return EXIT_IDS;
        }
        // Built here: the child below must not allocate.
        let gid_map = format!("{egid} {egid} 1\n");
        let uid_map = format!("{euid} {euid} 1\n");

        // SAFETY: a clone with no CLONE_VM and a null stack is a fork. All
        // remaining arguments are zero, so their per-architecture order does
        // not matter. The child only makes plain system calls and ends with
        // _exit.
        let pid = unsafe {
            libc::syscall(
                libc::SYS_clone,
                (libc::CLONE_NEWUSER | libc::SIGCHLD) as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        };
        if pid == -1 {
            eprintln!("clone: {}", std::io::Error::last_os_error());
            return EXIT_CLONE;
        }
        if pid == 0 {
            let code = in_new_namespace(gid_map.as_bytes(), uid_map.as_bytes());
            // SAFETY: ends this process without running any Rust or C cleanup.
            unsafe { libc::_exit(code) };
        }

        let mut status = 0;
        loop {
            // SAFETY: waits for our own child and writes one integer we own.
            let waited = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
            if waited == pid as libc::pid_t {
                break;
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return EXIT_WAIT;
            }
        }
        if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else {
            EXIT_WAIT
        }
    }

    /// The child's side. Async-signal-safe calls only.
    fn in_new_namespace(gid_map: &[u8], uid_map: &[u8]) -> i32 {
        const SETGROUPS: &CStr = c"/proc/self/setgroups";
        // SAFETY: a valid C string.
        let has_setgroups = unsafe { libc::access(SETGROUPS.as_ptr(), libc::F_OK) } == 0;
        if has_setgroups && !write_proc(SETGROUPS, b"deny") {
            return EXIT_SETGROUPS;
        }
        if !write_proc(c"/proc/self/gid_map", gid_map) {
            return EXIT_GID_MAP;
        }
        if !write_proc(c"/proc/self/uid_map", uid_map) {
            return EXIT_UID_MAP;
        }
        if !drop_all_capabilities() {
            return EXIT_CAPS;
        }
        // Under Ubuntu's AppArmor restriction the namespace may be created but
        // its capabilities are denied, so the earlier steps or this one fail.
        // SAFETY: affects only this throwaway process.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
            return EXIT_UNSHARE;
        }
        EXIT_OK
    }

    /// One write to an existing file. Never creates it.
    fn write_proc(path: &CStr, data: &[u8]) -> bool {
        // SAFETY: a valid C string and a buffer of the stated length; the
        // descriptor is ours and closed once.
        unsafe {
            let fd = libc::open(path.as_ptr(), libc::O_WRONLY);
            if fd == -1 {
                return false;
            }
            let written = libc::write(fd, data.as_ptr().cast(), data.len());
            let closed = libc::close(fd) == 0;
            closed && written == data.len() as libc::ssize_t
        }
    }

    /// `capset` with empty effective, permitted and inheritable sets.
    fn drop_all_capabilities() -> bool {
        #[repr(C)]
        struct Header {
            version: u32,
            pid: libc::c_int,
        }
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Data {
            effective: u32,
            permitted: u32,
            inheritable: u32,
        }
        const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
        let header = Header {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        let data = [Data {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        }; 2];
        // SAFETY: the kernel ABI for version 3 is this header and two data
        // structs, both only read.
        unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) == 0 }
    }

    /// What to run. Production runs this very executable in probe mode; tests
    /// substitute other programs.
    #[derive(Debug, Clone)]
    pub struct ProbeCommand {
        pub program: PathBuf,
        pub args: Vec<OsString>,
    }

    impl ProbeCommand {
        /// `/proc/self/exe`, so an AppArmor profile for this binary's path
        /// applies to the probe as it will to Chromium's own processes.
        pub fn this_executable() -> Self {
            Self::executable(PathBuf::from("/proc/self/exe"))
        }

        pub fn executable(program: PathBuf) -> Self {
            Self {
                program,
                args: vec![PROBE_ARG.into()],
            }
        }
    }

    /// Why the sandbox cannot be used. Every variant means: do not start CEF.
    #[derive(Debug, thiserror::Error, PartialEq, Eq)]
    pub enum ProbeFailure {
        #[error("the sandbox test process could not be run: {0}")]
        Run(String),
        #[error("the sandbox test did not finish in time")]
        Timeout,
        #[error("{step} (exit {code}{detail})")]
        Refused {
            code: i32,
            step: &'static str,
            detail: String,
        },
        #[error("the sandbox test process was killed by signal {0}")]
        Signal(i32),
        #[error("the sandbox test process did not report success")]
        NoReport,
    }

    /// Runs the probe and waits for it, at most `timeout`. `Ok` only for exit
    /// status 0 together with [`PROBE_OK`] on stdout.
    pub fn check_user_namespaces(
        command: &ProbeCommand,
        timeout: Duration,
    ) -> Result<(), ProbeFailure> {
        let run = |e: std::io::Error| ProbeFailure::Run(e.to_string());
        let mut cmd = Command::new(&command.program);
        cmd.args(&command.args)
            // As for the document parser: nothing of the app's environment, but
            // the loader needs LD_LIBRARY_PATH where the build relies on it.
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            cmd.env("LD_LIBRARY_PATH", path);
        }
        let mut child = cmd.spawn().map_err(run)?;
        let group = child.id() as libc::pid_t;
        let kill_group = || {
            // SAFETY: killpg only sends a signal; the child led its own group.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        };

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                outcome => {
                    kill_group();
                    let _ = child.wait();
                    return Err(match outcome {
                        Err(e) => run(e),
                        _ => ProbeFailure::Timeout,
                    });
                }
            }
        };
        // Anything left in the group would hold the pipes open below.
        kill_group();

        let read = |pipe: Option<&mut dyn Read>| {
            let mut bytes = Vec::new();
            if let Some(pipe) = pipe {
                let _ = pipe.take(4096).read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).trim().to_owned()
        };
        if let Some(signal) = status.signal() {
            return Err(ProbeFailure::Signal(signal));
        }
        match status.code() {
            Some(EXIT_OK) => {
                if read(child.stdout.as_mut().map(|p| p as &mut dyn Read)) == PROBE_OK {
                    Ok(())
                } else {
                    Err(ProbeFailure::NoReport)
                }
            }
            Some(code) => {
                let stderr = read(child.stderr.as_mut().map(|p| p as &mut dyn Read));
                Err(ProbeFailure::Refused {
                    code,
                    step: step_name(code),
                    detail: if stderr.is_empty() {
                        String::new()
                    } else {
                        format!(": {stderr}")
                    },
                })
            }
            None => Err(ProbeFailure::Run("no exit status".to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(args: &[&str]) -> Option<&'static str> {
        refused_switch(std::iter::once("quietrabbit").chain(args.iter().copied()))
    }

    #[test]
    fn an_ordinary_command_line_is_accepted() {
        assert_eq!(refused(&[]), None);
        assert_eq!(
            refused(&["--ozone-platform=x11", "--enable-logging", "file.txt"]),
            None
        );
    }

    #[test]
    fn the_refused_list_is_exactly_the_derived_set() {
        let mut got: Vec<&str> = SANDBOX_SWITCHES.to_vec();
        got.sort_unstable();
        let mut want = vec![
            "allow-sandbox-debugging",
            "browser-subprocess-path",
            "disable-gpu-sandbox",
            "disable-namespace-sandbox",
            "disable-seccomp-filter-sandbox",
            "disable-setuid-sandbox",
            "gpu-launcher",
            "in-process-gpu",
            "no-sandbox",
            "no-zygote",
            "no-zygote-sandbox",
            "renderer-cmd-prefix",
            "service-sandbox-type",
            "single-process",
            "utility-cmd-prefix",
            "zygote-cmd-prefix",
        ];
        want.sort_unstable();
        assert_eq!(got, want);
    }

    #[test]
    fn every_listed_switch_is_refused_in_each_spelling_chromium_accepts() {
        for name in SANDBOX_SWITCHES {
            for arg in [
                format!("--{name}"),
                format!("-{name}"),
                format!("--{name}="),
                format!("--{name}=x=y"),
                format!(" \t--{name}\x0b\n"),
            ] {
                assert_eq!(refused(&["--other", &arg]), Some(*name), "{arg:?}");
            }
        }
    }

    #[test]
    fn what_chromium_would_not_read_as_that_switch_is_accepted() {
        for arg in [
            "no-sandbox",
            "--No-Sandbox",
            "--NO-SANDBOX",
            "---no-sandbox",
            "--no-sandbox-extra",
            "--no-sand",
            "--url=--no-sandbox",
            "--gpu-sandbox-allow-sysv-shm",
            "--disable-landlock-sandbox",
            "--disable-webnn-compiler-sandbox",
            "--no-unsandboxed-zygote",
            "--gpu-sandbox-start-early",
        ] {
            assert_eq!(refused(&[arg]), None, "{arg:?}");
        }
    }

    #[test]
    fn nothing_after_a_bare_double_dash_is_a_switch() {
        assert_eq!(refused(&["--", "--no-sandbox"]), None);
        assert_eq!(refused(&[" -- ", "--no-sandbox"]), None);
        assert_eq!(refused(&["--no-sandbox", "--"]), Some("no-sandbox"));
    }

    #[test]
    fn the_program_name_is_not_a_switch() {
        assert_eq!(refused_switch(["--no-sandbox"]), None);
    }

    #[test]
    fn failures_fatal_is_refused_only_when_turned_off() {
        let name = "gpu-sandbox-failures-fatal";
        assert_eq!(refused(&["--gpu-sandbox-failures-fatal=no"]), Some(name));
        // The last value wins in Chromium; an earlier "no" is refused anyway.
        assert_eq!(
            refused(&[
                "--gpu-sandbox-failures-fatal=no",
                "--gpu-sandbox-failures-fatal=yes"
            ]),
            Some(name)
        );
        assert_eq!(refused(&["--gpu-sandbox-failures-fatal"]), None);
        assert_eq!(refused(&["--gpu-sandbox-failures-fatal=yes"]), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_argument_is_looked_at_by_its_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let args = vec![
            OsString::from("quietrabbit"),
            OsString::from_vec(vec![0xff, 0xfe]),
            OsString::from_vec(b"--no-sandbox=\xff".to_vec()),
        ];
        assert_eq!(refused_switch(args), Some("no-sandbox"));
    }

    fn release_refused(args: &[&str], release: bool, windows: bool) -> Option<&'static str> {
        let args = std::iter::once("quietrabbit").chain(args.iter().copied());
        refused_release_switch(args, release, windows)
    }

    #[test]
    fn a_release_build_refuses_debugging_and_security_off_switches() {
        for name in [
            "remote-debugging-port",
            "remote-debugging-pipe",
            "disable-web-security",
            "ignore-certificate-errors",
            "ignore-certificate-errors-spki-list",
        ] {
            for arg in [
                format!("--{name}"),
                format!("-{name}"),
                format!(" --{name}=9222\n"),
            ] {
                for windows in [false, true] {
                    let got = release_refused(&["--other", &arg], true, windows);
                    assert_eq!(got, Some(name), "{arg:?} windows={windows}");
                }
                // A developer keeps them in a debug build.
                assert_eq!(release_refused(&[&arg], false, false), None, "{arg:?}");
            }
        }
    }

    #[test]
    fn a_release_build_still_accepts_other_switches() {
        for arg in [
            "remote-debugging-port=9222",
            "--remote-debugging-port-extra=1",
            "--enable-logging=stderr",
            "--ozone-platform=x11",
            "--url=--disable-web-security",
        ] {
            assert_eq!(release_refused(&[arg], true, false), None, "{arg:?}");
        }
        assert_eq!(
            release_refused(&["--", "--disable-web-security"], true, false),
            None
        );
    }

    #[test]
    fn windows_reads_a_slash_and_any_case_and_linux_does_not() {
        for arg in ["/remote-debugging-port=1", "--Remote-Debugging-Port=1"] {
            assert_eq!(
                release_refused(&[arg], true, true),
                Some("remote-debugging-port")
            );
            assert_eq!(release_refused(&[arg], true, false), None);
        }
    }
}
