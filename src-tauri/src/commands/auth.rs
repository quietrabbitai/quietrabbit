// src-tauri/src/commands/auth.rs
//
// Group 11 — Auth. Account creation, sign-in and sign-out, the session read,
// and the first recovery phrase.
//
// CREATE AND SIGN IN ARE SEPARATE (items.id=637). create_account makes the
// install's first account, once, and signs it in; login() never creates one and
// answers `no_account` on an empty install. get_bootstrap_state says which of
// the two the signed-out screen shows. Both of these run before sign-in.
//
// RECOVERY PHRASE (items.id=229, 629, 637; decisions.id=893): independent
// recovery entropy made at account creation, not the key itself. It cannot be
// re-derived from anything stored, so it is held in KeyRegistry's pending slot
// until it is confirmed or the session ends. Confirmation is recorded in the
// encrypted integration_keys.db (persistence::recovery_confirmation_store); the
// app stays behind the phrase screen until the live recovery key has a record.
//
// SIGNATURE CHANGE, flagged: login() originally took only `password:
// String`. It now also takes `display_name: String` -- user_store's
// login-lookup path is keyed on display_name (see auth::user_store's own
// module header on why), so a single-parameter login() cannot identify
// which account to authenticate against. No frontend exists yet to be
// broken by this (confirmed this session, Architecture Section 14), but
// this is a real IPC contract change from the original stub, not a
// transparent one.
//
// FIRST-RUN PERSONA (items.id=685, decisions.id=867): account creation ends
// with one Persona ("Personal"), created by finish_login (first_run) after the
// session is installed. A failure there never fails the sign-in; the frontend's
// empty-state card creates the Persona later. The rest of onboarding
// (items.id=180) is still unbuilt.
//
// LOCKOUT (items.id=632, decisions.id=856; the policy is auth::lockout): a wrong
// password is recorded, and enough of them lock the typed name. login() checks
// the lock and counts the same way for a name with no account, and every
// signed-out answer costs one Argon2 derivation, so neither the message nor the
// timing says whether an account exists. A successful sign-in resets.
//
// PASSWORD CHECK (items.id=629, decisions.id=893): there is no password_hash
// column. login() derives the Argon2id password key (PK) and unwraps the
// account's random data key (DEK) from its user_key_wrappers row; the wrap's
// ChaCha20-Poly1305 tag is the password check, so a wrong password fails
// there, before any database is opened. The DEK, not the PK, is what the
// registry holds and what every store opens with.
//
// FAILURE CLASSIFICATION: a wrong password (wrap tag failure) and an
// unrelated failure (corrupt row, I/O error) are deliberately NOT treated
// the same (Jason's direction, 2026-08-01) -- only a confirmed wrong-
// password failure counts toward auth_failures/lockout bookkeeping.
//
// SESSION LIFECYCLE ON LOGOUT: auth_sessions rows are soft-expired
// (expires_at set to now), never deleted -- Jason's direction, 2026-08-01,
// to preserve an audit trail of when sessions existed and ended.
// (auth_failures is pruned after 30 days: auth::lockout.)

use std::sync::OnceLock;

use tauri::State;

use crate::auth::account_files::{self, AccountFile};
use crate::auth::data_key::{self, DataKeyError};
use crate::auth::epoch_guard;
use crate::auth::kdf;
use crate::auth::lockout::{self, LockKey};
use crate::auth::registry::{key_hex, GroupKeyRegistry, KeyRegistry, NewPhraseSlot, UnlockedKey};
use crate::auth::sharing_keypair;
use crate::auth::user_store;
use crate::commands::key_rotation::{
    answers_match, random_positions, NewRecoveryPhrase, WordAnswer,
};
use crate::persistence::migrations::MigrationError;
use crate::persistence::persona_store;
use crate::persistence::recovery_confirmation_store;

// ---------------------------------------------------------------------------
// IPC types
// ---------------------------------------------------------------------------

/// Where the signed-in account stands with its recovery phrase (items.id=637).
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct RecoveryPhraseStatus {
    /// The live recovery key was confirmed. False: ask before the app opens.
    pub confirmed: bool,
    /// The first phrase of a just-created account is still in memory, so it
    /// can be shown. False and unconfirmed: a new phrase has to be made.
    pub first_phrase_available: bool,
    /// Unconfirmed because a damaged settings file lost the record, not
    /// because the person never confirmed (items.id=1083).
    pub confirmation_lost: bool,
}

/// `confirm_first_recovery_phrase`: the words were not the ones asked for. It
/// does not say which, and nothing is counted toward a lock.
pub const RECOVERY_CONFIRMATION_FAILED: &str = "confirmation_failed";
/// `get_recovery_key_display` and `confirm_first_recovery_phrase`: there is no
/// unconfirmed first phrase in memory.
pub const RECOVERY_NO_PENDING_PHRASE: &str = "no_pending_phrase";

/// What the sign-in screen needs before anyone is signed in: whether to show
/// Create account or Log in. One bit, and nothing else about any account.
#[derive(Debug, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct BootstrapState {
    pub has_users: bool,
}

/// `login`'s answer on an install with no account.
pub const LOGIN_NO_ACCOUNT: &str = "no_account";

/// `create_account`'s coded answers. `account_exists` is
/// user_store::UserStoreError::AccountExists.
pub const CREATE_ACCOUNT_EXISTS: &str = "account_exists";
pub const CREATE_NAME_EMPTY: &str = "name_empty";
pub const CREATE_PASSWORD_EMPTY: &str = "password_empty";
pub const CREATE_PASSWORD_TOO_SHORT: &str = "password_too_short";
pub const CREATE_PASSWORD_BLOCKED: &str = "password_blocked";
pub const CREATE_PASSWORD_MISMATCH: &str = "password_mismatch";

/// One account creation at a time in this process. A second process is held
/// off by the insert itself (user_store::create_first_user_with_wrapper).
static FIRST_ACCOUNT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The current session's user identity, for get_session (items.id=267).
/// Deliberately excludes master_key/key_hex -- CLAUDE.md's "Master key
/// never persisted" rule has no IPC-boundary carve-out.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct SessionInfo {
    pub user_id: String,
    pub display_name: String,
    pub role: String,
    pub is_primary: bool,
}

/// Shown for an account with no key wrapper -- created before the data-key
/// format. Deliberately neutral: it states what is true of the account and
/// says nothing about any remedy.
const LEGACY_ACCOUNT_MESSAGE: &str =
    "This account was created before the data-key format and can't be opened";

// ---------------------------------------------------------------------------
// Lockout (the policy is auth::lockout)
// ---------------------------------------------------------------------------

/// `login`'s answer when no attempt may follow.
fn refused_attempt(e: lockout::BeginError) -> String {
    match e {
        lockout::BeginError::Locked(secs) => locked_answer(secs),
        lockout::BeginError::NotWritten(detail) => {
            log::warn!("lockout: couldn't write an attempt: {detail}");
            LOGIN_ATTEMPT_NOT_SAVED.to_owned()
        }
        // items.id=1047 (R29-4): a busy database is not a disk problem.
        lockout::BeginError::Busy(detail) => {
            log::warn!("lockout: the attempt couldn't be written, shared.db was busy: {detail}");
            LOGIN_ATTEMPT_BUSY.to_owned()
        }
    }
}

// ---------------------------------------------------------------------------
// Password-key derivation for login (items.id=639)
// ---------------------------------------------------------------------------

/// Argon2id cost parameters, as stored per account in user_salts.
#[derive(Clone, Copy)]
struct KdfCost {
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
}

impl KdfCost {
    /// What a new account is written with, and what the unknown-name dummy
    /// derivation costs.
    const DEFAULT: KdfCost = KdfCost {
        memory_kib: kdf::DEFAULT_ARGON2_MEMORY_KIB,
        iterations: kdf::DEFAULT_ARGON2_ITERATIONS,
        parallelism: kdf::DEFAULT_ARGON2_PARALLELISM,
    };
}

#[cfg(test)]
thread_local! {
    /// derive_candidate calls made on this thread. Per-thread so parallel
    /// tests cannot disturb each other's count.
    static DERIVE_CANDIDATE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The one place login derives a password key: the bootstrap, the known-account
/// and the unknown-name paths all come through here, so each costs exactly one
/// Argon2 derivation by construction, and always on the blocking pool.
async fn derive_candidate(
    password: &str,
    salt: &[u8],
    cost: KdfCost,
) -> Result<zeroize::Zeroizing<[u8; kdf::MASTER_KEY_LEN]>, String> {
    #[cfg(test)]
    DERIVE_CANDIDATE_CALLS.with(|c| c.set(c.get() + 1));
    kdf::derive_password_key_blocking(
        password.as_bytes(),
        salt,
        cost.memory_kib,
        cost.iterations,
        cost.parallelism,
    )
    .await
    .map_err(|e| e.to_string())
}

/// A random salt for the unknown-name derivation, generated on first use and
/// kept for the life of the process. Never stored.
fn dummy_salt() -> Result<&'static [u8; kdf::SALT_LEN], String> {
    static DUMMY_SALT: OnceLock<[u8; kdf::SALT_LEN]> = OnceLock::new();
    if let Some(salt) = DUMMY_SALT.get() {
        return Ok(salt);
    }
    let fresh = kdf::generate_salt().map_err(|e| e.to_string())?;
    Ok(DUMMY_SALT.get_or_init(|| fresh))
}

/// The lock key of a typed name that has no account. Costs one derivation, which
/// is the one the unknown-name path owes anyway (items.id=639).
pub(crate) async fn unknown_name_key(
    pool: &sqlx::SqlitePool,
    display_name: &str,
) -> Result<LockKey, String> {
    let salt = lockout::name_salt(pool).await?;
    let derived = derive_candidate(display_name, &salt, KdfCost::DEFAULT).await?;
    Ok(LockKey::unknown(&derived))
}

/// One derivation whose result is thrown away, for an answer that would
/// otherwise come back faster than a wrong password does.
pub(crate) async fn dummy_derivation(password: &str) -> Result<(), String> {
    derive_candidate(password, dummy_salt()?, KdfCost::DEFAULT)
        .await
        .map(drop)
}

/// `login`'s answer when the attempt could not be written down, so the password
/// was not checked (items.id=1028). The same whatever the password is.
pub const LOGIN_ATTEMPT_NOT_SAVED: &str = "attempt_not_saved";
/// items.id=1047 (R29-4): the attempt couldn't be written because shared.db was
/// busy. The password was not checked; trying again shortly can work.
pub const LOGIN_ATTEMPT_BUSY: &str = "attempt_busy";

/// `login`'s locked answer: this prefix, then the seconds left.
pub const LOGIN_ACCOUNT_LOCKED_PREFIX: &str = "account_locked:";

fn locked_answer(retry_after_secs: u32) -> String {
    format!("{LOGIN_ACCOUNT_LOCKED_PREFIX}{retry_after_secs}")
}

/// A reset that cannot be written is logged: the credential was right, and
/// refusing the user for it would not help.
pub(crate) async fn reset_lockout(pool: &sqlx::SqlitePool, display_name: &str) {
    if let Err(e) = lockout::reset(pool, &LockKey::account(display_name)).await {
        log::warn!("lockout: couldn't reset after a successful credential: {e}");
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// items.id=661: refuse a shared.db built before private metadata moved out of
/// it, before anything else reads it. Names the objects in the log only.
async fn refuse_legacy_store(pool: &sqlx::SqlitePool) -> Result<(), String> {
    match crate::persistence::legacy_shape::legacy_plaintext_objects(pool).await {
        Ok(found) if !found.is_empty() => {
            log::error!(
                "sign-in: shared.db has pre-items.id=661 objects ({}); the data directory \
                 must be reset",
                found.join(", ")
            );
            Err(crate::persistence::legacy_shape::LEGACY_PLAINTEXT_MESSAGE.to_owned())
        }
        Ok(_) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// There is no account row, yet account folders are on this computer
/// (items.id=1083): a new account is never offered then.
const ACCOUNT_LIST_LOST: &str = "account_list_lost";

fn refuse_lost_account_list() -> Result<(), String> {
    let root = crate::providers::utils::try_get_data_root();
    if root.is_some_and(|r| crate::persistence::shared_spare::account_folders_exist(&r)) {
        return Err(ACCOUNT_LIST_LOST.to_owned());
    }
    Ok(())
}

/// Whether this install has an account (items.id=637).
///
/// RUNS BEFORE SIGN-IN: the start screen has to choose between Create account
/// and Log in, and there is no session on an install with no account. It
/// answers that one bit and nothing about any account.
#[tauri::command]
#[specta::specta]
pub async fn get_bootstrap_state(
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<BootstrapState, String> {
    refuse_legacy_store(&pool).await?;
    let has_users = user_store::has_any_users(&pool)
        .await
        .map_err(|e| e.to_string())?;
    if !has_users {
        refuse_lost_account_list()?;
    }
    Ok(BootstrapState { has_users })
}

/// Create the install's first account and sign it in (items.id=637,
/// decisions.id=858). The password is the key, so it is typed twice and judged
/// here (auth::password_policy) whatever the screen did.
///
/// RUNS BEFORE SIGN-IN: there is nobody to sign in as yet. It refuses once any
/// account exists, so on an install in use it reveals that one fact, which
/// get_bootstrap_state already tells.
#[tauri::command]
#[specta::specta]
pub async fn create_account(
    display_name: String,
    password: String,
    password_confirmation: String,
    key_registry: State<'_, KeyRegistry>,
    group_key_registry: State<'_, GroupKeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: both typed copies are wiped when this returns.
    let password = zeroize::Zeroizing::new(password);
    let password_confirmation = zeroize::Zeroizing::new(password_confirmation);
    refuse_legacy_store(&pool).await?;
    check_first_account(&display_name, &password, &password_confirmation)?;
    create_first_account(
        &user_store::normalise_display_name(&display_name),
        &password,
        &key_registry,
        &group_key_registry,
        &pool,
    )
    .await
}

/// What was typed, judged before anything is looked up or written.
fn check_first_account(
    display_name: &str,
    password: &str,
    password_confirmation: &str,
) -> Result<(), String> {
    use crate::auth::password_policy::{self, PasswordPolicyError};

    if user_store::normalise_display_name(display_name).is_empty() {
        return Err(CREATE_NAME_EMPTY.to_owned());
    }
    password_policy::validate_new_password(password).map_err(|e| {
        match e {
            PasswordPolicyError::Empty => CREATE_PASSWORD_EMPTY,
            PasswordPolicyError::TooShort => CREATE_PASSWORD_TOO_SHORT,
            PasswordPolicyError::Blocked => CREATE_PASSWORD_BLOCKED,
        }
        .to_owned()
    })?;
    if !password_policy::same_password(password, password_confirmation) {
        return Err(CREATE_PASSWORD_MISMATCH.to_owned());
    }
    Ok(())
}

/// create_account without the rules on what was typed. Callers: create_account,
/// and tests that need an account with a short password.
async fn create_first_account(
    display_name: &str,
    password: &str,
    key_registry: &State<'_, KeyRegistry>,
    group_key_registry: &State<'_, GroupKeyRegistry>,
    pool: &sqlx::SqlitePool,
) -> Result<(), String> {
    // Held from the check until the account is signed in.
    let _one_at_a_time = FIRST_ACCOUNT.lock().await;
    if user_store::has_any_users(pool)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err(CREATE_ACCOUNT_EXISTS.to_owned());
    }

    refuse_lost_account_list()?;

    let salt = kdf::generate_salt().map_err(|e| e.to_string())?;
    let user_id = uuid::Uuid::new_v4().to_string();

    // items.id=629 (decisions.id=893): the Argon2id output is only the password
    // key. A random DEK and independent recovery entropy are generated here,
    // the DEK is wrapped under the PK and sealed to the recovery public key,
    // and the PK is dropped (zeroized) as soon as the wrap exists.
    let material = {
        let password_key = derive_candidate(password, &salt, KdfCost::DEFAULT).await?;
        data_key::create_account_key_material(&user_id, &password_key).map_err(|e| e.to_string())?
    };
    let key_epoch = material.wrapper.key_epoch;
    // Chosen before anything is written, so a failure here leaves no account.
    let confirm_positions = random_positions().map_err(|_| "internal error".to_owned())?;

    // items.id=614: the first databases are created BEFORE the account rows, so
    // no row exists unless its databases do; any failure here leaves nothing
    // behind (no rows, no users/<user_id>/, no resident epoch) and the recovery
    // phrase below is not yet pending.
    create_account_atomically(pool, &user_id, display_name, &salt, &material).await?;

    // Held until the phrase is confirmed or the session ends.
    key_registry
        .set_pending_recovery(NewPhraseSlot {
            user_id: user_id.clone(),
            entropy: material.recovery_entropy.clone(),
            confirm_positions,
            failed_confirmations: 0,
        })
        .await;

    let signed_in = finish_login(
        &user_id,
        *material.dek,
        key_epoch,
        key_registry,
        group_key_registry,
        pool,
        true,
    )
    .await;
    // items.id=1091 (163 F1): no session holds the words, so they go. The
    // account's next sign-in asks for a new phrase (items.id=630).
    if signed_in.is_err() {
        drop(key_registry.take_pending_recovery().await);
    }
    signed_in
}

/// Tests' way in: create the account on an empty install (any password), else
/// sign in. login() itself never creates one.
#[cfg(test)]
pub(crate) async fn create_or_login(
    display_name: String,
    password: String,
    key_registry: State<'_, KeyRegistry>,
    group_key_registry: State<'_, GroupKeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    if user_store::has_any_users(&pool)
        .await
        .map_err(|e| e.to_string())?
    {
        login(
            display_name,
            password,
            key_registry,
            group_key_registry,
            pool,
        )
        .await
    } else {
        create_first_account(
            &display_name,
            &password,
            &key_registry,
            &group_key_registry,
            &pool,
        )
        .await
    }
}

#[tauri::command]
#[specta::specta]
pub async fn login(
    display_name: String,
    password: String,
    key_registry: State<'_, KeyRegistry>,
    group_key_registry: State<'_, GroupKeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: the typed password is wiped when login returns. The copy
    // the IPC layer deserialized it from is outside this crate's reach.
    let password = zeroize::Zeroizing::new(password);

    refuse_legacy_store(&pool).await?;

    let has_users = user_store::has_any_users(&pool)
        .await
        .map_err(|e| e.to_string())?;

    // items.id=637: signing in never creates an account (create_account does).
    if !has_users {
        return Err(LOGIN_NO_ACCOUNT.to_owned());
    }

    {
        // Held until the attempt is recorded or has succeeded.
        let gate = lockout::attempt_gate().await;
        let Some(user) = user_store::find_login_user(&pool, &display_name)
            .await
            .map_err(|e| e.to_string())?
        else {
            // Same answers, lock and Argon2 work as an existing account
            // (items.id=639, 632): neither the message nor the timing reveals
            // whether the display_name exists.
            let key =
                unknown_name_key(&pool, &user_store::normalise_display_name(&display_name)).await?;
            if let Some(secs) = lockout::remaining_secs(&pool, &key).await? {
                return Err(locked_answer(secs));
            }
            lockout::begin_attempt(&pool, &key)
                .await
                .map_err(refused_attempt)?
                .count(&pool)
                .await;
            return Err("invalid credentials".to_owned());
        };

        // From here on the stored name, whatever form was typed.
        let display_name = user.display_name.clone();
        let key = LockKey::account(&display_name);
        if let Some(secs) = lockout::remaining_secs(&pool, &key).await? {
            dummy_derivation(&password).await?;
            return Err(locked_answer(secs));
        }

        let (salt, mem, iter, par) = user_store::get_salt_params(&pool, &user.id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                // Should be impossible: create_user() always writes both
                // rows atomically. Surfaced distinctly rather than folded
                // into "invalid credentials" -- this is a real internal
                // inconsistency, not a wrong password, and hiding it
                // behind the generic message would make it undebuggable.
                "internal error: account exists with no salt record".to_owned()
            })?;

        // An account with no wrapper row predates the data-key format. It
        // is named as such rather than folded into "invalid credentials":
        // it is not a wrong password and retrying cannot fix it.
        let wrapper_state = user_store::get_key_wrapper_state(&pool, &user.id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| LEGACY_ACCOUNT_MESSAGE.to_owned())?;
        let wrapper = wrapper_state.wrapper;
        if wrapper.format_version != data_key::WRAP_FORMAT_VERSION {
            return Err(format!(
                "couldn't verify credentials: unsupported key wrapper format {}",
                wrapper.format_version
            ));
        }

        // items.id=630: a data-key rotation was interrupted. The databases are
        // split between two keys, so there is no ordinary unlock; this
        // finishes the rotation (new password) or reports it (old password).
        if wrapper_state.pending_rotation.is_some() {
            return login_with_pending_rotation(
                gate,
                &user,
                &display_name,
                &password,
                &key_registry,
                &group_key_registry,
                &pool,
            )
            .await;
        }

        // items.id=1028: on file before the password is checked. If it cannot
        // be written, nothing is checked, and the answer costs what any other
        // does.
        let attempt = match lockout::begin_attempt(&pool, &key).await {
            Ok(attempt) => attempt,
            Err(e) => {
                dummy_derivation(&password).await?;
                return Err(refused_attempt(e));
            }
        };
        let cost = KdfCost {
            memory_kib: mem,
            iterations: iter,
            parallelism: par,
        };
        let password_key = match derive_candidate(&password, &salt, cost).await {
            Ok(key) => key,
            Err(e) => {
                // Nothing was checked, so nothing is counted.
                attempt.discard(&pool).await;
                return Err(e);
            }
        };

        match data_key::unwrap_dek(
            &password_key,
            &wrapper.password_wrap,
            &user.id,
            wrapper.key_epoch,
            wrapper.format_version,
        ) {
            Err(DataKeyError::WrongPassword) => {
                attempt.count(&pool).await;
                Err("invalid credentials".to_owned())
            }
            Err(e) => {
                // Deliberately NOT counted as a failed attempt (Jason's
                // direction, 2026-08-01) -- a malformed wrapper is not
                // evidence the password was wrong.
                attempt.discard(&pool).await;
                Err(format!("couldn't verify credentials: {e}"))
            }
            Ok(dek) => {
                // items.id=1047 (R29-5): reset while the attempt gate is still
                // held. After the gate is released another attempt may count a
                // failure or write a lock, and a later reset would wipe it.
                attempt.discard(&pool).await;
                reset_lockout(&pool, &display_name).await;
                drop(gate);
                // Idempotent create-or-migrate: a crash between
                // create_user_with_wrapper() and the file creation in the
                // bootstrap branch leaves an account whose wrapper is
                // complete but whose first databases do not exist yet --
                // this recreates them under the same DEK instead of
                // leaving the account unusable.
                // items.id=630: register the epoch BEFORE any database is
                // opened, so its subkey is derived for the right epoch.
                epoch_guard::set_resident(&user.id, wrapper.key_epoch);
                if let Err(answer) =
                    establish_or_recover_account_dbs(&user.id, &dek, wrapper.key_epoch).await
                {
                    epoch_guard::clear_resident_for(&user.id);
                    return Err(answer);
                }
                finish_login(
                    &user.id,
                    *dek,
                    wrapper.key_epoch,
                    &key_registry,
                    &group_key_registry,
                    &pool,
                    false,
                )
                .await?;
                Ok(())
            }
        }
    }
}

/// `login` error codes for an interrupted data-key rotation (items.id=630).
/// Stable strings the frontend matches on; they carry no ids or paths.
///
/// The account's password change (or restore, or new phrase) was interrupted
/// and the password typed is the OLD one, which can no longer open the data.
/// Sign in with the new password, or use the recovery phrase, to finish it.
pub const LOGIN_ROTATION_INTERRUPTED: &str = "rotation_interrupted";
/// The interrupted change was undone while resuming; sign in with the old
/// password.
pub const LOGIN_ROTATION_ROLLED_BACK: &str = "rotation_rolled_back";
/// The interrupted change could not be finished right now and stays pending.
pub const LOGIN_ROTATION_RESUME_FAILED: &str = "rotation_resume_failed";

/// Unlock an account whose data-key rotation is pending (items.id=630).
///
/// The typed password is tried against the STAGED new wrap first (that is the
/// only way to reach the new data key from a password; the old data key comes
/// out of the pending row). On success the rotation is finished and the
/// account is signed in. If the staged wrap does not open but the LIVE wrap
/// does, the user typed the old password: that is not a failed attempt and
/// not a session, it is the interrupted-change result. Anything else is a
/// wrong password.
async fn login_with_pending_rotation(
    gate: lockout::AttemptGuard,
    user: &user_store::UserRecord,
    display_name: &str,
    password: &str,
    key_registry: &State<'_, KeyRegistry>,
    group_key_registry: &State<'_, GroupKeyRegistry>,
    pool: &sqlx::SqlitePool,
) -> Result<(), String> {
    use crate::auth::key_rotation::{
        self, ResumeOutcome, RotationEnv, StagedCredential, StagedUnlockError,
    };

    let pending = user_store::get_pending_rotation(pool, &user.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "internal error: a rotation is flagged but missing".to_owned())?;

    // The live wrapper, for telling the old password from a wrong one. Read
    // before the attempt is on file, so a read that fails counts nothing.
    let state = user_store::get_key_wrapper_state(pool, &user.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| LEGACY_ACCOUNT_MESSAGE.to_owned())?;
    let (live_salt, lm, li, lp) = user_store::get_salt_params(pool, &user.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "internal error: account exists with no salt record".to_owned())?;
    let attempt = match lockout::begin_attempt(pool, &LockKey::account(display_name)).await {
        Ok(attempt) => attempt,
        Err(e) => {
            dummy_derivation(password).await?;
            return Err(refused_attempt(e));
        }
    };

    match key_rotation::unlock_staged(
        &pending,
        &user.id,
        StagedCredential::Password(password.as_bytes()),
    )
    .await
    {
        Ok(unlock) => {
            // items.id=1047 (R29-5): under the gate, as in login.
            attempt.discard(pool).await;
            reset_lockout(pool, display_name).await;
            drop(gate);
            let env = RotationEnv::new(
                pool,
                &user.id,
                crate::persistence::migrations::get_data_root()
                    .join("users")
                    .join(&user.id),
            );
            match key_rotation::resume_rotation(
                &env,
                &pending,
                unlock.new_dek.clone(),
                unlock.credential(),
            )
            .await
            {
                Ok(ResumeOutcome::Completed(outcome)) => {
                    finish_login(
                        &user.id,
                        *outcome.new_dek,
                        outcome.to_epoch,
                        key_registry,
                        group_key_registry,
                        pool,
                        false,
                    )
                    .await?;
                    Ok(())
                }
                Ok(ResumeOutcome::RolledBack) => Err(LOGIN_ROTATION_ROLLED_BACK.to_owned()),
                Err(e) => {
                    log::warn!("login: couldn't finish the interrupted rotation: {e}");
                    Err(LOGIN_ROTATION_RESUME_FAILED.to_owned())
                }
            }
        }
        Err(StagedUnlockError::Unusable) => {
            attempt.discard(pool).await;
            Err(LOGIN_ROTATION_RESUME_FAILED.to_owned())
        }
        Err(StagedUnlockError::Kdf(e)) => {
            attempt.discard(pool).await;
            Err(e.to_string())
        }
        Err(StagedUnlockError::WrongCredential) => {
            // Not the new password. Is it the old one?
            let live_pk = match kdf::derive_password_key_blocking(
                password.as_bytes(),
                &live_salt,
                lm,
                li,
                lp,
            )
            .await
            {
                Ok(key) => key,
                Err(e) => {
                    attempt.discard(pool).await;
                    return Err(e.to_string());
                }
            };
            match data_key::unwrap_dek(
                &live_pk,
                &state.wrapper.password_wrap,
                &user.id,
                state.wrapper.key_epoch,
                state.wrapper.format_version,
            ) {
                Ok(_) => {
                    attempt.discard(pool).await;
                    Err(LOGIN_ROTATION_INTERRUPTED.to_owned())
                }
                Err(DataKeyError::WrongPassword) => {
                    attempt.count(pool).await;
                    Err("invalid credentials".to_owned())
                }
                Err(e) => {
                    attempt.discard(pool).await;
                    Err(format!("couldn't verify credentials: {e}"))
                }
            }
        }
        Err(StagedUnlockError::Failed(e)) => {
            attempt.discard(pool).await;
            Err(format!("couldn't verify credentials: {e}"))
        }
    }
}

/// The bootstrap's account-creation sequence (items.id=614): register the key
/// epoch, create the account's first databases under the new DEK, and write the
/// account rows LAST. On any failure the half-built state is undone -- the
/// registered epoch is cleared and users/<user_id>/ is removed -- and the
/// original error is returned. On success the epoch stays registered for
/// finish_login.
async fn create_account_atomically(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    display_name: &str,
    salt: &[u8],
    material: &data_key::NewAccountKeyMaterial,
) -> Result<(), String> {
    let key_epoch = material.wrapper.key_epoch;

    // items.id=630: every database key is derived for the epoch this process
    // unlocked under (auth::subkeys), so the epoch is registered before any
    // database is opened or created. It needs no users row.
    epoch_guard::set_resident(user_id, key_epoch);

    let result = async {
        establish_account_dbs(user_id, &material.dek)
            .await
            .map_err(|(_, e)| e.to_string())?;

        // items.id=289, decisions.id=677: derived once here purely to get
        // the public key for the shared.db write below (create_user_with_wrapper
        // writes it atomically alongside users/user_salts and the key
        // wrapper). finish_login re-derives the same keypair a second time to
        // populate the resident KeyRegistry entry -- a deliberate, cheap
        // redundancy (see that call site's own comment) rather than
        // threading this value through as extra state.
        let (_, sharing_public_key) =
            sharing_keypair::derive_sharing_keypair(&material.dek, user_id, key_epoch);

        user_store::create_first_user_with_wrapper(
            pool,
            user_id,
            display_name,
            "admin",
            true,
            salt,
            kdf::DEFAULT_ARGON2_MEMORY_KIB,
            kdf::DEFAULT_ARGON2_ITERATIONS,
            kdf::DEFAULT_ARGON2_PARALLELISM,
            sharing_public_key.as_bytes(),
            &material.wrapper,
        )
        .await
        .map_err(|e| e.to_string())
    }
    .await;

    if result.is_err() {
        epoch_guard::clear_resident_for(user_id);
        discard_half_built_account(user_id).await;
    }
    result
}

/// Best-effort removal of users/<user_id>/ after a failed bootstrap. Only ever
/// called with the UUID the failed bootstrap itself generated, so it cannot
/// touch another account's files. A failure to remove is logged and never
/// replaces the original error: an orphan directory is unreferenced by any row
/// and the next bootstrap uses a fresh id.
async fn discard_half_built_account(user_id: &str) {
    let dir = crate::persistence::migrations::get_data_root()
        .join("users")
        .join(user_id);
    match tokio::fs::remove_dir_all(&dir).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("bootstrap cleanup: could not remove {dir:?}: {e}"),
    }
}

/// establish_account_dbs at sign-in: a damaged one of the two is set aside and
/// made again (items.id=1083), so that it never keeps the person out.
async fn establish_or_recover_account_dbs(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
    key_epoch: u64,
) -> Result<(), String> {
    let _one = account_files::ONE_AT_A_TIME.lock().await;
    account_files::finish_replacement(user_id, dek, key_epoch).await?;
    // Each file is dealt with once; a settled sidecar may cost one more turn.
    let mut tried = Vec::new();
    loop {
        let Err((file, e)) = establish_account_dbs(user_id, dek).await else {
            return Ok(());
        };
        if tried.iter().filter(|f| **f == file).count() > 1 {
            return Err(account_files::SIGN_IN_UNREADABLE.to_owned());
        }
        tried.push(file);
        match account_files::recover(user_id, dek, key_epoch, file, &e).await {
            account_files::Recovery::TryAgain => {}
            account_files::Recovery::Refused(answer) => return Err(answer),
        }
    }
}

/// Create-or-migrate the two per-account databases every account has from
/// its first moment (integration_keys.db, cloud_chat_cookies.db) under the
/// DEK. Safe to repeat.
async fn establish_account_dbs(
    user_id: &str,
    dek: &[u8; kdf::MASTER_KEY_LEN],
) -> Result<(), (AccountFile, MigrationError)> {
    let dek_hex = zeroize::Zeroizing::new(key_hex(dek));
    // Establishes integration_keys.db under the real key (migrate_keys_db is
    // create-or-migrate).
    crate::persistence::migrations::migrate_keys_db(user_id, &dek_hex)
        .await
        .map_err(|e| (AccountFile::Keys, e))?;

    // Establishes cloud_chat_cookies.db, same create-or-migrate call shape
    // as integration_keys.db just above (items.id=224 resolution,
    // decisions.id=711) -- see tier3_cookies_001.sql's own header.
    crate::persistence::migrations::migrate_tier3_cookies_db(user_id, &dek_hex)
        .await
        .map_err(|e| (AccountFile::Cookies, e))?;
    Ok(())
}

pub(crate) async fn finish_login(
    user_id: &str,
    data_key: [u8; kdf::MASTER_KEY_LEN],
    key_epoch: u64,
    key_registry: &State<'_, KeyRegistry>,
    group_key_registry: &State<'_, GroupKeyRegistry>,
    pool: &sqlx::SqlitePool,
    first_run: bool,
) -> Result<(), String> {
    crate::persistence::shared_spare::mark_signed_in(user_id);
    crate::persistence::shared_spare::refresh(pool).await;

    // items.id=778: everything below touches the account's data (interrupted-run
    // recovery, share pulls, group-key rehydration), so it holds a lease. A
    // rotation of this account under way refuses the sign-in; the callers'
    // epoch registration is dropped, as for any failure here.
    let _lease =
        match crate::auth::writer_gate::acquire(user_id, crate::auth::writer_gate::Kind::Command) {
            Ok(lease) => lease,
            Err(e) => {
                epoch_guard::clear_resident_for(user_id);
                return Err(e.to_string());
            }
        };
    let now = crate::providers::utils::now();

    // items.id=621: the session row is written BEFORE the key becomes
    // resident. It is the only step here that can fail, and run in this order
    // a failed INSERT leaves nothing unlocked (it used to return Err with the
    // key already installed and no session row for the idle check to find).
    // The callers registered this account's key epoch (items.id=630) before
    // calling in, so a failure here also drops that registration. A pending
    // recovery phrase, set by the bootstrap branch, is dropped by that branch
    // (items.id=1091, 163 F1).
    let mut conn = match pool.acquire().await {
        Ok(conn) => conn,
        Err(e) => {
            epoch_guard::clear_resident_for(user_id);
            return Err(e.to_string());
        }
    };
    // Section 3.1: absolute session lifetime, "hard ceiling... currently
    // 30 days... stays out of the settings surface entirely" -- a
    // constant, not a per-row/per-user configurable field (unlike
    // idle_timeout_minutes on users, which is per-user and adjustable).
    let expires_at = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
    if let Err(e) = sqlx::query(
        "INSERT INTO auth_sessions
         (session_id, user_id, created_at, last_active_at, expires_at, is_remember_me)
         VALUES (?, ?, ?, ?, ?, 0)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(user_id)
    .bind(&now)
    .bind(&now)
    .bind(&expires_at)
    .execute(&mut *conn)
    .await
    {
        epoch_guard::clear_resident_for(user_id);
        return Err(e.to_string());
    }
    // Return the connection before the best-effort work below, which uses the pool.
    drop(conn);

    // From here the key is resident, so a failure must not leave it there.
    // Every step in install_session is best-effort today and returns Ok; this
    // clears both registries should one ever return Err.
    if let Err(e) = install_session(
        user_id,
        data_key,
        key_epoch,
        &now,
        key_registry,
        group_key_registry,
        pool,
    )
    .await
    {
        key_registry.clear().await;
        crate::auth::clear_group_keys_for_user(pool, group_key_registry, user_id).await;
        return Err(e);
    }

    // items.id=685 (decisions.id=867): a new account starts with one Persona.
    // Under this function's lease, and after install_session, so its share pulls
    // and background recovery never open the new Persona's databases.
    if first_run {
        create_first_persona(pool, user_id, &data_key).await;
    }

    // items.id=678 (decisions.id=864): the Privacy Filter model is a required
    // component, checked at EVERY login so a failed attempt is retried. This
    // only claims the single flight and spawns; it never waits, takes no
    // account state, and its result is shown by the privacy-check state, never
    // by this login.
    crate::privacy_model::runtime::ensure_started();

    // items.id=891: finish any device purge a stop left half done, and remove the
    // case and configuration rows of a device that no longer exists, for every
    // Persona of this account (persistence::entity_purge::reconcile). Best effort
    // and never awaited: a failure is logged, and a sign-in does not wait for it.
    // The task holds a sweep lease, so it never runs under a key rotation.
    {
        let pool = pool.clone();
        let user_id = user_id.to_owned();
        let key_hex_str = crate::auth::registry::key_hex(&data_key);
        crate::task_supervision::spawn_supervised("entity_purge_reconcile", false, move || {
            let pool = pool.clone();
            let user_id = user_id.clone();
            let key_hex_str = key_hex_str.clone();
            async move {
                let Ok(_lease) = crate::auth::writer_gate::acquire(
                    &user_id,
                    crate::auth::writer_gate::Kind::Sweep,
                ) else {
                    return;
                };
                crate::persistence::entity_purge::reconcile_user(&pool, &user_id, &key_hex_str)
                    .await;
            }
        });
    }

    Ok(())
}

/// Create the account's first Persona, when it has none. One attempt, and a
/// failure never fails the sign-in: it is logged (the store's errors carry ids,
/// never a name or a key), and the empty-state card creates the Persona later.
async fn create_first_persona(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    data_key: &[u8; kdf::MASTER_KEY_LEN],
) {
    let created: Result<(), persona_store::PersonaStoreError> = async {
        if !persona_store::list_persona_ids_for_user(pool, user_id)
            .await?
            .is_empty()
        {
            return Ok(());
        }
        persona_store::create_persona(
            pool,
            &uuid::Uuid::new_v4().to_string(),
            persona_store::PERSONAL_PERSONA_NAME,
            "standard",
            user_id,
            &key_hex(data_key),
            None,
        )
        .await
        .map(drop)
    }
    .await;
    if let Err(e) = created {
        log::warn!("finish_login: couldn't create the first Persona for user={user_id}: {e}");
    }
}

/// Everything `finish_login` does once the session row exists: install the key,
/// register its epoch, then the best-effort work that needs the key resident
/// (share pulls, interrupted-run recovery, spend recovery, group-key
/// rehydration).
async fn install_session(
    user_id: &str,
    data_key: [u8; kdf::MASTER_KEY_LEN],
    key_epoch: u64,
    now: &str,
    key_registry: &State<'_, KeyRegistry>,
    group_key_registry: &State<'_, GroupKeyRegistry>,
    pool: &sqlx::SqlitePool,
) -> Result<(), String> {
    // items.id=289, decisions.id=677: re-derived here (not persisted -- see
    // auth::sharing_keypair's module header) so it follows data_key's own
    // single-slot lifecycle exactly -- both installed into the registry
    // together, both evicted together on logout/clear.
    let (sharing_private_key, sharing_public_key) =
        sharing_keypair::derive_sharing_keypair(&data_key, user_id, key_epoch);

    key_registry
        .replace(UnlockedKey {
            user_id: user_id.to_owned(),
            data_key,
            key_epoch,
            sharing_private_key: sharing_private_key.to_bytes(),
            unlocked_at: now.to_owned(),
        })
        .await;
    // items.id=629: from here every store open for this account compares
    // the epoch it unlocked under against the stored one (auth::epoch_guard).
    epoch_guard::set_resident(user_id, key_epoch);
    // items.id=1061: the pins of the models this account added, held until the
    // key leaves. A failed read leaves only the built-in models.
    crate::providers::pin_set::load_user_pins(key_registry, user_id, &key_hex(&data_key)).await;

    // items.id=303 (decisions.id=722): persona-share sync's "app-start" pull
    // trigger -- the moment this account's sharing private key becomes
    // resident, mirroring auth::group_invitations::accept_invitation's own
    // immediate pull for the identical reason (the registry starts empty at
    // process boot, so a literal process-boot pull would find nothing;
    // main.rs's periodic timer covers the steady-state case). Best-effort,
    // fire-and-forget inside the fn -- never turns an otherwise-successful
    // login into an Err.
    let install_started = std::time::Instant::now();
    let phase_started = std::time::Instant::now();
    let personal_key_hex_for_sync = key_hex(&data_key);
    // items.id=1083: before anything lists a Persona.
    crate::persistence::persona_label_store::reconcile(pool, user_id, &personal_key_hex_for_sync)
        .await;
    log::info!(
        "finish_login: Persona names took {} ms for user={user_id}",
        phase_started.elapsed().as_millis()
    );
    let phase_started = std::time::Instant::now();
    // items.id=1038: the other accounts on this computer read this account's
    // identity and current sharing key from shared.db.
    if let Err(e) = crate::auth::persona_identity::publish(
        pool,
        user_id,
        &personal_key_hex_for_sync,
        sharing_public_key.as_bytes(),
        key_epoch,
    )
    .await
    {
        log::warn!("finish_login: sharing keys not published for user={user_id}: {e}");
    }
    crate::persona_sync::engine::pull_all_accepted_shares_on_login(
        pool,
        user_id,
        &personal_key_hex_for_sync,
    )
    .await;

    // items.id=304 (decisions.id=723): same "app-start" pull trigger, for
    // VIEW-ONLY shares -- mirrors the SYNCED call immediately above, as a
    // separate sibling call for the same module-separation reasoning
    // persona_view_sync::engine's own header gives.
    crate::persona_view_sync::engine::pull_all_accepted_view_shares_on_login(
        pool,
        user_id,
        &personal_key_hex_for_sync,
    )
    .await;

    log::info!(
        "finish_login: share pulls took {} ms for user={user_id}",
        phase_started.elapsed().as_millis()
    );

    // items.id=779: the persona list is read ONCE (after the share pulls, which
    // may materialise a persona) and shared by the interrupted-run recovery and
    // the group-key rehydrate below -- each used to list it separately.
    let phase_started = std::time::Instant::now();
    let personas = match persona_store::list_persona_ids_for_user(pool, user_id).await {
        Ok(personas) => Some(personas),
        Err(e) => {
            log::warn!(
                "finish_login: couldn't list personas for user={user_id}: {e} -- \
                 skipping interrupted-run recovery and group-key rehydration entirely"
            );
            None
        }
    };
    log::info!(
        "finish_login: listing personas took {} ms ({} personas) for user={user_id}",
        phase_started.elapsed().as_millis(),
        personas.as_ref().map_or(0, Vec::len)
    );

    // items.id=252: crash-interrupted focus_runs recovery -- a third
    // sibling call in this same "the moment key material becomes resident"
    // sequence as the two pull calls above. There is no per-persona "unlock"
    // event in this codebase (key_hex is derived once per-user here;
    // persona_id is just a routing parameter passed alongside it) so this is
    // the correct, and only, call site -- demote_interrupted_runs()
    // (conductor::lifecycle) is otherwise never invoked, leaving
    // crash-interrupted runs stuck at running/initializing forever.
    // Best-effort per persona: logged and skipped, never turns an
    // otherwise-successful login into an Err.
    //
    // items.id=779: it runs in a background task (nothing the session needs
    // waits on it), spawned here so it overlaps the spend recovery and the
    // rehydrate below.
    if let Some(personas) = &personas {
        spawn_interrupted_run_recovery(
            user_id,
            personal_key_hex_for_sync.clone(),
            key_epoch,
            personas.clone(),
        );
    }
    let phase_started = std::time::Instant::now();

    // items.id=710: spend-ledger recovery -- one more sibling call in this
    // "the moment key material becomes resident" sequence. A hosted call that
    // was reserved in the ledger but never settled because the process died
    // is converted to `interrupted` and stays charged at its reserved worst
    // case, so a crash can never make spend vanish from the caps. Best-effort:
    // logged inside, never turns an otherwise-successful login into an Err.
    let _ = crate::persistence::provider_spend_store::recover_interrupted_spend(
        user_id,
        &personal_key_hex_for_sync,
    )
    .await;
    log::info!(
        "finish_login: spend recovery took {} ms for user={user_id}",
        phase_started.elapsed().as_millis()
    );

    // items.id=290, decisions.id=718: rehydrate GroupKeyRegistry from every
    // one of this account's personas' personal.db group_keys tables --
    // GroupKeyRegistry itself stays deliberately volatile (auth/registry.rs's
    // own header), so this is the only point anything re-populates it after
    // a restart. Best-effort at every level (Q1, confirmed): a malformed
    // row, an entire persona's unreadable personal.db, or the persona list
    // itself failing are all logged and skipped, never propagated -- this
    // is account-level login, and blocking an entire account over one
    // corrupted ancillary row would be a lockout bug, not a safety
    // improvement (there would be no way to fix the row without being able
    // to log in in the first place).
    let phase_started = std::time::Instant::now();
    let personal_key_hex = key_hex(&data_key);
    if let Some(personas) = &personas {
        for persona_id in personas {
            // items.id=635: also settles a group-key rotation that a stop
            // left half done, by opening each such group.db.
            if let Err(e) = crate::auth::group_membership::rehydrate_group_keys(
                user_id,
                persona_id,
                &personal_key_hex,
                group_key_registry,
                now,
            )
            .await
            {
                log::warn!(
                    "finish_login: couldn't read group_keys for persona={}: {e} -- \
                     skipping this persona",
                    persona_id
                );
            }
        }
    }
    log::info!(
        "finish_login: group-key rehydrate took {} ms; session usable after {} ms for user={user_id}",
        phase_started.elapsed().as_millis(),
        install_started.elapsed().as_millis()
    );

    Ok(())
}

/// What one run of the background interrupted-run recovery did (items.id=779).
#[derive(Debug, Default, PartialEq, Eq)]
struct RecoverySummary {
    /// Personas whose demote ran to completion.
    personas_done: usize,
    /// Personas whose demote returned an error (logged, skipped).
    personas_failed: usize,
    /// Focus runs moved to paused across all personas.
    runs_demoted: u64,
    /// History entries made for chats that had none (items.id=1079).
    chats_filed: u64,
    /// Replies the app was closed in that now say so (items.id=1105).
    replies_finished: u64,
    /// Parked runs whose snapshots had expired and were cancelled (items.id=681).
    runs_expired: u64,
    /// Personas not attempted because the loop stopped early (session no
    /// longer resident, or the writer gate left Open).
    personas_skipped: usize,
    /// Personas whose demote was deferred because a reply or Focus run was
    /// alive (items.id=794). They are demoted at the next login, not before.
    personas_deferred: usize,
    /// Deleted documents' stored files, totalled across personas (items.id=1015).
    blobs: crate::persistence::output_store::BlobSweep,
    /// Personas whose file sweep returned an error, so nothing was removed.
    blob_personas_unchecked: usize,
    /// Leftovers of failed or interrupted imports, totalled across personas
    /// (items.id=823).
    leftovers: crate::persistence::ingest_leftover_sweep::LeftoverSweep,
    /// Personas whose leftover sweep returned an error, so nothing more was
    /// removed, or that were skipped because an import was in progress.
    leftover_personas_unchecked: usize,
}

/// Why `recover_interrupted_runs` stops before the next persona, if it does.
///
/// The recovery owns a copy of the data key, so unlike a reply that outlives
/// its session (items.id=781) it must NOT keep using it once the session ends:
/// its Sweep lease pins the key epoch, so the epoch guard alone would let it
/// carry on after a logout, an idle lock or the 30-day ceiling. Checked before
/// EVERY persona. The persona already open when a lock lands finishes (one open
/// and one UPDATE), then the loop stops and the key copy is dropped.
///   - the session is no longer resident under the epoch the task started with
///     (lock, logout, another account, a re-login under a new epoch);
///   - the writer gate left Open (a rotation is draining or closing): a
///     rotation must never wait behind this best-effort work (items.id=778).
fn recovery_stop_reason(user_id: &str, key_epoch: u64) -> Option<&'static str> {
    if epoch_guard::resident_epoch(user_id) != Some(key_epoch) {
        return Some("the session is no longer resident");
    }
    if crate::auth::writer_gate::phase(user_id) != crate::auth::writer_gate::Phase::Open {
        return Some("a key rotation is draining the writer gate");
    }
    None
}

/// The body of the background recovery, split from the spawn so tests can
/// await it.
async fn recover_interrupted_runs(
    user_id: &str,
    key_hex: &str,
    key_epoch: u64,
    persona_ids: &[String],
) -> RecoverySummary {
    let mut summary = RecoverySummary::default();
    for (i, persona_id) in persona_ids.iter().enumerate() {
        if let Some(reason) = recovery_stop_reason(user_id, key_epoch) {
            summary.personas_skipped = persona_ids.len() - i;
            log::info!(
                "finish_login: interrupted-run recovery stopping for user={user_id} with {} \
                 personas left: {reason}",
                summary.personas_skipped
            );
            break;
        }
        match crate::conductor::lifecycle::demote_interrupted_runs(user_id, persona_id, key_hex)
            .await
        {
            Ok(Some(n)) => {
                summary.personas_done += 1;
                summary.runs_demoted += n;
            }
            Ok(None) => summary.personas_deferred += 1,
            Err(e) => {
                summary.personas_failed += 1;
                log::warn!(
                    "finish_login: couldn't demote interrupted focus_runs for \
                     persona={persona_id}: {e} -- skipping this persona"
                );
            }
        }
        // items.id=1079: a History entry for the chat of a run that was cut off,
        // so the question can be reached, and for the old unnamed chat. Before
        // the expiry, which cancels long-paused runs. Best effort.
        let filed = match crate::conductor::lifecycle::cut_off_chat_keys(
            user_id, persona_id, key_hex,
        )
        .await
        {
            Ok(keys) => crate::persistence::chat_store::file_unlisted_chats(
                user_id, persona_id, key_hex, &keys,
            )
            .await
            .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match filed {
            Ok(n) => summary.chats_filed += n,
            Err(e) => log::warn!("finish_login: couldn't file chats for persona={persona_id}: {e}"),
        }
        // items.id=1105: then the reply rows the app was closed in, by the rule every
        // other ending goes through. After the demote, so a run it paused counts as
        // ended. Best effort.
        match crate::commands::messages::finish_cut_off_replies(
            user_id,
            persona_id,
            key_hex,
            || recovery_stop_reason(user_id, key_epoch).is_some(),
        )
        .await
        {
            Ok(n) => summary.replies_finished += n,
            Err(e) => {
                log::warn!("finish_login: couldn't finish replies for persona={persona_id}: {e}")
            }
        }
        // items.id=681: one expiry pass right after the demote, so a run a crash
        // paused long ago does not wait for the first hourly tick. Best effort; a
        // run in a live process is protected by the status guard. No AppHandle
        // here: the UI reads run state after login.
        match crate::persistence::output_store::expire_parked_runs(
            user_id,
            persona_id,
            key_hex,
            chrono::Utc::now(),
        )
        .await
        {
            Ok(ids) => summary.runs_expired += ids.len() as u64,
            Err(e) => {
                log::debug!("finish_login: parked-run expiry skipped for persona={persona_id}: {e}")
            }
        }
        // items.id=888 (F8): and the post-output runs (the chat window of a run at
        // awaiting_extract_confirm cleared at once, such runs and awaiting_feedback ones
        // settled as complete after 30 days). Best effort, like the expiry.
        if let Err(e) = crate::persistence::output_store::sweep_post_output_runs(
            user_id,
            persona_id,
            key_hex,
            chrono::Utc::now(),
        )
        .await
        {
            log::debug!("finish_login: post-output sweep skipped for persona={persona_id}: {e}")
        }
        // items.id=888 stage 7: and the 30-day sweep of the chat stores (the one-time latch
        // exempt). Best effort; a sweep that fails deletes nothing.
        if let Err(e) = crate::persistence::store_sweep::sweep_stores(
            user_id,
            persona_id,
            key_hex,
            chrono::Utc::now(),
        )
        .await
        {
            log::debug!("finish_login: store sweep skipped for persona={persona_id}: {e}")
        }
    }
    // items.id=1015: then the stored files of already-deleted documents. A loop of
    // its own, after the one above, so removing files never delays any persona's
    // demote or expiry. Best effort; the stop check also runs before each removal.
    for persona_id in persona_ids {
        let keep_going = || recovery_stop_reason(user_id, key_epoch).is_none();
        if !keep_going() {
            break;
        }
        match crate::persistence::output_store::sweep_deleted_blobs(
            user_id, persona_id, key_hex, keep_going,
        )
        .await
        {
            Ok(sweep) => {
                summary.blobs.removed += sweep.removed;
                summary.blobs.failed += sweep.failed;
                summary.blobs.left_alone += sweep.left_alone;
            }
            Err(_) => summary.blob_personas_unchecked += 1,
        }
        // items.id=823: then the leftovers of a failed or interrupted import
        // (an orphan blob directory, a stray system-ingest run), at least an
        // hour old and never while the account has an Ingest lease (PLAN_823
        // D2). Read before each persona, so an import started meanwhile stops
        // the sweep from touching its files.
        if !keep_going() {
            break;
        }
        let import_live = crate::auth::writer_gate::counts(user_id).ingests > 0;
        match crate::persistence::ingest_leftover_sweep::sweep_ingest_leftovers(
            user_id,
            persona_id,
            key_hex,
            import_live,
            std::time::SystemTime::now(),
            keep_going,
        )
        .await
        {
            Ok(sweep) if sweep.skipped_for_import => summary.leftover_personas_unchecked += 1,
            Ok(sweep) => {
                let total = &mut summary.leftovers;
                total.orphans_removed += sweep.orphans_removed;
                total.orphans_failed += sweep.orphans_failed;
                total.orphans_kept += sweep.orphans_kept;
                total.stray_runs_removed += sweep.stray_runs_removed;
                total.stray_runs_kept += sweep.stray_runs_kept;
            }
            Err(_) => summary.leftover_personas_unchecked += 1,
        }
    }
    summary
}

/// The file sweep's one log line: fixed text and counts, no path, id or name.
/// Nothing is logged when there was nothing to report.
fn log_blob_sweep(summary: &RecoverySummary) {
    log_leftover_sweep(summary);
    let blobs = summary.blobs;
    let unchecked = summary.blob_personas_unchecked;
    if blobs == Default::default() && unchecked == 0 {
        return;
    }
    let level = if blobs.failed > 0 || unchecked > 0 {
        log::Level::Warn
    } else {
        log::Level::Info
    };
    log::log!(
        level,
        "finish_login: stored files of deleted documents: {} removed, {} failed, {} left \
         alone, {} personas not checked",
        blobs.removed,
        blobs.failed,
        blobs.left_alone,
        unchecked
    );
}

/// items.id=823: the leftover sweep's one log line, fixed text and counts only
/// (no path, id or name). Nothing is logged when there was nothing to report.
fn log_leftover_sweep(summary: &RecoverySummary) {
    let l = summary.leftovers;
    let unchecked = summary.leftover_personas_unchecked;
    if l == Default::default() && unchecked == 0 {
        return;
    }
    let level = if l.orphans_failed > 0 || l.stray_runs_kept > 0 || unchecked > 0 {
        log::Level::Warn
    } else {
        log::Level::Info
    };
    log::log!(
        level,
        "finish_login: leftovers of failed imports: {} file folders removed, {} failed, {} kept \
         as recent, {} run records removed, {} kept, {} personas not checked",
        l.orphans_removed,
        l.orphans_failed,
        l.orphans_kept,
        l.stray_runs_removed,
        l.stray_runs_kept,
        unchecked
    );
}

/// Run the interrupted-run recovery for `persona_ids` in a background task
/// (items.id=779) so login returns as soon as the session is usable.
///
/// The Sweep lease is taken HERE, before the spawn, and moved into the task:
/// there is no gap in which a rotation could start unseen, a rotation that
/// begins afterwards waits for this short task (and `recovery_stop_reason`
/// ends it early), and a gate that is already draining, closed or rotating
/// refuses the lease, so the recovery is skipped. Skipping is safe: the demote
/// is idempotent and runs again at the next login. Decisions.id=847: this work
/// only ever runs while a key is resident.
fn spawn_interrupted_run_recovery(
    user_id: &str,
    key_hex: zeroize::Zeroizing<String>,
    key_epoch: u64,
    persona_ids: Vec<String>,
) {
    if persona_ids.is_empty() {
        return;
    }
    let lease =
        match crate::auth::writer_gate::acquire(user_id, crate::auth::writer_gate::Kind::Sweep) {
            Ok(lease) => lease,
            Err(e) => {
                log::info!(
                    "finish_login: skipping interrupted-run recovery for user={user_id}: {e}"
                );
                return;
            }
        };
    let user_id = user_id.to_owned();
    tokio::spawn(async move {
        let _lease = lease;
        let started = std::time::Instant::now();
        let summary = recover_interrupted_runs(&user_id, &key_hex, key_epoch, &persona_ids).await;
        log::info!(
            "finish_login: interrupted-run recovery for user={user_id} took {} ms: {} personas \
             done, {} deferred, {} failed, {} skipped, {} runs paused, {} chats filed, {} replies \
             finished, {} parked runs expired",
            started.elapsed().as_millis(),
            summary.personas_done,
            summary.personas_deferred,
            summary.personas_failed,
            summary.personas_skipped,
            summary.runs_demoted,
            summary.chats_filed,
            summary.replies_finished,
            summary.runs_expired
        );
        log_blob_sweep(&summary);
    });
}

#[tauri::command]
#[specta::specta]
pub async fn logout(
    app_handle: tauri::AppHandle,
    key_registry: State<'_, KeyRegistry>,
    group_key_registry: State<'_, GroupKeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
    connect_sessions: State<'_, crate::provider_credentials::session::ConnectSessions>,
) -> Result<(), String> {
    let result = logout_core(key_registry, group_key_registry, pool, connect_sessions).await;
    // items.id=775: tell the webview, whatever the soft-expire's outcome --
    // the key is gone either way. A webview that initiated this ignores it.
    crate::auth::idle_timeout::emit_session_locked(
        &app_handle,
        crate::auth::idle_timeout::LockReason::LoggedOut,
    );
    result
}

/// The body of `logout`, split out so tests can call it without an
/// `AppHandle` (a concrete `tauri::AppHandle` cannot be built from the mock
/// runtime -- same split commands::consent uses).
pub(crate) async fn logout_core(
    key_registry: State<'_, KeyRegistry>,
    group_key_registry: State<'_, GroupKeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
    connect_sessions: State<'_, crate::provider_credentials::session::ConnectSessions>,
) -> Result<(), String> {
    let user_id = key_registry.with_key(|k| k.user_id.clone()).await;
    // items.id=621: the same clear path an idle or ceiling lock uses. It clears
    // everything holding key material first, whether or not a key was
    // resident (items.id=714: a connect dialog's session and any clipboard
    // text it held for an unconfirmed key must not outlive the account), and
    // reports a failed session-row soft-expire last.
    crate::auth::idle_timeout::lock_session(
        &pool,
        &key_registry,
        &group_key_registry,
        &connect_sessions,
        user_id.as_deref(),
        crate::auth::idle_timeout::LockReason::LoggedOut,
    )
    .await
}

/// Record activity on the resident account's live session(s) (items.id=311).
/// Called by a debounced frontend listener (mouse/keyboard/scroll/click),
/// not on every IPC command -- see auth::idle_timeout's own module header
/// for why a frontend-driven activity signal was chosen over a backend-
/// command-tracked one. A no-op, not an error, when nobody is logged in --
/// a stray ping racing a logout is expected, not exceptional.
#[tauri::command]
#[specta::specta]
pub async fn record_activity(
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    let user_id = key_registry.with_key(|k| k.user_id.clone()).await;
    if let Some(user_id) = user_id {
        let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
        let now = crate::providers::utils::now();
        sqlx::query(
            "UPDATE auth_sessions SET last_active_at = ?
             WHERE user_id = ? AND expires_at > ?",
        )
        .bind(&now)
        .bind(&user_id)
        .bind(&now)
        .execute(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    }

    Ok(())
}

/// The just-created account's 24-word recovery phrase and the word positions
/// to confirm (items.id=629, 637, decisions.id=893, Architecture 8.5). The
/// phrase is independent 256-bit recovery entropy generated at account
/// creation, not the data key, and it is held only in KeyRegistry's pending
/// slot. It can be asked for again, with the same words and positions, until
/// it is confirmed; after that, or once the session ends, it is gone. QR
/// never stores it. Requires a resident session.
#[tauri::command]
#[specta::specta]
pub async fn get_recovery_key_display(
    key_registry: State<'_, KeyRegistry>,
) -> Result<NewRecoveryPhrase, String> {
    // items.id=638: the session guard, before anything else.
    let session = crate::auth::session::require_session(&key_registry).await?;
    if !key_registry.is_occupied().await {
        return Err("not logged in".to_owned());
    }

    let (mnemonic, confirm_positions) = key_registry
        .with_pending_recovery(session.user_id(), |slot| {
            (
                data_key::mnemonic_from_entropy(&slot.entropy),
                slot.confirm_positions.clone(),
            )
        })
        .await
        .ok_or_else(|| RECOVERY_NO_PENDING_PHRASE.to_owned())?;

    // A plain String for the window; NewRecoveryPhrase wipes it on drop.
    Ok(NewRecoveryPhrase {
        mnemonic: mnemonic.map_err(|e| e.to_string())?.to_string(),
        confirm_positions,
    })
}

/// The resident account, its data key, its epoch and the recovery public key
/// shared.db holds for it now.
async fn resident_recovery_key(
    key_registry: &KeyRegistry,
    pool: &sqlx::SqlitePool,
) -> Result<
    (
        String,
        zeroize::Zeroizing<[u8; kdf::MASTER_KEY_LEN]>,
        u64,
        [u8; sharing_keypair::PUBLIC_KEY_LEN],
    ),
    String,
> {
    let (user_id, dek, epoch) = key_registry
        .with_key(|k| {
            (
                k.user_id.clone(),
                zeroize::Zeroizing::new(k.data_key),
                k.key_epoch,
            )
        })
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    let state = user_store::get_key_wrapper_state(pool, &user_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| LEGACY_ACCOUNT_MESSAGE.to_owned())?;
    Ok((user_id, dek, epoch, state.wrapper.recovery_public_key))
}

/// Whether the signed-in account has confirmed its recovery phrase
/// (items.id=637). The app asks after every sign-in and after a reload.
#[tauri::command]
#[specta::specta]
pub async fn get_recovery_phrase_status(
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<RecoveryPhraseStatus, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, dek, epoch, public) = resident_recovery_key(&key_registry, &pool).await?;
    let confirmed = recovery_confirmation_store::is_confirmed(&user_id, &dek, epoch, &public)
        .await
        .map_err(|e| e.to_string())?;
    let first_phrase_available = key_registry
        .with_pending_recovery(&user_id, |_| ())
        .await
        .is_some();
    Ok(RecoveryPhraseStatus {
        confirmed,
        first_phrase_available,
        confirmation_lost: !confirmed && crate::auth::keys_salvage::confirmation_was_lost(&user_id),
    })
}

/// Confirm the first recovery phrase by re-entering the asked-for words
/// (items.id=637). A wrong answer changes nothing and locks nothing.
#[tauri::command]
#[specta::specta]
pub async fn confirm_first_recovery_phrase(
    answers: Vec<WordAnswer>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, dek, epoch, stored) = resident_recovery_key(&key_registry, &pool).await?;
    let (correct, public) = key_registry
        .with_pending_recovery(&user_id, |slot| {
            (
                answers_match(slot, &answers),
                *data_key::derive_recovery_keypair(&slot.entropy, &user_id)
                    .1
                    .as_bytes(),
            )
        })
        .await
        .ok_or_else(|| RECOVERY_NO_PENDING_PHRASE.to_owned())?;
    if !correct {
        return Err(RECOVERY_CONFIRMATION_FAILED.to_owned());
    }
    // The words shown must be the ones that open this account.
    if public != stored {
        return Err(RECOVERY_NO_PENDING_PHRASE.to_owned());
    }
    recovery_confirmation_store::record(&user_id, &dek, epoch, &public)
        .await
        .map_err(|e| e.to_string())?;
    drop(key_registry.take_pending_recovery().await);
    Ok(())
}

/// Read back the current session's identity (items.id=267), if any.
/// `Ok(None)` -- not `Err` -- is the expected result on every cold app
/// launch: the master key is never persisted (CLAUDE.md), so KeyRegistry
/// starts empty every process lifetime and there is no auto-relogin. `Err`
/// is reserved for a real query failure, including the internal
/// inconsistency of a resident user_id with no matching users row (should
/// be impossible -- same reasoning login()'s "account exists with no salt
/// record" branch uses).
#[tauri::command]
#[specta::specta]
pub async fn get_session(
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Option<SessionInfo>, String> {
    let Some(user_id) = key_registry.with_key(|k| k.user_id.clone()).await else {
        return Ok(None);
    };

    let user = user_store::find_user_by_id(&pool, &user_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "internal error: session references a nonexistent user".to_owned())?;

    Ok(Some(SessionInfo {
        user_id: user.id,
        display_name: user.display_name,
        role: user.role,
        is_primary: user.is_primary,
    }))
}

#[cfg(test)]
#[path = "auth_damaged_file_tests.rs"]
mod damaged_file_tests;

#[cfg(test)]
#[path = "persona_label_tests.rs"]
mod persona_label_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::registry::UnlockedGroupKey;
    use crate::persistence::{group_key_store, persona_registry_store};
    use tauri::Manager;

    // Shared across every test module that mutates QR_DATA_ROOT (items.id=
    // 205, 2026-08-01) -- see test_support.rs for why this must be one
    // true mutex, not a per-module copy. This file previously declared its
    // own local static ENV_MUTEX (reasoning at the time: "not shared...
    // small, stable, no real duplication cost") -- that reasoning was
    // wrong: three textually-identical but structurally independent
    // ENV_MUTEX statics (this file, auth::user_store, providers::utils)
    // raced against each other under parallel test execution, causing 15
    // spurious failures when the full suite ran (confirmed this session --
    // passed 438/438 serial via --test-threads=1, failed 15 in parallel
    // before this fix). Fixed by importing the one shared mutex instead.
    use crate::test_support::ENV_MUTEX;

    /// The name prefix of this module's fixture connection threads (at most
    /// 15 bytes with the id, the kernel's limit for a thread name).
    const FIXTURE_THREADS: &str = "qrfx-auth-";

    pub(super) struct TestEnv {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
        pub(super) pool: sqlx::SqlitePool,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            // items.id=742 U3: the mock apps of this module keep this pool
            // alive after they are dropped; close it here, before ENV_MUTEX
            // (a field, dropped after this body) lets the next fixture start.
            crate::test_support::close_pool_on_drop(&self.pool);
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    pub(super) async fn setup() -> TestEnv {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();

        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");

        // Named connection threads (items.id=742 U3), so the guard test can
        // count this module's fixture connections apart from other tests'.
        let pool = sqlx::SqlitePool::connect_with(
            crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            )
            .thread_name(|id| format!("{FIXTURE_THREADS}{id}")),
        )
        .await
        .expect("shared.db pool must connect");

        TestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
            pool,
        }
    }

    /// A mock Tauri app with a fresh, empty KeyRegistry managed as state --
    /// tauri::test::mock_app() (feature "test", dev-dependencies only)
    /// builds a real App<MockRuntime> without needing a webview or config
    /// file (verified against tauri 2.11.x docs this session). Commands
    /// are called directly as functions, not through the IPC layer -- this
    /// tests login()/logout_core()'s own logic, not Tauri's invoke plumbing.
    pub(super) fn mock_app_with_registry(
        pool: sqlx::SqlitePool,
    ) -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_app();
        app.manage(KeyRegistry::default());
        app.manage(GroupKeyRegistry::default());
        app.manage(crate::provider_credentials::session::ConnectSessions::default());
        app.manage(pool);
        app
    }

    /// items.id=742 rider U3, the guard test: a fixture whose pool went to a
    /// mock app and through a real sign-in leaves no connection thread and no
    /// open descriptor once it is dropped. The counts are this module's own
    /// (named fixture threads, descriptors under the fixture's directory), so
    /// tests running beside it in other modules do not move them. Without the
    /// close in TestEnv's Drop the mock app keeps the pool alive and both stay
    /// above zero (Duet handoff 19 task 144: about 100 threads and 330
    /// descriptors over commands::auth, 22 and 87 over auth::idle_timeout).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_dropped_fixture_leaves_no_connection_or_descriptor_open() {
        use crate::test_support::{
            connections_returned, descriptors_under, settles, threads_named,
        };
        let env = setup().await;
        let dir = env._tempdir.path().to_path_buf();
        let app = mock_app_with_registry(env.pool.clone());
        {
            let registry = app.state::<KeyRegistry>();
            let group_key_registry = app.state::<GroupKeyRegistry>();
            let pool = app.state::<sqlx::SqlitePool>();
            create_or_login(
                "Alice".to_owned(),
                "correct horse battery staple".to_owned(),
                registry.clone(),
                group_key_registry.clone(),
                pool.clone(),
            )
            .await
            .unwrap();
        }
        assert!(
            threads_named(FIXTURE_THREADS) > 0 && descriptors_under(&dir) > 0,
            "the counts see the fixture's connections: {} threads, {} descriptors",
            threads_named(FIXTURE_THREADS),
            descriptors_under(&dir)
        );
        // The sign-in's last connection may still be on its way back, and it
        // can only get there while this runtime runs: not during Drop.
        assert!(
            connections_returned(&env.pool).await,
            "the sign-in kept a shared.db connection checked out"
        );
        drop(app);
        drop(env);
        // No other fixture of this module can start while this is held.
        let _serial = ENV_MUTEX.lock().await;
        assert!(
            settles(|| threads_named(FIXTURE_THREADS) == 0),
            "fixture connection threads left after the fixture was dropped: {}",
            threads_named(FIXTURE_THREADS)
        );
        assert!(
            settles(|| descriptors_under(&dir) == 0),
            "descriptors left open on the dropped fixture's files: {}",
            descriptors_under(&dir)
        );
    }

    #[tokio::test]
    async fn bootstrap_login_creates_primary_admin_and_populates_registry() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        let result = create_or_login(
            "Alice".to_owned(),
            "correct horse battery staple".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await;
        assert!(result.is_ok(), "bootstrap login should succeed: {result:?}");
        assert!(
            registry.is_occupied().await,
            "registry should hold a key after bootstrap login"
        );

        let user = user_store::find_user_by_display_name(&pool, "Alice")
            .await
            .unwrap();
        assert!(user.is_some());
        let user = user.unwrap();
        assert_eq!(user.role, "admin");
        assert!(user.is_primary);
    }

    #[tokio::test]
    async fn bootstrap_login_writes_a_session_row() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();

        let mut conn = pool.acquire().await.unwrap();
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM auth_sessions")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(
            count.0, 1,
            "exactly one session row should exist after bootstrap login"
        );
    }

    #[tokio::test]
    async fn record_activity_updates_last_active_at_for_the_logged_in_user() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "correct horse battery staple".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();

        let mut conn = pool.acquire().await.unwrap();
        let original: String = sqlx::query_scalar("SELECT last_active_at FROM auth_sessions")
            .fetch_one(&mut *conn)
            .await
            .unwrap();

        // Ensure the next timestamp is observably later -- to_rfc3339()
        // includes sub-second precision, but back the clock off by a
        // second's worth of margin rather than relying on real-time
        // granularity between two calls a few microseconds apart.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

        record_activity(registry.clone(), pool.clone())
            .await
            .unwrap();

        let updated: String = sqlx::query_scalar("SELECT last_active_at FROM auth_sessions")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert!(
            updated > original,
            "record_activity must bump last_active_at forward"
        );
    }

    #[tokio::test]
    async fn second_bootstrap_attempt_is_a_real_login_not_a_second_bootstrap() {
        // Once has_any_users() is true, a subsequent login() call must take
        // the existing-account branch, not try to bootstrap a second
        // primary admin (which the DB would reject anyway via the partial
        // unique index -- but login() should never attempt it).
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        registry.clear().await; // simulate a fresh process, key not resident

        let result = create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await;
        assert!(
            result.is_ok(),
            "logging in again with the correct password should succeed: {result:?}"
        );
    }

    #[tokio::test]
    async fn wrong_password_on_existing_account_fails_and_does_not_populate_registry() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "correct-password".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        registry.clear().await;

        let result = create_or_login(
            "Alice".to_owned(),
            "wrong-password".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await;
        assert!(result.is_err(), "wrong password must fail");
        assert!(
            !registry.is_occupied().await,
            "registry must stay empty after a failed login"
        );
    }

    #[tokio::test]
    async fn wrong_password_records_a_failed_attempt() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "correct-password".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        registry.clear().await;

        let _ = create_or_login(
            "Alice".to_owned(),
            "wrong-password".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await;

        let mut conn = pool.acquire().await.unwrap();
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM auth_failures WHERE display_name = 'Alice'")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!(
            count.0, 1,
            "one auth_failures row should be recorded for the wrong password"
        );
    }

    #[tokio::test]
    async fn unknown_display_name_fails_without_revealing_nonexistence() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        // Bootstrap someone first so has_any_users() is true and this
        // exercises the existing-account branch, not bootstrap.
        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        registry.clear().await;

        let result = create_or_login(
            "Nobody".to_owned(),
            "whatever".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await;
        assert_eq!(result, Err("invalid credentials".to_owned()));
    }

    fn derive_candidate_calls() -> usize {
        DERIVE_CANDIDATE_CALLS.with(|c| c.get())
    }

    /// items.id=639: an unknown display name and a wrong password each cost
    /// exactly one derivation. Counts calls, not time (timing is flaky in CI).
    #[tokio::test]
    async fn unknown_name_and_wrong_password_each_derive_exactly_once() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());

        let before = derive_candidate_calls();
        do_login(&app, "Alice", "correct-password").await.unwrap();
        assert_eq!(
            derive_candidate_calls() - before,
            1,
            "bootstrap derives once"
        );
        app.state::<KeyRegistry>().clear().await;

        let before = derive_candidate_calls();
        let unknown = do_login(&app, "Nobody", "whatever").await;
        assert_eq!(unknown, Err("invalid credentials".to_owned()));
        assert_eq!(
            derive_candidate_calls() - before,
            1,
            "an unknown name derives exactly once"
        );

        let before = derive_candidate_calls();
        let wrong = do_login(&app, "Alice", "wrong-password").await;
        assert_eq!(
            wrong, unknown,
            "same error for an unknown name and a wrong password"
        );
        assert_eq!(
            derive_candidate_calls() - before,
            1,
            "a wrong password derives exactly once"
        );
    }

    async fn refuse_failure_rows(pool: &sqlx::SqlitePool) {
        sqlx::query(
            "CREATE TRIGGER refuse_failure BEFORE INSERT ON auth_failures
             BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    /// items.id=1028 (A): an attempt that cannot be written down is not made.
    /// The right and the wrong password get the same answer, so a disk that
    /// refuses the write gives no unlimited guesses.
    #[tokio::test]
    async fn an_attempt_that_cannot_be_written_answers_the_same_for_any_password() {
        let env = setup().await;
        let app = mock_app_with_registry(env.pool.clone());
        do_login(&app, "Alice", "correct-password").await.unwrap();
        app.state::<KeyRegistry>().clear().await;
        refuse_failure_rows(&env.pool).await;

        for name in ["Alice", "Nobody"] {
            for password in ["wrong-password", "correct-password"] {
                let before = derive_candidate_calls();
                let answer = do_login(&app, name, password).await;
                assert_eq!(
                    answer,
                    Err(LOGIN_ATTEMPT_NOT_SAVED.to_owned()),
                    "{name} {password}"
                );
                assert_eq!(derive_candidate_calls() - before, 1, "{name} {password}");
                assert!(!app.state::<KeyRegistry>().is_occupied().await);
            }
        }

        sqlx::query("DROP TRIGGER refuse_failure")
            .execute(&env.pool)
            .await
            .unwrap();
        do_login(&app, "Alice", "correct-password").await.unwrap();
    }

    /// items.id=1028 (A): the lock is decided again from the rows on file, so a
    /// lock that could not be written when the fifth wrong password was typed
    /// is applied at the next attempt.
    #[tokio::test]
    async fn a_lock_that_could_not_be_written_applies_at_the_next_attempt() {
        let env = setup().await;
        let app = mock_app_with_registry(env.pool.clone());
        do_login(&app, "Alice", "correct-password").await.unwrap();
        app.state::<KeyRegistry>().clear().await;
        sqlx::query(
            "CREATE TRIGGER refuse_lock BEFORE INSERT ON auth_lockouts
             BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END",
        )
        .execute(&env.pool)
        .await
        .unwrap();
        for _ in 0..5 {
            assert_eq!(
                do_login(&app, "Alice", "wrong-password").await,
                Err("invalid credentials".to_owned())
            );
        }
        assert_eq!(
            do_login(&app, "Alice", "correct-password").await,
            Err(LOGIN_ATTEMPT_NOT_SAVED.to_owned()),
            "five are on file and the lock cannot be written: no sixth guess"
        );
        sqlx::query("DROP TRIGGER refuse_lock")
            .execute(&env.pool)
            .await
            .unwrap();
        let answer = do_login(&app, "Alice", "correct-password").await;
        assert!(
            answer
                .as_ref()
                .is_err_and(|e| e.starts_with(LOGIN_ACCOUNT_LOCKED_PREFIX)),
            "{answer:?}"
        );
    }

    /// items.id=639: on a current_thread runtime the test's own thread is the
    /// one running the login future, so an inline derivation would record that
    /// thread. None of bootstrap, known and unknown logins may.
    #[tokio::test(flavor = "current_thread")]
    async fn login_derives_off_the_runtime_thread() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());

        do_login(&app, "Alice", "correct-password").await.unwrap();
        app.state::<KeyRegistry>().clear().await;
        let _ = do_login(&app, "Alice", "wrong-password").await;
        let _ = do_login(&app, "Nobody", "whatever").await;

        assert!(
            !kdf::derive_threads::ran_on_current_thread(),
            "a login derivation ran inline on the runtime thread"
        );
    }

    /// items.id=661: a shared.db built before private metadata moved out of it
    /// is refused at login with one clear message, before an account is created
    /// or opened, and nothing is unlocked.
    #[tokio::test]
    async fn login_refuses_a_shared_db_that_predates_the_privacy_move() {
        let _env = setup().await;
        sqlx::query("ALTER TABLE personas ADD COLUMN display_name TEXT")
            .execute(&_env.pool)
            .await
            .unwrap();
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        let result = login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry,
            pool.clone(),
        )
        .await;

        assert_eq!(
            result.unwrap_err(),
            crate::persistence::legacy_shape::LEGACY_PLAINTEXT_MESSAGE
        );
        // items.id=637: and neither of the two commands that run before it.
        let legacy = Err(crate::persistence::legacy_shape::LEGACY_PLAINTEXT_MESSAGE.to_owned());
        assert_eq!(create(&app, "Alice", GOOD, GOOD).await, legacy);
        assert_eq!(get_bootstrap_state(pool.clone()).await.map(drop), legacy);
        assert!(!registry.is_occupied().await);
        assert!(
            !user_store::has_any_users(&pool).await.unwrap(),
            "no account may be created against the old shape"
        );
    }

    #[tokio::test]
    async fn logout_clears_the_registry() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        assert!(registry.is_occupied().await);

        logout_core(
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
            app.state::<crate::provider_credentials::session::ConnectSessions>(),
        )
        .await
        .unwrap();
        assert!(
            !registry.is_occupied().await,
            "registry must be empty after logout"
        );
    }

    #[tokio::test]
    async fn logout_clears_group_keys_for_every_persona_under_the_account_but_not_others() {
        // items.id=469: logout_core() previously called only key_registry.clear()
        // -- group keys resident for the logged-out account's Personas
        // outlived the session. This exercises the multi-Persona case
        // (one account can have more than one Persona) and confirms the
        // eviction is scoped correctly: a different account's Persona group
        // key must survive this account's logout.
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        let alice = user_store::find_user_by_display_name(&pool, "Alice")
            .await
            .unwrap()
            .unwrap();

        let alice_persona_1 = uuid::Uuid::new_v4().to_string();
        let alice_persona_2 = uuid::Uuid::new_v4().to_string();
        persona_store::create_persona_anchor_for_test(&pool, &alice_persona_1, &alice.id)
            .await
            .expect("create_persona must succeed");
        persona_store::create_persona_anchor_for_test(&pool, &alice_persona_2, &alice.id)
            .await
            .expect("create_persona must succeed");

        // A different account's Persona -- registry.clear_persona() must
        // never touch this, since it belongs to an account other than the
        // one logging out (even though KeyRegistry's single-slot model
        // means only one account's master key can ever be resident at a
        // time, GroupKeyRegistry itself has no such constraint).
        let bob_id = uuid::Uuid::new_v4().to_string();
        user_store::create_user(
            &pool,
            &bob_id,
            "Bob",
            "user",
            false,
            &[0u8; 16],
            kdf::DEFAULT_ARGON2_MEMORY_KIB,
            kdf::DEFAULT_ARGON2_ITERATIONS,
            kdf::DEFAULT_ARGON2_PARALLELISM,
            &[0u8; 32],
        )
        .await
        .expect("create_user must succeed");
        let bob_persona = uuid::Uuid::new_v4().to_string();
        persona_store::create_persona_anchor_for_test(&pool, &bob_persona, &bob_id)
            .await
            .expect("create_persona must succeed");

        for (persona_id, group_id) in [
            (&alice_persona_1, "group-a1"),
            (&alice_persona_2, "group-a2"),
            (&bob_persona, "group-b1"),
        ] {
            group_key_registry
                .replace(
                    persona_id,
                    group_id,
                    UnlockedGroupKey {
                        group_id: group_id.to_owned(),
                        group_key: [0xAAu8; kdf::MASTER_KEY_LEN],
                        unlocked_at: crate::providers::utils::now(),
                    },
                )
                .await;
        }
        assert!(
            group_key_registry
                .is_occupied(&alice_persona_1, "group-a1")
                .await
        );
        assert!(
            group_key_registry
                .is_occupied(&alice_persona_2, "group-a2")
                .await
        );
        assert!(
            group_key_registry
                .is_occupied(&bob_persona, "group-b1")
                .await
        );

        logout_core(
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
            app.state::<crate::provider_credentials::session::ConnectSessions>(),
        )
        .await
        .unwrap();

        assert!(
            !group_key_registry
                .is_occupied(&alice_persona_1, "group-a1")
                .await,
            "logout must evict this account's first Persona's group keys"
        );
        assert!(
            !group_key_registry
                .is_occupied(&alice_persona_2, "group-a2")
                .await,
            "logout must evict this account's second Persona's group keys too"
        );
        assert!(
            group_key_registry
                .is_occupied(&bob_persona, "group-b1")
                .await,
            "logout must not clear a different account's Persona group keys"
        );
    }

    #[tokio::test]
    async fn logout_soft_expires_the_session_row_rather_than_deleting_it() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        logout_core(
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
            app.state::<crate::provider_credentials::session::ConnectSessions>(),
        )
        .await
        .unwrap();

        let mut conn = pool.acquire().await.unwrap();
        // Row must still exist (not deleted) -- audit trail, Jason's
        // direction, 2026-08-01.
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM auth_sessions")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(
            count.0, 1,
            "session row must persist after logout, not be deleted"
        );

        let row: (String,) = sqlx::query_as("SELECT expires_at FROM auth_sessions LIMIT 1")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let now = crate::providers::utils::now();
        assert!(
            row.0 <= now,
            "expires_at must be updated to at or before now after logout"
        );
    }

    /// items.id=714: a connect session and the clipboard candidate it holds do
    /// not survive logout, whether or not a key was resident.
    #[tokio::test]
    async fn logout_ends_a_connect_session_and_drops_its_clipboard_candidate() {
        use crate::provider_credentials::session::{ConnectSessions, SessionError};
        use std::time::Instant;

        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();
        let sessions = app.state::<ConnectSessions>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        let user_id = registry.with_key(|k| k.user_id.clone()).await.unwrap();

        let now = Instant::now();
        let id = sessions.begin(&user_id, "some-provider", now).unwrap();
        sessions
            .with_session(&id, &user_id, now, |s| {
                s.set_candidate(zeroize::Zeroizing::new(
                    "fx_candidate_0123456789".to_owned(),
                ))
            })
            .unwrap();
        assert_eq!(
            sessions.with_session(&id, &user_id, now, |s| s.has_candidate()),
            Ok(true)
        );

        logout_core(
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
            sessions.clone(),
        )
        .await
        .unwrap();

        assert!(sessions.is_empty(), "logout must drop the session");
        assert_eq!(
            sessions.with_session(&id, &user_id, now, |s| s.has_candidate()),
            Err(SessionError::NoSession),
            "the candidate must not be reachable after logout, even for the same user"
        );
    }

    #[tokio::test]
    async fn logout_clears_a_connect_session_even_when_no_key_was_resident() {
        use crate::provider_credentials::session::ConnectSessions;

        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();
        let sessions = app.state::<ConnectSessions>();
        sessions
            .begin("someone", "some-provider", std::time::Instant::now())
            .unwrap();

        logout_core(
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
            sessions.clone(),
        )
        .await
        .unwrap();
        assert!(sessions.is_empty());
    }

    #[tokio::test]
    async fn logout_on_empty_registry_is_a_no_op_not_an_error() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        let result = logout_core(
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
            app.state::<crate::provider_credentials::session::ConnectSessions>(),
        )
        .await;
        assert!(result.is_ok(), "logout with no resident key must not error");
    }

    // -----------------------------------------------------------------
    // Data-key hierarchy (items.id=629, decisions.id=893)
    // -----------------------------------------------------------------

    use crate::test_support::{CaptureLogger, CAPTURED_LOGS};

    fn hex_of(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub(super) async fn do_login(
        app: &tauri::App<tauri::test::MockRuntime>,
        name: &str,
        password: &str,
    ) -> Result<(), String> {
        create_or_login(
            name.to_owned(),
            password.to_owned(),
            app.state::<KeyRegistry>(),
            app.state::<GroupKeyRegistry>(),
            app.state::<sqlx::SqlitePool>(),
        )
        .await
    }

    // ---- items.id=1061: the pins of the models an account added ----

    const ADDED_PIN: &str = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f";

    /// Records an added model for the signed-in account, as Add model will.
    async fn record_added_model(app: &tauri::App<tauri::test::MockRuntime>, name: &str) {
        use crate::persistence::user_local_model_store::{self, NewUserModel};
        let (user_id, hex) = app
            .state::<KeyRegistry>()
            .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
            .await
            .unwrap();
        let mut conn =
            crate::persistence::integration_keys_store::open_integration_keys_db(&user_id, &hex)
                .await
                .unwrap();
        let model = NewUserModel {
            name: crate::providers::library_model_name::LibraryModelName::parse(name).unwrap(),
            pin: ADDED_PIN.to_owned(),
            size_bytes: 1,
            licence_sha256: None,
            context_length: None,
            think_enabled: false,
        };
        user_local_model_store::put_after_verified_pull_conn(&mut conn, &model, chrono::Utc::now())
            .await
            .unwrap();
    }

    /// The pins are read at sign-in and gone at a lock, a sign-out, and when
    /// another account signs in. Nothing about them reaches shared.db.
    #[tokio::test]
    async fn an_accounts_added_pins_are_held_only_while_its_key_is_in() {
        use crate::providers::pin_set::{pin_for, Pin};
        let env = setup().await;
        let app = mock_app_with_registry(env.pool.clone());
        let held = Some(Pin::User(ADDED_PIN.to_owned()));
        do_login(&app, "Alice", "correct-password").await.unwrap();
        record_added_model(&app, "mistral:7b").await;
        assert_eq!(pin_for("mistral:7b"), None, "read at sign-in, not later");

        app.state::<KeyRegistry>().clear().await;
        do_login(&app, "Alice", "correct-password").await.unwrap();
        assert_eq!(pin_for("mistral:7b"), held, "after a sign-in");

        app.state::<KeyRegistry>().clear().await;
        assert_eq!(pin_for("mistral:7b"), None, "after a lock");

        do_login(&app, "Alice", "correct-password").await.unwrap();
        logout_core(
            app.state::<KeyRegistry>(),
            app.state::<GroupKeyRegistry>(),
            app.state::<sqlx::SqlitePool>(),
            app.state::<crate::provider_credentials::session::ConnectSessions>(),
        )
        .await
        .unwrap();
        assert_eq!(pin_for("mistral:7b"), None, "after a sign-out");

        do_login(&app, "Alice", "correct-password").await.unwrap();
        assert_eq!(pin_for("mistral:7b"), held);
        // A second account's sign-in, from the point its password is accepted.
        let bob = uuid::Uuid::new_v4().to_string();
        user_store::create_user(
            &env.pool,
            &bob,
            "Bob",
            "user",
            false,
            &[0u8; 16],
            kdf::DEFAULT_ARGON2_MEMORY_KIB,
            kdf::DEFAULT_ARGON2_ITERATIONS,
            kdf::DEFAULT_ARGON2_PARALLELISM,
            &[0u8; 32],
        )
        .await
        .unwrap();
        std::fs::create_dir_all(crate::persistence::path_segment::user_dir(&bob).unwrap()).unwrap();
        install_session(
            &bob,
            [5; kdf::MASTER_KEY_LEN],
            1,
            "2026-12-26T00:00:00Z",
            &app.state::<KeyRegistry>(),
            &app.state::<GroupKeyRegistry>(),
            &env.pool,
        )
        .await
        .unwrap();
        assert_eq!(pin_for("mistral:7b"), None, "for a second account");
        app.state::<KeyRegistry>().clear().await;

        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM providers WHERE local_model_tag = ?")
                .bind("mistral:7b")
                .fetch_one(&env.pool)
                .await
                .unwrap();
        assert_eq!(rows, 0);
    }

    /// A read that fails leaves the compiled pins and nothing else.
    #[tokio::test]
    async fn a_failed_read_of_the_added_pins_leaves_the_compiled_ones() {
        use crate::providers::pin_set::{load_user_pins, pin_for, Pin};
        let env = setup().await;
        let app = mock_app_with_registry(env.pool.clone());
        do_login(&app, "Alice", "correct-password").await.unwrap();
        record_added_model(&app, "mistral:7b").await;
        let registry = app.state::<KeyRegistry>();
        let user_id = registry.with_key(|k| k.user_id.clone()).await.unwrap();

        load_user_pins(&registry, &user_id, &"0".repeat(64)).await;
        assert_eq!(pin_for("mistral:7b"), None);
        assert!(matches!(pin_for("llama3.2:3b"), Some(Pin::Compiled(_))));
        registry.clear().await;
    }

    // ---- items.id=637: create_account, and login never creates one ----

    async fn create(
        app: &tauri::App<tauri::test::MockRuntime>,
        name: &str,
        password: &str,
        again: &str,
    ) -> Result<(), String> {
        create_account(
            name.to_owned(),
            password.to_owned(),
            again.to_owned(),
            app.state::<KeyRegistry>(),
            app.state::<GroupKeyRegistry>(),
            app.state::<sqlx::SqlitePool>(),
        )
        .await
    }

    async fn plain_login(
        app: &tauri::App<tauri::test::MockRuntime>,
        name: &str,
        password: &str,
    ) -> Result<(), String> {
        login(
            name.to_owned(),
            password.to_owned(),
            app.state::<KeyRegistry>(),
            app.state::<GroupKeyRegistry>(),
            app.state::<sqlx::SqlitePool>(),
        )
        .await
    }

    fn account_dirs() -> usize {
        std::fs::read_dir(crate::persistence::migrations::get_data_root().join("users"))
            .map_or(0, Iterator::count)
    }

    const GOOD: &str = "seven quiet rabbits read slowly";

    #[tokio::test]
    async fn login_on_an_install_with_no_account_creates_nothing() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());

        assert_eq!(
            plain_login(&app, "Alice", GOOD).await,
            Err(LOGIN_NO_ACCOUNT.to_owned())
        );
        assert!(!user_store::has_any_users(&_env.pool).await.unwrap());
        assert!(!app.state::<KeyRegistry>().is_occupied().await);
        assert_eq!(account_dirs(), 0);
    }

    #[tokio::test]
    async fn the_bootstrap_state_says_only_whether_an_account_exists() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let pool = app.state::<sqlx::SqlitePool>();

        assert!(!get_bootstrap_state(pool.clone()).await.unwrap().has_users);
        create(&app, "Alice", GOOD, GOOD).await.unwrap();
        assert!(get_bootstrap_state(pool.clone()).await.unwrap().has_users);
    }

    #[tokio::test]
    async fn create_account_refuses_each_bad_entry_with_its_code_and_writes_nothing() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());

        // A real entry of the pinned blocklist.
        let listed = "123456789daniel";
        for (name, password, again, code) in [
            ("", GOOD, GOOD, CREATE_NAME_EMPTY),
            (" \t ", GOOD, GOOD, CREATE_NAME_EMPTY),
            ("Alice", "", "", CREATE_PASSWORD_EMPTY),
            (
                "Alice",
                "fourteen chars",
                "fourteen chars",
                CREATE_PASSWORD_TOO_SHORT,
            ),
            ("Alice", listed, listed, CREATE_PASSWORD_BLOCKED),
            (
                "Alice",
                GOOD,
                "seven quiet rabbits read slowli",
                CREATE_PASSWORD_MISMATCH,
            ),
            ("Alice", GOOD, "", CREATE_PASSWORD_MISMATCH),
        ] {
            assert_eq!(
                create(&app, name, password, again).await,
                Err(code.to_owned()),
                "{name:?} {password:?} {again:?}"
            );
        }
        assert!(!user_store::has_any_users(&_env.pool).await.unwrap());
        assert!(!app.state::<KeyRegistry>().is_occupied().await);
        assert_eq!(account_dirs(), 0);

        // Fifteen characters is enough.
        create(&app, "Alice", "fifteen letters", "fifteen letters")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_account_makes_a_signed_in_admin_under_the_normalised_name() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();

        // Outer spaces, and the name's last letter as e + combining acute.
        create(&app, "  Ame\u{301}lie ", GOOD, GOOD).await.unwrap();

        let user = user_store::find_user_by_display_name(&_env.pool, "Am\u{e9}lie")
            .await
            .unwrap()
            .expect("stored trimmed and NFC");
        assert_eq!(user.role, "admin");
        assert!(user.is_primary);
        assert!(registry.is_occupied().await);
        assert!(registry.take_pending_recovery().await.is_some());
    }

    #[tokio::test]
    async fn create_account_refuses_once_an_account_exists() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        create(&app, "Alice", GOOD, GOOD).await.unwrap();
        app.state::<KeyRegistry>().clear().await;

        for name in ["Alice", "Bob"] {
            assert_eq!(
                create(&app, name, GOOD, GOOD).await,
                Err(CREATE_ACCOUNT_EXISTS.to_owned())
            );
        }
        assert!(!app.state::<KeyRegistry>().is_occupied().await);
        assert_eq!(account_dirs(), 1);
    }

    #[tokio::test]
    async fn two_creates_at_once_make_one_account_and_derive_once() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());

        let before = DERIVE_CANDIDATE_CALLS.with(std::cell::Cell::get);
        let (a, b) = tokio::join!(
            create(&app, "Alice", GOOD, GOOD),
            create(&app, "Bob", GOOD, GOOD)
        );
        let refused: Vec<_> = [a, b].into_iter().filter_map(Result::err).collect();
        assert_eq!(refused, [CREATE_ACCOUNT_EXISTS.to_owned()]);
        // The loser waited and saw the account: it never got as far as a key.
        assert_eq!(
            DERIVE_CANDIDATE_CALLS.with(std::cell::Cell::get) - before,
            1
        );
        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&_env.pool)
            .await
            .unwrap();
        assert_eq!(users, 1);
        assert_eq!(account_dirs(), 1);
    }

    /// The guard for a second process, which shares no lock: the insert itself
    /// refuses, and the half-made account is removed.
    #[tokio::test]
    async fn the_first_account_insert_refuses_when_a_user_row_exists() {
        let _env = setup().await;
        let first = uuid::Uuid::new_v4().to_string();
        create_account_atomically(
            &_env.pool,
            &first,
            "Alice",
            &[1u8; 16],
            &test_material(&first),
        )
        .await
        .unwrap();

        let second = uuid::Uuid::new_v4().to_string();
        let result = create_account_atomically(
            &_env.pool,
            &second,
            "Bob",
            &[1u8; 16],
            &test_material(&second),
        )
        .await;

        assert_eq!(result, Err(CREATE_ACCOUNT_EXISTS.to_owned()));
        for table in ["users", "user_salts", "user_key_wrappers"] {
            let n: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&_env.pool)
                .await
                .unwrap();
            assert_eq!(n, 1, "{table}");
        }
        assert!(!user_dir(&second).exists());
        epoch_guard::clear_resident_for(&first);
    }

    /// A name stored before names were normalised still opens, and a typed name
    /// with stray spaces finds a normalised one. Lockout is filed under the
    /// stored name either way.
    #[tokio::test]
    async fn login_finds_the_typed_name_exactly_then_normalised() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        do_login(&app, " Old Name ", GOOD).await.unwrap();
        app.state::<KeyRegistry>().clear().await;
        plain_login(&app, " Old Name ", GOOD)
            .await
            .expect("the stored name, typed as stored");
        app.state::<KeyRegistry>().clear().await;

        sqlx::query("UPDATE users SET display_name = 'Am\u{e9}lie'")
            .execute(&_env.pool)
            .await
            .unwrap();
        plain_login(&app, " Ame\u{301}lie ", GOOD).await.unwrap();
        app.state::<KeyRegistry>().clear().await;

        assert!(plain_login(&app, "Am\u{e9}lie  ", "not the password")
            .await
            .is_err());
        let failures: Vec<String> = sqlx::query_scalar("SELECT display_name FROM auth_failures")
            .fetch_all(&_env.pool)
            .await
            .unwrap();
        assert_eq!(failures, ["Am\u{e9}lie"]);
    }

    // ---- items.id=637: the first recovery phrase ----

    fn words_at(display: &NewRecoveryPhrase) -> Vec<WordAnswer> {
        let words: Vec<&str> = display.mnemonic.split_whitespace().collect();
        display
            .confirm_positions
            .iter()
            .map(|&position| WordAnswer {
                position,
                word: words[position as usize - 1].to_owned(),
            })
            .collect()
    }

    async fn confirm(
        app: &tauri::App<tauri::test::MockRuntime>,
        answers: Vec<WordAnswer>,
    ) -> Result<(), String> {
        confirm_first_recovery_phrase(
            answers,
            app.state::<KeyRegistry>(),
            app.state::<sqlx::SqlitePool>(),
        )
        .await
    }

    async fn phrase_status(app: &tauri::App<tauri::test::MockRuntime>) -> (bool, bool) {
        let s =
            get_recovery_phrase_status(app.state::<KeyRegistry>(), app.state::<sqlx::SqlitePool>())
                .await
                .unwrap();
        (s.confirmed, s.first_phrase_available)
    }

    #[tokio::test]
    async fn wrong_words_never_say_which_never_lock_and_change_nothing() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "pw").await.unwrap();
        let shown = get_recovery_key_display(registry.clone()).await.unwrap();
        assert_eq!(shown.confirm_positions.len(), 3);

        // Each word wrong in turn, none, and all: one and the same answer.
        let right = words_at(&shown);
        let mut tries: Vec<Vec<WordAnswer>> = (0..3)
            .map(|i| {
                let mut answers = right.clone();
                answers[i].word = "zzzz".to_owned();
                answers
            })
            .collect();
        tries.push(Vec::new());
        tries.push(right[..2].to_vec());
        for answers in tries.iter().cycle().take(20) {
            assert_eq!(
                confirm(&app, answers.clone()).await,
                Err(RECOVERY_CONFIRMATION_FAILED.to_owned())
            );
        }
        let failures: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_failures")
            .fetch_one(&_env.pool)
            .await
            .unwrap();
        assert_eq!(failures, 0, "a wrong word is not a sign-in attempt");
        assert_eq!(phrase_status(&app).await, (false, true));
        let again = get_recovery_key_display(registry.clone()).await.unwrap();
        assert_eq!(again.mnemonic, shown.mnemonic);
        assert_eq!(again.confirm_positions, shown.confirm_positions);

        // Case and outer spaces do not matter.
        let typed = right
            .iter()
            .map(|a| WordAnswer {
                position: a.position,
                word: format!(" {} ", a.word.to_uppercase()),
            })
            .collect();
        confirm(&app, typed).await.unwrap();
        assert_eq!(phrase_status(&app).await, (true, false));
        assert_eq!(
            get_recovery_key_display(registry.clone()).await.err(),
            Some(RECOVERY_NO_PENDING_PHRASE.to_owned()),
            "once confirmed the words are gone"
        );
        assert_eq!(
            confirm(&app, right).await,
            Err(RECOVERY_NO_PENDING_PHRASE.to_owned())
        );
    }

    #[tokio::test]
    async fn the_phrase_commands_need_a_session() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        do_login(&app, "Alice", "pw").await.unwrap();
        app.state::<KeyRegistry>().clear().await;

        assert!(confirm(&app, Vec::new()).await.is_err());
        assert!(get_recovery_phrase_status(
            app.state::<KeyRegistry>(),
            app.state::<sqlx::SqlitePool>()
        )
        .await
        .is_err());
    }

    /// shared.db can be written by anything running as the user. A swapped
    /// recovery key reads as unconfirmed, before and after a confirmation.
    #[tokio::test]
    async fn a_swapped_recovery_key_in_shared_db_is_not_confirmed() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "pw").await.unwrap();
        let shown = get_recovery_key_display(registry.clone()).await.unwrap();
        let real: String =
            sqlx::query_scalar("SELECT recovery_public_key_hex FROM user_key_wrappers")
                .fetch_one(&_env.pool)
                .await
                .unwrap();
        let set_key = |hex: String| {
            let pool = _env.pool.clone();
            async move {
                sqlx::query("UPDATE user_key_wrappers SET recovery_public_key_hex = ?")
                    .bind(hex)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        };

        set_key("11".repeat(32)).await;
        assert_eq!(
            confirm(&app, words_at(&shown)).await,
            Err(RECOVERY_NO_PENDING_PHRASE.to_owned())
        );
        set_key(real).await;
        confirm(&app, words_at(&shown)).await.unwrap();
        assert!(phrase_status(&app).await.0);
        set_key("22".repeat(32)).await;
        assert!(!phrase_status(&app).await.0);
    }

    /// The record lives and dies with integration_keys.db. A replaced, empty
    /// one (set aside as damaged, say) asks again: less, never more.
    #[tokio::test]
    async fn a_recreated_keys_database_is_not_confirmed() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "pw").await.unwrap();
        let shown = get_recovery_key_display(registry.clone()).await.unwrap();
        confirm(&app, words_at(&shown)).await.unwrap();
        let user_id = registry.with_key(|k| k.user_id.clone()).await.unwrap();
        registry.clear().await;

        let ik = crate::providers::utils::db_path_integration_keys(&user_id).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", ik.display()));
        }
        crate::persistence::migrations::forget_migrated_for_test(&ik);

        do_login(&app, "Alice", "pw").await.unwrap();
        assert_eq!(phrase_status(&app).await, (false, false));
    }

    /// A restore proves the data key by opening an existing database, so the
    /// record must never make one.
    #[tokio::test]
    async fn the_confirmation_record_never_creates_the_database() {
        let _env = setup().await;
        let user_id = uuid::Uuid::new_v4().to_string();
        std::fs::create_dir_all(user_dir(&user_id)).unwrap();
        let path = crate::providers::utils::db_path_integration_keys(&user_id).unwrap();

        let written =
            recovery_confirmation_store::record(&user_id, &[5u8; 32], 1, &[6u8; 32]).await;
        assert!(written.is_err());
        assert!(
            !recovery_confirmation_store::is_confirmed(&user_id, &[5u8; 32], 1, &[6u8; 32])
                .await
                .unwrap()
        );
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn create_then_unlock_round_trip_resolves_the_same_data_key_and_epoch() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();

        do_login(&app, "Alice", "correct horse battery staple")
            .await
            .unwrap();
        let first = registry
            .with_key(|k| (k.data_key, k.key_epoch, k.user_id.clone()))
            .await
            .unwrap();
        assert_eq!(first.1, 1, "a new account starts at key epoch 1");

        registry.clear().await;
        assert!(!registry.is_occupied().await);

        do_login(&app, "Alice", "correct horse battery staple")
            .await
            .unwrap();
        let second = registry
            .with_key(|k| (k.data_key, k.key_epoch, k.user_id.clone()))
            .await
            .unwrap();
        assert_eq!(
            first, second,
            "unlock must unwrap the same DEK, not derive a new one"
        );

        // The unwrapped DEK really is the key the account's stores use.
        crate::persistence::integration_keys_store::open_integration_keys_db(
            &second.2,
            &crate::auth::registry::key_hex_plain(&second.0),
        )
        .await
        .expect("integration_keys.db must open under the unwrapped DEK");
    }

    #[tokio::test]
    async fn the_dek_is_not_the_password_key() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "a password").await.unwrap();
        let (dek, user_id) = registry
            .with_key(|k| (k.data_key, k.user_id.clone()))
            .await
            .unwrap();

        let (salt, mem, iter, par) = user_store::get_salt_params(&_env.pool, &user_id)
            .await
            .unwrap()
            .unwrap();
        let pk = kdf::derive_password_key(b"a password", &salt, mem, iter, par).unwrap();
        assert_ne!(pk, dek, "the Argon2id output is only the password key");
    }

    #[tokio::test]
    async fn recovery_phrase_unseals_the_resident_data_key() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "pw-for-recovery").await.unwrap();
        let (dek, user_id) = registry
            .with_key(|k| (k.data_key, k.user_id.clone()))
            .await
            .unwrap();

        let display = get_recovery_key_display(registry.clone()).await.unwrap();
        assert_eq!(display.mnemonic.split_whitespace().count(), 24);

        let entropy = data_key::entropy_from_mnemonic(&display.mnemonic).unwrap();
        assert_ne!(
            *entropy, dek,
            "Option B is retired: the phrase is not the key"
        );

        let wrapper = user_store::get_key_wrapper(&_env.pool, &user_id)
            .await
            .unwrap()
            .unwrap();
        let (secret, public) = data_key::derive_recovery_keypair(&entropy, &user_id);
        assert_eq!(public.as_bytes(), &wrapper.recovery_public_key);

        let unsealed = data_key::unseal_dek_with_recovery_key(
            &secret,
            &wrapper.recovery_seal,
            &user_id,
            wrapper.key_epoch,
            wrapper.format_version,
        )
        .unwrap();
        assert_eq!(
            *unsealed, dek,
            "the typed words must recover the resident DEK"
        );
    }

    #[tokio::test]
    async fn get_recovery_key_display_fails_without_a_resident_session() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();

        let result = get_recovery_key_display(registry.clone()).await;
        assert_eq!(result.err(), Some("not logged in".to_owned()));
    }

    #[tokio::test]
    async fn get_recovery_key_display_repeats_the_phrase_until_the_session_ends() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "pw").await.unwrap();

        let first = get_recovery_key_display(registry.clone()).await.unwrap();
        let second = get_recovery_key_display(registry.clone()).await.unwrap();
        assert_eq!(first.mnemonic, second.mnemonic);

        // A later unlock is not account creation: no phrase is available.
        registry.clear().await;
        do_login(&app, "Alice", "pw").await.unwrap();
        assert_eq!(
            get_recovery_key_display(registry.clone()).await.err(),
            Some(RECOVERY_NO_PENDING_PHRASE.to_owned())
        );
    }

    #[tokio::test]
    async fn logout_discards_an_undisplayed_recovery_phrase() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "pw").await.unwrap();
        registry.clear().await;
        assert!(registry.take_pending_recovery().await.is_none());
    }

    #[tokio::test]
    async fn wrong_password_fails_at_the_wrap_tag_before_any_store_is_opened() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "right-password").await.unwrap();
        let user_id = registry.with_key(|k| k.user_id.clone()).await.unwrap();
        registry.clear().await;

        // Remove every per-account store. The old check opened
        // integration_keys.db and would have reported an I/O-style failure
        // here. The wrap tag needs no file.
        let ik = crate::providers::utils::db_path_integration_keys(&user_id).unwrap();
        let ck = crate::providers::utils::db_path_tier3_cookies(&user_id).unwrap();
        for p in [&ik, &ck] {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
            }
        }

        let result = do_login(&app, "Alice", "wrong-password").await;
        assert_eq!(result, Err("invalid credentials".to_owned()));
        assert!(!registry.is_occupied().await);
        assert!(
            !ik.exists() && !ck.exists(),
            "a failed password check must not touch any store"
        );

        let mut conn = _env.pool.acquire().await.unwrap();
        let failures: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM auth_failures WHERE display_name = 'Alice'")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!(failures.0, 1);
    }

    #[tokio::test]
    async fn interrupted_wrapper_write_leaves_no_half_made_account_and_a_retry_works() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();

        let mut conn = _env.pool.acquire().await.unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_wrapper_write BEFORE INSERT ON user_key_wrappers
             BEGIN SELECT RAISE(ABORT, 'simulated interruption'); END",
        )
        .execute(&mut *conn)
        .await
        .unwrap();

        let result = do_login(&app, "Alice", "pw").await;
        assert!(
            result.is_err(),
            "the failed wrapper write must fail account creation"
        );
        assert!(!registry.is_occupied().await);
        for table in [
            "users",
            "user_salts",
            "user_sharing_keys",
            "user_key_wrappers",
        ] {
            let n: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&mut *conn)
                .await
                .unwrap();
            assert_eq!(n.0, 0, "{table} must be rolled back with the wrapper");
        }

        sqlx::query("DROP TRIGGER fail_wrapper_write")
            .execute(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        do_login(&app, "Alice", "pw")
            .await
            .expect("a retry must bootstrap cleanly");
        assert!(registry.is_occupied().await);
    }

    #[tokio::test]
    async fn crash_after_the_account_rows_are_written_still_unlocks_and_recreates_the_stores() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "pw").await.unwrap();
        let user_id = registry.with_key(|k| k.user_id.clone()).await.unwrap();
        registry.clear().await;

        // The state a crash between create_user_with_wrapper() and the
        // first database creation leaves behind: complete rows, no files.
        let ik = crate::providers::utils::db_path_integration_keys(&user_id).unwrap();
        let ck = crate::providers::utils::db_path_tier3_cookies(&user_id).unwrap();
        for p in [&ik, &ck] {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
            }
        }

        do_login(&app, "Alice", "pw")
            .await
            .expect("account must still unlock");
        assert!(
            ik.exists() && ck.exists(),
            "unlock must recreate the first databases"
        );
    }

    // ---- items.id=614: a failed bootstrap leaves no half-built account ----

    /// Key material for a known user id, with a fixed password key (no Argon2).
    fn test_material(user_id: &str) -> data_key::NewAccountKeyMaterial {
        data_key::create_account_key_material(user_id, &[7u8; kdf::MASTER_KEY_LEN]).unwrap()
    }

    fn user_dir(user_id: &str) -> std::path::PathBuf {
        crate::persistence::migrations::get_data_root()
            .join("users")
            .join(user_id)
    }

    /// Nothing anywhere points at, or remains of, the account `user_id`.
    async fn assert_no_account_left(pool: &sqlx::SqlitePool, user_id: &str) {
        assert!(!user_store::has_any_users(pool).await.unwrap());
        for table in [
            "users",
            "user_salts",
            "user_sharing_keys",
            "user_key_wrappers",
        ] {
            let n: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(n.0, 0, "{table} must be empty");
        }
        assert!(
            !user_dir(user_id).exists(),
            "users/<user_id>/ must be removed"
        );
        assert_eq!(
            epoch_guard::resident_epoch(user_id),
            None,
            "the registered key epoch must be cleared"
        );
    }

    #[tokio::test]
    async fn a_failing_cookies_database_leaves_no_account_and_no_directory() {
        let _env = setup().await;
        let user_id = uuid::Uuid::new_v4().to_string();
        let material = test_material(&user_id);

        // A directory where the cookies database file belongs: opening it
        // as a database fails, after integration_keys.db has been created.
        std::fs::create_dir_all(crate::providers::utils::db_path_tier3_cookies(&user_id).unwrap())
            .unwrap();

        let result =
            create_account_atomically(&_env.pool, &user_id, "Alice", &[1u8; 16], &material).await;
        assert!(result.is_err(), "a cookies database failure must surface");
        assert_no_account_left(&_env.pool, &user_id).await;
    }

    #[tokio::test]
    async fn a_failing_integration_keys_database_leaves_no_account_and_no_directory() {
        let _env = setup().await;
        let user_id = uuid::Uuid::new_v4().to_string();
        let material = test_material(&user_id);

        std::fs::create_dir_all(
            crate::providers::utils::db_path_integration_keys(&user_id).unwrap(),
        )
        .unwrap();

        let result =
            create_account_atomically(&_env.pool, &user_id, "Alice", &[1u8; 16], &material).await;
        assert!(result.is_err(), "an integration keys failure must surface");
        assert_no_account_left(&_env.pool, &user_id).await;
    }

    #[tokio::test]
    async fn a_failing_row_write_after_the_databases_exist_removes_the_directory() {
        let _env = setup().await;
        let user_id = uuid::Uuid::new_v4().to_string();
        let material = test_material(&user_id);

        sqlx::query(
            "CREATE TRIGGER fail_wrapper_write BEFORE INSERT ON user_key_wrappers
             BEGIN SELECT RAISE(ABORT, 'simulated interruption'); END",
        )
        .execute(&_env.pool)
        .await
        .unwrap();

        // Both files are created before the row write is attempted, so this
        // is the case where the cleanup has real files to remove.
        let result =
            create_account_atomically(&_env.pool, &user_id, "Alice", &[1u8; 16], &material).await;
        assert!(result.is_err(), "the failed row write must surface");
        assert_no_account_left(&_env.pool, &user_id).await;
    }

    #[tokio::test]
    async fn a_failed_bootstrap_login_leaves_no_account_and_no_pending_recovery() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();

        // `users` is a regular file, so no per-account directory can be made.
        std::fs::write(
            crate::persistence::migrations::get_data_root().join("users"),
            b"not a directory",
        )
        .unwrap();

        let result = do_login(&app, "Alice", "pw").await;
        assert!(result.is_err(), "the bootstrap must fail");
        assert!(!user_store::has_any_users(&_env.pool).await.unwrap());
        assert!(!registry.is_occupied().await);
        assert!(registry.take_pending_recovery().await.is_none());
    }

    #[tokio::test]
    async fn a_failed_row_write_in_login_leaves_no_directory_and_a_retry_shows_the_phrase() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();

        sqlx::query(
            "CREATE TRIGGER fail_wrapper_write BEFORE INSERT ON user_key_wrappers
             BEGIN SELECT RAISE(ABORT, 'simulated interruption'); END",
        )
        .execute(&_env.pool)
        .await
        .unwrap();

        assert!(do_login(&app, "Alice", "pw").await.is_err());
        assert!(!user_store::has_any_users(&_env.pool).await.unwrap());
        assert!(!registry.is_occupied().await);
        assert!(registry.take_pending_recovery().await.is_none());
        let users_dir = crate::persistence::migrations::get_data_root().join("users");
        assert_eq!(
            std::fs::read_dir(&users_dir).unwrap().count(),
            0,
            "no per-account directory may remain"
        );

        sqlx::query("DROP TRIGGER fail_wrapper_write")
            .execute(&_env.pool)
            .await
            .unwrap();
        do_login(&app, "Alice", "pw")
            .await
            .expect("a retry must bootstrap cleanly");
        assert!(
            get_recovery_key_display(registry.clone()).await.is_ok(),
            "the retry shows the first-run recovery phrase"
        );
    }

    /// items.id=1091 (163 F1, task 163's test): the rows are written, the
    /// session row fails. Nobody is signed in, so the recovery entropy (the
    /// secret that opens the account) must not stay in the process.
    #[tokio::test]
    async fn a_failed_first_sign_in_after_the_rows_leaves_no_recovery_phrase() {
        let env = setup().await;
        let app = mock_app_with_registry(env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        sqlx::query(
            "CREATE TRIGGER fail_session BEFORE INSERT ON auth_sessions
             BEGIN SELECT RAISE(ABORT, 'simulated interruption'); END",
        )
        .execute(&env.pool)
        .await
        .unwrap();

        assert!(do_login(&app, "Alice", "pw").await.is_err());
        assert!(
            user_store::has_any_users(&env.pool).await.unwrap(),
            "precondition: the rows were written before the session row"
        );
        assert!(!registry.is_occupied().await, "nobody is signed in");
        assert!(
            registry.take_pending_recovery().await.is_none(),
            "the recovery phrase is still held with no session"
        );
    }

    /// items.id=1091 (163 F1): a first phrase held for another account is not
    /// shown, not offered and not confirmed for the one signed in.
    #[tokio::test]
    async fn the_first_phrase_is_read_only_by_its_own_account() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "pw").await.unwrap();
        let shown = get_recovery_key_display(registry.clone()).await.unwrap();
        let answers = words_at(&shown);
        assert_eq!(phrase_status(&app).await, (false, true));

        // The same words, held as another account's.
        let entropy = registry
            .take_pending_recovery()
            .await
            .map(|slot| (slot.entropy.clone(), slot.confirm_positions.clone()))
            .unwrap();
        registry
            .set_pending_recovery(NewPhraseSlot {
                user_id: "another-account".to_owned(),
                entropy: entropy.0,
                confirm_positions: entropy.1,
                failed_confirmations: 0,
            })
            .await;
        assert_eq!(
            get_recovery_key_display(registry.clone()).await.err(),
            Some(RECOVERY_NO_PENDING_PHRASE.to_owned())
        );
        assert_eq!(phrase_status(&app).await, (false, false));
        assert_eq!(
            confirm(&app, answers).await,
            Err(RECOVERY_NO_PENDING_PHRASE.to_owned())
        );
    }

    #[tokio::test]
    async fn a_successful_bootstrap_writes_rows_files_and_the_recovery_display() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();

        do_login(&app, "Alice", "pw").await.unwrap();
        let user_id = registry.with_key(|k| k.user_id.clone()).await.unwrap();

        assert!(user_store::has_any_users(&_env.pool).await.unwrap());
        assert!(crate::providers::utils::db_path_integration_keys(&user_id)
            .unwrap()
            .exists());
        assert!(crate::providers::utils::db_path_tier3_cookies(&user_id)
            .unwrap()
            .exists());
        assert!(user_store::get_key_wrapper_state(&_env.pool, &user_id)
            .await
            .unwrap()
            .is_some());
        assert!(get_recovery_key_display(registry.clone()).await.is_ok());
    }

    #[tokio::test]
    async fn a_missing_integration_keys_db_is_recreated_only_for_the_right_password() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "right-password").await.unwrap();
        let user_id = registry.with_key(|k| k.user_id.clone()).await.unwrap();
        registry.clear().await;

        let ik = crate::providers::utils::db_path_integration_keys(&user_id).unwrap();
        // The sign-in drops some connections to this file, and each closes on its
        // own thread after it has returned; SQLite removes -wal and -shm as the last
        // one goes. Wait for that, so that nothing holds the file when it is deleted.
        let sidecars =
            ["-wal", "-shm"].map(|s| std::path::PathBuf::from(format!("{}{s}", ik.display())));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while sidecars.iter().any(|p| p.exists()) {
            assert!(
                std::time::Instant::now() < deadline,
                "integration_keys.db is still open after 30 s"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(ik.exists(), "the sign-in made the file");
        // Every delete must work: Windows refuses one while the file is open, and the
        // rest of the test would then be judging the old file (items.id=700). A file
        // that is not there counts as deleted.
        for path in std::iter::once(&ik).chain(&sidecars) {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => panic!("{}: {e}", path.display()),
            }
        }
        assert!(!ik.exists());

        let wrong = do_login(&app, "Alice", "wrong-password").await;
        assert_eq!(wrong, Err("invalid credentials".to_owned()));
        assert!(!ik.exists(), "a wrong password must not recreate the file");
        assert!(!registry.is_occupied().await);

        do_login(&app, "Alice", "right-password")
            .await
            .expect("the right password must unlock and heal");
        assert!(ik.exists(), "the right password recreates the file");
    }

    #[tokio::test]
    async fn an_account_with_no_wrapper_is_refused_neutrally_and_not_counted_as_a_failure() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();

        user_store::create_user(
            &_env.pool,
            "legacy-user",
            "Legacy",
            "admin",
            true,
            b"salt1234salt1234",
            1024,
            1,
            1,
            &[0u8; 32],
        )
        .await
        .unwrap();

        let result = do_login(&app, "Legacy", "anything").await;
        assert_eq!(
            result,
            Err(
                "This account was created before the data-key format and can't be opened"
                    .to_owned()
            )
        );
        assert!(!registry.is_occupied().await);
        let mut conn = _env.pool.acquire().await.unwrap();
        let failures: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM auth_failures")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(
            failures.0, 0,
            "a pre-wrapper account is not a wrong password"
        );
    }

    #[tokio::test]
    async fn a_changed_key_epoch_refuses_store_opens() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        do_login(&app, "Alice", "pw").await.unwrap();
        let (dek, user_id) = registry
            .with_key(|k| (k.data_key, k.user_id.clone()))
            .await
            .unwrap();
        let hex = crate::auth::registry::key_hex_plain(&dek);

        crate::persistence::integration_keys_store::open_integration_keys_db(&user_id, &hex)
            .await
            .expect("opens while the epoch matches");

        // Another OS session rotates: the stored epoch moves on.
        sqlx::query("UPDATE user_key_wrappers SET key_epoch = 2 WHERE user_id = ?")
            .bind(&user_id)
            .execute(&_env.pool)
            .await
            .unwrap();

        let err =
            crate::persistence::integration_keys_store::open_integration_keys_db(&user_id, &hex)
                .await
                .expect_err("a stale epoch must refuse the open");
        assert!(
            matches!(
                err,
                crate::persistence::integration_keys_store::IntegrationKeysStoreError::KeyEpoch(_)
            ),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn no_key_material_reaches_logs_or_ipc_responses() {
        let _ = log::set_logger(&CaptureLogger);
        log::set_max_level(log::LevelFilter::Trace);

        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let password = "pw-with-a-distinct-marker-9f3a";

        let create = do_login(&app, "Alice", password).await;
        let (dek, user_id) = registry
            .with_key(|k| (k.data_key, k.user_id.clone()))
            .await
            .unwrap();
        let display = get_recovery_key_display(registry.clone()).await.unwrap();
        let entropy = data_key::entropy_from_mnemonic(&display.mnemonic).unwrap();
        let (salt, mem, iter, par) = user_store::get_salt_params(&_env.pool, &user_id)
            .await
            .unwrap()
            .unwrap();
        let pk = kdf::derive_password_key(password.as_bytes(), &salt, mem, iter, par).unwrap();
        let wrapper = user_store::get_key_wrapper(&_env.pool, &user_id)
            .await
            .unwrap()
            .unwrap();

        registry.clear().await;
        let wrong = do_login(&app, "Alice", "not-the-password").await;
        let unlock = do_login(&app, "Alice", password).await;
        let session = get_session(registry.clone(), app.state::<sqlx::SqlitePool>())
            .await
            .unwrap();

        let secrets = [
            ("dek", hex_of(&dek)),
            ("password key", hex_of(&pk)),
            ("recovery entropy", hex_of(entropy.as_slice())),
            ("mnemonic", display.mnemonic.clone()),
            ("password", password.to_owned()),
        ];

        // IPC: what login/get_session return, plus the serialized session.
        let ipc = format!(
            "{create:?} {wrong:?} {unlock:?} {}",
            serde_json::to_string(&session).unwrap()
        );
        for (name, secret) in &secrets {
            assert!(
                !ipc.contains(secret.as_str()),
                "{name} leaked into an IPC response"
            );
        }
        // The one response that carries the phrase carries nothing else.
        let display_json = serde_json::to_string(&display).unwrap();
        for (name, secret) in secrets.iter().filter(|(n, _)| *n != "mnemonic") {
            assert!(
                !display_json.contains(secret.as_str()),
                "{name} leaked into the phrase response"
            );
        }

        // Logs and Debug output of every stored/derived type.
        let logs = CAPTURED_LOGS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .join("\n");
        let debug = format!("{wrapper:?}");
        for (name, secret) in &secrets {
            assert!(
                !logs.contains(secret.as_str()),
                "{name} leaked into the logs: {:?}",
                logs.lines().find(|l| l.contains(secret.as_str()))
            );
            assert!(
                !debug.contains(secret.as_str()),
                "{name} leaked into Debug output"
            );
        }
    }

    #[tokio::test]
    async fn get_session_with_no_resident_key_returns_ok_none() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let _group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        let result = get_session(registry.clone(), pool.clone()).await;
        assert_eq!(result, Ok(None));
    }

    #[tokio::test]
    async fn get_session_after_login_returns_session_info() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "correct horse battery staple".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();

        let session = get_session(registry.clone(), pool.clone()).await.unwrap();
        assert!(session.is_some());
        let session = session.unwrap();
        assert_eq!(session.display_name, "Alice");
        assert_eq!(session.role, "admin");
        assert!(session.is_primary);

        let user = user_store::find_user_by_display_name(&pool, "Alice")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.user_id, user.id);
    }

    #[tokio::test]
    async fn get_session_after_logout_reverts_to_none() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        assert!(get_session(registry.clone(), pool.clone())
            .await
            .unwrap()
            .is_some());

        logout_core(
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
            app.state::<crate::provider_credentials::session::ConnectSessions>(),
        )
        .await
        .unwrap();

        let result = get_session(registry.clone(), pool.clone()).await;
        assert_eq!(result, Ok(None));
    }

    // -- group-key rehydration (items.id=290, decisions.id=718) --------------

    #[tokio::test]
    async fn login_rehydrates_group_key_registry_from_personal_db() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();

        let user = user_store::find_user_by_display_name(&pool, "Alice")
            .await
            .unwrap()
            .unwrap();
        let personal_key_hex = registry.personal_key_hex().await.unwrap();

        let persona_id = uuid::Uuid::new_v4().to_string();
        persona_store::create_persona_anchor_for_test(&pool, &persona_id, &user.id)
            .await
            .expect("create_persona must succeed");

        let group_id = "group-rehydrate-1";
        let group_key_hex = "11".repeat(kdf::MASTER_KEY_LEN);
        group_key_store::save_group_key(
            &user.id,
            &persona_id,
            &personal_key_hex,
            group_id,
            &group_key_hex,
            &crate::providers::utils::now(),
            None,
        )
        .await
        .expect("save_group_key must succeed");

        assert!(
            !group_key_registry.is_occupied(&persona_id, group_id).await,
            "sanity check: nothing populated the registry yet"
        );

        // Simulate a process restart -- KeyRegistry loses its resident key,
        // GroupKeyRegistry is untouched by anything in this test (it was
        // never populated), matching a fresh process's empty state.
        registry.clear().await;

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .expect("second login must succeed");

        assert!(
            group_key_registry.is_occupied(&persona_id, group_id).await,
            "finish_login must rehydrate the durable group_keys row into GroupKeyRegistry"
        );
        let rehydrated_hex = group_key_registry
            .key_hex_for(&persona_id, group_id)
            .await
            .unwrap();
        assert_eq!(rehydrated_hex.as_str(), group_key_hex);
    }

    #[tokio::test]
    async fn login_skips_a_malformed_group_keys_row_without_failing() {
        // Q1 (decisions mid-planning, items.id=290): a corrupted personal.db
        // group_keys row must never block login -- account-level lockout
        // over one ancillary row would be a support-ticket bug, not a
        // safety improvement.
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();

        let user = user_store::find_user_by_display_name(&pool, "Alice")
            .await
            .unwrap()
            .unwrap();
        let personal_key_hex = registry.personal_key_hex().await.unwrap();

        let persona_id = uuid::Uuid::new_v4().to_string();
        persona_store::create_persona_anchor_for_test(&pool, &persona_id, &user.id)
            .await
            .expect("create_persona must succeed");

        let group_id = "group-malformed-1";
        group_key_store::save_group_key(
            &user.id,
            &persona_id,
            &personal_key_hex,
            group_id,
            "not-valid-hex", // odd length AND non-hex characters
            &crate::providers::utils::now(),
            None,
        )
        .await
        .expect(
            "save_group_key must succeed even for a malformed value -- \
                 the store layer doesn't validate, only the rehydration reader does",
        );

        registry.clear().await;

        let result = create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await;

        assert!(
            result.is_ok(),
            "login must succeed even when a group_keys row is malformed: {result:?}"
        );
        assert!(
            !group_key_registry.is_occupied(&persona_id, group_id).await,
            "the malformed row must be skipped, not loaded"
        );
    }

    /// items.id=252: demote_interrupted_runs() (conductor::lifecycle) had
    /// zero call sites before this item -- never invoked from the running
    /// app, so a run left at status='running' by a crash stayed that way
    /// forever. This confirms finish_login()'s new sibling call actually
    /// reaches it: a stale running focus_runs row must come back as
    /// 'paused' after a fresh login(), mirroring
    /// login_rehydrates_group_key_registry_from_personal_db's persona
    /// fixture shape immediately above.
    #[tokio::test]
    async fn login_demotes_a_stale_running_focus_run_to_paused() {
        use sqlx::ConnectOptions;

        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();

        let user = user_store::find_user_by_display_name(&pool, "Alice")
            .await
            .unwrap()
            .unwrap();
        let personal_key_hex = registry.personal_key_hex().await.unwrap();

        let persona_id = uuid::Uuid::new_v4().to_string();
        persona_store::create_persona_anchor_for_test(&pool, &persona_id, &user.id)
            .await
            .expect("create_persona must succeed");

        crate::persistence::migrations::migrate_outputs_db(
            &user.id,
            &persona_id,
            &personal_key_hex,
        )
        .await
        .expect("outputs.db migration must succeed");

        let db_path = crate::providers::utils::db_path_outputs(&user.id, &persona_id).unwrap();
        let run_id = uuid::Uuid::new_v4().to_string();
        let expired_id = uuid::Uuid::new_v4().to_string();
        {
            let outputs_key = crate::auth::subkeys::test_key_hex(
                &user.id,
                &personal_key_hex,
                crate::auth::subkeys::DbPurpose::Outputs,
                &persona_id,
            );
            let mut conn =
                crate::providers::utils::connect_options_encrypted(&db_path, &outputs_key)
                    .unwrap()
                    .create_if_missing(false)
                    .connect()
                    .await
                    .expect("must reopen outputs.db under its key");
            // started_at is far enough in the past to be stale under any
            // QR_INTERRUPT_THRESHOLD_MINUTES value -- no env var needed -- but inside
            // the 30-day retention (items.id=681: a paused run with no snapshot
            // older than that is expired by the login pass, tested just below).
            sqlx::query(
                "INSERT INTO focus_runs (id, focus_id, status, started_at)
                 VALUES (?, 'test-focus', 'running', ?)",
            )
            .bind(&run_id)
            .bind((chrono::Utc::now() - chrono::Duration::days(10)).to_rfc3339())
            .execute(&mut conn)
            .await
            .expect("seeding a stale focus_runs row must succeed");
            // items.id=681: a run parked long ago with no snapshot at all.
            sqlx::query(
                "INSERT INTO focus_runs (id, focus_id, status, started_at, user_input)
                 VALUES (?, 'test-focus', 'awaiting_user', '2020-01-01T00:00:00Z', 'window')",
            )
            .bind(&expired_id)
            .execute(&mut conn)
            .await
            .expect("seeding an old parked focus_runs row must succeed");
        }

        // Simulate a process restart -- KeyRegistry loses its resident key,
        // matching the empty state finish_login's recovery sweep must run
        // against at next login.
        registry.clear().await;

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .expect("second login must succeed");

        // items.id=779: the demote runs in a background task after login returns.
        wait_for_recovery(&user.id).await;

        let mut conn = crate::providers::utils::connect_options_encrypted(
            &db_path,
            &crate::auth::subkeys::test_key_hex(
                &user.id,
                &personal_key_hex,
                crate::auth::subkeys::DbPurpose::Outputs,
                &persona_id,
            ),
        )
        .unwrap()
        .create_if_missing(false)
        .connect()
        .await
        .expect("must reopen outputs.db under its key");
        let status: String = sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = ?")
            .bind(&run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            status, "paused",
            "finish_login must demote a stale running focus_run to paused"
        );
        // items.id=681: and the same recovery task expires a parked run that is past
        // its retention (no snapshot: started_at + 30 days), clearing its input.
        let (expired_status, expired_input): (String, Option<String>) =
            sqlx::query_as("SELECT status, user_input FROM focus_runs WHERE id = ?")
                .bind(&expired_id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(
            (expired_status.as_str(), expired_input),
            ("cancelled", None)
        );
    }

    /// Wait until the background interrupted-run recovery (items.id=779) has
    /// released its Sweep lease for `user_id`. The lease is taken before login
    /// returns, so a count of zero means the task is finished (or never started).
    async fn wait_for_recovery(user_id: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while crate::auth::writer_gate::counts(user_id).sweeps > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the background recovery must finish within 10 s");
    }

    /// A persona with an outputs.db holding one stale `running` focus_run and,
    /// optionally, one durable group key. Returns (persona_id, run_id).
    async fn seed_persona_with_stale_run(
        pool: &sqlx::SqlitePool,
        user_id: &str,
        personal_key_hex: &str,
        group: Option<(&str, &str)>,
    ) -> (String, String) {
        let persona_id = uuid::Uuid::new_v4().to_string();
        persona_store::create_persona_anchor_for_test(pool, &persona_id, user_id)
            .await
            .expect("create_persona must succeed");
        if let Some((group_id, group_key_hex)) = group {
            group_key_store::save_group_key(
                user_id,
                &persona_id,
                personal_key_hex,
                group_id,
                group_key_hex,
                &crate::providers::utils::now(),
                None,
            )
            .await
            .expect("save_group_key must succeed");
        }
        crate::persistence::migrations::migrate_outputs_db(user_id, &persona_id, personal_key_hex)
            .await
            .expect("outputs.db migration must succeed");
        let run_id = uuid::Uuid::new_v4().to_string();
        let mut conn = outputs_conn(user_id, &persona_id, personal_key_hex).await;
        sqlx::query(
            "INSERT INTO focus_runs (id, focus_id, status, started_at)
             VALUES (?, 'test-focus', 'running', ?)",
        )
        .bind(&run_id)
        // Stale for the demote under any threshold, but inside the 30-day retention
        // (items.id=681: the login pass expires an older paused run with no snapshot).
        .bind((chrono::Utc::now() - chrono::Duration::days(10)).to_rfc3339())
        .execute(&mut conn)
        .await
        .expect("seeding a stale focus_runs row must succeed");
        drop(conn);
        (persona_id, run_id)
    }

    async fn outputs_conn(
        user_id: &str,
        persona_id: &str,
        personal_key_hex: &str,
    ) -> sqlx::SqliteConnection {
        use sqlx::ConnectOptions;

        crate::providers::utils::connect_options_encrypted(
            &crate::providers::utils::db_path_outputs(user_id, persona_id).unwrap(),
            &crate::auth::subkeys::test_key_hex(
                user_id,
                personal_key_hex,
                crate::auth::subkeys::DbPurpose::Outputs,
                persona_id,
            ),
        )
        .unwrap()
        .create_if_missing(false)
        .connect()
        .await
        .expect("must reopen outputs.db under its key")
    }

    async fn run_status(
        user_id: &str,
        persona_id: &str,
        run_id: &str,
        personal_key_hex: &str,
    ) -> String {
        let mut conn = outputs_conn(user_id, persona_id, personal_key_hex).await;
        sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap()
    }

    async fn first_login(app: &tauri::App<tauri::test::MockRuntime>) -> (String, String, u64) {
        do_login(app, "Alice", "password123").await.unwrap();
        let registry = app.state::<KeyRegistry>();
        let (user_id, epoch) = registry
            .with_key(|k| (k.user_id.clone(), k.key_epoch))
            .await
            .unwrap();
        (
            user_id,
            crate::auth::registry::unwiped_copy(&registry.personal_key_hex().await.unwrap()),
            epoch,
        )
    }

    // -- the first-run Persona (items.id=685) --------------------------------

    async fn persona_count(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM personas")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn registry_entries(
        user_id: &str,
        key_hex: &str,
    ) -> Vec<persona_registry_store::PersonaRegistryEntry> {
        let mut keys = persona_registry_store::open(user_id, key_hex)
            .await
            .unwrap();
        persona_registry_store::all_conn(&mut keys)
            .await
            .unwrap()
            .into_values()
            .collect()
    }

    #[tokio::test]
    async fn a_new_account_has_one_standard_persona_named_personal() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let (user_id, key_hex, _) = first_login(&app).await;

        let personas = persona_store::list_personas_for_user(&_env.pool, &user_id, &key_hex)
            .await
            .unwrap();
        assert_eq!(personas.len(), 1);
        assert_eq!(personas[0].display_name, "Personal");
        assert_eq!(personas[0].persona_type, "standard");
        assert_eq!(personas[0].color, None);

        let seeded: Vec<String> = sqlx::query_scalar(
            "SELECT focus_id FROM focus_settings WHERE persona_id = ? ORDER BY focus_id",
        )
        .bind(&personas[0].id)
        .fetch_all(&_env.pool)
        .await
        .unwrap();
        let mut expected = persona_store::SEEDED_FOCUS_IDS.to_vec();
        expected.sort_unstable();
        assert_eq!(seeded, expected);
    }

    #[tokio::test]
    async fn a_failed_persona_creation_still_signs_in_and_only_a_first_run_creates() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        sqlx::query(
            "CREATE TRIGGER no_personas BEFORE INSERT ON personas
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        )
        .execute(&_env.pool)
        .await
        .unwrap();

        let (user_id, key_hex, _) = first_login(&app).await;

        assert!(registry.is_occupied().await);
        assert_eq!(persona_count(&_env.pool).await, 0);
        assert!(
            registry_entries(&user_id, &key_hex).await.is_empty(),
            "no registry entry is left behind"
        );

        // Creation would work now, and a later sign-in still does not do it.
        sqlx::query("DROP TRIGGER no_personas")
            .execute(&_env.pool)
            .await
            .unwrap();
        registry.clear().await;
        do_login(&app, "Alice", "password123").await.unwrap();
        assert_eq!(persona_count(&_env.pool).await, 0);
    }

    #[tokio::test]
    async fn a_second_sign_in_creates_no_second_persona() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        first_login(&app).await;
        app.state::<KeyRegistry>().clear().await;

        do_login(&app, "Alice", "password123").await.unwrap();

        assert_eq!(persona_count(&_env.pool).await, 1);
    }

    /// items.id=779: several personas -- every group key is rehydrated before
    /// login returns, and every interrupted run is demoted by the background task.
    #[tokio::test]
    async fn login_with_several_personas_rehydrates_every_group_key_and_demotes_every_run() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let (user_id, key_hex, _) = first_login(&app).await;

        let mut seeded = Vec::new();
        for i in 0..4u8 {
            let group_id = format!("group-many-{i}");
            let group_key_hex = format!("{:02x}", i + 1).repeat(kdf::MASTER_KEY_LEN);
            let (persona_id, run_id) = seed_persona_with_stale_run(
                &_env.pool,
                &user_id,
                &key_hex,
                Some((&group_id, &group_key_hex)),
            )
            .await;
            seeded.push((persona_id, run_id, group_id, group_key_hex));
        }
        registry.clear().await;

        do_login(&app, "Alice", "password123").await.unwrap();

        for (persona_id, _, group_id, group_key_hex) in &seeded {
            assert_eq!(
                group_key_registry
                    .key_hex_for(persona_id, group_id)
                    .await
                    .as_ref()
                    .map(|k| k.as_str()),
                Some(group_key_hex.as_str()),
                "every group key is rehydrated inline, before login returns"
            );
        }
        wait_for_recovery(&user_id).await;
        for (persona_id, run_id, _, _) in &seeded {
            assert_eq!(
                run_status(&user_id, persona_id, run_id, &key_hex).await,
                "paused",
                "every persona's interrupted run is demoted"
            );
        }
    }

    /// items.id=779: login returns while the demote is still running. One
    /// persona's outputs.db is write-locked by the test, so its demote blocks on
    /// the busy timeout; login still returns, the lease is still held, and the
    /// run is demoted once the lock is released.
    #[tokio::test]
    async fn login_returns_before_the_interrupted_run_demote_finishes() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let (user_id, key_hex, _) = first_login(&app).await;
        let (persona_id, run_id) =
            seed_persona_with_stale_run(&_env.pool, &user_id, &key_hex, None).await;
        registry.clear().await;

        let mut blocker = outputs_conn(&user_id, &persona_id, &key_hex).await;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut blocker)
            .await
            .unwrap();

        do_login(&app, "Alice", "password123").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        // Exactly one: the recovery task, whose demote is waiting on the lock. The
        // entity-purge reconcile that login also spawns takes its own Sweep lease,
        // but only reads this already-migrated outputs.db, so it does not wait and
        // is given time to finish.
        for _ in 0..200 {
            if crate::auth::writer_gate::counts(&user_id).sweeps <= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            crate::auth::writer_gate::counts(&user_id).sweeps,
            1,
            "login returned while the recovery task still holds its Sweep lease"
        );

        sqlx::query("ROLLBACK").execute(&mut blocker).await.unwrap();
        wait_for_recovery(&user_id).await;
        assert_eq!(
            run_status(&user_id, &persona_id, &run_id, &key_hex).await,
            "paused"
        );
    }

    /// items.id=779 (b): the recovery stops once the session is no longer
    /// resident under the epoch it started with, and once the writer gate leaves Open.
    #[tokio::test]
    async fn interrupted_run_recovery_stops_when_the_session_or_gate_changes() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let (user_id, key_hex, epoch) = first_login(&app).await;
        let (persona_id, run_id) =
            seed_persona_with_stale_run(&_env.pool, &user_id, &key_hex, None).await;
        let ids = vec![persona_id.clone()];

        // A different epoch than the resident one: nothing is attempted.
        let summary = recover_interrupted_runs(&user_id, &key_hex, epoch + 1, &ids).await;
        assert_eq!(
            summary,
            RecoverySummary {
                personas_skipped: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            run_status(&user_id, &persona_id, &run_id, &key_hex).await,
            "running"
        );

        // The gate is draining for a rotation: nothing is attempted.
        {
            let _drain = crate::auth::writer_gate::begin_drain(&user_id).unwrap();
            let summary = recover_interrupted_runs(&user_id, &key_hex, epoch, &ids).await;
            assert_eq!(summary.personas_skipped, 1);
            assert_eq!(summary.runs_demoted, 0);
        }

        // Control: resident under the same epoch and the gate open, it runs.
        let summary = recover_interrupted_runs(&user_id, &key_hex, epoch, &ids).await;
        assert_eq!(summary.personas_done, 1);
        assert_eq!(summary.runs_demoted, 1);
        assert_eq!(
            run_status(&user_id, &persona_id, &run_id, &key_hex).await,
            "paused"
        );

        // A locked session (key cleared): nothing is attempted either.
        registry.clear().await;
        let summary = recover_interrupted_runs(&user_id, &key_hex, epoch, &ids).await;
        assert_eq!(summary.personas_skipped, 1);
    }

    /// A deleted document with a stored file. Returns its directory.
    async fn seed_deleted_document(
        user_id: &str,
        persona_id: &str,
        key_hex: &str,
    ) -> std::path::PathBuf {
        use crate::persistence::output_store;
        let output_id = uuid::Uuid::new_v4().to_string();
        let path =
            crate::persistence::ingest_blob::ingest_blob_path(user_id, persona_id, &output_id, 1)
                .unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"x").unwrap();
        let run = output_store::create_ingest_focus_run(user_id, persona_id, key_hex)
            .await
            .unwrap();
        output_store::save_ingested_output(
            user_id,
            persona_id,
            key_hex,
            &output_id,
            &run,
            "document",
            "personal",
            "writing-assistant",
            None,
            &path.to_string_lossy(),
            "a.txt",
            None,
        )
        .await
        .unwrap();
        // Mark the row only, as a delete from before items.id=643 left it.
        let mut conn = output_store::open_outputs_db(user_id, persona_id, key_hex)
            .await
            .unwrap();
        sqlx::query("UPDATE outputs SET deleted_at = updated_at WHERE id = ?")
            .bind(&output_id)
            .execute(&mut conn)
            .await
            .unwrap();
        path.parent().unwrap().to_path_buf()
    }

    /// items.id=1015: a login removes a deleted document's stored files.
    #[tokio::test]
    async fn a_login_removes_a_deleted_documents_files() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let (user_id, key_hex, _) = first_login(&app).await;
        let (persona_id, _) =
            seed_persona_with_stale_run(&_env.pool, &user_id, &key_hex, None).await;
        wait_for_recovery(&user_id).await;
        let dir = seed_deleted_document(&user_id, &persona_id, &key_hex).await;
        registry.clear().await;

        do_login(&app, "Alice", "password123").await.unwrap();
        wait_for_recovery(&user_id).await;
        assert!(!dir.exists());
    }

    /// items.id=1015: a removal that fails does not fail the login or the recovery.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_file_removal_does_not_fail_the_login() {
        use std::os::unix::fs::PermissionsExt;
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let (user_id, key_hex, epoch) = first_login(&app).await;
        let (persona_id, _) =
            seed_persona_with_stale_run(&_env.pool, &user_id, &key_hex, None).await;
        wait_for_recovery(&user_id).await;
        let dir = seed_deleted_document(&user_id, &persona_id, &key_hex).await;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        registry.clear().await;

        let login = do_login(&app, "Alice", "password123").await;
        wait_for_recovery(&user_id).await;
        let resident = crate::auth::epoch_guard::resident_epoch(&user_id).unwrap_or(epoch);
        let ids = vec![persona_id.clone()];
        let summary = recover_interrupted_runs(&user_id, &key_hex, resident, &ids).await;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        login.expect("login must succeed");
        assert!(dir.exists());
        assert_eq!(summary.personas_done, 1);
        assert_eq!(summary.blobs.failed, 1);
    }

    /// items.id=779 (a): a login while the gate is draining still succeeds and
    /// rehydrates, but takes no Sweep lease and skips the recovery.
    #[tokio::test]
    async fn login_during_a_drain_skips_the_recovery_but_still_logs_in() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let (user_id, key_hex, _) = first_login(&app).await;
        let (persona_id, run_id) =
            seed_persona_with_stale_run(&_env.pool, &user_id, &key_hex, None).await;
        registry.clear().await;

        let _drain = crate::auth::writer_gate::begin_drain(&user_id).unwrap();
        do_login(&app, "Alice", "password123").await.unwrap();
        assert!(registry.is_occupied().await);
        assert_eq!(crate::auth::writer_gate::counts(&user_id).sweeps, 0);
        assert_eq!(
            run_status(&user_id, &persona_id, &run_id, &key_hex).await,
            "running",
            "the recovery was skipped; it runs again at the next login"
        );
    }

    /// items.id=1079: the sign-in repair that pauses a cut-off reply also lists
    /// its chat, so the question can be reached. A reply that failed while the
    /// app ran stays out (decisions.id=844). The old unnamed chat is listed once
    /// it holds a reply.
    #[tokio::test]
    async fn the_repair_lists_a_cut_off_chat_and_the_old_unnamed_one_and_no_failed_one() {
        use crate::persistence::{chat_store, message_store, output_store};

        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let (user_id, key_hex, epoch) = first_login(&app).await;
        let (persona_id, _) =
            seed_persona_with_stale_run(&_env.pool, &user_id, &key_hex, None).await;
        let unnamed = format!("tier3-access-{persona_id}");
        let ids = vec![persona_id.clone()];

        let mut conn = output_store::open_outputs_db(&user_id, &persona_id, &key_hex)
            .await
            .unwrap();
        for (run, status, chat) in [
            ("run-cut", "running", "chat-cut"),
            ("run-failed", "failed", "chat-failed"),
        ] {
            sqlx::query(
                "INSERT INTO focus_runs (id, focus_id, status, started_at, context_key)
                 VALUES (?, 'quiet-rabbit-chat', ?, ?, ?)",
            )
            .bind(run)
            .bind(status)
            .bind((chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339())
            .bind(chat)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for (chat, sender, content) in [
            ("chat-cut", "user", "the question that was cut off"),
            ("chat-cut", "assistant", ""),
            ("chat-failed", "user", "a question that failed"),
            (unnamed.as_str(), "user", "asked before the upgrade"),
            (unnamed.as_str(), "assistant", "answered"),
        ] {
            message_store::save_message(
                &user_id,
                &persona_id,
                &key_hex,
                chat,
                sender,
                content,
                None,
            )
            .await
            .unwrap();
        }
        let listed = || async {
            let mut keys: Vec<(String, Option<String>)> =
                chat_store::list_chats(&user_id, &persona_id, &key_hex)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|c| (c.context_key, c.title))
                    .collect();
            keys.sort();
            keys
        };
        assert!(listed().await.is_empty(), "unreachable before the repair");

        let summary = recover_interrupted_runs(&user_id, &key_hex, epoch, &ids).await;
        assert_eq!(summary.chats_filed, 2);
        let after = listed().await;
        assert_eq!(
            after,
            vec![
                (
                    "chat-cut".to_owned(),
                    Some("the question that was cut off".to_owned())
                ),
                (unnamed.clone(), Some("asked before the upgrade".to_owned())),
            ]
        );
        // A second sign-in makes no second row.
        let summary = recover_interrupted_runs(&user_id, &key_hex, epoch, &ids).await;
        assert_eq!(summary.chats_filed, 0);
        assert_eq!(listed().await, after);
        // The old chat, opened from History and continued, keeps its one row.
        assert!(chat_store::ensure_chat_and_bump_activity(
            &user_id,
            &persona_id,
            &key_hex,
            &unnamed,
            None,
            None
        )
        .await
        .unwrap());
    }

    /// items.id=1105: a login finishes the reply the app was closed in. The rule is
    /// tested in commands/crisis_reply_tests.rs; this is that the login runs it, also
    /// for a run that the same login then expires.
    #[tokio::test]
    async fn a_login_finishes_the_reply_the_app_was_closed_in() {
        use crate::commands::messages::GENERIC_FAILURE_MESSAGE;
        use crate::persistence::message_store;

        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let (user_id, key_hex, _) = first_login(&app).await;
        let mut seeded = Vec::new();
        // crisis.rs's own firing sentence, and an ordinary one. The first run is past
        // its retention, so this login also expires it.
        for (message, days) in [
            (
                "I'm going to kill myself tonight, I can't do this anymore.",
                60,
            ),
            ("Please draft a note to my neighbour.", 1),
        ] {
            let (persona_id, run_id) =
                seed_persona_with_stale_run(&_env.pool, &user_id, &key_hex, None).await;
            let mut conn = outputs_conn(&user_id, &persona_id, &key_hex).await;
            sqlx::query(
                "UPDATE focus_runs SET started_at = ?, context_key = 'chat-c' WHERE id = ?",
            )
            .bind((chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339())
            .bind(&run_id)
            .execute(&mut conn)
            .await
            .unwrap();
            for (sender, content, run) in [
                ("user", message, None),
                ("assistant", "", Some(run_id.as_str())),
            ] {
                message_store::save_message(
                    &user_id,
                    &persona_id,
                    &key_hex,
                    "chat-c",
                    sender,
                    content,
                    run,
                )
                .await
                .unwrap();
            }
            seeded.push((persona_id, run_id));
        }
        registry.clear().await;

        do_login(&app, "Alice", "password123").await.unwrap();
        wait_for_recovery(&user_id).await;

        let block = crate::conductor::crisis::resource_block();
        for ((persona_id, run_id), want, status) in [
            (
                &seeded[0],
                format!("{GENERIC_FAILURE_MESSAGE}\n\n{block}"),
                "cancelled",
            ),
            (&seeded[1], GENERIC_FAILURE_MESSAGE.to_owned(), "paused"),
        ] {
            let row = message_store::find_assistant_message_by_focus_run_id(
                &user_id, persona_id, &key_hex, run_id,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(row.content, want);
            assert!(row.is_error);
            assert_eq!(
                run_status(&user_id, persona_id, run_id, &key_hex).await,
                status
            );
        }
    }

    /// items.id=794: with a reply or Focus run alive, every persona's demote is
    /// deferred and the rows stay `running`; once the lease is gone the same
    /// call demotes them.
    #[tokio::test]
    async fn interrupted_run_recovery_defers_every_persona_while_a_reply_is_alive() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let (user_id, key_hex, epoch) = first_login(&app).await;
        let mut seeded = Vec::new();
        for _ in 0..3 {
            seeded.push(seed_persona_with_stale_run(&_env.pool, &user_id, &key_hex, None).await);
        }
        let ids: Vec<String> = seeded.iter().map(|(p, _)| p.clone()).collect();

        let reply =
            crate::auth::writer_gate::acquire(&user_id, crate::auth::writer_gate::Kind::Reply)
                .unwrap();
        let summary = recover_interrupted_runs(&user_id, &key_hex, epoch, &ids).await;
        assert_eq!(
            summary,
            RecoverySummary {
                personas_deferred: 3,
                ..Default::default()
            }
        );
        for (persona_id, run_id) in &seeded {
            assert_eq!(
                run_status(&user_id, persona_id, run_id, &key_hex).await,
                "running"
            );
        }

        drop(reply);
        let summary = recover_interrupted_runs(&user_id, &key_hex, epoch, &ids).await;
        assert_eq!(summary.personas_done, 3);
        assert_eq!(summary.personas_deferred, 0);
        assert_eq!(summary.runs_demoted, 3);
        for (persona_id, run_id) in &seeded {
            assert_eq!(
                run_status(&user_id, persona_id, run_id, &key_hex).await,
                "paused"
            );
        }
    }

    /// items.id=794, end to end through login: a reply that outlived its
    /// session (lease still held) keeps its stale-looking `running` row across
    /// a lock and a re-login; the next login after it ended demotes the row.
    #[tokio::test]
    async fn relogin_leaves_a_live_run_running_and_the_next_login_demotes_it() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let (user_id, key_hex, _) = first_login(&app).await;
        let (persona_id, run_id) =
            seed_persona_with_stale_run(&_env.pool, &user_id, &key_hex, None).await;

        let reply =
            crate::auth::writer_gate::acquire(&user_id, crate::auth::writer_gate::Kind::Reply)
                .unwrap();
        registry.clear().await;
        do_login(&app, "Alice", "password123").await.unwrap();
        wait_for_recovery(&user_id).await;
        assert_eq!(
            run_status(&user_id, &persona_id, &run_id, &key_hex).await,
            "running",
            "a live reply's run must not be demoted by a re-login"
        );

        drop(reply);
        registry.clear().await;
        do_login(&app, "Alice", "password123").await.unwrap();
        wait_for_recovery(&user_id).await;
        assert_eq!(
            run_status(&user_id, &persona_id, &run_id, &key_hex).await,
            "paused",
            "the next login with no live work demotes it"
        );
    }

    /// items.id=621: finish_login used to install the key before it wrote the
    /// session row, so a failed INSERT returned Err with the key resident.
    #[tokio::test]
    async fn a_failed_session_insert_leaves_no_key_resident() {
        let _env = setup().await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let group_key_registry = app.state::<GroupKeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await
        .unwrap();
        let user_id = registry.with_key(|k| k.user_id.clone()).await.unwrap();
        logout_core(
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
            app.state::<crate::provider_credentials::session::ConnectSessions>(),
        )
        .await
        .unwrap();

        // The INSERT now fails: no such table.
        sqlx::query("ALTER TABLE auth_sessions RENAME TO auth_sessions_gone")
            .execute(&*pool)
            .await
            .unwrap();

        let result = create_or_login(
            "Alice".to_owned(),
            "password123".to_owned(),
            registry.clone(),
            group_key_registry.clone(),
            pool.clone(),
        )
        .await;
        assert!(
            result.is_err(),
            "login must fail when the session row cannot be written"
        );
        assert!(
            !registry.is_occupied().await,
            "a failed login must not leave the key resident"
        );
        assert_eq!(
            epoch_guard::resident_epoch(&user_id),
            None,
            "nor a registered key epoch"
        );
    }

    // -- lockout (items.id=632) ---------------------------------------------

    /// An app with "Alice" created and signed out, on the shipped settings.
    async fn locking_app(env: &TestEnv) -> tauri::App<tauri::test::MockRuntime> {
        let app = mock_app_with_registry(env.pool.clone());
        do_login(&app, "Alice", "right-password").await.unwrap();
        app.state::<KeyRegistry>().clear().await;
        app
    }

    fn seconds_left(answer: Result<(), String>) -> u32 {
        let answer = answer.unwrap_err();
        answer
            .strip_prefix(LOGIN_ACCOUNT_LOCKED_PREFIX)
            .unwrap_or_else(|| panic!("not a locked answer: {answer}"))
            .parse()
            .unwrap()
    }

    async fn failure_rows(env: &TestEnv) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM auth_failures")
            .fetch_one(&env.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_known_and_an_unknown_name_are_counted_locked_and_costed_alike() {
        let env = setup().await;
        let app = locking_app(&env).await;
        for name in ["Alice", "Nobody"] {
            for attempt in 1..=7 {
                let before = DERIVE_CANDIDATE_CALLS.with(std::cell::Cell::get);
                let answer = do_login(&app, name, "wrong-password").await;
                let cost = DERIVE_CANDIDATE_CALLS.with(std::cell::Cell::get) - before;
                assert_eq!(cost, 1, "{name} attempt {attempt}");
                if attempt <= 5 {
                    assert_eq!(answer, Err("invalid credentials".to_owned()), "{name}");
                } else {
                    assert!((1..=300).contains(&seconds_left(answer)), "{name}");
                }
            }
        }
        // A refused attempt writes nothing.
        assert_eq!(failure_rows(&env).await, 10);
    }

    #[tokio::test]
    async fn a_locked_account_refuses_the_correct_password_until_the_lock_ends() {
        let env = setup().await;
        let app = locking_app(&env).await;
        for _ in 0..5 {
            do_login(&app, "Alice", "wrong-password").await.unwrap_err();
        }
        seconds_left(do_login(&app, "Alice", "right-password").await);
        assert!(!app.state::<KeyRegistry>().is_occupied().await);

        sqlx::query(
            "UPDATE auth_lockouts SET locked_at = '2020-01-01T00:00:00+00:00',
                 locked_until = '2020-01-01T00:05:00+00:00'",
        )
        .execute(&env.pool)
        .await
        .unwrap();
        do_login(&app, "Alice", "right-password").await.unwrap();
    }

    #[tokio::test]
    async fn a_successful_sign_in_resets_the_count() {
        let env = setup().await;
        let app = locking_app(&env).await;
        for _ in 0..2 {
            for _ in 0..4 {
                assert_eq!(
                    do_login(&app, "Alice", "wrong-password").await,
                    Err("invalid credentials".to_owned())
                );
            }
            do_login(&app, "Alice", "right-password").await.unwrap();
            app.state::<KeyRegistry>().clear().await;
        }
    }

    #[tokio::test]
    async fn parallel_attempts_cannot_pass_the_check_together() {
        let env = setup().await;
        let app = locking_app(&env).await;
        let answers =
            futures_util::future::join_all((0..12).map(|_| do_login(&app, "Alice", "wrong"))).await;
        let checked = answers
            .iter()
            .filter(|a| **a == Err("invalid credentials".to_owned()))
            .count();
        assert_eq!(checked, 5, "{answers:?}");
        assert_eq!(failure_rows(&env).await, 5);
    }

    /// shared.db is readable from disk: a password typed into the name field
    /// must not be in it.
    #[tokio::test]
    async fn a_name_with_no_account_is_never_stored_as_typed() {
        let env = setup().await;
        let app = locking_app(&env).await;
        const TYPED: &str = "canary-typed-into-the-name-box";
        for _ in 0..6 {
            do_login(&app, TYPED, "wrong-password").await.unwrap_err();
        }
        let keys: Vec<String> = sqlx::query_scalar(
            "SELECT display_name FROM auth_failures
             UNION SELECT display_name FROM auth_lockouts",
        )
        .fetch_all(&env.pool)
        .await
        .unwrap();
        assert_eq!(keys.len(), 1, "one key for one name: {keys:?}");
        assert!(keys[0].starts_with("u:") && keys[0].len() == 66, "{keys:?}");

        let db = crate::providers::utils::db_path_shared();
        for suffix in ["", "-wal"] {
            let bytes = std::fs::read(format!("{}{suffix}", db.display())).unwrap_or_default();
            assert!(
                !bytes.windows(TYPED.len()).any(|w| w == TYPED.as_bytes()),
                "shared.db{suffix}"
            );
        }
    }
}
