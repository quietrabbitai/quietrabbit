// src-tauri/tests/data_dir_umask.rs
//
// Audit M-9: main() sets umask 077 so that every file and directory QR or its
// children create afterwards is private to the account. umask is per process,
// so this runs in a test binary of its own rather than among the library's
// unit tests, where it would change the modes other tests see.

#[cfg(unix)]
#[test]
fn files_and_directories_made_after_restrict_umask_are_private() {
    use std::os::unix::fs::PermissionsExt;

    assert_eq!(quietrabbit_lib::data_dir_mode::original_umask(), None);
    let previous = quietrabbit_lib::data_dir_mode::restrict_umask();
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("shared.db");
    let dir = tmp.path().join("users");
    std::fs::write(&file, b"x").unwrap();
    std::fs::create_dir(&dir).unwrap();
    let file_mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;

    // A second call reports the umask the first one set.
    let now = quietrabbit_lib::data_dir_mode::restrict_umask();
    assert_eq!(now, quietrabbit_lib::data_dir_mode::PRIVATE_UMASK);
    assert_eq!(
        file_mode, 0o600,
        "a new file must be 0600 (umask was {previous:o})"
    );
    assert_eq!(dir_mode, 0o700, "a new directory must be 0700");
    // The umask QR started under is kept for the browser, not the 077 the
    // second call saw.
    assert_eq!(
        quietrabbit_lib::data_dir_mode::original_umask(),
        Some(previous)
    );
}
