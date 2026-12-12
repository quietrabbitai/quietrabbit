// src-tauri/src/provider_credentials/opener.rs
//
// The one place that asks the operating system to open a URL (items.id=714).
// Uses the `open` crate, called from Rust only: no Tauri opener plugin and no
// capability permission exists, so the webview cannot open anything itself
// (a source-scan test in provider_credentials/tests.rs pins both).
//
// Callers pass a URL that url_policy::resolve already accepted. The seam is a
// trait so tests record the URL instead of launching a browser.

/// Opens a URL in the user's default browser.
pub trait UrlOpener: Send + Sync {
    fn open(&self, url: &str) -> Result<(), String>;
}

/// The real opener.
pub struct SystemOpener;

impl UrlOpener for SystemOpener {
    fn open(&self, url: &str) -> Result<(), String> {
        // Detached: the browser process outlives this call and its output is
        // not ours. The error text carries no URL.
        open_detached(url).map_err(|e| format!("could not open the browser: {}", e.kind()))
    }
}

/// Linux and the other non-Apple unixes: the launcher (xdg-open and its
/// fallbacks) is our child, so a browser it starts would inherit QR's umask
/// 077 (audit M-9) and save everything the user downloads as 0600. Each
/// launcher therefore gets back the umask QR was started under.
#[cfg(all(unix, not(target_os = "macos")))]
fn open_detached(url: &str) -> std::io::Result<()> {
    let umask = crate::data_dir_mode::original_umask();
    let mut last_error = std::io::Error::other("no launcher");
    for mut command in open::commands(url) {
        match spawn_detached(&mut command, umask) {
            Ok(()) => return Ok(()),
            Err(e) => last_error = e,
        }
    }
    Err(last_error)
}

/// macOS hands the URL to LaunchServices and Windows to the shell: neither
/// browser is started under QR's umask, so the crate's own call is used.
#[cfg(not(all(unix, not(target_os = "macos"))))]
fn open_detached(url: &str) -> std::io::Result<()> {
    open::that_detached(url)
}

/// What open::that_detached does on these systems (no standard streams, a
/// second fork and a new session, so the launcher is not QR's child), plus
/// `umask` in the launcher when given.
#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_detached(command: &mut std::process::Command, umask: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: between fork and exec only umask, fork, _exit and setsid run,
    // all async-signal-safe, and nothing allocates.
    unsafe {
        command.pre_exec(move || {
            if let Some(mask) = umask {
                libc::umask(mask as libc::mode_t);
            }
            match libc::fork() {
                -1 => return Err(std::io::Error::last_os_error()),
                0 => (),
                _ => libc::_exit(0),
            }
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Reaps the intermediate child of the second fork.
    command.spawn()?.wait().map(|_| ())
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::*;

    /// The umask a launcher runs under, read back from the launcher itself.
    fn launched_umask(umask: Option<u32>) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("umask");
        let mut command = std::process::Command::new("sh");
        // Written aside and renamed, so a partial file is never read.
        command
            .arg("-c")
            .arg("umask > \"$0.part\" && mv \"$0.part\" \"$0\"")
            .arg(&out);
        spawn_detached(&mut command, umask).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !out.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the launcher never ran"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::read_to_string(&out).unwrap().trim().to_owned()
    }

    /// Audit M-9: the browser gets the umask it is handed, not QR's own.
    #[test]
    fn a_launcher_gets_the_umask_it_is_given() {
        for mask in [0o022_u32, 0o007] {
            let seen = launched_umask(Some(mask));
            assert_eq!(u32::from_str_radix(&seen, 8).unwrap(), mask, "{seen}");
        }
    }
}
