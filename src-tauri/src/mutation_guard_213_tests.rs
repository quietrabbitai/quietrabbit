// Handoff 28 task 213: a test that catches a mutation no existing test noticed
// (main 568ad49d). Every value is invented.

use crate::auth::key_rotation_io as io;
use crate::auth::keys_salvage;

/// D04 (auth/keys_salvage.rs replace): the marker that names the set-aside file
/// is written before the keys file is moved, so a replacement stopped between
/// the two can be finished, never leaving an empty keys file. A crash cannot
/// be made between two lines, so the move is made to fail instead: a directory
/// stands where its -wal sidecar must go. The marker must already be there.
#[tokio::test]
async fn d04_the_salvage_marker_is_written_before_the_keys_file_moves() {
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("integration_keys.db");
    std::fs::write(&keys, b"a damaged keys file").unwrap();
    std::fs::write(dir.path().join("integration_keys.db-wal"), b"its wal").unwrap();
    let aside = io::aside_path(&keys, 3);
    let mut blocked = aside.as_os_str().to_owned();
    blocked.push("-wal");
    let blocked = std::path::PathBuf::from(blocked);
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("keep"), b"x").unwrap();

    let result = keys_salvage::replace(&keys, "00", "00", 3).await;
    assert!(result.is_err(), "the move fails");
    assert!(keys.exists(), "the keys file was not moved");
    assert!(
        keys_salvage::is_unfinished(&keys),
        "the marker was written before the move"
    );
}
