//! The two account databases sign-in cannot do without, integration_keys.db and
//! cloud_chat_cookies.db, when one of them cannot be opened (items.id=1083).
//!
//! The judgement of what is damaged is auth::key_rotation_io's (assess_db): a
//! page that does not authenticate, or content that fails quick_check. Busy, a
//! full disk and any other failure are never called damage. Sign-in reaches
//! this only after the password has unwrapped the data key, so a wrong
//! password never does.

use std::path::{Path, PathBuf};

use crate::auth::kdf;
use crate::auth::key_rotation_io::{self as io, DbHealth, ItemTarget, OpenProbe, RekeyError};
use crate::auth::subkeys::DbPurpose;
use crate::persistence::migrations::MigrationError;

/// A file is damaged and the recovery phrase gets the person back in.
pub const SIGN_IN_DAMAGED_USE_PHRASE: &str = "account_file_damaged_use_phrase";
/// A file is damaged and no way in can be promised.
pub const SIGN_IN_DAMAGED: &str = "account_file_damaged";
/// Another program holds a file.
pub const SIGN_IN_BUSY: &str = "account_file_busy";
pub const SIGN_IN_DISK_FULL: &str = "disk_full";
/// A file could not be opened for a reason that says nothing about its content.
pub const SIGN_IN_UNREADABLE: &str = "account_file_unreadable";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountFile {
    Keys,
    Cookies,
}

impl AccountFile {
    pub fn name(self) -> &'static str {
        match self {
            AccountFile::Keys => "integration_keys.db",
            AccountFile::Cookies => "cloud_chat_cookies.db",
        }
    }

    pub fn purpose(self) -> DbPurpose {
        match self {
            AccountFile::Keys => DbPurpose::IntegrationKeys,
            AccountFile::Cookies => DbPurpose::CloudCookies,
        }
    }
}

/// What is wrong with a file that could not be opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    /// A page does not authenticate, or SQLite says corrupt or not a database.
    PagesDamaged,
    /// Every page authenticates and the content fails its check.
    StructureDamaged,
    Busy,
    DiskFull,
    Other,
}

/// What an error says without the file being looked at again.
fn trouble_of_error(e: &MigrationError) -> Option<Trouble> {
    let text = match e {
        MigrationError::Locked => return Some(Trouble::Busy),
        MigrationError::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            ) =>
        {
            return Some(Trouble::DiskFull)
        }
        MigrationError::Failed {
            diagnostic: Some(diagnostic),
            ..
        } => diagnostic.clone(),
        other => other.to_string(),
    };
    // SQLite's primary result codes: busy 5, locked 6, full 13.
    if text.contains("(code: 5)") || text.contains("(code: 6)") || text.contains("(code: 517)") {
        Some(Trouble::Busy)
    } else if text.contains("(code: 13)") {
        Some(Trouble::DiskFull)
    } else {
        None
    }
}

/// Why the file at `path` could not be opened under `db_key`.
pub async fn diagnose(path: &Path, db_key: &str, e: &MigrationError) -> Trouble {
    if let Some(trouble) = trouble_of_error(e) {
        return trouble;
    }
    if !path.is_file() {
        return Trouble::Other;
    }
    match io::assess_db(path, db_key).await {
        Ok(DbHealth::Damaged) => Trouble::PagesDamaged,
        Ok(DbHealth::StructureOnly) => Trouble::StructureDamaged,
        Ok(DbHealth::Sound) => Trouble::Other,
        Err(RekeyError::Busy) => Trouble::Busy,
        Err(_) => Trouble::Other,
    }
}

/// Whether any other database of the account opens under this data key. It is
/// what shows that a file which does not open is damaged and the key is right
/// (the rotation's own rule, items.id=1028), and what a restore by recovery
/// phrase needs.
pub async fn another_database_opens(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
    epoch: u64,
    not: &Path,
) -> bool {
    let Ok(dir) = crate::persistence::path_segment::user_dir(user_id) else {
        return false;
    };
    let Ok(inventory) = io::inventory(&dir).await else {
        return false;
    };
    for item in inventory.items {
        let ItemTarget::Db(target) = &item.target else {
            continue;
        };
        // An empty file opens under any key and proves nothing.
        if item.abs_path == not || item.bytes == 0 {
            continue;
        }
        let Ok(key) = io::db_key_for(target, dek, user_id, epoch) else {
            continue;
        };
        if io::probe_open(&item.abs_path, &key).await == OpenProbe::Opens {
            return true;
        }
    }
    false
}

pub fn path_of(user_id: &str, file: AccountFile) -> Option<PathBuf> {
    crate::persistence::path_segment::user_dir(user_id)
        .ok()
        .map(|dir| dir.join(file.name()))
}

pub fn key_of(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
    epoch: u64,
    file: AccountFile,
) -> Option<zeroize::Zeroizing<String>> {
    let target = io::DbTarget {
        purpose: file.purpose(),
        scope: crate::auth::subkeys::ACCOUNT_SCOPE.to_owned(),
    };
    io::db_key_for(&target, dek, user_id, epoch).ok()
}

/// What `login` answers when `file` could not be opened. A stable code, or the
/// migration's own plain sentence; never the database's text.
pub async fn sign_in_answer(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
    epoch: u64,
    file: AccountFile,
    e: &MigrationError,
) -> String {
    log::warn!("sign-in: {} could not be opened: {e:?}", file.name());
    let (Some(path), Some(key)) = (path_of(user_id, file), key_of(user_id, dek, epoch, file))
    else {
        return SIGN_IN_UNREADABLE.to_owned();
    };
    match diagnose(&path, &key, e).await {
        Trouble::PagesDamaged => {
            if another_database_opens(user_id, dek, epoch, &path).await {
                SIGN_IN_DAMAGED_USE_PHRASE.to_owned()
            } else {
                SIGN_IN_DAMAGED.to_owned()
            }
        }
        // A restore carries such a file as it is (items.id=1028), so the
        // phrase would not help.
        Trouble::StructureDamaged => SIGN_IN_DAMAGED.to_owned(),
        Trouble::Busy => SIGN_IN_BUSY.to_owned(),
        Trouble::DiskFull => SIGN_IN_DISK_FULL.to_owned(),
        Trouble::Other => match e {
            MigrationError::Failed { plain_language, .. } => plain_language.clone(),
            _ => SIGN_IN_UNREADABLE.to_owned(),
        },
    }
}
