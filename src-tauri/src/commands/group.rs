// src-tauri/src/commands/group.rs
//
// Group 15 — Group folder sync (items.id=287, group.db 266e).
// Commands: set_group_sync_folder, get_group_sync_folder.
//
// Backend-only -- no frontend UI exists yet to call these (there is no
// group.db IPC layer anywhere yet at all; see group_store.rs's and
// document_fork_store.rs's own #[allow(dead_code)] history). Matches the
// codebase's established pattern of shipping commands ahead of frontend.
//
// Both commands need the unlocked session (items.id=661, decisions.id=862):
// group_sync_settings lives in the user's encrypted integration_keys.db, not
// shared.db, because the folder path is a user-chosen location that must not
// be readable without the password. They are not gated on the GROUP key being
// unlocked, only on the account being unlocked.
//
// Group 16 — Group membership (items.id=288, group.db 266f).
// Commands: remove_group_member, rekey_group.
//
// Ships ahead of frontend too, same precedent as Group 15 above -- but for
// a sharper reason than "that's what we did last time": document CRUD
// (283-286) stayed library-only because it had an internal hook (a future
// save event) to eventually attach to; folder-path config (287) broke that
// because it's inherently user-initiated, no internal hook exists. Member
// removal is the same shape as 287's case, not 283-286's -- nothing else in
// this system would ever call remove_member on its own; someone must always
// explicitly trigger it. A library-only version here would be exactly as
// dead as pre-287 group_store CRUD was.
//
// Group 17 — Group creation (items.id=291).
// Commands: create_group.
//
// Same user-initiated shape as Group 16 -- someone must always explicitly
// create a group, so this ships as a real command ahead of frontend rather
// than staying library-only like send_invitation.

use serde::Serialize;
use specta::Type;
use tauri::State;

use crate::auth::group_creation;
use crate::auth::group_member_view;
use crate::auth::group_membership::{self, DepartureReason};
use crate::auth::registry::{key_hex, GroupKeyRegistry, KeyRegistry};
use crate::group_sync::settings_store;
use crate::persistence::group_fact_sources_store;
use crate::persistence::group_key_store;
use crate::persistence::persona_store;

#[derive(Debug, Serialize, Type)]
pub struct GroupSyncSettingsInfo {
    pub folder_path: String,
    pub last_synced_at: Option<String>,
    pub last_error: Option<String>,
    pub updated_at: String,
}

/// Configure (or reconfigure) this install's folder-sync destination for a
/// (persona_id, group_id) pair. Upsert -- see
/// group_sync::settings_store::set_group_sync_folder's own doc comment.
#[tauri::command]
#[specta::specta]
pub async fn set_group_sync_folder(
    persona_id: String,
    group_id: String,
    folder_path: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex_str) =
        crate::commands::persona::session_user_and_key(&key_registry).await?;
    let ctx = settings_store::GroupSyncCtx {
        user_id: &user_id,
        data_key_hex: &key_hex_str,
    };
    settings_store::set_group_sync_folder(&ctx, &persona_id, &group_id, &folder_path)
        .await
        .map_err(|e| e.to_string())
}

/// Fetch this install's folder-sync settings for a (persona_id, group_id)
/// pair. Returns Ok(None) if sync has never been configured for this pair
/// -- not an error, matching get_focus_settings-style "None is a valid
/// state" shape for a settings row that may genuinely not exist yet.
#[tauri::command]
#[specta::specta]
pub async fn get_group_sync_folder(
    persona_id: String,
    group_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<Option<GroupSyncSettingsInfo>, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex_str) =
        crate::commands::persona::session_user_and_key(&key_registry).await?;
    let ctx = settings_store::GroupSyncCtx {
        user_id: &user_id,
        data_key_hex: &key_hex_str,
    };
    let settings = settings_store::get_group_sync_settings(&ctx, &persona_id, &group_id)
        .await
        .map_err(|e| e.to_string())?;

    Ok(settings.map(|s| GroupSyncSettingsInfo {
        folder_path: s.folder_path,
        last_synced_at: s.last_synced_at,
        last_error: s.last_error,
        updated_at: s.updated_at,
    }))
}

/// Remove a member from a group (or record their own departure): rotates
/// the group's symmetric key and queues redistribution to remaining
/// members via the same asymmetric-keypair envelope mechanism item 284's
/// invitation flow uses (items.id=288, group.db 266f). Does not itself
/// rekey any local group.db file -- see auth::group_membership's own module
/// header (TWO HALVES) for why that happens separately, per remaining
/// member, via the periodic poll loop in main.rs.
///
/// `reason` is "left" or "removed" -- any other value is rejected with a
/// string error before reaching group_membership::remove_member.
///
/// Who may call this (items.id=659, decisions.id=921): "left" only for the
/// acting Persona's own departure, "removed" only when the acting Persona is
/// the group's admin as its own group.db has it pinned. `acting_persona_id`
/// must belong to the logged-in account.
#[tauri::command]
#[specta::specta]
#[allow(clippy::too_many_arguments)] // the IPC arguments plus the managed state
pub async fn remove_group_member(
    group_id: String,
    acting_persona_id: String,
    departing_persona_id: String,
    reason: String,
    sender_label: String,
    group_key_registry: State<'_, GroupKeyRegistry>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &acting_persona_id)
        .await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let reason: DepartureReason = reason
        .parse()
        .map_err(|e: group_membership::GroupMembershipError| e.to_string())?;
    let group_key = group_key_registry
        .with_key(&acting_persona_id, &group_id, |k| {
            zeroize::Zeroizing::new(k.group_key)
        })
        .await
        .ok_or_else(|| "this Persona has no unlocked key for that group".to_owned())?;
    group_membership::authorize_departure(
        &acting_persona_id,
        &departing_persona_id,
        reason,
        &group_id,
        &group_key,
    )
    .await
    .map_err(|e| e.to_string())?;
    group_membership::remove_member(
        &pool,
        &group_id,
        &acting_persona_id,
        &departing_persona_id,
        reason,
        &sender_label,
        &group_key_registry,
        &key_registry,
    )
    .await
    .map_err(|e| e.to_string())
}

/// Give every remaining member of a group a new key without removing anyone
/// (items.id=1071): brings up a member that missed a key change. Admin only,
/// as the acting Persona's own group.db has it pinned. `acting_persona_id`
/// must belong to the logged-in account. Each member takes the key on its next
/// poll. No screen calls it yet (items.id=407).
#[tauri::command]
#[specta::specta]
pub async fn rekey_group(
    group_id: String,
    acting_persona_id: String,
    sender_label: String,
    group_key_registry: State<'_, GroupKeyRegistry>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &acting_persona_id)
        .await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    group_membership::rekey_group(
        &pool,
        &group_id,
        &acting_persona_id,
        &sender_label,
        &group_key_registry,
        &key_registry,
    )
    .await
    .map_err(|e| e.to_string())
}

/// The members of one group, for the acting Persona's own view (items.id=659
/// step 8). Public-key fingerprints and flags only: see auth::group_member_view
/// for what it never returns (a Persona id, an invitation id, key material).
/// `acting_persona_id` must belong to the logged-in account and have the group's
/// key unlocked.
#[tauri::command]
#[specta::specta]
pub async fn list_group_members(
    group_id: String,
    acting_persona_id: String,
    group_key_registry: State<'_, GroupKeyRegistry>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<group_member_view::GroupMemberInfo>, String> {
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &acting_persona_id)
        .await?;
    let key_hex = group_view_key_hex(&group_key_registry, &acting_persona_id, &group_id).await?;
    let (user_id, data_key_hex) =
        crate::commands::persona::session_user_and_key(&key_registry).await?;
    let labels: std::collections::HashMap<String, String> =
        persona_store::list_personas_for_user(&pool, &user_id, &data_key_hex)
            .await
            .map_err(|e| {
                log::warn!("list_group_members: persona names not read: {e}");
                group_member_view::MemberViewError::Unreadable.to_string()
            })?
            .into_iter()
            .map(|p| (p.id, p.display_name))
            .collect();
    let mut conn = group_member_view::open(&acting_persona_id, &group_id, &key_hex)
        .await
        .map_err(|e| e.to_string())?;
    group_member_view::list(&mut conn, &group_id, &labels)
        .await
        .map_err(|e| e.to_string())
}

/// Record that the acting Persona compared a member's fingerprint with the key
/// this install pins for them (items.id=659 step 8, decisions.id=919). The
/// fingerprint must match the member's CURRENT key: a mismatch writes nothing.
/// Each person's own act, held only in their own group.db, and never synced.
#[tauri::command]
#[specta::specta]
pub async fn set_group_member_verified(
    group_id: String,
    acting_persona_id: String,
    member_id: String,
    fingerprint: String,
    group_key_registry: State<'_, GroupKeyRegistry>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &acting_persona_id)
        .await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex = group_view_key_hex(&group_key_registry, &acting_persona_id, &group_id).await?;
    let mut conn = group_member_view::open(&acting_persona_id, &group_id, &key_hex)
        .await
        .map_err(|e| e.to_string())?;
    group_member_view::set_verified(
        &mut conn,
        &group_id,
        &acting_persona_id,
        &member_id,
        &fingerprint,
    )
    .await
    .map_err(|e| e.to_string())
}

/// The group key as hex for one Persona's group, or the same refusal as a group
/// the Persona does not have.
async fn group_view_key_hex(
    registry: &GroupKeyRegistry,
    persona_id: &str,
    group_id: &str,
) -> Result<zeroize::Zeroizing<String>, String> {
    registry
        .with_key(persona_id, group_id, |k| key_hex(&k.group_key))
        .await
        .ok_or_else(|| group_member_view::MemberViewError::GroupUnavailable.to_string())
}

/// Create a new group: generates its symmetric key and id, materializes the
/// creator's own local group.db, and establishes the creator's own
/// membership state (items.id=291). See auth::group_creation's own module
/// header for the full design, including how the creator's own membership
/// is made visible to group_membership::remaining_members.
///
/// The caller must currently be logged in as `creator_persona_id`'s owning
/// account -- returns an error otherwise, rather than silently failing
/// later when personal.db can't be opened.
#[tauri::command]
#[specta::specta]
pub async fn create_group(
    creator_persona_id: String,
    group_display_name: String,
    creator_label: String,
    group_key_registry: State<'_, GroupKeyRegistry>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<String, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    group_creation::create_group(
        &pool,
        &creator_persona_id,
        &group_display_name,
        &creator_label,
        &group_key_registry,
        &key_registry,
    )
    .await
    .map_err(|e| e.to_string())
}

// Group 18 -- Group facts opt-in (items.id=296, group.db 266h;
// GROUP_DB_DESIGN_20260802.md Section 3.2/3.3).
//
// Backend-only -- no frontend UI exists yet to call these (manual-entry UI
// and the promotion-from-personal-fact flow are separate, still-open work,
// out of scope for this item). Same "ships ahead of frontend" precedent as
// Groups 15-17 above: opting into a group's facts is inherently
// user-initiated, no internal hook to eventually attach to.
//
// user_id is deliberately NOT a command parameter -- derived from
// key_registry instead (same convention get_qr_hosted_config/
// set_qr_hosted_provider_preference already use), so it can't be spoofed by
// whatever the frontend happens to pass.

/// Opt (or opt back out) `persona_id`'s context assembly into checking
/// `group_id`'s facts. One-time-per-persona decision (Section 3.2) -- not
/// re-evaluated per Focus run; conductor::lifecycle::build_personal_track()
/// reads this table once per run and separately checks whether the group's
/// key is currently resident (auth::registry::GroupKeyRegistry) before
/// actually loading anything.
#[tauri::command]
#[specta::specta]
pub async fn set_group_fact_source_opt_in(
    persona_id: String,
    group_id: String,
    opted_in: bool,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex_str) = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    if opted_in {
        group_fact_sources_store::opt_in_to_group_facts(
            &user_id,
            &persona_id,
            &key_hex_str,
            &group_id,
        )
        .await
        .map_err(|e| e.to_string())
    } else {
        group_fact_sources_store::opt_out_of_group_facts(
            &user_id,
            &persona_id,
            &key_hex_str,
            &group_id,
        )
        .await
        .map_err(|e| e.to_string())
    }
}

/// Every group_id `persona_id` is currently opted into.
#[tauri::command]
#[specta::specta]
pub async fn get_group_fact_sources(
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<Vec<String>, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex_str) = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    group_fact_sources_store::list_group_fact_sources(&user_id, &persona_id, &key_hex_str)
        .await
        .map_err(|e| e.to_string())
}

/// Group 23 -- History screen's Group row (items.id=404). Every group_id
/// `persona_id` currently holds a durable key for -- actual group
/// membership, distinct from get_group_fact_sources' opt-in-to-facts
/// subset above (a persona can be a group member without having opted
/// that group's facts into its own context assembly). Frontend-facing
/// existence/count check only: deliberately strips group_key_hex (key
/// material) and created_at, returning bare ids -- see GroupKeyRow's own
/// fields. No group-metadata table exists anywhere to resolve these ids
/// to a real display name -- that's items.id=407's scope, not this one's.
#[tauri::command]
#[specta::specta]
pub async fn list_persona_group_ids(
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<Vec<String>, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex_str) = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    group_key_store::list_group_keys(&user_id, &persona_id, &key_hex_str)
        .await
        .map(|rows| rows.into_iter().map(|row| row.group_id).collect())
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// items.id=638: commands check Persona ownership, so the fixture Persona
    /// is a canonical UUID that "user-1" belongs to.
    const PERSONA_1: &str = "8b2d4f6a-1c3e-4a5b-9d7f-2e4c6a8b0d1f";
    use super::*;
    use crate::test_support::{mock_app_with_registry, populate_registry, ENV_MUTEX};
    use tauri::Manager;

    struct TestEnv {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
        pool: sqlx::SqlitePool,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn setup() -> TestEnv {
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
        crate::test_support::grant_persona(&pool, "user-1", PERSONA_1).await;

        TestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
            pool,
        }
    }

    fn mock_app(pool: sqlx::SqlitePool) -> tauri::App<tauri::test::MockRuntime> {
        mock_app_with_registry(pool)
    }

    #[tokio::test]
    async fn get_group_sync_folder_is_none_before_any_configuration() {
        let _env = setup().await;
        let app = mock_app(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(
            &registry,
            "user-1",
            [0x11u8; crate::auth::kdf::MASTER_KEY_LEN],
        )
        .await;
        let result = get_group_sync_folder(
            PERSONA_1.to_owned(),
            "group-1".to_owned(),
            registry,
            app.state(),
        )
        .await
        .expect("get_group_sync_folder must succeed");
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn set_then_get_round_trips_through_the_command_layer() {
        let _env = setup().await;
        let app = mock_app(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(
            &registry,
            "user-1",
            [0x11u8; crate::auth::kdf::MASTER_KEY_LEN],
        )
        .await;
        set_group_sync_folder(
            PERSONA_1.to_owned(),
            "group-1".to_owned(),
            "/mnt/nas/family".to_owned(),
            registry.clone(),
            app.state(),
        )
        .await
        .expect("set_group_sync_folder must succeed");

        let info = get_group_sync_folder(
            PERSONA_1.to_owned(),
            "group-1".to_owned(),
            registry,
            app.state(),
        )
        .await
        .expect("get_group_sync_folder must succeed")
        .expect("settings must exist after set_group_sync_folder");
        assert_eq!(info.folder_path, "/mnt/nas/family");
        assert!(info.last_synced_at.is_none());
        assert!(info.last_error.is_none());
    }

    #[tokio::test]
    async fn set_group_sync_folder_rejects_empty_path_with_a_string_error() {
        let _env = setup().await;
        let app = mock_app(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(
            &registry,
            "user-1",
            [0x11u8; crate::auth::kdf::MASTER_KEY_LEN],
        )
        .await;
        let result = set_group_sync_folder(
            PERSONA_1.to_owned(),
            "group-1".to_owned(),
            "   ".to_owned(),
            registry,
            app.state(),
        )
        .await;
        assert!(result.is_err());
    }

    // -- Group 18: group facts opt-in ----------------------------------------

    #[tokio::test]
    async fn get_group_fact_sources_is_empty_before_any_opt_in() {
        let _env = setup().await;
        let app = mock_app(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(
            &registry,
            "user-1",
            [0x11u8; crate::auth::kdf::MASTER_KEY_LEN],
        )
        .await;

        let result = get_group_fact_sources(PERSONA_1.to_owned(), registry, app.state())
            .await
            .expect("get_group_fact_sources must succeed");
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn set_then_get_group_fact_source_opt_in_round_trips() {
        let _env = setup().await;
        let app = mock_app(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(
            &registry,
            "user-1",
            [0x22u8; crate::auth::kdf::MASTER_KEY_LEN],
        )
        .await;

        set_group_fact_source_opt_in(
            PERSONA_1.to_owned(),
            "group-1".to_owned(),
            true,
            registry.clone(),
            app.state(),
        )
        .await
        .expect("set_group_fact_source_opt_in must succeed");

        let result = get_group_fact_sources(PERSONA_1.to_owned(), registry, app.state())
            .await
            .expect("get_group_fact_sources must succeed");
        assert_eq!(result, vec!["group-1".to_owned()]);
    }

    #[tokio::test]
    async fn set_group_fact_source_opt_in_false_removes_a_prior_opt_in() {
        let _env = setup().await;
        let app = mock_app(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(
            &registry,
            "user-1",
            [0x33u8; crate::auth::kdf::MASTER_KEY_LEN],
        )
        .await;

        set_group_fact_source_opt_in(
            PERSONA_1.to_owned(),
            "group-1".to_owned(),
            true,
            registry.clone(),
            app.state(),
        )
        .await
        .unwrap();
        set_group_fact_source_opt_in(
            PERSONA_1.to_owned(),
            "group-1".to_owned(),
            false,
            registry.clone(),
            app.state(),
        )
        .await
        .expect("opting out must succeed");

        let result = get_group_fact_sources(PERSONA_1.to_owned(), registry, app.state())
            .await
            .unwrap();
        assert!(result.is_empty());
    }

    // -- Group 23: History screen's Group row (items.id=404) -----------------

    #[tokio::test]
    async fn list_persona_group_ids_is_empty_on_a_fresh_persona() {
        let _env = setup().await;
        let app = mock_app(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        populate_registry(
            &registry,
            "user-1",
            [0x44u8; crate::auth::kdf::MASTER_KEY_LEN],
        )
        .await;

        let result = list_persona_group_ids(PERSONA_1.to_owned(), registry, app.state())
            .await
            .expect("list_persona_group_ids must succeed");
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn list_persona_group_ids_reflects_saved_group_keys_without_leaking_key_material() {
        let _env = setup().await;
        let app = mock_app(_env.pool.clone());
        let registry = app.state::<KeyRegistry>();
        let master_key = [0x55u8; crate::auth::kdf::MASTER_KEY_LEN];
        populate_registry(&registry, "user-1", master_key).await;
        let key_hex_str = key_hex(&master_key);

        group_key_store::save_group_key(
            "user-1",
            PERSONA_1,
            &key_hex_str,
            "group-abc",
            "deadbeef",
            "2026-09-02T00:00:00Z",
            None,
        )
        .await
        .expect("save_group_key must succeed");

        let result = list_persona_group_ids(PERSONA_1.to_owned(), registry, app.state())
            .await
            .expect("list_persona_group_ids must succeed");
        assert_eq!(result, vec!["group-abc".to_owned()]);
    }

    #[tokio::test]
    async fn set_group_fact_source_opt_in_fails_cleanly_when_not_logged_in() {
        let app = tauri::test::mock_app();
        app.manage(KeyRegistry::default());
        app.manage(sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap());
        let registry = app.state::<KeyRegistry>();

        let result = set_group_fact_source_opt_in(
            PERSONA_1.to_owned(),
            "group-1".to_owned(),
            true,
            registry,
            app.state(),
        )
        .await;
        assert!(result.is_err());
    }
}
