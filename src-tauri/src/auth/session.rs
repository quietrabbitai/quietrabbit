// src-tauri/src/auth/session.rs
//
// The one session guard for IPC commands (items.id=638, plan IMPL-P1-S7 step 1).
//
// WHO THE CALLER IS COMES FROM THE KEY REGISTRY, NEVER FROM THE WEBVIEW.
// `require_session` reads the account whose data key is resident in this
// process (KeyRegistry is single-slot: at most one account is unlocked at a
// time). A command takes no `user_id` argument: it asks the session.
//
// A PERSONA ID FROM THE WEBVIEW IS CHECKED BEFORE IT IS USED. `require_persona`
// accepts only a canonical, hyphenated, lower-case UUID that belongs to the
// signed-in account in shared.db's plaintext membership table
// (user_personas). Both failures answer alike ("persona_not_found"), so a
// caller learns nothing about another account's Personas. The strict UUID
// shape lives here, at the IPC boundary; the path builders keep their wider
// segment rule (persistence/path_segment.rs) because test fixtures use ids
// like "persona-lib-test".
//
// KEY MATERIAL: the session's key hex is held in `Zeroizing`, so the copy is
// wiped when the Session drops. sqlx still copies the key into its own PRAGMA
// string (connect_options_encrypted); that copy is outside QR's reach and is
// documented as residual exposure in auth/registry.rs.
//
// Which commands may run without a session is listed, with reasons, in
// SESSION_EXEMPT (commands/session_guard.rs), and a source scan there
// fails when a registered command neither calls `require_session` nor takes a
// writer lease (which itself refuses with no session) nor is listed.

use zeroize::Zeroizing;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::persistence::persona_store;

/// The error every guarded command returns with no account unlocked. The same
/// text as the writer gate's `GateError::NotLoggedIn`, so the frontend sees one
/// answer whichever guard refused.
pub const NOT_LOGGED_IN: &str = "not logged in";

/// The error for a Persona id that is malformed or not the signed-in
/// account's. One answer for both, on purpose.
pub const PERSONA_NOT_FOUND: &str = "persona_not_found";

/// The error when shared.db could not be read to check a Persona id.
pub const PERSONA_LOOKUP_UNAVAILABLE: &str = "persona_lookup_unavailable";

/// The signed-in account, read from the key registry.
pub struct Session {
    user_id: String,
    key_hex: Zeroizing<String>,
}

impl Session {
    /// The signed-in account's id.
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// The account's store key as hex, for the store functions that take
    /// `key_hex: &str`. The owned copy is wiped when the Session drops.
    pub fn key_hex(&self) -> &str {
        &self.key_hex
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("user_id", &self.user_id)
            .field("key_hex", &"<redacted>")
            .finish()
    }
}

/// The signed-in account, or `NOT_LOGGED_IN`. Every command not on the exempt
/// list calls this (or takes a writer lease, which refuses the same way) before
/// it touches anything.
pub async fn require_session(key_registry: &KeyRegistry) -> Result<Session, String> {
    key_registry
        .with_key(|k| Session {
            user_id: k.user_id.clone(),
            key_hex: key_hex(&k.data_key),
        })
        .await
        .ok_or_else(|| NOT_LOGGED_IN.to_owned())
}

/// Whether `persona_id` is a canonical hyphenated lower-case UUID.
pub fn is_canonical_uuid(id: &str) -> bool {
    uuid::Uuid::parse_str(id)
        .map(|u| u.hyphenated().to_string() == id)
        .unwrap_or(false)
}

/// The Persona id must be a canonical UUID AND belong to the session's account.
/// Both failures answer `PERSONA_NOT_FOUND`.
pub async fn require_persona(
    pool: &sqlx::SqlitePool,
    session: &Session,
    persona_id: &str,
) -> Result<(), String> {
    require_persona_of(pool, session.user_id(), persona_id).await
}

/// Why a Persona id was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum PersonaCheck {
    /// Malformed, or not the session account's. Answered as `PERSONA_NOT_FOUND`.
    NotFound,
    /// shared.db could not be read. Carries the store error for the log only;
    /// it never crosses IPC.
    Lookup(String),
}

/// The check behind `require_persona`, for a command module that maps a lookup
/// failure to its own fixed error string. `session_user_id` must come from the
/// session.
pub async fn check_persona(
    pool: &sqlx::SqlitePool,
    session_user_id: &str,
    persona_id: &str,
) -> Result<(), PersonaCheck> {
    if !is_canonical_uuid(persona_id) {
        return Err(PersonaCheck::NotFound);
    }
    match persona_store::is_user_in_persona(pool, session_user_id, persona_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(PersonaCheck::NotFound),
        Err(e) => Err(PersonaCheck::Lookup(e.to_string())),
    }
}

/// `require_persona` for a caller that already holds the session's user id
/// (a body function shared with tests). A lookup failure is logged and answered
/// with a fixed string, so no store error text reaches the webview.
pub async fn require_persona_of(
    pool: &sqlx::SqlitePool,
    session_user_id: &str,
    persona_id: &str,
) -> Result<(), String> {
    check_persona(pool, session_user_id, persona_id)
        .await
        .map_err(|e| match e {
            PersonaCheck::NotFound => PERSONA_NOT_FOUND.to_owned(),
            PersonaCheck::Lookup(e) => {
                log::warn!("session: persona lookup failed: {e}");
                PERSONA_LOOKUP_UNAVAILABLE.to_owned()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::kdf;
    use crate::auth::registry::UnlockedKey;

    fn key_for(user_id: &str) -> UnlockedKey {
        UnlockedKey {
            user_id: user_id.to_owned(),
            data_key: [0x5a; kdf::MASTER_KEY_LEN],
            key_epoch: 0,
            sharing_private_key: [0u8; 32],
            unlocked_at: "2026-12-14T00:00:00Z".to_owned(),
        }
    }

    #[tokio::test]
    async fn no_resident_key_is_not_logged_in() {
        let registry = KeyRegistry::default();
        let err = require_session(&registry).await.unwrap_err();
        assert_eq!(err, NOT_LOGGED_IN);
        // The same words the writer gate uses.
        let gate: String = crate::auth::writer_gate::GateError::NotLoggedIn.into();
        assert_eq!(err, gate);
    }

    #[tokio::test]
    async fn the_session_is_the_resident_account() {
        let registry = KeyRegistry::default();
        registry.replace(key_for("user-a")).await;
        let s = require_session(&registry).await.unwrap();
        assert_eq!(s.user_id(), "user-a");
        assert_eq!(s.key_hex(), key_hex(&[0x5a; kdf::MASTER_KEY_LEN]).as_str());
        // The key never shows in a debug print.
        assert!(!format!("{s:?}").contains("5a5a"));
        registry.clear().await;
        assert!(require_session(&registry).await.is_err());
    }

    #[test]
    fn only_a_canonical_uuid_is_accepted() {
        assert!(is_canonical_uuid("0b9c3f0e-8f3a-4c1d-9a2b-3c4d5e6f7a8b"));
        for bad in [
            "",
            "persona-lib-test",
            "../etc",
            "0B9C3F0E-8F3A-4C1D-9A2B-3C4D5E6F7A8B",
            "0b9c3f0e8f3a4c1d9a2b3c4d5e6f7a8b",
            "{0b9c3f0e-8f3a-4c1d-9a2b-3c4d5e6f7a8b}",
            "0b9c3f0e-8f3a-4c1d-9a2b-3c4d5e6f7a8b\0",
            "0b9c3f0e-8f3a-4c1d-9a2b-3c4d5e6f7a8b/..",
        ] {
            assert!(!is_canonical_uuid(bad), "{bad:?} accepted");
        }
    }

    async fn shared_pool_with_membership(user_id: &str, persona_id: &str) -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE user_personas (user_id TEXT NOT NULL, persona_id TEXT NOT NULL, \
             PRIMARY KEY (user_id, persona_id))",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO user_personas (user_id, persona_id) VALUES (?1, ?2)")
            .bind(user_id)
            .bind(persona_id)
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn another_accounts_persona_answers_like_a_missing_one() {
        let mine = "11111111-2222-4333-8444-555555555555";
        let theirs = "66666666-7777-4888-9999-aaaaaaaaaaaa";
        let pool = shared_pool_with_membership("user-b", theirs).await;
        sqlx::query("INSERT INTO user_personas (user_id, persona_id) VALUES ('user-a', ?1)")
            .bind(mine)
            .execute(&pool)
            .await
            .unwrap();
        let registry = KeyRegistry::default();
        registry.replace(key_for("user-a")).await;
        let s = require_session(&registry).await.unwrap();

        assert_eq!(require_persona(&pool, &s, mine).await, Ok(()));
        assert_eq!(
            require_persona(&pool, &s, theirs).await,
            Err(PERSONA_NOT_FOUND.to_owned())
        );
        assert_eq!(
            require_persona(&pool, &s, "77777777-7777-4777-8777-777777777777").await,
            Err(PERSONA_NOT_FOUND.to_owned())
        );
        assert_eq!(
            require_persona(&pool, &s, "persona-lib-test").await,
            Err(PERSONA_NOT_FOUND.to_owned())
        );
    }

    /// The UUID shape is a rule of its own, not a side effect of the membership
    /// lookup: an id that is not canonical is refused even when shared.db says
    /// the account belongs to it.
    #[tokio::test]
    async fn a_non_uuid_id_is_refused_even_for_a_member() {
        let pool = shared_pool_with_membership("user-a", "persona-1").await;
        assert_eq!(
            require_persona_of(&pool, "user-a", "persona-1").await,
            Err(PERSONA_NOT_FOUND.to_owned())
        );
    }
}
