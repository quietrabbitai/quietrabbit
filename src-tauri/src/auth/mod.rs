// src-tauri/src/auth/mod.rs
//
// Auth module -- cryptographic and lifecycle logic for QR's account/session
// model (items.id=205, Architecture/AUTH_MULTIUSER_ARCHITECTURE.md).
// Deliberately separate from commands/auth.rs, which holds only the thin
// Tauri IPC surface (login/logout/get_recovery_key_display) -- same
// separation persistence/personal_store.rs already uses relative to
// commands/personal.rs.

pub mod account_files;
pub mod data_key;
pub mod envelope_payload;
pub mod envelope_signing;
pub mod epoch_guard;
pub mod export_password_slot;
pub mod group_creation;
pub mod group_invitations;
pub mod group_key_successor;
pub mod group_member_view;
pub mod group_membership;
pub mod group_signing;
pub mod idle_timeout;
pub mod kdf;
pub mod key_rotation;
pub mod key_rotation_io;
pub mod keys_salvage;
pub mod lockout;
pub mod password_policy;
pub mod persona_grant;
pub mod persona_identity;
pub mod persona_sharing;
pub mod persona_update;
pub mod registry;
pub mod session;
pub mod sharing_keypair;
pub mod subkeys;
pub mod user_store;
pub mod writer_gate;

use crate::auth::registry::GroupKeyRegistry;
use crate::persistence::persona_store;

/// Evict every group key resident for one account's Personas -- the
/// session-boundary counterpart to KeyRegistry::clear() (items.id=469).
/// Call this alongside key_registry.clear() at every point a session ends:
/// commands::auth::logout() and auth::idle_timeout::run_periodic_check().
/// registry::GroupKeyRegistry::clear_persona() already existed and worked
/// correctly for exactly this case, but nothing called it -- group keys
/// outlived logout/idle-timeout until the process itself exited.
///
/// ENUMERATION: persona_store::list_persona_ids_for_user(user_id) -- the same
/// query commands::auth::finish_login already uses to rehydrate
/// GroupKeyRegistry on login, run in reverse here. It reads ids from the
/// plaintext membership table only (items.id=661): this runs AFTER
/// key_registry.clear(), when the encrypted Persona registry can no longer be
/// opened, and eviction needs only the ids.
///
/// SAFE BY user_id ALONE: KeyRegistry is single-slot (registry.rs's own
/// header) -- at most one account's master key is ever resident in this
/// process at a time, so there is never a second, still-logged-in account
/// whose Personas this could accidentally clear.
///
/// Never fails the caller: a lookup failure is logged and falls back to
/// clearing every resident group key (items.id=621) rather than propagating --
/// failing a logout or idle-timeout clear over an ancillary lookup would be
/// worse, and leaving keys resident would be worse still.
pub async fn clear_group_keys_for_user(
    pool: &sqlx::SqlitePool,
    group_key_registry: &GroupKeyRegistry,
    user_id: &str,
) {
    match persona_store::list_persona_ids_for_user(pool, user_id).await {
        Ok(persona_ids) => {
            for persona_id in persona_ids {
                group_key_registry.clear_persona(&persona_id).await;
            }
        }
        Err(e) => {
            // Fail closed (items.id=621): without the Persona list the keys
            // cannot be evicted one Persona at a time, and this runs only at
            // a session boundary, where the single-slot KeyRegistry means
            // every resident group key belongs to the account that just ended.
            log::warn!(
                "clear_group_keys_for_user: couldn't list personas for user={user_id}: {e} -- \
                 clearing every resident group key instead"
            );
            group_key_registry.clear_all().await;
        }
    }
}
