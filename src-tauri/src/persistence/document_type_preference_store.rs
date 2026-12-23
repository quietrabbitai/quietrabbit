// src-tauri/src/persistence/document_type_preference_store.rs
//
// What the user usually picks for one Focus and document type: the launch mode
// and the strategy (items.id=1059, decisions.id=942 Q13). personal.db, table
// document_type_preferences (personal_015.sql), one row per (focus_id,
// document_type) and Persona.
//
// NOTHING READS THIS YET. items.id=909 learns and shows these. A remembered
// strategy may only PRESELECT a chooser: it never approves a hosted or paid
// step, which always takes its own plan approval (decisions.id=942 Q3, items.id
// =1059 D5). A test below fails on any production file that names this module
// or its table, so whoever wires it in changes that test on purpose.
//
// Not to be confused with pf_standing_preferences (personal_store.rs), which is
// the Privacy Filter's "remember this" answer for one fact.

use sqlx::Row;

use crate::conductor::run_plan::StrategyKind;
use crate::persistence::personal_store::{open_personal_db, PersonalStoreError};

/// Who put the row there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceOrigin {
    UserSet,
    LearnedConfirmed,
}

impl PreferenceOrigin {
    fn as_str(self) -> &'static str {
        match self {
            PreferenceOrigin::UserSet => "user_set",
            PreferenceOrigin::LearnedConfirmed => "learned_confirmed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentTypePreference {
    pub launch_mode: Option<String>,
    pub strategy: Option<StrategyKind>,
    pub origin: PreferenceOrigin,
}

pub async fn get_document_type_preference(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: &str,
    document_type: &str,
) -> Result<Option<DocumentTypePreference>, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let Some(row) = sqlx::query(
        "SELECT launch_mode, strategy, origin FROM document_type_preferences
         WHERE focus_id = ? AND document_type = ?",
    )
    .bind(focus_id)
    .bind(document_type)
    .fetch_optional(&mut conn)
    .await?
    else {
        return Ok(None);
    };

    // The table's CHECKs make any other word unreachable.
    let strategy = row.try_get::<Option<String>, _>("strategy")?.and_then(|s| {
        [
            StrategyKind::Local,
            StrategyKind::PaidApi,
            StrategyKind::ManualHandoff,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    });
    let origin = match row.try_get::<String, _>("origin")?.as_str() {
        "learned_confirmed" => PreferenceOrigin::LearnedConfirmed,
        _ => PreferenceOrigin::UserSet,
    };
    Ok(Some(DocumentTypePreference {
        launch_mode: row.try_get("launch_mode")?,
        strategy,
        origin,
    }))
}

/// Replace the preference for a Focus and document type. A preference holds at
/// least one of the two values (the table refuses neither).
pub async fn set_document_type_preference(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: &str,
    document_type: &str,
    preference: &DocumentTypePreference,
) -> Result<(), PersonalStoreError> {
    let timestamp = crate::providers::utils::now();
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    sqlx::query(
        "INSERT INTO document_type_preferences
           (focus_id, document_type, launch_mode, strategy, origin, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (focus_id, document_type) DO UPDATE SET
           launch_mode = excluded.launch_mode, strategy = excluded.strategy,
           origin = excluded.origin, updated_at = excluded.updated_at",
    )
    .bind(focus_id)
    .bind(document_type)
    .bind(preference.launch_mode.as_deref())
    .bind(preference.strategy.map(StrategyKind::as_str))
    .bind(preference.origin.as_str())
    .bind(&timestamp)
    .bind(&timestamp)
    .execute(&mut conn)
    .await?;
    Ok(())
}

/// True when there was a preference to remove.
pub async fn clear_document_type_preference(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: &str,
    document_type: &str,
) -> Result<bool, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let done = sqlx::query(
        "DELETE FROM document_type_preferences WHERE focus_id = ? AND document_type = ?",
    )
    .bind(focus_id)
    .bind(document_type)
    .execute(&mut conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_preference_is_one_row_per_focus_and_type_and_can_be_cleared() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let (user, persona) = ("dtp-user", "dtp-persona");
        let key = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
        let get = |focus: &'static str, document_type: &'static str| {
            get_document_type_preference(user, persona, key, focus, document_type)
        };
        let set = |preference: DocumentTypePreference| async move {
            set_document_type_preference(user, persona, key, "f", "cover_letter", &preference).await
        };
        let first = DocumentTypePreference {
            launch_mode: Some("high".to_owned()),
            strategy: Some(StrategyKind::PaidApi),
            origin: PreferenceOrigin::UserSet,
        };
        let second = DocumentTypePreference {
            launch_mode: None,
            strategy: Some(StrategyKind::ManualHandoff),
            origin: PreferenceOrigin::LearnedConfirmed,
        };

        let none = get("f", "cover_letter").await.unwrap();
        set(first.clone()).await.unwrap();
        let after_first = get("f", "cover_letter").await.unwrap();
        set(second.clone()).await.unwrap();
        let after_second = get("f", "cover_letter").await.unwrap();
        let other_type = get("f", "essay_section").await.unwrap();
        let other_focus = get("g", "cover_letter").await.unwrap();
        let neither = set(DocumentTypePreference {
            launch_mode: None,
            strategy: None,
            origin: PreferenceOrigin::UserSet,
        })
        .await;
        let cleared = clear_document_type_preference(user, persona, key, "f", "cover_letter").await;
        let again = clear_document_type_preference(user, persona, key, "f", "cover_letter").await;
        let gone = get("f", "cover_letter").await.unwrap();

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(none, None);
        assert_eq!(after_first, Some(first));
        assert_eq!(after_second, Some(second));
        assert_eq!(other_type, None);
        assert_eq!(other_focus, None);
        assert!(neither.is_err());
        assert!(cleared.unwrap());
        assert!(!again.unwrap());
        assert_eq!(gone, None);
    }

    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// items.id=1059 D5: no production code reads a remembered strategy, so none
    /// can approve a step with it. Test files, inline test modules and comments
    /// are not production code.
    #[test]
    fn no_production_file_outside_this_store_names_it_or_its_table() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let test_module =
            regex::Regex::new(r"(?m)^#\[cfg\(test\)\]\s*\n\s*(?:pub\(crate\)\s+)?mod\s+\w+\s*\{")
                .unwrap();
        let name = regex::Regex::new("document_type_preference").unwrap();
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let mut offenders = Vec::new();
        let mut scanned_the_plan_gate = false;
        for path in files {
            let rel = path
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel.ends_with("tests.rs")
                || rel == "test_support.rs"
                || rel == "persistence/document_type_preference_store.rs"
            {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let production = test_module
                .find(&text)
                .map_or(&*text, |m| &text[..m.start()]);
            scanned_the_plan_gate |= rel == "conductor/plan_gate.rs";
            for line in production.lines() {
                let line = line.trim();
                if line.starts_with("//")
                    || (rel == "persistence/mod.rs"
                        && line == "pub mod document_type_preference_store;")
                {
                    continue;
                }
                if name.is_match(line) {
                    offenders.push(format!("{rel}: {line}"));
                }
            }
        }
        assert!(scanned_the_plan_gate, "the scan reached the plan gate");
        assert!(offenders.is_empty(), "{offenders:#?}");
    }
}
