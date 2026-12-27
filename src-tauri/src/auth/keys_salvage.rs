//! A damaged integration_keys.db is set aside and a new one made with what can
//! still be read from it (items.id=1083). Used by sign-in and by a key change
//! or restore, which must do it before the old key is dropped.
//!
//! THE SAFE SIDE (Jason's ruling, 2026-12-24): only rows that cannot widen what
//! the app may do are carried over. Never a consent; never an approval to spend
//! unattended; of the provider choices only the refusals. A table this module
//! does not list is not carried (a test makes a new table choose).
//!
//! Reading is table by table and row by row (sqlite's recover does not work on
//! an encrypted file): a table with a damaged page gives the rows before it.
//! With the first page or the salt damaged nothing is readable.
//!
//! CRASH SAFETY: `<name>.salvage` names the set-aside file and exists from just
//! before it is set aside until the new file is in place; `<name>.rebuild` is
//! the new file while it is filled. A stop anywhere is finished by `replace`
//! at the next sign-in. The set-aside file is never written to on purpose and
//! never deleted.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use futures_util::TryStreamExt;
use sqlx::{ConnectOptions, Connection, Row, SqliteConnection, TypeInfo, ValueRef};

use crate::auth::key_rotation_io as io;
use crate::persistence::migrations::MigrationError;

/// What a table's rows may do in the new file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Carry {
    All,
    /// Never: the person is asked again, or the app works it out again.
    Nothing,
    /// Only the rows matching this condition.
    Where(&'static str),
    /// All rows, with these columns replaced by this SQL value.
    Set(&'static [(&'static str, &'static str)]),
}

const CONFIRMATION_TABLE: &str = "recovery_confirmations";

/// In an order that keeps foreign keys satisfied.
const TABLES: &[(&str, Carry)] = &[
    ("integration_keys", Carry::All),
    ("provider_consent", Carry::Nothing),
    // Looser than none: after a new consent a kept row covers its model
    // without the checks a new model gets (spend/consent_terms.rs).
    ("model_baseline", Carry::Nothing),
    // Agrees to nothing (consent is still judged), and without it a moved
    // catalog default would move the person.
    ("model_followed", Carry::All),
    // items.id=1085: an answer about a newer version. Agrees to nothing.
    ("model_update_choice", Carry::All),
    (
        "provider_limits",
        Carry::Set(&[("approves_unattended", "0")]),
    ),
    ("provider_usage_ledger", Carry::All),
    ("price_overrides", Carry::All),
    ("calibration", Carry::Nothing),
    ("provider_rate_snapshot", Carry::Nothing),
    // A limit the person set on a model's replies.
    (
        "provider_live_models",
        Carry::Where("user_output_limit IS NOT NULL"),
    ),
    ("provider_model_refresh", Carry::Nothing),
    ("persona_registry", Carry::All),
    (
        "user_provider_preference",
        Carry::Where("user_preference = 'declined'"),
    ),
    ("group_sync_settings", Carry::All),
    // With no hash the next push sends again, a revocation included.
    (
        "persona_share_sync_settings",
        Carry::Set(&[("last_content_hash", "NULL"), ("last_pushed_at", "NULL")]),
    ),
    ("persona_view_share_settings", Carry::All),
    ("export_events", Carry::All),
    ("export_event_personas", Carry::All),
    ("persona_import_aliases", Carry::All),
    (CONFIRMATION_TABLE, Carry::All),
    ("user_local_models", Carry::All),
    ("model_speed", Carry::Nothing),
    // The sharing identity and the share keys cross together or not at all
    // (`drop_half_a_sharing_identity`). A checked code is about another account.
    ("identity_key", Carry::All),
    ("identity_contacts", Carry::All),
    ("persona_share_keys", Carry::All),
];

const VIEW_SHARE_TABLE: &str = "persona_view_share_settings";

const LEDGER_TABLE: &str = "provider_usage_ledger";

/// The model_id of a ledger row written by [`count_cost_limits_as_reached`],
/// not by a call, so a screen can tell it apart.
pub const SALVAGED_MODEL_ID: &str = "salvaged";

/// items.id=1083 (182-F1): a ledger that did not come across whole has lost
/// spending, and the newest rows are the ones lost (they end the file), while
/// the limits came across whole. Counted as it is, every cost limit would have
/// more room than before the damage. So each carried cost limit gets one row,
/// dated now, in its own scope, at the limit's own value: it counts as reached
/// until its period turns. Run limits are left out: they count one run.
/// Written into the new file before it is put in place, so a stop before that
/// writes it again.
async fn count_cost_limits_as_reached(
    new: &mut SqliteConnection,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), SalvageError> {
    let limits: Vec<(String, Option<String>, i64)> = sqlx::query_as(
        "SELECT scope_kind, scope_id, limit_value FROM provider_limits \
         WHERE metric = 'cost_usd' AND period <> 'run'",
    )
    .fetch_all(&mut *new)
    .await?;
    let at = crate::persistence::provider_spend_store::ledger_timestamp(now);
    for (kind, scope_id, limit) in limits {
        let scoped = |want: &str| scope_id.as_deref().filter(|_| kind == want);
        sqlx::query(
            "INSERT INTO provider_usage_ledger \
             (id, recorded_at, provider_id, model_id, persona_id, focus_id, run_id, \
              tokens_in, tokens_out, requests, cost_micros, price_source, outcome, usage_source) \
             VALUES (?, ?, ?, ?, ?, ?, NULL, 0, 0, 0, ?, 'unknown', 'ok', 'none')",
        )
        .bind(format!("salvaged-{}", uuid::Uuid::new_v4()))
        .bind(&at)
        .bind(scoped("provider").unwrap_or(SALVAGED_MODEL_ID))
        .bind(SALVAGED_MODEL_ID)
        .bind(scoped("persona"))
        .bind(scoped("focus"))
        .bind(limit)
        .execute(&mut *new)
        .await?;
    }
    Ok(())
}

/// A view-only share received, whose folder did not come across, can no longer
/// be told that it was withdrawn: its copy is set aside, not shown on. Before
/// the new file is in place, so that a stopped run does this again.
async fn set_aside_view_caches(
    keys: &Path,
    new: &mut SqliteConnection,
    epoch: u64,
) -> Result<(), SalvageError> {
    let Some(shares) = keys.parent().map(|d| d.join("persona_view_shares")) else {
        return Ok(());
    };
    if !shares.is_dir() {
        return Ok(());
    }
    let known: BTreeSet<String> =
        sqlx::query_scalar("SELECT share_id FROM persona_view_share_settings")
            .fetch_all(new)
            .await?
            .into_iter()
            .collect();
    for entry in std::fs::read_dir(shares)? {
        let entry = entry?;
        if !known.contains(entry.file_name().to_string_lossy().as_ref()) {
            io::set_aside(&entry.path().join("view_cache.db"), epoch)?;
        }
    }
    Ok(())
}

/// What the person is still to be told (items.id=1083): codes, one a line, in
/// the account folder. No name, path or secret. A file and not a row, because
/// the database that would hold it is the one that was damaged.
const NOTICE_FILE: &str = "account_files.notice";

pub fn read_notice(user_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(user_dir.join(NOTICE_FILE))
        .map(|s| s.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Add codes to what is already waiting.
pub fn add_notice(user_dir: &Path, codes: &[&str]) -> std::io::Result<()> {
    let mut all = read_notice(user_dir);
    for code in codes {
        if !all.iter().any(|c| c == code) {
            all.push((*code).to_owned());
        }
    }
    std::fs::write(user_dir.join(NOTICE_FILE), all.join("\n"))
}

/// After the names were restored from their copies (items.id=1083): a waiting
/// notice says some Persona names are lost only if `lost`. One that is already
/// dismissed is not brought back.
pub fn settle_names_notice(user_dir: &Path, lost: bool) -> std::io::Result<()> {
    let mut codes = read_notice(user_dir);
    let concerned = codes
        .iter()
        .any(|c| c == "names" || c == "settings_unreadable");
    if !concerned {
        return Ok(());
    }
    codes.retain(|c| c != "names");
    if lost {
        codes.push("names".to_owned());
    }
    if codes.is_empty() {
        return dismiss_notice(user_dir);
    }
    std::fs::write(user_dir.join(NOTICE_FILE), codes.join("\n"))
}

pub fn dismiss_notice(user_dir: &Path) -> std::io::Result<()> {
    io::remove_if_exists(&user_dir.join(NOTICE_FILE)).map(drop)
}

/// In the account folder while the record of a confirmed recovery phrase is one
/// a damaged file took with it. Unlike the notice, dismissing does not end it.
const CONFIRMATION_LOST: &str = "recovery_confirmation.lost";

pub fn confirmation_was_lost(user_id: &str) -> bool {
    crate::persistence::path_segment::user_dir(user_id)
        .is_ok_and(|dir| dir.join(CONFIRMATION_LOST).is_file())
}

/// A phrase has been confirmed again.
pub fn forget_confirmation_lost(user_id: &str) {
    if let Ok(dir) = crate::persistence::path_segment::user_dir(user_id) {
        if let Err(e) = io::remove_if_exists(&dir.join(CONFIRMATION_LOST)) {
            log::warn!("keys_salvage: couldn't remove the lost-confirmation mark: {e}");
        }
    }
}

impl Salvage {
    /// The codes of what the person is told.
    fn notice_codes(&self) -> Vec<&'static str> {
        if self.unreadable {
            return vec!["settings_unreadable"];
        }
        let mut codes = vec!["settings_file"];
        if self.consents_lost {
            codes.push("consents");
        }
        if self.choices_lost {
            codes.push("choices");
        }
        for table in &self.incomplete {
            codes.push(match *table {
                "integration_keys" => "keys",
                "provider_limits" => "limits",
                "provider_usage_ledger" | "price_overrides" => "usage",
                "persona_registry" => "names",
                "group_sync_settings"
                | "persona_share_sync_settings"
                | "persona_view_share_settings" => "folders",
                "identity_key" | "identity_contacts" | "persona_share_keys" => "sharing",
                _ => "other",
            });
        }
        codes
    }
}

/// What did not come across.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Salvage {
    /// Tables that could not be read to the end, or had a row the new file
    /// refused.
    pub incomplete: BTreeSet<&'static str>,
    /// The file held, or may have held, a consent.
    pub consents_lost: bool,
    /// The file held, or may have held, provider choices other than refusals.
    pub choices_lost: bool,
    /// Nothing in the file could be read at all. What it held is not known, so
    /// the person is told that and not a list of losses they may never have had.
    pub unreadable: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SalvageError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Migration(#[from] MigrationError),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Sqlcipher(#[from] crate::persistence::sqlcipher_guard::SqlcipherUnavailable),
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

fn marker(path: &Path) -> PathBuf {
    beside(path, ".salvage")
}

/// Whether a replacement of `path` was started and not finished.
pub fn is_unfinished(path: &Path) -> bool {
    marker(path).exists()
}

/// The set-aside file a marker names, if it is there.
fn marked_aside(path: &Path) -> Option<PathBuf> {
    let name = std::fs::read_to_string(marker(path)).ok()?;
    let aside = path.parent()?.join(name.trim());
    aside.is_file().then_some(aside)
}

fn remove_new_file(rebuild: &Path) -> std::io::Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        io::remove_if_exists(&beside(rebuild, suffix))?;
    }
    Ok(())
}

/// Set the keys database at `path` aside and put a new one, holding its safe
/// readable rows, in its place. Safe to repeat: it finishes a replacement that
/// was stopped. `None` when there was nothing to do.
///
/// `old_key` opens the file as it is now, `new_key` the new one (the same at
/// sign-in; the two sides of a key change otherwise).
pub async fn replace(
    path: &Path,
    old_key: &str,
    new_key: &str,
    epoch: u64,
) -> Result<Option<Salvage>, SalvageError> {
    let aside = match marked_aside(path) {
        // The new file is only ever put in place whole.
        Some(_) if path.exists() => {
            std::fs::remove_file(marker(path))?;
            return Ok(None);
        }
        Some(aside) => aside,
        None => {
            io::remove_if_exists(&marker(path))?;
            if !path.exists() {
                return Ok(None);
            }
            let aside = io::aside_path(path, epoch);
            let name = aside.file_name().unwrap_or_default().to_string_lossy();
            std::fs::write(marker(path), name.as_bytes())?;
            io::set_aside_to(path, &aside)?;
            aside
        }
    };

    let rebuild = beside(path, ".rebuild");
    remove_new_file(&rebuild)?;
    crate::persistence::migrations::migrate_keys_db_with_key(&rebuild, new_key).await?;
    let mut new = crate::providers::utils::connect_options_encrypted(&rebuild, new_key)?
        .create_if_missing(false)
        .connect()
        .await?;
    let salvage = copy_rows(&aside, old_key, &mut new).await?;
    if salvage.incomplete.contains(LEDGER_TABLE) {
        count_cost_limits_as_reached(&mut new, chrono::Utc::now()).await?;
    }
    if salvage.incomplete.contains(VIEW_SHARE_TABLE) {
        set_aside_view_caches(path, &mut new, epoch).await?;
    }
    if let Some(dir) = path.parent() {
        add_notice(dir, &salvage.notice_codes())?;
        if salvage.unreadable || salvage.incomplete.contains(CONFIRMATION_TABLE) {
            std::fs::write(dir.join(CONFIRMATION_LOST), b"")?;
        }
    }
    // One file, with nothing beside it, so that renaming it moves all of it.
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&mut new)
        .await?;
    sqlx::query("PRAGMA journal_mode=DELETE")
        .execute(&mut new)
        .await?;
    new.close().await?;
    std::fs::rename(&rebuild, path)?;
    std::fs::remove_file(marker(path))?;
    Ok(Some(salvage))
}

async fn columns(conn: &mut SqliteConnection, table: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
        .bind(table)
        .fetch_all(conn)
        .await
}

/// Everything unreadable: nothing crossed.
fn nothing_read() -> Salvage {
    Salvage {
        incomplete: TABLES
            .iter()
            .filter(|(_, carry)| *carry != Carry::Nothing)
            .map(|(table, _)| *table)
            .collect(),
        consents_lost: true,
        choices_lost: true,
        unreadable: true,
    }
}

/// The set-aside file, read-only: opening it must not write to it.
async fn open_old(aside: &Path, old_key: &str) -> Result<Option<SqliteConnection>, SalvageError> {
    let options = crate::providers::utils::connect_options_encrypted(aside, old_key)?
        .create_if_missing(false)
        .read_only(true);
    Ok(options.connect().await.ok())
}

/// A connection for each question: after a page fails to authenticate,
/// SQLCipher answers nothing more on the same one.
async fn copy_rows(
    aside: &Path,
    old_key: &str,
    new: &mut SqliteConnection,
) -> Result<Salvage, SalvageError> {
    // Its list of tables first: without that no row can be reached.
    let listed = match open_old(aside, old_key).await? {
        Some(mut old) => sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sqlite_master")
            .fetch_one(&mut old)
            .await
            .is_ok(),
        None => false,
    };
    if !listed {
        return Ok(nothing_read());
    }
    let mut salvage = Salvage {
        consents_lost: may_hold(aside, old_key, "SELECT count(*) FROM provider_consent").await?,
        choices_lost: may_hold(
            aside,
            old_key,
            "SELECT count(*) FROM user_provider_preference NOT INDEXED \
             WHERE user_preference <> 'declined'",
        )
        .await?,
        ..Salvage::default()
    };
    for &(table, carry) in TABLES {
        if carry == Carry::Nothing {
            continue;
        }
        let complete = match open_old(aside, old_key).await? {
            Some(mut old) => copy_table(&mut old, new, table, carry).await?,
            None => false,
        };
        if !complete {
            salvage.incomplete.insert(table);
        }
    }
    drop_half_a_sharing_identity(new, &mut salvage).await?;
    Ok(salvage)
}

/// items.id=1038 (decisions.id=1015): the identity key and the share keys are
/// only right together. A share record that is lost while the identity stays
/// lets an old grant be accepted again, from sequence zero and as never
/// withdrawn; a record that stays while the identity is lost would be used
/// under a new one. With a new identity every old grant is refused, and without
/// records nothing is sent or applied.
async fn drop_half_a_sharing_identity(
    new: &mut SqliteConnection,
    salvage: &mut Salvage,
) -> Result<(), SalvageError> {
    const PAIR: [&str; 2] = ["identity_key", "persona_share_keys"];
    let orphaned: i64 = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM persona_share_keys)
         AND NOT EXISTS (SELECT 1 FROM identity_key)",
    )
    .fetch_one(&mut *new)
    .await?;
    if orphaned == 0 && !PAIR.iter().any(|t| salvage.incomplete.contains(t)) {
        return Ok(());
    }
    for table in PAIR {
        sqlx::query(&format!("DELETE FROM {table}"))
            .execute(&mut *new)
            .await?;
        salvage.incomplete.insert(table);
    }
    Ok(())
}

/// Whether the count is above zero, or cannot be told.
async fn may_hold(aside: &Path, old_key: &str, count: &str) -> Result<bool, SalvageError> {
    let Some(mut old) = open_old(aside, old_key).await? else {
        return Ok(true);
    };
    let n = sqlx::query_scalar::<_, i64>(count)
        .fetch_one(&mut old)
        .await;
    Ok(n.map_or(true, |n| n > 0))
}

enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

fn value(row: &sqlx::sqlite::SqliteRow, i: usize) -> Result<Value, sqlx::Error> {
    let raw = row.try_get_raw(i)?;
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let kind = raw.type_info().name().to_owned();
    Ok(match kind.as_str() {
        "INTEGER" | "BOOLEAN" => Value::Integer(row.try_get_unchecked(i)?),
        "REAL" => Value::Real(row.try_get_unchecked(i)?),
        "BLOB" => Value::Blob(row.try_get_unchecked(i)?),
        _ => Value::Text(row.try_get_unchecked(i)?),
    })
}

/// Copy one table. `Ok(false)`: not all of it came across. `Err`: the NEW file
/// could not be written, and the whole replacement is tried again later.
async fn copy_table(
    old: &mut SqliteConnection,
    new: &mut SqliteConnection,
    table: &str,
    carry: Carry,
) -> Result<bool, sqlx::Error> {
    let Ok(old_columns) = columns(old, table).await else {
        return Ok(false);
    };
    // A file from before this table existed has none: nothing is lost.
    if old_columns.is_empty() {
        return Ok(true);
    }
    let shared: Vec<String> = columns(new, table)
        .await?
        .into_iter()
        .filter(|c| old_columns.contains(c))
        .collect();
    let selected: Vec<String> = shared
        .iter()
        .map(|c| match carry {
            Carry::Set(set) => set
                .iter()
                .find(|(name, _)| name == c)
                .map_or_else(|| c.clone(), |(_, v)| (*v).to_owned()),
            _ => c.clone(),
        })
        .collect();
    let condition = match carry {
        Carry::Where(condition) => format!(" WHERE {condition}"),
        _ => String::new(),
    };
    // NOT INDEXED: a damaged index must not hide rows the table still has.
    let select = format!(
        "SELECT {} FROM {table} NOT INDEXED{condition}",
        selected.join(", ")
    );
    let insert = format!(
        "INSERT OR IGNORE INTO {table} ({}) VALUES ({})",
        shared.join(", "),
        vec!["?"; shared.len()].join(", ")
    );
    let mut complete = true;
    let mut rows = sqlx::query(&select).fetch(&mut *old);
    loop {
        let row = match rows.try_next().await {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(_) => return Ok(false),
        };
        let mut query = sqlx::query(&insert);
        let mut readable = true;
        for i in 0..shared.len() {
            query = match value(&row, i) {
                Ok(Value::Null) => query.bind(None::<String>),
                Ok(Value::Integer(v)) => query.bind(v),
                Ok(Value::Real(v)) => query.bind(v),
                Ok(Value::Text(v)) => query.bind(v),
                Ok(Value::Blob(v)) => query.bind(v),
                Err(_) => {
                    readable = false;
                    break;
                }
            };
        }
        // A row the new file's rules refuse is left out and said so.
        if !readable || query.execute(&mut *new).await?.rows_affected() == 0 {
            complete = false;
        }
    }
    Ok(complete)
}

#[cfg(test)]
#[path = "keys_salvage_tests.rs"]
mod tests;
