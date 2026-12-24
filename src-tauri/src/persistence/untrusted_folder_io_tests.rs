use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use super::*;

const SHARE: &str = "share-1";

fn share_dir(folder: &Path) -> PathBuf {
    folder.join("quietrabbit/persona-shares").join(SHARE)
}

fn update(folder: &Path) -> PathBuf {
    share_dir(folder).join(UPDATE_NAME)
}

fn write(folder: &Path, bytes: &[u8]) -> Result<(), ShareFolderError> {
    os::write(folder, SHARE, bytes, || {})
}

fn read(folder: &Path) -> Result<Option<Vec<u8>>, ShareFolderError> {
    os::read(folder, SHARE, || {}, || {})
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_written_update_is_read_back_and_leaves_no_temp_file() {
    let folder = tempfile::tempdir().unwrap();
    write(folder.path(), b"one").unwrap();
    write(folder.path(), b"two").unwrap();
    assert_eq!(read(folder.path()).unwrap().unwrap(), b"two");
    assert_eq!(names(&share_dir(folder.path())), [UPDATE_NAME]);
}

#[test]
fn nothing_to_read_is_none_and_a_missing_folder_is_not_created() {
    let folder = tempfile::tempdir().unwrap();
    assert!(read(folder.path()).unwrap().is_none());
    assert!(names(folder.path()).is_empty(), "a read creates nothing");

    let gone = folder.path().join("unplugged");
    assert!(read(&gone).unwrap().is_none());
    assert!(write(&gone, b"x").is_err());
    assert!(!gone.exists(), "a write never creates the chosen folder");
}

#[test]
fn a_link_at_a_directory_level_is_refused_and_its_target_untouched() {
    for level in 0..3 {
        let folder = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        let parts = ["quietrabbit", "persona-shares", SHARE];
        let mut path = folder.path().to_path_buf();
        for part in &parts[..level] {
            path.push(part);
            std::fs::create_dir(&path).unwrap();
        }
        symlink(victim.path(), path.join(parts[level])).unwrap();

        assert!(
            matches!(write(folder.path(), b"x"), Err(ShareFolderError::Link)),
            "level {level}"
        );
        assert!(
            matches!(read(folder.path()), Err(ShareFolderError::Link)),
            "level {level}"
        );
        assert!(names(victim.path()).is_empty(), "level {level}");
    }
}

#[test]
fn a_link_at_the_update_file_or_an_old_temp_name_leaves_its_target_untouched() {
    let folder = tempfile::tempdir().unwrap();
    let victim = folder.path().join("victim");
    std::fs::write(&victim, "keep me").unwrap();
    std::fs::create_dir_all(share_dir(folder.path())).unwrap();
    symlink(&victim, update(folder.path())).unwrap();
    // The fixed name the old writer staged into.
    symlink(&victim, share_dir(folder.path()).join("update.qrshare.tmp")).unwrap();

    assert!(matches!(read(folder.path()), Err(ShareFolderError::Link)));
    write(folder.path(), b"new").unwrap();

    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
    assert!(!update(folder.path())
        .symlink_metadata()
        .unwrap()
        .is_symlink());
    assert_eq!(read(folder.path()).unwrap().unwrap(), b"new");
}

#[test]
fn a_directory_swapped_after_it_was_opened_has_no_effect_on_a_write() {
    for level in ["quietrabbit", "quietrabbit/persona-shares/share-1"] {
        let folder = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(victim.path().join("persona-shares").join(SHARE)).unwrap();
        let swapped = folder.path().join(level);
        let moved = folder.path().join("moved");

        os::write(folder.path(), SHARE, b"mine", || {
            std::fs::rename(&swapped, &moved).unwrap();
            symlink(victim.path(), &swapped).unwrap();
        })
        .unwrap();

        assert_eq!(names(victim.path()), ["persona-shares"], "{level}");
        assert!(names(&victim.path().join("persona-shares").join(SHARE)).is_empty());
        let landed = if level == "quietrabbit" {
            moved.join("persona-shares").join(SHARE)
        } else {
            moved
        };
        assert_eq!(std::fs::read(landed.join(UPDATE_NAME)).unwrap(), b"mine");
    }
}

#[test]
fn a_directory_swapped_after_it_was_opened_has_no_effect_on_a_read() {
    let folder = tempfile::tempdir().unwrap();
    write(folder.path(), b"mine").unwrap();
    let other = tempfile::tempdir().unwrap();
    write(other.path(), b"theirs").unwrap();

    let got = os::read(
        folder.path(),
        SHARE,
        || {
            std::fs::rename(share_dir(folder.path()), folder.path().join("moved")).unwrap();
            symlink(share_dir(other.path()), share_dir(folder.path())).unwrap();
        },
        || {},
    )
    .unwrap();

    assert_eq!(got.unwrap(), b"mine");
}

/// What is judged is what was opened, whatever the path names by then.
#[test]
fn a_file_replaced_after_it_was_opened_is_still_the_one_judged_and_read() {
    let folder = tempfile::tempdir().unwrap();
    write(folder.path(), b"mine").unwrap();
    let got = os::read(
        folder.path(),
        SHARE,
        || {},
        || {
            std::fs::remove_file(update(folder.path())).unwrap();
            std::fs::File::create(update(folder.path()))
                .unwrap()
                .set_len(MAX_SHARE_FILE_BYTES as u64 + 1)
                .unwrap();
        },
    )
    .unwrap();
    assert_eq!(got.unwrap(), b"mine");
}

#[test]
fn an_oversize_file_is_refused_and_one_at_the_cap_is_read() {
    let folder = tempfile::tempdir().unwrap();
    write(folder.path(), &vec![7u8; MAX_SHARE_FILE_BYTES]).unwrap();
    assert_eq!(
        read(folder.path()).unwrap().unwrap().len(),
        MAX_SHARE_FILE_BYTES
    );
    std::fs::File::create(update(folder.path()))
        .unwrap()
        .set_len(MAX_SHARE_FILE_BYTES as u64 + 1)
        .unwrap();
    assert!(matches!(
        read(folder.path()),
        Err(ShareFolderError::TooLargeToRead)
    ));
}

#[test]
fn a_fifo_a_directory_and_a_dev_zero_link_are_refused_without_waiting() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(share_dir(folder.path())).unwrap();
    let path = update(folder.path());

    let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    assert!(matches!(
        read(folder.path()),
        Err(ShareFolderError::NotOrdinary)
    ));

    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(
        read(folder.path()),
        Err(ShareFolderError::NotOrdinary)
    ));

    std::fs::remove_dir(&path).unwrap();
    symlink("/dev/zero", &path).unwrap();
    assert!(matches!(read(folder.path()), Err(ShareFolderError::Link)));
}

#[test]
fn only_our_own_old_temp_files_are_removed() {
    let folder = tempfile::tempdir().unwrap();
    let dir = share_dir(folder.path());
    std::fs::create_dir_all(&dir).unwrap();
    let old = std::time::SystemTime::now() - STALE_TEMP_AGE * 2;
    for name in [".update.aaaa.tmp", "notes.tmp"] {
        std::fs::File::create(dir.join(name))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    std::fs::File::create(dir.join(".update.bbbb.tmp")).unwrap();

    write(folder.path(), b"x").unwrap();

    assert_eq!(names(&dir), [".update.bbbb.tmp", "notes.tmp", UPDATE_NAME]);
}

#[tokio::test]
async fn a_share_id_that_is_a_path_and_an_over_cap_update_are_refused() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().to_str().unwrap();
    for id in ["..", "../x", "a/b", ""] {
        assert!(matches!(
            write_update(root, id, b"x".to_vec()).await,
            Err(ShareFolderError::ShareId(_))
        ));
        assert!(matches!(
            read_update(root, id).await,
            Err(ShareFolderError::ShareId(_))
        ));
    }
    assert!(matches!(
        write_update(root, SHARE, vec![0; MAX_SHARE_FILE_BYTES + 1]).await,
        Err(ShareFolderError::TooLargeToSend)
    ));
    assert!(names(folder.path()).is_empty());
}
