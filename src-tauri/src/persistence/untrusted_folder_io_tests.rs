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

/// A data root that shares no ancestry with the folder but the temp directory.
fn data() -> &'static Path {
    static DATA: std::sync::LazyLock<tempfile::TempDir> =
        std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
    DATA.path()
}

/// A folder the user has chosen.
fn chosen() -> tempfile::TempDir {
    let folder = tempfile::tempdir().unwrap();
    os::prepare(folder.path(), data()).unwrap();
    folder
}

fn write(folder: &Path, bytes: &[u8]) -> Result<(), ShareFolderError> {
    os::write(folder, data(), SHARE, bytes, || {})
}

fn read(folder: &Path) -> Result<Option<Vec<u8>>, ShareFolderError> {
    os::read(folder, data(), SHARE, || {}, || {})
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
    let folder = chosen();
    write(folder.path(), b"one").unwrap();
    write(folder.path(), b"two").unwrap();
    assert_eq!(read(folder.path()).unwrap().unwrap(), b"two");
    assert_eq!(names(&share_dir(folder.path())), [UPDATE_NAME]);
}

#[test]
fn nothing_to_read_is_none_and_a_read_creates_nothing() {
    let folder = chosen();
    assert!(read(folder.path()).unwrap().is_none());
    assert_eq!(names(&folder.path().join("quietrabbit")), [MARKER_NAME]);
}

#[test]
fn a_missing_folder_or_an_empty_one_in_its_place_is_paused_and_gets_nothing() {
    let parent = tempfile::tempdir().unwrap();
    let folder = parent.path().join("disk");
    std::fs::create_dir(&folder).unwrap();
    os::prepare(&folder, data()).unwrap();
    write(&folder, b"one").unwrap();
    let away = parent.path().join("away");
    let paused = |folder: &Path| {
        for result in [
            os::check(folder, data()),
            write(folder, b"two"),
            read(folder).map(drop),
        ] {
            assert!(
                matches!(result, Err(ShareFolderError::Paused)),
                "{result:?}"
            );
        }
    };

    // Unplugged: nothing is created where it was.
    std::fs::rename(&folder, &away).unwrap();
    paused(&folder);
    assert!(!folder.exists());

    // An empty mount point left behind: nothing is written into it.
    std::fs::create_dir(&folder).unwrap();
    paused(&folder);
    assert!(names(&folder).is_empty());

    // The directory is there and the marker is not.
    std::fs::create_dir(folder.join("quietrabbit")).unwrap();
    paused(&folder);
    assert!(names(&folder.join("quietrabbit")).is_empty());

    // The disk is back.
    std::fs::remove_dir(folder.join("quietrabbit")).unwrap();
    std::fs::remove_dir(&folder).unwrap();
    std::fs::rename(&away, &folder).unwrap();
    assert_eq!(read(&folder).unwrap().unwrap(), b"one");
    write(&folder, b"two").unwrap();
}

#[test]
fn choosing_needs_an_existing_folder_and_marks_it_once() {
    let parent = tempfile::tempdir().unwrap();
    let missing = parent.path().join("missing");
    let file = parent.path().join("file");
    std::fs::write(&file, "x").unwrap();
    for path in [&missing, &file] {
        assert!(matches!(
            os::prepare(path, data()),
            Err(ShareFolderError::NoFolder)
        ));
    }
    assert!(!missing.exists(), "the folder is never created");

    let folder = chosen();
    let marker = folder.path().join("quietrabbit").join(MARKER_NAME);
    assert_eq!(std::fs::read(&marker).unwrap(), MARKER_TEXT);
    os::prepare(folder.path(), data()).unwrap();
    assert_eq!(std::fs::read(&marker).unwrap(), MARKER_TEXT);
}

/// Takes the write permission away, and says whether that had an effect (it
/// has none for root).
fn read_only(paths: &[&Path]) -> bool {
    use std::os::unix::fs::PermissionsExt;
    for path in paths {
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & !0o222)).unwrap();
    }
    std::fs::File::create(paths[0].join("probe")).is_err()
}

fn writable(paths: &[&Path]) {
    use std::os::unix::fs::PermissionsExt;
    for path in paths {
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o200)).unwrap();
    }
}

#[test]
fn a_marked_folder_that_is_read_only_can_be_chosen_and_read_but_not_written() {
    let folder = chosen();
    write(folder.path(), b"one").unwrap();
    let top = folder.path().join("quietrabbit");
    let dir = share_dir(folder.path());
    let marker = top.join(MARKER_NAME);
    let all = [folder.path(), &top, &dir, &marker];
    if !read_only(&all) {
        writable(&all);
        return;
    }
    let chosen_again = os::prepare(folder.path(), data());
    let got = read(folder.path());
    let written = write(folder.path(), b"two");
    writable(&all);
    chosen_again.unwrap();
    assert_eq!(got.unwrap().unwrap(), b"one");
    assert!(
        matches!(&written, Err(ShareFolderError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "{written:?}"
    );
}

#[test]
fn a_read_only_folder_with_no_marker_or_an_empty_one_is_refused_at_choosing() {
    for empty_marker in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        let top = folder.path().join("quietrabbit");
        let marker = top.join(MARKER_NAME);
        let mut all = vec![folder.path().to_path_buf()];
        if empty_marker {
            std::fs::create_dir(&top).unwrap();
            std::fs::write(&marker, "").unwrap();
            all.extend([top.clone(), marker.clone()]);
        }
        let all: Vec<&Path> = all.iter().map(|p| p.as_path()).collect();
        if !read_only(&all) {
            writable(&all);
            return;
        }
        let result = os::prepare(folder.path(), data());
        writable(&all);
        assert!(
            matches!(&result, Err(ShareFolderError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
            "{result:?}"
        );
    }
}

#[test]
fn a_link_at_the_marker_or_its_directory_is_refused_and_its_target_untouched() {
    let folder = tempfile::tempdir().unwrap();
    let victim = tempfile::tempdir().unwrap();
    symlink(victim.path(), folder.path().join("quietrabbit")).unwrap();
    assert!(matches!(
        os::prepare(folder.path(), data()),
        Err(ShareFolderError::Link)
    ));
    assert!(names(victim.path()).is_empty());

    std::fs::remove_file(folder.path().join("quietrabbit")).unwrap();
    std::fs::create_dir(folder.path().join("quietrabbit")).unwrap();
    let target = victim.path().join("target");
    symlink(&target, folder.path().join("quietrabbit").join(MARKER_NAME)).unwrap();
    assert!(matches!(
        os::prepare(folder.path(), data()),
        Err(ShareFolderError::Link)
    ));
    assert!(matches!(
        os::check(folder.path(), data()),
        Err(ShareFolderError::Link)
    ));
    assert!(!target.exists());
}

#[test]
fn a_folder_that_is_inside_or_contains_the_data_root_is_refused_at_every_use() {
    let parent = tempfile::tempdir().unwrap();
    let data = parent.path().join("home/data");
    let inside = data.join("sub");
    std::fs::create_dir_all(&inside).unwrap();
    let link = parent.path().join("link");
    symlink(&inside, &link).unwrap();

    for folder in [&data, &inside, &link] {
        assert!(matches!(
            os::prepare(folder, &data),
            Err(ShareFolderError::InsideData)
        ));
    }
    for folder in [parent.path().join("home"), parent.path().to_path_buf()] {
        assert!(matches!(
            os::prepare(&folder, &data),
            Err(ShareFolderError::ContainsData)
        ));
    }
    assert!(
        names(&inside).is_empty(),
        "nothing is written to a refused folder"
    );

    // Chosen while it was fine, then turned into a link to the data root.
    let folder = parent.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    os::prepare(&folder, &data).unwrap();
    std::fs::create_dir_all(data.join("quietrabbit")).unwrap();
    std::fs::write(data.join("quietrabbit").join(MARKER_NAME), "x").unwrap();
    std::fs::rename(&folder, parent.path().join("old")).unwrap();
    symlink(&data, &folder).unwrap();
    assert!(matches!(
        os::write(&folder, &data, SHARE, b"x", || {}),
        Err(ShareFolderError::InsideData)
    ));
    assert!(matches!(
        os::read(&folder, &data, SHARE, || {}, || {}),
        Err(ShareFolderError::InsideData)
    ));
    assert_eq!(names(&data.join("quietrabbit")), [MARKER_NAME]);
}

#[test]
fn a_link_at_a_directory_level_is_refused_and_its_target_untouched() {
    for level in 0..3 {
        let folder = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        std::fs::write(victim.path().join(MARKER_NAME), "x").unwrap();
        let parts = ["quietrabbit", "persona-shares", SHARE];
        let mut path = folder.path().to_path_buf();
        for part in &parts[..level] {
            path.push(part);
            std::fs::create_dir(&path).unwrap();
        }
        if level > 0 {
            std::fs::write(folder.path().join("quietrabbit").join(MARKER_NAME), "x").unwrap();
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
        assert_eq!(names(victim.path()), [MARKER_NAME], "level {level}");
    }
}

#[test]
fn a_link_at_the_update_file_or_an_old_temp_name_leaves_its_target_untouched() {
    let folder = chosen();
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
        let folder = chosen();
        let victim = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(victim.path().join("persona-shares").join(SHARE)).unwrap();
        std::fs::write(victim.path().join(MARKER_NAME), "x").unwrap();
        let swapped = folder.path().join(level);
        let moved = folder.path().join("moved");

        os::write(folder.path(), data(), SHARE, b"mine", || {
            std::fs::rename(&swapped, &moved).unwrap();
            symlink(victim.path(), &swapped).unwrap();
        })
        .unwrap();

        assert_eq!(
            names(victim.path()),
            [MARKER_NAME, "persona-shares"],
            "{level}"
        );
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
    let folder = chosen();
    write(folder.path(), b"mine").unwrap();
    let other = chosen();
    write(other.path(), b"theirs").unwrap();

    let got = os::read(
        folder.path(),
        data(),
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
    let folder = chosen();
    write(folder.path(), b"mine").unwrap();
    let got = os::read(
        folder.path(),
        data(),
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
    let folder = chosen();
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
    let folder = chosen();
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
    let folder = chosen();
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

/// The public functions take the data root from the app.
#[tokio::test]
async fn a_share_id_that_is_a_path_and_an_over_cap_update_are_refused() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    std::env::set_var("QR_DATA_ROOT", data());
    let folder = chosen();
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
    assert_eq!(names(&folder.path().join("quietrabbit")), [MARKER_NAME]);
    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
}
