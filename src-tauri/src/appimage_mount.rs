// src-tauri/src/appimage_mount.rs
//
// items.id=1012 U3: detach the AppImage's FUSE mount ourselves, immediately
// before `_exit(0)`.
//
// How the type2 runtime (release 20251108, runtime.c) cleans up: the process
// that started the app forks a FUSE server, which daemonizes and keeps the
// write end of a pipe; the app inherits the read end (fd 3, also held by every
// child that did not close it). When the last reader is gone, the server's pipe
// thread sends itself SIGTERM, libfuse ends the loop, removes its signal
// handlers and unmounts. When systemd launched the app as a service, the stop
// that follows the app's exit sends SIGTERM to the whole unit cgroup, which
// holds that server. If that second SIGTERM lands while the server is
// unmounting, the handler is already gone and the server dies with the mount
// still in place: a dead mount that makes `df` exit 1 until reboot.
//
// Before webkit_children, WebKit's helpers held the pipe for a few seconds
// after the app exited, so only systemd's SIGTERM arrived and the unmount was
// clean. With them stopped at exit, both signals arrive together.
//
// This module removes the dependency on the server's unmount: after the app has
// done everything else it detaches the mount lazily (`fusermount3 -u -z`). A
// lazy detach succeeds while files are open; the server's connection is aborted
// when this process is gone and the server ends on its own. After a successful
// detach it also removes the empty mount-point directory, which the server
// would have removed had it survived.
//
// OWNERSHIP: APPIMAGE and APPDIR are inherited by every child. A .deb, .rpm or
// development build started from another AppImage's environment must not detach
// THAT app's mount. So it acts only when this process's own executable
// (/proc/self/exe, canonical) lies inside the canonical $APPDIR and $APPDIR is
// still a FUSE mount point.
//
// It never delays or blocks the exit: a missing tool, a failed call or a slow
// call (killed after UNMOUNT_WAIT_MS) all fall through to `_exit`. It cannot
// run when the app is killed with SIGKILL or crashes; the server's own unmount
// is then the only one (linux-packaging rule file).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the unmount tool gets before it is killed and the exit goes on.
pub const UNMOUNT_WAIT_MS: u64 = 1000;

/// Directories searched after PATH's, for the unmount tool.
const FALLBACK_DIRS: [&str; 2] = ["/usr/bin", "/bin"];

/// What `detach_before_exit` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Not running from an AppImage FUSE mount that this process owns.
    NotAnAppImageMount,
    /// No unmount tool found.
    NoTool,
    /// The tool ran and reported success.
    Detached,
    /// The tool ran and failed, or was killed after the wait.
    Failed(String),
}

/// What the process was started with.
pub struct Inputs {
    /// Whether APPIMAGE is set.
    pub appimage_set: bool,
    /// APPDIR, as given.
    pub appdir: Option<PathBuf>,
    /// The canonical /proc/self/exe.
    pub exe: Option<PathBuf>,
    /// The text of /proc/self/mountinfo.
    pub mountinfo: String,
    /// PATH, as given.
    pub path: Option<OsString>,
}

/// Lazily unmounts `$APPDIR` if this process runs from that AppImage FUSE mount.
pub fn detach_before_exit() {
    let inputs = Inputs {
        appimage_set: std::env::var_os("APPIMAGE").is_some(),
        appdir: std::env::var_os("APPDIR").map(PathBuf::from),
        exe: std::fs::canonicalize("/proc/self/exe").ok(),
        mountinfo: std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(),
        path: std::env::var_os("PATH"),
    };
    let outcome = detach(&inputs, Duration::from_millis(UNMOUNT_WAIT_MS));
    log::info!("appimage_mount: {outcome:?}");
}

/// The decision and the call, from explicit inputs.
pub fn detach(inputs: &Inputs, wait: Duration) -> Outcome {
    let Some(appdir) = inputs.appdir.as_ref().filter(|_| inputs.appimage_set) else {
        return Outcome::NotAnAppImageMount;
    };
    let Ok(real) = std::fs::canonicalize(appdir) else {
        return Outcome::NotAnAppImageMount;
    };
    let Some(exe) = inputs.exe.as_ref() else {
        return Outcome::NotAnAppImageMount;
    };
    if !exe.starts_with(&real) || !is_fuse_mount_point(&inputs.mountinfo, &real) {
        return Outcome::NotAnAppImageMount;
    }
    let Some(tool) = find_tool(&tool_dirs(inputs.path.as_deref(), &real)) else {
        return Outcome::NoTool;
    };
    let outcome = run_unmount(&tool, &real, wait);
    if outcome == Outcome::Detached {
        // After a lazy detach the path is the empty directory underneath;
        // errors do not matter.
        let _ = std::fs::remove_dir(&real);
    }
    outcome
}

/// Whether `mountinfo` (the text of /proc/self/mountinfo) lists `path` as the
/// mount point of a FUSE file system.
pub fn is_fuse_mount_point(mountinfo: &str, path: &Path) -> bool {
    mountinfo.lines().any(|line| {
        let Some((head, tail)) = line.split_once(" - ") else {
            return false;
        };
        let Some(point) = head.split_whitespace().nth(4) else {
            return false;
        };
        let fstype = tail.split_whitespace().next().unwrap_or("");
        unescape(point) == path.as_os_str().to_string_lossy() && fstype.starts_with("fuse")
    })
}

/// mountinfo writes space, tab, newline and backslash as \040 \011 \012 \134.
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..=i + 3]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value = (u32::from(bytes[i + 1] - b'0') << 6)
                | (u32::from(bytes[i + 2] - b'0') << 3)
                | u32::from(bytes[i + 3] - b'0');
            out.push(value as u8);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// PATH's directories without any that lie under `appdir` (a bundled copy of
/// the tool would not be setuid root), then /usr/bin and /bin.
pub fn tool_dirs(path: Option<&std::ffi::OsStr>, appdir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path
        .map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default();
    dirs.retain(|dir| {
        let real = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        !real.starts_with(appdir) && !dir.starts_with(appdir)
    });
    for fallback in FALLBACK_DIRS {
        let fallback = PathBuf::from(fallback);
        if !dirs.contains(&fallback) {
            dirs.push(fallback);
        }
    }
    dirs
}

/// `fusermount3`, else `fusermount`, the first executable file found in `dirs`.
#[cfg(unix)]
fn find_tool(dirs: &[PathBuf]) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    for name in ["fusermount3", "fusermount"] {
        for dir in dirs {
            let candidate = dir.join(name);
            if let Ok(meta) = std::fs::metadata(&candidate) {
                if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// AppImage is Linux only, so other targets have no FUSE unmount tool to find
/// (items.id=798). `detach_before_exit` already stops earlier there,
/// because no /proc/self/exe or FUSE mount exists.
#[cfg(not(unix))]
fn find_tool(_dirs: &[PathBuf]) -> Option<PathBuf> {
    None
}

/// How long to wait before trying the spawn again after "text file busy".
const BUSY_RETRY: Duration = Duration::from_millis(10);

/// Runs `<tool> -u -z -- <mount>` from `/`, with the app's library path
/// removed, and gives up after `wait`.
///
/// items.id=1054: a spawn that fails with ETXTBSY ("text file busy": the
/// file is still open for writing somewhere, e.g. in a process that forked
/// before the writer closed it and has not yet reached its own exec) is tried
/// again until `wait` runs out. The same deadline covers the spawn and the
/// run.
fn run_unmount(tool: &Path, mount: &Path, wait: Duration) -> Outcome {
    let deadline = Instant::now() + wait;
    let mut command = Command::new(tool);
    command
        .args(["-u", "-z", "--"])
        .arg(mount)
        .current_dir("/")
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("LD_PRELOAD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(error) if is_text_file_busy(&error) && Instant::now() < deadline => {
                std::thread::sleep(BUSY_RETRY);
            }
            Err(error) => return Outcome::Failed(format!("spawn: {error}")),
        }
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Outcome::Detached,
            Ok(Some(status)) => return Outcome::Failed(format!("status {status}")),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Outcome::Failed("timed out".into());
            }
            Err(error) => return Outcome::Failed(format!("wait: {error}")),
        }
    }
}

#[cfg(unix)]
fn is_text_file_busy(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ETXTBSY)
}

#[cfg(not(unix))]
fn is_text_file_busy(_error: &std::io::Error) -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const SHORT: Duration = Duration::from_millis(500);

    const INFO: &str = "\
36 25 0:30 / /tmp/.mount_qr12.AbCdEf ro,nosuid,nodev,relatime shared:5 - fuse.qr12.AppImage qr12.AppImage ro,user_id=2000,group_id=2000
37 25 0:31 / /tmp/.mount_pcloud ro,nosuid,nodev,relatime - fuse.pcloud pcloud ro
38 25 0:32 / /tmp/with\\040space ro - fuse.x x ro
39 25 0:33 / /tmp/not-fuse rw - tmpfs tmpfs rw
";

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A temporary "mount": a canonical directory that mountinfo lists as FUSE.
    fn fake_mount() -> (tempfile::TempDir, PathBuf, String) {
        let tmp = tempfile::tempdir().unwrap();
        let mount = std::fs::canonicalize(tmp.path()).unwrap().join("mnt");
        std::fs::create_dir(&mount).unwrap();
        let info = format!("50 25 0:40 / {} ro - fuse.test test ro\n", mount.display());
        (tmp, mount, info)
    }

    fn inputs(mount: &Path, exe: &Path, info: &str, path: Option<&Path>) -> Inputs {
        Inputs {
            appimage_set: true,
            appdir: Some(mount.to_path_buf()),
            exe: Some(exe.to_path_buf()),
            mountinfo: info.to_string(),
            path: path.map(|p| p.as_os_str().to_owned()),
        }
    }

    #[test]
    fn a_fuse_mount_point_is_recognised() {
        assert!(is_fuse_mount_point(
            INFO,
            Path::new("/tmp/.mount_qr12.AbCdEf")
        ));
        assert!(is_fuse_mount_point(INFO, Path::new("/tmp/with space")));
    }

    #[test]
    fn a_directory_that_is_not_a_fuse_mount_point_is_not() {
        assert!(!is_fuse_mount_point(INFO, Path::new("/tmp/not-fuse")));
        assert!(!is_fuse_mount_point(INFO, Path::new("/tmp/.mount_qr12")));
        assert!(!is_fuse_mount_point(INFO, Path::new("/tmp")));
    }

    #[test]
    fn without_the_appimage_variables_nothing_is_done() {
        let (_tmp, mount, info) = fake_mount();
        let exe = mount.join("usr/bin/quietrabbit");
        let mut input = inputs(&mount, &exe, &info, None);
        input.appimage_set = false;
        assert_eq!(detach(&input, SHORT), Outcome::NotAnAppImageMount);
        let mut input = inputs(&mount, &exe, &info, None);
        input.appdir = None;
        assert_eq!(detach(&input, SHORT), Outcome::NotAnAppImageMount);
        let mut input = inputs(&mount, &exe, &info, None);
        input.exe = None;
        assert_eq!(detach(&input, SHORT), Outcome::NotAnAppImageMount);
        // Extract-and-run: APPDIR is an ordinary directory, not in mountinfo.
        let input = inputs(&mount, &exe, INFO, None);
        assert_eq!(detach(&input, SHORT), Outcome::NotAnAppImageMount);
    }

    /// OWNERSHIP, negative: another AppImage's mount is listed and APPDIR names
    /// it, but this process's executable is elsewhere. The tool must not run.
    #[test]
    fn an_exe_outside_the_mount_is_not_ours_and_the_tool_is_not_run() {
        let (tmp, mount, info) = fake_mount();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let marker = tmp.path().join("called");
        script(
            &bin,
            "fusermount3",
            &format!("touch '{}'", marker.display()),
        );
        let outside = Path::new("/usr/bin/quietrabbit");
        let out = detach(&inputs(&mount, outside, &info, Some(&bin)), SHORT);
        assert_eq!(out, Outcome::NotAnAppImageMount);
        assert!(!marker.exists(), "the tool ran for a mount we do not own");
        assert!(mount.exists(), "the directory was removed");
    }

    /// OWNERSHIP, positive: the executable is inside the mount, the tool runs
    /// with `-u -z -- <mount>` and the empty directory is removed.
    #[test]
    fn an_exe_inside_the_mount_detaches_and_removes_the_directory() {
        let (tmp, mount, info) = fake_mount();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let record = tmp.path().join("args");
        script(
            &bin,
            "fusermount3",
            &format!("echo \"$@\" > '{}'", record.display()),
        );
        let exe = mount.join("usr/bin/quietrabbit");
        let out = detach(&inputs(&mount, &exe, &info, Some(&bin)), SHORT);
        assert_eq!(out, Outcome::Detached);
        let args = std::fs::read_to_string(&record).unwrap();
        assert_eq!(args.trim(), format!("-u -z -- {}", mount.display()));
        assert!(!mount.exists(), "the empty mount-point directory stays");
    }

    #[test]
    fn a_failing_tool_is_reported_and_the_directory_stays() {
        let (tmp, mount, info) = fake_mount();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        script(&bin, "fusermount3", "exit 1");
        let exe = mount.join("usr/bin/quietrabbit");
        let out = detach(&inputs(&mount, &exe, &info, Some(&bin)), SHORT);
        assert!(matches!(out, Outcome::Failed(_)));
        assert!(mount.exists());
    }

    #[test]
    fn path_entries_under_appdir_are_skipped_and_fallbacks_added() {
        let tmp = tempfile::tempdir().unwrap();
        let appdir = std::fs::canonicalize(tmp.path()).unwrap().join("app");
        let inside = appdir.join("usr/bin");
        std::fs::create_dir_all(&inside).unwrap();
        let outside = tmp.path().join("host");
        std::fs::create_dir(&outside).unwrap();
        let path = std::env::join_paths([inside.clone(), outside.clone()]).unwrap();
        let dirs = tool_dirs(Some(&path), &appdir);
        assert!(!dirs.contains(&inside));
        assert_eq!(dirs[0], outside);
        assert!(dirs.contains(&PathBuf::from("/usr/bin")));
        assert!(dirs.contains(&PathBuf::from("/bin")));
        // A bundled tool is never the one found: with only that directory on
        // PATH, the answer can come only from the fallbacks.
        script(&inside, "fusermount3", "exit 0");
        let found = find_tool(&tool_dirs(Some(inside.as_os_str()), &appdir));
        assert!(found.is_none_or(|tool| !tool.starts_with(&appdir)));
    }

    #[test]
    fn a_missing_tool_is_reported_not_fatal() {
        assert_eq!(find_tool(&[PathBuf::from("/nonexistent-dir")]), None);
        assert_eq!(find_tool(&[]), None);
    }

    /// items.id=1054: the tool is still open for writing when the unmount
    /// starts (what a sibling test's fork does to a script this test has
    /// just written). The spawn is tried again until the file is closed.
    #[test]
    fn a_tool_still_open_for_writing_is_run_once_it_is_closed() {
        let (tmp, mount, info) = fake_mount();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let record = tmp.path().join("args");
        let tool = script(
            &bin,
            "fusermount3",
            &format!("echo \"$@\" > '{}'", record.display()),
        );
        let writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&tool)
            .unwrap();
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(writer);
        });
        let exe = mount.join("usr/bin/quietrabbit");
        let out = detach(&inputs(&mount, &exe, &info, Some(&bin)), SHORT);
        closer.join().unwrap();
        assert_eq!(out, Outcome::Detached);
        assert!(record.exists(), "the tool never ran");
        assert!(!mount.exists());
    }

    /// items.id=1054: a tool that stays busy is given up on at the deadline,
    /// with the spawn error, not retried for ever.
    #[test]
    fn a_tool_that_stays_busy_fails_at_the_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = script(tmp.path(), "fusermount3", "exit 0");
        let _writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&tool)
            .unwrap();
        let started = Instant::now();
        let out = run_unmount(&tool, Path::new("/tmp"), Duration::from_millis(200));
        let took = started.elapsed();
        assert!(
            matches!(&out, Outcome::Failed(m) if m.starts_with("spawn:")),
            "{out:?}"
        );
        assert!(
            took >= Duration::from_millis(200),
            "gave up early: {took:?}"
        );
        assert!(took < Duration::from_millis(1500), "kept trying: {took:?}");
    }

    /// A real slow executable: killed after the wait, and the call returns.
    #[test]
    fn a_slow_tool_is_killed_after_the_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let slow = script(tmp.path(), "fusermount3", "exec sleep 30");
        let started = Instant::now();
        let out = run_unmount(&slow, Path::new("/tmp"), Duration::from_millis(200));
        assert_eq!(out, Outcome::Failed("timed out".into()));
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(200),
            "returned early: {took:?}"
        );
        assert!(took < Duration::from_millis(1500), "not killed: {took:?}");
    }
}
