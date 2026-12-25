// src-tauri/src/ollama_log.rs
//
// items.id=1091 (audit L-15): where the sidecar's own output goes. It went to
// the app's stderr, and so into the journal. It now goes to a file of its own
// in the sidecar's HOME (0700), with a size cap.
//
// The files hold what Ollama and its runner print: its configuration, model
// loading and per-request timings and token counts. No prompt or reply text:
// Ollama prints those only with OLLAMA_DEBUG*, which the sidecar never
// inherits (ollama_spawn_thread::INHERITED_ENV). Checked on 0.40.19; re-check
// on a pin bump.
//
// One file for the current start (`serve.log`) and one for what came before
// (`serve.log.1`). The sidecar writes to the file itself, in append mode, not
// through a pipe of QR's: a Go program dies of SIGPIPE when its stderr reader
// is gone, which would stop `serve` before it stops its runner on the way out
// (PROC-4). The cap is therefore applied by looking at the file (`cap`, on the
// liveness poll), so it can be passed by what is written between two looks.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Past this size the current file is moved aside and emptied.
pub(crate) const CAP_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn path(home: &Path) -> PathBuf {
    home.join("serve.log")
}

pub(crate) fn previous_path(home: &Path) -> PathBuf {
    home.join("serve.log.1")
}

/// Before a start: the last start's file becomes the previous one.
pub(crate) fn rotate(home: &Path) {
    match fs::rename(path(home), previous_path(home)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("ollama_log: could not move the old sidecar log aside: {e}"),
    }
}

/// The file a sidecar writes to, readable by this user only on unix. `None`
/// (the output is then thrown away, never inherited) when it cannot be opened.
pub(crate) fn open(home: &Path) -> Option<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path(home)) {
        Ok(file) => Some(file),
        Err(e) => {
            log::warn!("ollama_log: could not open the sidecar log, discarding its output: {e}");
            None
        }
    }
}

/// Keeps the current file under `cap_bytes`: copies it over the previous one
/// and empties it in place, so the sidecar's append handle stays good.
pub(crate) fn cap(home: &Path, cap_bytes: u64) {
    let current = path(home);
    if !fs::metadata(&current).is_ok_and(|m| m.len() > cap_bytes) {
        return;
    }
    let previous = previous_path(home);
    let _ = fs::remove_file(&previous);
    if let Err(e) = fs::copy(&current, &previous) {
        log::warn!("ollama_log: could not keep a copy of the sidecar log: {e}");
    }
    // Emptied even when the copy failed: the cap holds either way.
    if let Err(e) = OpenOptions::new()
        .write(true)
        .open(&current)
        .and_then(|file| file.set_len(0))
    {
        log::warn!("ollama_log: could not empty the sidecar log: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn rotate_keeps_exactly_the_last_start() {
        let home = tempfile::tempdir().unwrap();
        rotate(home.path()); // nothing there yet
        for text in ["first", "second"] {
            rotate(home.path());
            open(home.path())
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }
        assert_eq!(fs::read(path(home.path())).unwrap(), b"second");
        assert_eq!(fs::read(previous_path(home.path())).unwrap(), b"first");
    }

    #[test]
    fn past_the_cap_the_file_is_emptied_and_the_writer_goes_on_from_the_start() {
        let home = tempfile::tempdir().unwrap();
        let mut writer = open(home.path()).unwrap();
        writer.write_all(b"0123456789").unwrap();
        cap(home.path(), 10);
        assert_eq!(fs::read(path(home.path())).unwrap(), b"0123456789");
        assert!(!previous_path(home.path()).exists());

        writer.write_all(b"x").unwrap();
        cap(home.path(), 10);
        assert_eq!(fs::read(path(home.path())).unwrap(), b"");
        assert_eq!(
            fs::read(previous_path(home.path())).unwrap(),
            b"0123456789x"
        );

        // Append mode: no hole where the old contents were.
        writer.write_all(b"after").unwrap();
        assert_eq!(fs::read(path(home.path())).unwrap(), b"after");
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        open(home.path()).unwrap();
        let mode = fs::metadata(path(home.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
