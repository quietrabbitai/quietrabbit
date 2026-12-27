//! items.id=638 (IMPL-P1-S7 step 5): the single-use nonce that ties a
//! friction-gate decision to the blocked `update_focus_settings` call that
//! raised it.
//!
//! When `update_focus_settings` refuses a loosening it issues a nonce, bound
//! to the session's account, the Persona, the Focus and the three
//! gate-relevant fields of that request, and returns it inside
//! `FrictionGateDetail`. `submit_friction_gate_decision` must present it
//! with the same request; the nonce is taken on the first attempt, right or
//! wrong, so it works once. A decision with no nonce, a reused, expired or
//! foreign one, or one presented with a different change is refused and
//! writes nothing. Only the newest nonce for an (account, Persona, Focus)
//! is live. The registry is in memory: a restart forgets every nonce, and
//! the user saves again.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::commands::persona::UpdateFocusSettingsRequest;

/// How long a nonce stays usable: long enough to read the prompt.
pub const NONCE_TTL: Duration = Duration::from_secs(10 * 60);

/// The answer to a decision whose nonce is missing, reused, expired, foreign
/// or presented with another change.
pub const NONCE_REFUSED: &str = "friction_gate_nonce_invalid";

type Key = (String, String, String);

struct Issued {
    nonce: String,
    change: String,
    at: Instant,
}

fn registry() -> &'static Mutex<HashMap<Key, Issued>> {
    static ISSUED: OnceLock<Mutex<HashMap<Key, Issued>>> = OnceLock::new();
    ISSUED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(user_id: &str, request: &UpdateFocusSettingsRequest) -> Key {
    (
        user_id.to_owned(),
        request.persona_id.clone(),
        request.focus_id.clone(),
    )
}

/// The gate-relevant part of the request the nonce is bound to.
fn change_of(request: &UpdateFocusSettingsRequest) -> String {
    format!(
        "{:?}|{:?}|{:?}",
        request.privacy_tier, request.focus_profile, request.max_permitted_tier
    )
}

/// Issues the nonce for a refused loosening; replaces any earlier one for
/// the same account, Persona and Focus. `user_id` must come from the session.
pub fn issue(user_id: &str, request: &UpdateFocusSettingsRequest) -> String {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, i| i.at.elapsed() < NONCE_TTL);
    map.insert(
        key(user_id, request),
        Issued {
            nonce: nonce.clone(),
            change: change_of(request),
            at: Instant::now(),
        },
    );
    nonce
}

/// Takes the live nonce for this account, Persona and Focus, and answers
/// whether `presented` is it, unexpired, for the same change. Any attempt
/// uses it up.
pub fn take(user_id: &str, request: &UpdateFocusSettingsRequest, presented: &str) -> bool {
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    let Some(issued) = map.remove(&key(user_id, request)) else {
        return false;
    };
    !presented.is_empty()
        && issued.nonce == presented
        && issued.at.elapsed() < NONCE_TTL
        && issued.change == change_of(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::persona::PrivacyPreference;

    fn request(persona: &str, tier: Option<PrivacyPreference>) -> UpdateFocusSettingsRequest {
        UpdateFocusSettingsRequest {
            persona_id: persona.to_owned(),
            focus_id: "quiet-rabbit-chat".to_owned(),
            context_flow: None,
            library_visibility: None,
            privacy_tier: tier,
            max_permitted_tier: None,
            focus_profile: None,
        }
    }

    #[test]
    fn a_nonce_works_once_for_its_own_account_persona_and_change() {
        let p = "0b1c2d3e-4f50-4a6b-8c7d-8e9f0a1b2c3d";
        let r = request(p, Some(PrivacyPreference::Green));
        let n = issue("nonce-user-a", &r);
        assert!(!take("nonce-user-b", &r, &n), "another account");
        // The foreign attempt did not use up a's nonce (it was keyed by b).
        assert!(take("nonce-user-a", &r, &n));
        assert!(!take("nonce-user-a", &r, &n), "reused");

        let n = issue("nonce-user-a", &r);
        assert!(
            !take(
                "nonce-user-a",
                &request(p, Some(PrivacyPreference::Yellow)),
                &n
            ),
            "another change"
        );
        assert!(!take("nonce-user-a", &r, &n), "a wrong attempt used it up");

        let n = issue("nonce-user-a", &r);
        assert!(
            !take(
                "nonce-user-a",
                &request(
                    "1b1c2d3e-4f50-4a6b-8c7d-8e9f0a1b2c3d",
                    Some(PrivacyPreference::Green)
                ),
                &n
            ),
            "another persona"
        );
        assert!(!take("nonce-user-a", &r, "not-the-nonce"));
        assert!(!take("nonce-user-a", &r, ""), "missing");
    }

    #[test]
    fn only_the_newest_nonce_is_live() {
        let r = request(
            "2b1c2d3e-4f50-4a6b-8c7d-8e9f0a1b2c3d",
            Some(PrivacyPreference::Green),
        );
        let first = issue("nonce-user-c", &r);
        let second = issue("nonce-user-c", &r);
        assert!(!take("nonce-user-c", &r, &first));
        let third = issue("nonce-user-c", &r);
        assert_ne!(second, third);
        assert!(take("nonce-user-c", &r, &third));
    }

    #[test]
    fn an_expired_nonce_is_refused() {
        let r = request(
            "3b1c2d3e-4f50-4a6b-8c7d-8e9f0a1b2c3d",
            Some(PrivacyPreference::Green),
        );
        let n = issue("nonce-user-d", &r);
        registry()
            .lock()
            .unwrap()
            .get_mut(&key("nonce-user-d", &r))
            .unwrap()
            .at = Instant::now().checked_sub(NONCE_TTL).unwrap();
        assert!(!take("nonce-user-d", &r, &n));
    }
}
