//! The check on a new export file's password (items.id=966 unit 4;
//! decisions.id=971 J9, 975; decisions.id=662 addendum 3). The password must
//! pass the account password rules and must NOT be the account password.
//!
//! The second test is a guessing oracle for the account password at an unlocked
//! session, so EVERY SUBMIT THAT GETS AN ANSWER ABOUT THE ACCOUNT WRITES
//! EXACTLY ONE auth_failures ROW, a match included (this amends
//! decisions.id=856 for export): a row means a counted attempt. A submit the
//! password rules reject never reaches the account check and is not counted.
//!
//! WHAT STOPS GUESSING is the sign-in lockout (items.id=632), which is NOT
//! BUILT: today `is_locked_out` is false and the rows pile up uncounted. Nothing
//! in the app calls this yet (items.id=971 adds the command), and the export
//! ships only after 632. For 632 to cover this, its threshold and lock writing
//! must live inside `record_failed_attempt`, which both outcomes reach, with
//! count and lock in one transaction. A successful SIGN-IN resets the count; an
//! export check never does.
//!
//! ONE AT A TIME, so a parallel submit cannot pass the lock check before the
//! last one's row is written. This does not serialise it against a sign-in or a
//! credential change at the same moment: that is 632's.
//!
//! NO PASSWORD IS STORED, LOGGED OR PUT IN AN ERROR. This module prints
//! nothing, and its errors carry nothing.

use std::future::Future;

use thiserror::Error;
use zeroize::Zeroizing;

use crate::auth::password_policy::{self, PasswordPolicyError};
use crate::auth::registry::KeyRegistry;
use crate::auth::user_store;
use crate::commands::auth::record_failed_attempt;
use crate::commands::key_rotation::{verify_password, KeyRotationError};

/// Why no export password is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ExportPasswordError {
    #[error("no account is signed in")]
    NotLoggedIn,
    /// Another check is running. Nothing was looked at or counted.
    #[error("a password is already being checked")]
    Busy,
    #[error("no password was given")]
    Empty,
    #[error("the password is too short")]
    TooShort,
    #[error("that password is too common")]
    Blocked,
    /// It is the password the account signs in with.
    #[error("the file needs a different password from the account")]
    SameAsAccount,
    #[error("the account is locked for now")]
    AccountLocked,
    #[error("a change to the account's password or recovery phrase is not finished")]
    RotationInProgress,
    /// A lock, sign-out, new sign-in or cancel happened during the check. The
    /// answer, whichever it was, is not given.
    #[error("the session ended during the check")]
    SessionEnded,
    #[error("the password could not be checked")]
    Internal,
}

/// Check `password` for a new export file and, if it passes, hold it in the
/// registry for the export (`KeyRegistry::take_export_password`). The account is
/// the signed-in one. Any password held from an earlier submit is dropped first,
/// whatever happens to this one.
///
/// Costs one Argon2 derivation, run on the blocking pool, for either answer.
pub async fn check_and_hold(
    key_registry: &KeyRegistry,
    pool: &sqlx::SqlitePool,
    password: Zeroizing<String>,
) -> Result<(), ExportPasswordError> {
    check_with(key_registry, pool, password, async {}).await
}

/// [`check_and_hold`] with `after_account_check` awaited between the account
/// check and the answer, so tests can make a lock, a cancel, a panic or a
/// dropped command happen exactly there.
async fn check_with(
    key_registry: &KeyRegistry,
    pool: &sqlx::SqlitePool,
    password: Zeroizing<String>,
    after_account_check: impl Future<Output = ()>,
) -> Result<(), ExportPasswordError> {
    // Released when this future ends, however it ends.
    let _one_at_a_time = key_registry
        .begin_export_check()
        .ok_or(ExportPasswordError::Busy)?;
    let (user_id, attempt) = key_registry
        .begin_export_attempt()
        .await
        .ok_or(ExportPasswordError::NotLoggedIn)?;

    // The rules first: their answer depends only on what was typed.
    password_policy::validate_new_password(&password).map_err(|e| match e {
        PasswordPolicyError::Empty => ExportPasswordError::Empty,
        PasswordPolicyError::TooShort => ExportPasswordError::TooShort,
        PasswordPolicyError::Blocked => ExportPasswordError::Blocked,
    })?;

    let same = is_account_password(pool, &user_id, &password).await;
    after_account_check.await;
    // Anything that ended the attempt means no answer about the account, and
    // nothing held. What was counted stays counted.
    if !key_registry.is_export_attempt_current(attempt).await {
        return Err(ExportPasswordError::SessionEnded);
    }
    if same? {
        return Err(ExportPasswordError::SameAsAccount);
    }
    if !key_registry.hold_export_password(attempt, password).await {
        return Err(ExportPasswordError::SessionEnded);
    }
    Ok(())
}

/// Whether `password` is the account's own, with the attempt counted either way.
/// Err when there is no answer.
async fn is_account_password(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    password: &str,
) -> Result<bool, ExportPasswordError> {
    let user = user_store::find_user_by_id(pool, user_id)
        .await
        .map_err(|_| ExportPasswordError::Internal)?
        .ok_or(ExportPasswordError::Internal)?;
    match verify_password(pool, user_id, &user.display_name, password).await {
        // It opens the account: the same password, whichever data key it gives
        // (a key other than this session's means the account was rotated
        // elsewhere, and the password still signs in). The key is dropped at
        // once. verify_password records nothing here, so this does. Without the
        // row there is no answer.
        Ok(data_key) => {
            drop(data_key);
            record_failed_attempt(pool, &user.display_name)
                .await
                .map_err(|_| ExportPasswordError::Internal)?;
            Ok(true)
        }
        // A different password. verify_password has recorded the attempt, and
        // answers Internal instead when it cannot.
        Err(KeyRotationError::InvalidCredentials) => Ok(false),
        Err(KeyRotationError::AccountLocked) => Err(ExportPasswordError::AccountLocked),
        Err(KeyRotationError::RotationInProgress) => Err(ExportPasswordError::RotationInProgress),
        Err(_) => Err(ExportPasswordError::Internal),
    }
}

#[cfg(test)]
#[path = "export_password_tests.rs"]
mod tests;
