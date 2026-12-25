//! A spare copy of shared.db (items.id=1083). shared.db holds the only wraps of
//! every account's data key: lost or damaged, nobody can sign in, and the app
//! used to look freshly installed.
//!
//! `refresh` writes the whole file to instance/shared.spare.db (the ruling: all
//! of it, so that limits on what a Focus may do come back too). `recover` runs
//! before the migration at startup and uses the spare only when the real file
//! is damaged, missing or has lost its accounts while account folders are
//! there. The damaged file is set aside, never deleted. A spare can be older
//! than the file it replaces, so each account is told to check its settings.

use std::path::{Path, PathBuf};

use sqlx::{ConnectOptions, Connection};

use crate::auth::{key_rotation_io as io, keys_salvage};

const SPARE: &str = "shared.spare.db";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to do.
    Fine,
    /// The spare copy is now shared.db.
    Restored,
    /// Damaged (or without its accounts) and no spare to use.
    DamagedNoSpare,
    /// Gone, account folders are there, and no spare to use.
    MissingNoSpare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Missing,
    /// Readable, with at least one account.
    WithAccounts,
    NoAccounts,
    Damaged,
    /// Busy, a read error: not judged and not touched.
    Unsure,
}

fn main_path(root: &Path) -> PathBuf {
    root.join("instance").join("shared.db")
}

fn spare_path(root: &Path) -> PathBuf {
    root.join("instance").join(SPARE)
}

fn account_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root.join("users")) else {
        return Vec::new();
    };
    entries.flatten().map(|e| e.path()).collect()
}

/// Written into an account's folder at each sign-in: the folder is an account.
const SIGNED_IN: &str = "signed_in";

pub fn mark_signed_in(user_id: &str) {
    let Ok(dir) = crate::persistence::path_segment::user_dir(user_id) else {
        return;
    };
    if let Err(e) = std::fs::write(dir.join(SIGNED_IN), b"") {
        log::warn!("shared_spare: couldn't mark an account folder: {e}");
    }
}

/// An account that was signed in at least once: it carries the mark, or (from
/// before the mark) has its keys file, or what is left of one, and a
/// `personas` folder. A creation that stopped has neither, and must not keep a
/// fresh install from creating its account.
fn is_account_folder(dir: &Path) -> bool {
    if dir.join(SIGNED_IN).is_file() {
        return true;
    }
    dir.join("personas").is_dir()
        && std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("integration_keys.db")
            })
        })
}

pub fn account_folders_exist(root: &Path) -> bool {
    account_dirs(root).iter().any(|d| is_account_folder(d))
}

fn says_damaged(e: &sqlx::Error) -> bool {
    let text = e.to_string();
    // SQLite: 11 corrupt, 26 not a database.
    text.contains("(code: 11)") || text.contains("(code: 26)") || text.contains("(code: 267)")
}

async fn state_of(path: &Path) -> State {
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return State::Missing,
        Err(_) => return State::Unsure,
    }
    let judged = async {
        let mut conn = crate::providers::utils::quiet_connect_options()
            .filename(path)
            .create_if_missing(false)
            .connect()
            .await?;
        let rows: Vec<String> = sqlx::query_scalar("PRAGMA quick_check")
            .fetch_all(&mut conn)
            .await?;
        if rows.iter().any(|r| r != "ok") {
            return Ok(State::Damaged);
        }
        let users: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'users'",
        )
        .fetch_one(&mut conn)
        .await?;
        let any = users > 0
            && sqlx::query_scalar::<_, i64>("SELECT count(*) FROM users")
                .fetch_one(&mut conn)
                .await?
                > 0;
        conn.close().await?;
        Ok::<_, sqlx::Error>(if any {
            State::WithAccounts
        } else {
            State::NoAccounts
        })
    };
    match judged.await {
        Ok(state) => state,
        Err(e) if says_damaged(&e) => State::Damaged,
        Err(e) => {
            log::warn!("shared_spare: couldn't check a database: {e}");
            State::Unsure
        }
    }
}

/// Write the spare copy from the live pool. Never from a file with no account
/// in it, so that an emptied file does not replace a good spare. A failure
/// removes the old spare: it may hold a password wrap that no longer works.
pub async fn refresh(pool: &sqlx::SqlitePool) {
    let Some(root) = crate::providers::utils::try_get_data_root() else {
        return;
    };
    if let Err(e) = write_spare(pool, &root).await {
        log::warn!("shared_spare: couldn't write the spare copy: {e}");
        if let Err(e) = io::remove_if_exists(&spare_path(&root)) {
            log::warn!("shared_spare: couldn't remove the out-of-date spare copy: {e}");
        }
    }
}

static WRITING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn write_spare(
    pool: &sqlx::SqlitePool,
    root: &Path,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _one = WRITING.lock().await;
    let mut conn = pool.acquire().await?;
    let any: Option<i64> = sqlx::query_scalar("SELECT 1 FROM users LIMIT 1")
        .fetch_optional(&mut *conn)
        .await?;
    if any.is_none() {
        return Ok(());
    }
    let tmp = root.join("instance").join("shared.spare.tmp");
    io::remove_if_exists(&tmp)?;
    sqlx::query("VACUUM INTO ?")
        .bind(tmp.to_string_lossy().into_owned())
        .execute(&mut *conn)
        .await?;
    // No more readable than the file it copies.
    std::fs::set_permissions(&tmp, std::fs::metadata(main_path(root))?.permissions())?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)?
        .sync_all()?;
    std::fs::rename(&tmp, spare_path(root))?;
    Ok(())
}

/// Run before shared.db is migrated or opened.
pub async fn recover(root: &Path) -> std::io::Result<Outcome> {
    let main = main_path(root);
    let state = state_of(&main).await;
    let folders = account_folders_exist(root);
    let lost = match state {
        State::WithAccounts | State::Unsure => false,
        State::NoAccounts | State::Missing => folders,
        State::Damaged => true,
    };
    if !lost {
        return Ok(Outcome::Fine);
    }
    let spare = spare_path(root);
    if state_of(&spare).await != State::WithAccounts {
        return Ok(if state == State::Missing {
            Outcome::MissingNoSpare
        } else {
            Outcome::DamagedNoSpare
        });
    }
    let tmp = root.join("instance").join("shared.restore.tmp");
    std::fs::copy(&spare, &tmp)?;
    if state == State::Missing {
        // Sidecars of a file that is gone must not meet the copy.
        let aside = io::aside_path(&main, 0);
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut from = main.as_os_str().to_owned();
            from.push(suffix);
            let mut to = aside.as_os_str().to_owned();
            to.push(suffix);
            if Path::new(&from).exists() {
                std::fs::rename(&from, &to)?;
            }
        }
    } else {
        io::set_aside(&main, 0)?;
    }
    std::fs::rename(&tmp, &main)?;
    for dir in account_dirs(root) {
        if is_account_folder(&dir) {
            keys_salvage::add_notice(&dir, &["main_restored"])?;
        }
    }
    log::warn!("shared_spare: shared.db was replaced by its spare copy");
    Ok(Outcome::Restored)
}

#[cfg(test)]
#[path = "shared_spare_tests.rs"]
mod tests;
