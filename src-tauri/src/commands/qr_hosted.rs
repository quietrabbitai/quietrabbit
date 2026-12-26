// src-tauri/src/commands/qr_hosted.rs
//
// Group 9 — Tier 1.5 (qr_hosted) configuration.
// Commands: get_qr_hosted_config, set_qr_hosted_provider.
//
// Wired (items.id=185, 2026-08-02) against persistence::integration_keys_store
// and auth::registry::KeyRegistry, per Architecture/AUTH_MULTIUSER_ARCHITECTURE.md
// Section 4.2: "every encrypted-store open() call reads key_hex from this
// registry instead of taking it as a bare caller-supplied parameter." This
// item is a deliberate narrow first slice of that contract (qr_hosted.rs
// only, renamed from tier2.rs by items.id=528 Phase 2) --
// every other store in this codebase still takes key_hex as a bare parameter,
// confirmed unchanged this session; that is a separate, larger, later
// migration, not part of this item.
//
// SCOPE, deliberate: both commands operate on user-global keys only
// (integration_keys_store::get_active_key/upsert_key called with
// persona_id=None) -- neither command signature carries a persona_id
// parameter today (the stub this replaces did not have one, and no
// frontend caller exists yet to have specified one). Persona-scoped Tier 1.5
// (qr_hosted) keys are supported by the underlying schema and store (keys_001.sql's
// persona_id column, integration_keys_store::get_active_key's persona_id
// parameter) but adding that to the IPC surface is a frontend-contract
// decision outside this item's scope -- flagged in this session's handoff.
//
// key_type is hardcoded to "qr_hosted" in both commands (renamed from
// "tier2" by keys_002.sql, items.id=528 Phase 2) -- this module's only
// concern is Tier 1.5 (qr_hosted) provider configuration (hosted providers are
// rows in the providers table, items.id=708); cloud_frontier and
// future non-AI integrations use the same table via a different key_type,
// through their own future command modules.
//
// api_key/credential must NEVER be returned to the frontend (write-only per
// this module's own original spec comment) -- QrHostedConfig below carries no
// credential field; get_qr_hosted_config only reports whether a key is
// configured and which provider is active, never the key value itself.
//
// KEY CONSUMER (items.id=709): the generic hosted client's executor-side
// resolver (conductor/executor.rs) reads the key saved here with
// integration_keys_store::get_active_key at call time. The old environment
// variable bridge in the retired per-provider adapters is gone; a key saved
// by set_qr_hosted_provider below is the only key a hosted call uses.

use tauri::State;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::persistence::integration_keys_store::{self, QR_HOSTED_KEY_TYPE};
use crate::persistence::provider_store;
use crate::persistence::user_provider_preference_store::{
    self, NewUserProviderPreference, UserPreference, UserProviderPreference,
};

// ---------------------------------------------------------------------------
// IPC types
// ---------------------------------------------------------------------------

/// Non-secret Tier 1.5 (qr_hosted) configuration state -- never carries the credential
/// itself. `configured` is true iff an active user-global qr_hosted key exists
/// for `provider`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct QrHostedConfig {
    pub provider: String,
    pub configured: bool,
    pub expires_at: Option<String>,
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Report configuration state for a Tier 1.5 (qr_hosted) provider. Returns
/// configured=false (not an error) when no key is set yet -- an
/// unconfigured provider is a normal, expected state, not a failure.
#[tauri::command]
#[specta::specta]
pub async fn get_qr_hosted_config(
    provider: String,
    key_registry: State<'_, KeyRegistry>,
) -> Result<QrHostedConfig, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let session = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    let (user_id, key_hex_str) = session;

    let existing = integration_keys_store::get_active_key(
        &user_id,
        &key_hex_str,
        &provider,
        QR_HOSTED_KEY_TYPE,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(match existing {
        Some(key) => QrHostedConfig {
            provider: key.provider,
            configured: true,
            expires_at: key.expires_at,
        },
        None => QrHostedConfig {
            provider,
            configured: false,
            expires_at: None,
        },
    })
}

/// Set (or replace) the credential for a Tier 1.5 (qr_hosted) provider, user-global scope.
#[tauri::command]
#[specta::specta]
pub async fn set_qr_hosted_provider(
    provider: String,
    api_key: String,
    key_registry: State<'_, KeyRegistry>,
) -> Result<(), String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let session = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    let (user_id, key_hex_str) = session;

    integration_keys_store::upsert_key(
        &user_id,
        &key_hex_str,
        &provider,
        QR_HOSTED_KEY_TYPE,
        &api_key,
        None,
        Some("api_key"),
        None,
    )
    .await
    .map_err(|e| e.to_string())
}

/// Set (or clear, with `provider: None`) the current user's Tier 1.5 (qr_hosted)
/// provider preference -- distinct from set_qr_hosted_provider above, which stores a
/// credential. This is the "which provider should QR actually use" choice.
///
/// items.id=432: lifecycle.rs resolves an account-wide user_provider_preference
/// row via find_preferred_provider()/resolve_preference() (items.id=428/432)
/// instead of the legacy users.tier2_provider_preference column (dropped by
/// items.id=433 -- this command wrote it as a dual-write in the interim, now
/// removed along with the column). Selecting a provider marks its
/// account-wide row Preferred and downgrades any OTHER qr_hosted candidate's
/// account-wide row that was previously Preferred to Allowed, preserving
/// find_preferred_provider()'s "at most one Preferred" assumption. Clearing
/// (`provider: None`) downgrades any currently-Preferred candidate the same
/// way, without picking a new one.
#[tauri::command]
#[specta::specta]
pub async fn set_qr_hosted_provider_preference(
    provider: Option<String>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex_str) = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    // The preference rows live in the user's encrypted integration_keys.db
    // (items.id=661, decisions.id=862); the provider catalog is shared.db.
    let mut conn = crate::persistence::provider_spend_store::open(&user_id, &key_hex_str)
        .await
        .map_err(|e| e.to_string())?;

    let candidates = provider_store::list_providers_by_type(&pool, "cloud_inference_api")
        .await
        .map_err(|e| e.to_string())?;

    if let Some(p) = &provider {
        if !candidates.iter().any(|c| c.id == *p) {
            let valid = candidates
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "invalid Tier 1.5 provider: {p}. Valid: {valid}, or null to clear"
            ));
        }
    }

    // items.id=756 C1: the whole change is one transaction, so a failure part way
    // (a demotion written, the new choice not) leaves the old choice in place.
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut conn)
        .await
        .map_err(|e| e.to_string())?;
    let changed = set_account_choice(&mut conn, &user_id, &candidates, provider.as_deref()).await;
    let ended = match &changed {
        Ok(()) => sqlx::query("COMMIT").execute(&mut conn).await,
        Err(_) => sqlx::query("ROLLBACK").execute(&mut conn).await,
    };
    changed?;
    ended.map(drop).map_err(|e| e.to_string())
}

/// The account-wide choice among `candidates`: `provider` Preferred (the store
/// demotes any other Preferred row at the account scope with it), and with
/// `None` every Preferred candidate Allowed. Runs inside the caller's
/// transaction.
async fn set_account_choice(
    conn: &mut sqlx::SqliteConnection,
    user_id: &str,
    candidates: &[crate::persistence::provider_store::Provider],
    provider: Option<&str>,
) -> Result<(), String> {
    for candidate in candidates {
        let existing = user_provider_preference_store::get_preference_at_scope(
            &mut *conn,
            user_id,
            None,
            None,
            &candidate.id,
        )
        .await
        .map_err(|e| e.to_string())?;

        let is_selected = provider == Some(candidate.id.as_str());
        let was_preferred = existing
            .as_ref()
            .map(|e| e.user_preference == UserPreference::Preferred)
            .unwrap_or(false);

        let new_preference = if is_selected {
            UserPreference::Preferred
        } else if was_preferred {
            UserPreference::Allowed
        } else {
            // Not the selected candidate and never Preferred -- nothing to
            // change (avoids creating a fresh 'allowed' row for every
            // untouched candidate on every call).
            continue;
        };

        let login_available = existing
            .as_ref()
            .map(|e| e.login_available)
            .unwrap_or(false);
        let local_model_version = existing
            .as_ref()
            .and_then(|e| e.local_model_version.clone());
        let subscription_status = existing.as_ref().and_then(|e| e.subscription_status);
        // items.id=708: upsert_preference overwrites these, so carry the
        // existing plan and model selection through unchanged.
        let plan_key = existing.as_ref().and_then(|e| e.plan_key.clone());
        let model_id = existing.as_ref().and_then(|e| e.model_id.clone());

        user_provider_preference_store::upsert_preference(
            &mut *conn,
            NewUserProviderPreference {
                user_id,
                persona_id: None,
                focus_id: None,
                provider_id: &candidate.id,
                login_available,
                user_preference: new_preference,
                local_model_version: local_model_version.as_deref(),
                subscription_status,
                plan_key: plan_key.as_deref(),
                model_id: model_id.as_deref(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    }

    Ok(())
}

/// List every provider preference row for the current user, across every
/// scope (account-wide, Persona-wide, Focus-specific) -- for a future
/// settings-surface listing. items.id=254 Part 1.
#[tauri::command]
#[specta::specta]
pub async fn get_qr_hosted_provider_preferences(
    key_registry: State<'_, KeyRegistry>,
) -> Result<Vec<UserProviderPreference>, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex_str) = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    let mut conn = crate::persistence::provider_spend_store::open(&user_id, &key_hex_str)
        .await
        .map_err(|e| e.to_string())?;

    user_provider_preference_store::list_preferences_for_user(&mut conn, &user_id)
        .await
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{mock_app_with_registry, populate_registry, ENV_MUTEX};
    use tauri::Manager;

    struct TestEnv {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    /// Sets up a tempdir QR_DATA_ROOT and a real, migrated
    /// integration_keys.db for `user_id` under `master_key` -- mirrors
    /// commands/auth.rs's own test setup() pattern (bootstrap via the
    /// real migration path, not a hand-built schema), so this test
    /// exercises the actual production code path end to end: real
    /// SQLCipher file, real KeyRegistry, real store queries.
    fn dummy_pool() -> sqlx::SqlitePool {
        sqlx::SqlitePool::connect_lazy_with(
            sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"),
        )
    }

    async fn setup(user_id: &str, master_key: &[u8; crate::auth::kdf::MASTER_KEY_LEN]) -> TestEnv {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();

        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        crate::persistence::migrations::migrate_keys_db(user_id, &key_hex(master_key))
            .await
            .expect("integration_keys.db migration must succeed in test setup");

        TestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
        }
    }

    #[tokio::test]
    async fn get_qr_hosted_config_reports_unconfigured_when_no_key_set() {
        let master_key = [0x11u8; crate::auth::kdf::MASTER_KEY_LEN];
        let _env = setup("user-a", &master_key).await;
        let app = mock_app_with_registry(dummy_pool());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, "user-a", master_key).await;

        let config = get_qr_hosted_config("fixture-host".to_owned(), registry.clone())
            .await
            .expect("get_qr_hosted_config must succeed when logged in");

        assert!(!config.configured);
        assert_eq!(config.provider, "fixture-host");
        assert_eq!(config.expires_at, None);
    }

    #[tokio::test]
    async fn set_then_get_round_trips_and_never_exposes_the_key() {
        let master_key = [0x22u8; crate::auth::kdf::MASTER_KEY_LEN];
        let _env = setup("user-b", &master_key).await;
        let app = mock_app_with_registry(dummy_pool());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, "user-b", master_key).await;

        set_qr_hosted_provider(
            "fixture-host".to_owned(),
            "fixture_secret_value".to_owned(),
            registry.clone(),
        )
        .await
        .expect("set_qr_hosted_provider must succeed when logged in");

        let config = get_qr_hosted_config("fixture-host".to_owned(), registry.clone())
            .await
            .expect("get_qr_hosted_config must succeed after set_qr_hosted_provider");

        assert!(config.configured);
        assert_eq!(config.provider, "fixture-host");
        // QrHostedConfig has no field capable of carrying the credential --
        // a structural guarantee checked at compile time by the struct
        // definition itself, not something this test could violate even
        // if it tried. Asserted here as documentation of that intent.
    }

    #[tokio::test]
    async fn set_qr_hosted_provider_fails_cleanly_when_not_logged_in() {
        let app = tauri::test::mock_app();
        app.manage(KeyRegistry::default());
        let registry = app.state::<KeyRegistry>();

        let result =
            set_qr_hosted_provider("fixture-host".to_owned(), "some-key".to_owned(), registry)
                .await;
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // set_qr_hosted_provider_preference tests
    //
    // This command touches shared.db (via auth::user_store), not
    // integration_keys.db -- the TestEnv/setup() above (which migrates the
    // SQLCipher keys db) doesn't apply here. This is a separate fixture that
    // mirrors auth/user_store.rs's own setup(): migrate_shared_db() + a real
    // user row via create_user(), combined with this file's existing
    // mock_app_with_registry()/populate_registry() for the KeyRegistry half.
    // -----------------------------------------------------------------------

    struct SharedDbTestEnv {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
        pool: sqlx::SqlitePool,
    }

    impl Drop for SharedDbTestEnv {
        fn drop(&mut self) {
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn setup_shared_db(user_id: &str) -> SharedDbTestEnv {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();

        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");

        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .expect("shared.db pool must connect");

        crate::auth::user_store::create_user(
            &pool,
            user_id,
            "Alice",
            "admin",
            true,
            b"salt1234",
            1024,
            1,
            1,
            &[0u8; 32],
        )
        .await
        .expect("create_user must succeed in test setup");

        SharedDbTestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
            pool,
        }
    }

    /// items.id=432/433: set_qr_hosted_provider_preference must write an
    /// account-wide Preferred row in user_provider_preference -- the table
    /// lifecycle.rs::find_preferred_provider() actually reads. Switching
    /// the choice must downgrade the previously-Preferred candidate to
    /// Allowed rather than leaving two candidates both Preferred (which
    /// would make find_preferred_provider() return an ambiguous None).
    #[tokio::test]
    async fn set_qr_hosted_provider_preference_downgrades_other_candidate() {
        let master_key = [0x66u8; crate::auth::kdf::MASTER_KEY_LEN];
        let _env = setup_shared_db("user-f").await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, "user-f", master_key).await;
        let pool = app.state::<sqlx::SqlitePool>();

        // Two seeded hosted providers, chosen by field so this test names no
        // provider (decisions.id=872).
        let hosted: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM providers WHERE provider_type = 'cloud_inference_api' \
             ORDER BY id LIMIT 2",
        )
        .fetch_all(&*pool)
        .await
        .unwrap();
        let first = hosted[0].0.clone();
        let second = hosted[1].0.clone();

        set_qr_hosted_provider_preference(Some(first.clone()), registry.clone(), pool.clone())
            .await
            .expect("set_qr_hosted_provider_preference must succeed when logged in");

        let mut conn =
            crate::persistence::provider_spend_store::open("user-f", &key_hex(&master_key))
                .await
                .unwrap();
        let first_pref = user_provider_preference_store::get_preference_at_scope(
            &mut conn, "user-f", None, None, &first,
        )
        .await
        .unwrap()
        .expect("an account-wide row must exist after selecting a provider");
        assert_eq!(first_pref.user_preference, UserPreference::Preferred);

        // Switch to the second -- the first row must be downgraded to
        // Allowed, not left Preferred (which would make
        // find_preferred_provider return an ambiguous None instead of the
        // second provider).
        set_qr_hosted_provider_preference(Some(second.clone()), registry.clone(), pool.clone())
            .await
            .expect("switching provider must succeed");

        let first_after = user_provider_preference_store::get_preference_at_scope(
            &mut conn, "user-f", None, None, &first,
        )
        .await
        .unwrap()
        .expect("the first row must still exist, just downgraded");
        assert_eq!(first_after.user_preference, UserPreference::Allowed);

        let second_after = user_provider_preference_store::get_preference_at_scope(
            &mut conn, "user-f", None, None, &second,
        )
        .await
        .unwrap()
        .expect("an account-wide row must exist after selecting the second provider");
        assert_eq!(second_after.user_preference, UserPreference::Preferred);

        let preferred = user_provider_preference_store::find_preferred_provider(
            &mut conn,
            "user-f",
            None,
            None,
            &[first.clone(), second.clone()],
        )
        .await
        .unwrap();
        assert_eq!(preferred, Some(second));
    }

    /// items.id=756 C1: a switch that fails part way changes nothing. The loop
    /// demotes the old choice first and then writes the new one; a failure in the
    /// second write used to leave no provider Preferred at all.
    #[tokio::test]
    async fn a_switch_that_fails_part_way_keeps_the_old_choice() {
        let master_key = [0x67u8; crate::auth::kdf::MASTER_KEY_LEN];
        let _env = setup_shared_db("user-g").await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, "user-g", master_key).await;
        let pool = app.state::<sqlx::SqlitePool>();

        // In the command's own loop order, so the old choice is met first.
        let candidates = provider_store::list_providers_by_type(&pool, "cloud_inference_api")
            .await
            .unwrap();
        let (old, new) = (candidates[0].id.clone(), candidates[1].id.clone());
        set_qr_hosted_provider_preference(Some(old.clone()), registry.clone(), pool.clone())
            .await
            .unwrap();

        let mut conn =
            crate::persistence::provider_spend_store::open("user-g", &key_hex(&master_key))
                .await
                .unwrap();
        sqlx::query(&format!(
            "CREATE TRIGGER fail_new BEFORE INSERT ON user_provider_preference
             WHEN NEW.provider_id = '{new}'
             BEGIN SELECT RAISE(ABORT, 'simulated'); END"
        ))
        .execute(&mut conn)
        .await
        .unwrap();
        assert!(set_qr_hosted_provider_preference(
            Some(new.clone()),
            registry.clone(),
            pool.clone()
        )
        .await
        .is_err());
        let old_after = user_provider_preference_store::get_preference_at_scope(
            &mut conn, "user-g", None, None, &old,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            old_after.user_preference,
            UserPreference::Preferred,
            "the old choice stays when the new one could not be written"
        );
        sqlx::query("DROP TRIGGER fail_new")
            .execute(&mut conn)
            .await
            .unwrap();
        set_qr_hosted_provider_preference(Some(new.clone()), registry.clone(), pool.clone())
            .await
            .expect("the same switch works once nothing stops it");
    }

    #[tokio::test]
    async fn set_qr_hosted_provider_preference_rejects_unknown_provider() {
        let master_key = [0x44u8; crate::auth::kdf::MASTER_KEY_LEN];
        let _env = setup_shared_db("user-d").await;
        let app = mock_app_with_registry(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, "user-d", master_key).await;
        let pool = app.state::<sqlx::SqlitePool>();

        let result =
            set_qr_hosted_provider_preference(Some("not-a-provider".to_owned()), registry, pool)
                .await;
        let err = result.expect_err("an unknown id is not a valid Tier 1.5 provider");
        assert!(err.contains("invalid Tier 1.5 provider"), "got: {err}");
    }

    #[tokio::test]
    async fn set_qr_hosted_provider_preference_fails_cleanly_when_not_logged_in() {
        let app = tauri::test::mock_app();
        app.manage(KeyRegistry::default());
        app.manage(dummy_pool());
        let registry = app.state::<KeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();

        let result =
            set_qr_hosted_provider_preference(Some("fixture-host".to_owned()), registry, pool)
                .await;
        assert!(result.is_err());
    }
}
