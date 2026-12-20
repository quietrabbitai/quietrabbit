// src-tauri/src/commands/plan_provider_facts.rs
//
// items.id=904 (PLAN_904 D5 B): the facts the strategy chooser needs about the providers a run
// plan names, in ONE read: each provider's display name, its privacy level (the existing
// PrivacyGuardianDefaultLevel the privacy chip is drawn from, standing rule 18) and whether it
// is a local model. The plan DTOs (commands/run_plan.rs) carry provider ids only, by design, and
// get_provider_disclosure stays about consent, so the screen asks here.
//
//   get_plan_provider_facts(provider_ids) -> Vec<PlanProviderFact>
//
// READ ONLY. Catalogue data from shared.db (curator-owned rows, no account data), in the order
// asked with duplicates dropped. An id that is not shaped like a provider id, or that no row
// has, is left out (the screen shows its own fallback, never the raw id). More than
// MAX_PROVIDER_IDS ids is `invalid_choice`; a store failure is `plan_unavailable` (the codes
// and the keys of the run plan screen, plan.error.*). The session is checked and the writer
// gate taken first, like every plan command, although nothing here is per-account.
//
// It never widens anything: it reads labels for a screen and decides nothing.

use serde::Serialize;
use specta::Type;
use tauri::State;

use crate::auth::registry::KeyRegistry;
use crate::persistence::provider_store::{self, PrivacyGuardianDefaultLevel};

/// The most provider ids one call may ask about (a plan names at most a few).
pub const MAX_PROVIDER_IDS: usize = 64;

/// Every error string this module returns (both are run plan codes with plan.error.* keys).
pub const ERROR_CODES: [&str; 2] = ["invalid_choice", "plan_unavailable"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct PlanProviderFact {
    pub provider_id: String,
    /// The catalogue's display name for the provider.
    pub display_name: String,
    /// The provider's privacy level, the input of the privacy chip. None when the row has
    /// none (the screen then shows no chip, never a guessed one).
    pub privacy_level: Option<PrivacyGuardianDefaultLevel>,
    /// A local model (providers.is_local): the chip is the neutral Local model chip.
    pub is_local: bool,
}

#[tauri::command]
#[specta::specta]
pub async fn get_plan_provider_facts(
    provider_ids: Vec<String>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<PlanProviderFact>, String> {
    crate::auth::session::require_session(&key_registry).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    get_plan_provider_facts_for_session(&pool, &provider_ids).await
}

/// A provider id: letters, digits and `.`, `_`, `-`, `:`, 1 to 128 characters.
fn is_provider_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
}

pub(crate) async fn get_plan_provider_facts_for_session(
    pool: &sqlx::SqlitePool,
    provider_ids: &[String],
) -> Result<Vec<PlanProviderFact>, String> {
    if provider_ids.len() > MAX_PROVIDER_IDS {
        return Err("invalid_choice".to_owned());
    }
    let mut seen = std::collections::HashSet::new();
    let mut facts = Vec::new();
    for id in provider_ids {
        if !is_provider_id(id) || !seen.insert(id.as_str()) {
            continue;
        }
        match provider_store::get_provider(pool, id).await {
            Ok(Some(p)) => facts.push(PlanProviderFact {
                provider_id: p.id,
                display_name: p.display_name,
                privacy_level: p.privacy_guardian_default_level,
                is_local: p.is_local,
            }),
            Ok(None) => {}
            Err(_) => {
                // A fixed string: no id and no error text.
                log::warn!("plan_provider_facts: the provider store could not be read");
                return Err("plan_unavailable".to_owned());
            }
        }
    }
    Ok(facts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conductor::run_plan::tests::{hosted_rig, with_temp_shared_db, HOST, PRICE_TEXT};

    async fn local_id(pool: &sqlx::SqlitePool) -> String {
        sqlx::query_scalar("SELECT id FROM providers WHERE is_local = 1 ORDER BY id LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("the shipped catalogue has a local model")
    }

    #[tokio::test]
    async fn provider_facts_return_name_level_and_local_for_known_ids_and_skip_unknown() {
        with_temp_shared_db(|pool| async move {
            hosted_rig(&pool, Some(PRICE_TEXT)).await;
            let local = local_id(&pool).await;
            let ask = vec![
                HOST.to_owned(),
                "no-such-provider".to_owned(),
                local.clone(),
                HOST.to_owned(),
                "has a space".to_owned(),
                String::new(),
            ];
            let facts = get_plan_provider_facts_for_session(&pool, &ask)
                .await
                .unwrap();
            assert_eq!(
                facts.len(),
                2,
                "unknown, malformed and repeated ids are left out"
            );
            assert_eq!(facts[0].provider_id, HOST, "the order asked");
            assert_eq!(facts[0].display_name, HOST);
            assert_eq!(
                facts[0].privacy_level,
                Some(PrivacyGuardianDefaultLevel::Low)
            );
            assert!(!facts[0].is_local);
            assert_eq!(facts[1].provider_id, local);
            assert!(facts[1].is_local);

            // Too many ids is refused, and the empty list is an empty answer.
            let many: Vec<String> = (0..=MAX_PROVIDER_IDS).map(|i| format!("p{i}")).collect();
            assert_eq!(
                get_plan_provider_facts_for_session(&pool, &many).await,
                Err("invalid_choice".to_owned())
            );
            assert_eq!(
                get_plan_provider_facts_for_session(&pool, &[]).await,
                Ok(vec![])
            );

            // A store that cannot be read is plan_unavailable, with no detail.
            sqlx::query("DROP TABLE providers")
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(
                get_plan_provider_facts_for_session(&pool, &[HOST.to_owned()]).await,
                Err("plan_unavailable".to_owned())
            );
        })
        .await;
    }

    fn code_of_module() -> String {
        include_str!("plan_provider_facts.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn provider_facts_take_the_gate_first_and_need_a_session() {
        let code = code_of_module();
        let body = code
            .split("pub async fn get_plan_provider_facts(")
            .nth(1)
            .unwrap();
        let body = body.split("\n}\n").next().unwrap();
        let session = body
            .find("require_session(")
            .expect("a session is required");
        let gate = body.find("writer_gate::command(").expect("the writer gate");
        let work = body.find("_for_session(").expect("the body");
        assert!(session < gate && gate < work);
        // Registered, and not exempt from the session check.
        let ipc = include_str!("../ipc.rs");
        assert!(ipc.contains("commands::plan_provider_facts::get_plan_provider_facts,"));
        assert!(!crate::commands::session_guard::SESSION_EXEMPT
            .iter()
            .any(|e| e.command.contains("get_plan_provider_facts")));
        // Read only: nothing here writes.
        for writer in ["INSERT", "UPDATE", "DELETE", "create_provider", "set_"] {
            assert!(!code.contains(writer), "names {writer}");
        }
        // Every code returned is a run plan code with a key.
        for (i, _) in code.match_indices("Err(\"") {
            let lit = code[i + 5..].split('"').next().unwrap();
            assert!(ERROR_CODES.contains(&lit), "{lit}");
            assert!(
                crate::commands::run_plan::ERROR_CODES.contains(&lit),
                "{lit}"
            );
        }
    }
}
