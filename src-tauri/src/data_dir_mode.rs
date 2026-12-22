// src-tauri/src/data_dir_mode.rs
//
// Audit M-9: QR's data directory and the files in it are private to the
// account that runs QR.
//
// Before this, the data root was made with create_dir_all under the usual
// umask 022, so it was 0755 and every database 0644. Wherever the home
// directory can be traversed (homes carried over from older Debian and Ubuntu
// releases, admin-made accounts), another local account could read plaintext
// shared.db (names, the Argon2 salt with the password wrap and recovery seal,
// sign-in history) and copy every encrypted database for offline guessing.
//
// Three parts, all called from main.rs:
// - restrict_umask(): umask 077 for the whole process, early in main(), before
//   any file, thread or child, so everything QR or its children create later
//   (databases, WAL and journal files, blobs, exports, CEF and Ollama files) is
//   0600 or 0700. The two re-invocation dispatches above it create no file, and
//   the children they serve are started later by this process, so they inherit
//   it. A file a user exports is now 0600 too. The browser QR opens is the
//   exception: it gets original_umask() back (provider_credentials/opener.rs).
// - prepare_data_root(): creates the data root (and any missing parent, as the
//   XDG base directory spec asks) with mode 0700, then REPAIRS the mode of the
//   data root and instance/ when an older build left them open to group or
//   others. Closing the two directories closes every file under them, so the
//   0644 files an older build wrote need no change.
// - A data root or instance/ owned by another account is not changed (chmod
//   would fail); prepare_data_root reports it and main.rs logs a warning.
//
// Unix only. On other targets restrict_umask does nothing and
// prepare_data_root is create_dir_all; no Windows ACL is set.
//
// This module also says where the data root is (data_root_dir).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The directory QR keeps its data in: Tauri's app-data directory, except on
/// Windows, where it is the local one (%LOCALAPPDATA%, decisions.id=992). The
/// Windows app-data directory is in the roaming profile, which a domain can copy
/// to a server, and QR's data is encrypted databases and models of many GB.
/// The one place the crate asks Tauri for it (tested below).
pub fn data_root_dir<R: tauri::Runtime>(app: &impl tauri::Manager<R>) -> tauri::Result<PathBuf> {
    if cfg!(windows) {
        app.path().app_local_data_dir()
    } else {
        app.path().app_data_dir()
    }
}

/// The umask the process started with, kept by the first restrict_umask().
static ORIGINAL_UMASK: OnceLock<u32> = OnceLock::new();

/// The umask QR was started under, or None where restrict_umask() has not run.
/// For the one child that is the user's own program, not a part of QR: the
/// browser QR opens (provider_credentials::opener) gets it back, so what that
/// browser saves has the modes the user chose.
pub fn original_umask() -> Option<u32> {
    ORIGINAL_UMASK.get().copied()
}

/// The umask main() sets: no group or other bits on anything QR creates.
pub const PRIVATE_UMASK: u32 = 0o077;

/// The mode of the data root and instance/.
pub const PRIVATE_DIR_MODE: u32 = 0o700;

/// Sets the process umask to 077 and returns the previous one. Affects every
/// thread and every child started afterwards.
#[cfg(unix)]
pub fn restrict_umask() -> u32 {
    // SAFETY: umask takes a plain integer and cannot fail.
    let previous = unsafe { libc::umask(PRIVATE_UMASK as libc::mode_t) } as u32;
    // Only the first call saw the umask the process was started with.
    let _ = ORIGINAL_UMASK.set(previous);
    previous
}

/// Not unix: nothing to do.
#[cfg(not(unix))]
pub fn restrict_umask() -> u32 {
    0
}

/// Creates `dir` with mode 0700 if it is missing and repairs the mode of `dir`
/// and `dir/instance` if group or other bits are set. Either may be a symlink
/// to a directory: the directory it points to is checked. Returns one warning for
/// each of the two that belongs to another account (left as it is). An error
/// means the directory could not be made or repaired; main.rs stops startup.
#[cfg(unix)]
pub fn prepare_data_root(dir: &Path) -> io::Result<Vec<String>> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(dir)?;

    // SAFETY: geteuid takes no argument and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let mut warnings = Vec::new();
    for path in [dir.to_path_buf(), dir.join("instance")] {
        // items.id=1047 (R28-1): follows a symlink, so a data root or
        // instance/ moved to another disk and linked back is accepted, and
        // the directory it points to is the one checked and repaired
        // (set_permissions follows links too). A link to anything but a
        // directory is still refused.
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if !meta.is_dir() {
            return Err(io::Error::other(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        if meta.uid() != uid {
            warnings.push(format!(
                "{} belongs to another account (uid {}), not to this one (uid {uid}); \
                 its permissions were not changed",
                path.display(),
                meta.uid()
            ));
            continue;
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(PRIVATE_DIR_MODE))?;
        }
    }
    Ok(warnings)
}

/// Not unix: create the directory, nothing to repair.
#[cfg(not(unix))]
pub fn prepare_data_root(dir: &Path) -> io::Result<Vec<String>> {
    std::fs::create_dir_all(dir)?;
    Ok(Vec::new())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_new_data_root_and_its_missing_parents_are_private() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("share").join("ai.quietrabbit.app");
        let warnings = prepare_data_root(&root).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(root.parent().unwrap()), 0o700);
    }

    #[test]
    fn an_open_data_root_and_instance_dir_are_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ai.quietrabbit.app");
        let instance = root.join("instance");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(instance.join("shared.db"), b"x").unwrap();
        for dir in [&root, &instance] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let warnings = prepare_data_root(&root).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&instance), 0o700);
    }

    #[test]
    fn a_private_data_root_is_left_as_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ai.quietrabbit.app");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        prepare_data_root(&root).unwrap();
        assert_eq!(mode(&root), 0o700);
    }

    #[test]
    fn a_data_root_that_is_a_file_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ai.quietrabbit.app");
        std::fs::write(&root, b"not a directory").unwrap();
        assert!(prepare_data_root(&root).is_err());
    }

    /// R28-1 (items.id=1047): a data root that is a symlink to a directory
    /// (moved to another disk, say) is accepted as it was before M-9, and the
    /// directory it points to is the one whose mode is repaired.
    #[test]
    fn a_symlinked_data_root_is_followed_and_its_target_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("other-disk");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = tmp.path().join("ai.quietrabbit.app");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let warnings = prepare_data_root(&link).expect("a symlinked data root is accepted");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(mode(&real), 0o700, "the target's mode is repaired");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link itself is left in place"
        );
    }

    /// R28-1 (items.id=1047), second case: a real data root whose instance/ is
    /// a symlink to a directory is accepted, and the target is repaired.
    #[test]
    fn a_symlinked_instance_dir_is_followed_and_its_target_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ai.quietrabbit.app");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let real = tmp.path().join("instance-elsewhere");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::os::unix::fs::symlink(&real, root.join("instance")).unwrap();
        prepare_data_root(&root).expect("a symlinked instance/ is accepted");
        assert_eq!(mode(&real), 0o700);
    }

    /// A symlink to a file is still not a directory, and is refused.
    #[test]
    fn a_symlink_to_a_file_is_still_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ai.quietrabbit.app");
        std::fs::create_dir(&root).unwrap();
        let file = tmp.path().join("a-file");
        std::fs::write(&file, b"x").unwrap();
        std::os::unix::fs::symlink(&file, root.join("instance")).unwrap();
        let err = prepare_data_root(&root).unwrap_err();
        assert!(err.to_string().contains("is not a directory"), "{err}");
    }
}

/// data_root_dir runs only against a built app, which these tests do not have,
/// and the Windows branch never runs on the test machines, so both are checked
/// as text.
#[cfg(test)]
mod data_root_tests {
    use std::path::Path;

    fn sources(dir: &Path, found: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                found.push((crate::test_support::slashed(&path), text));
            }
        }
    }

    #[test]
    fn windows_takes_the_local_app_data_directory() {
        let own = include_str!("data_dir_mode.rs");
        let body = &own[own.find("pub fn data_root_dir").unwrap()..];
        let body: String = body[..body.find("\n}\n").unwrap()]
            .split_whitespace()
            .collect();
        assert!(
            body.ends_with(
                "ifcfg!(windows){app.path().app_local_data_dir()}\
                 else{app.path().app_data_dir()}"
            ),
            "{body}"
        );
    }

    /// decisions.id=992: a second place resolving a data directory could put
    /// Windows data back in the roaming profile.
    #[test]
    fn nothing_else_asks_tauri_for_a_data_directory() {
        let mut found = Vec::new();
        sources(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.len() > 50, "the scan found {} files", found.len());
        for (path, text) in found {
            if path.ends_with("data_dir_mode.rs") {
                continue;
            }
            for needle in [
                "app_data_dir(",
                "app_local_data_dir(",
                "app_config_dir(",
                "app_cache_dir(",
                "BaseDirectory::",
                "dirs::data",
            ] {
                let code = text
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .any(|l| l.contains(needle));
                assert!(!code, "{path} resolves a data directory with {needle}");
            }
        }
    }
}
