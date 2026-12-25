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
use crate::auth::keys_salvage::{self, SalvageError};
use crate::auth::subkeys::DbPurpose;
use crate::persistence::migrations::MigrationError;

/// A file is damaged, and nothing shows that the key is right.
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

/// What `recover` did about a file that could not be opened.
#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    /// The file was set aside (or a leftover sidecar settled): open it again.
    TryAgain,
    /// Sign-in fails with this answer. A stable code, or the migration's own
    /// plain sentence; never the database's text.
    Refused(String),
}

/// Deal with a `file` that could not be opened at sign-in. A damaged one is
/// renamed `<name>.damaged-e<epoch>` with its sidecars, never deleted, and the
/// caller then creates a new one. Called only after the password unwrapped
/// `dek`, under ONE_AT_A_TIME.
///
/// PAGES that do not authenticate are damage only when another database of the
/// account opens under the same key (items.id=1028); that includes a file
/// locked with an older key, say one copied back from a backup. A file whose
/// pages all authenticate and whose content fails its check proves the key
/// itself.
pub async fn recover(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
    epoch: u64,
    file: AccountFile,
    e: &MigrationError,
) -> Recovery {
    log::warn!("sign-in: {} could not be opened: {e:?}", file.name());
    let refused = |code: &str| Recovery::Refused(code.to_owned());
    let (Some(path), Some(key)) = (path_of(user_id, file), key_of(user_id, dek, epoch, file))
    else {
        return refused(SIGN_IN_UNREADABLE);
    };
    let mut trouble = diagnose(&path, &key, e).await;
    // A leftover -wal or -journal may be all that stops the file opening
    // (the rotation's own settle; it acts only on "not a database").
    if trouble == Trouble::PagesDamaged
        && io::probe_open(&path, &key).await == OpenProbe::NotADatabase
    {
        match io::settle_stale_sidecars(&path, &[&key]).await {
            Ok(true) => return Recovery::TryAgain,
            Ok(false) => {}
            Err(RekeyError::Busy) => trouble = Trouble::Busy,
            Err(_) => trouble = Trouble::Other,
        }
    }
    match trouble {
        Trouble::PagesDamaged => {
            if !another_database_opens(user_id, dek, epoch, &path).await {
                return refused(SIGN_IN_DAMAGED);
            }
        }
        Trouble::StructureDamaged => {}
        Trouble::Busy => return refused(SIGN_IN_BUSY),
        Trouble::DiskFull => return refused(SIGN_IN_DISK_FULL),
        Trouble::Other => {
            return match e {
                MigrationError::Failed { plain_language, .. } => {
                    Recovery::Refused(plain_language.clone())
                }
                _ => refused(SIGN_IN_UNREADABLE),
            }
        }
    }
    let done = match file {
        AccountFile::Keys => keys_salvage::replace(&path, &key, &key, epoch)
            .await
            .map(drop),
        // Nothing in it is worth reading back: the websites are signed in again.
        AccountFile::Cookies => path
            .parent()
            .map_or(Ok(()), |dir| keys_salvage::add_notice(dir, &["cookies"]))
            .and_then(|()| io::set_aside(&path, epoch))
            .map_err(SalvageError::from),
    };
    match done {
        Ok(()) => {
            log::warn!(
                "sign-in: {} was damaged and has been set aside",
                file.name()
            );
            Recovery::TryAgain
        }
        Err(e) => {
            log::warn!("sign-in: couldn't set {} aside: {e}", file.name());
            refused(answer_for_salvage(&e))
        }
    }
}

fn answer_for_salvage(e: &SalvageError) -> &'static str {
    let full = matches!(e, SalvageError::Io(io) if io.kind() == std::io::ErrorKind::StorageFull)
        || e.to_string().contains("(code: 13)");
    if full {
        SIGN_IN_DISK_FULL
    } else {
        SIGN_IN_UNREADABLE
    }
}

/// Finish a keys replacement an earlier run was stopped in, before anything
/// makes an empty file in its place.
pub async fn finish_replacement(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
    epoch: u64,
) -> Result<(), String> {
    let file = AccountFile::Keys;
    let (Some(path), Some(key)) = (path_of(user_id, file), key_of(user_id, dek, epoch, file))
    else {
        return Ok(());
    };
    if keys_salvage::is_unfinished(&path) {
        if let Err(e) = keys_salvage::replace(&path, &key, &key, epoch).await {
            log::warn!("sign-in: couldn't finish replacing {}: {e}", file.name());
            return Err(answer_for_salvage(&e).to_owned());
        }
    }
    Ok(())
}

/// Held while sign-in opens and, if need be, replaces the account files, so
/// that one attempt never sets aside what another has just made.
pub static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
