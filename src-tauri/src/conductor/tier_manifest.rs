// src-tauri/src/conductor/tier_manifest.rs
//
// items.id=878 (decisions.id=938 point 4): the bundled tier manifest.
//
// A read-only table, compiled into the binary and keyed by focus_id, giving each
// shipped Focus's maximum routing tier. It is the reference the loader holds a
// DATABASE-composed shipped Focus against: shared.db is unencrypted and a
// focuses row is only data, so the row alone must not decide how far a shipped
// Focus may reach. Stage 1 (items.id=129) compared a database row only against a
// bundled .focus file, so a Focus authored only as database rows (no .focus
// file) had no reference at all.
//
// RULE (lifecycle::load_focus_definition): the loader takes the STRICTER of the
// database row's max_routing_tier, the bundled .focus file's (when one exists)
// and this manifest's. A row can narrow a shipped Focus and can never widen it.
//
// A focus_id with NO entry here gets DEFAULT_TIER, the most restrictive one
// (local_only), so adding a database row for a Focus without recording its
// ceiling here fails closed rather than loading wide. This applies to every
// focuses row, whatever its status column says: the table holds shipped content
// only (decisions.id=862), and a rule keyed on status would let a tampered row
// opt out by changing it.
//
// WHY COMPILED IN rather than a bundled data file: it cannot be missing, moved
// or unreadable at run time (the .focus lookup is silently skipped when the
// bundle directory is unset), it needs no parse step that could fail open, and
// a shipped Focus cannot be added without a release anyway. It sits BESIDE the
// .focus comparison and does not replace it: the file stays the authoring source
// of truth for a YAML Focus, and a test holds the two together.
//
// Adding a shipped Focus: add its entry here in the same change as its seed
// migration or .focus file. The drift test in lifecycle.rs (manifest_matches_every_bundled_focus_file) fails on a bundled
// .focus file with no entry or with a different ceiling.

use crate::conductor::tokens::ExternalAccess;

/// Ceiling for a focus_id with no entry: the most restrictive tier.
pub const DEFAULT_TIER: ExternalAccess = ExternalAccess::LocalOnly;

/// (focus_id, max routing tier). Mirrors the max_routing_tier of each bundled
/// .focus file under app/core_artifacts/focuses/ (YAML 1 = local_only, 2 =
/// anonymous_required, 3 = unrestricted). Keep sorted by focus_id.
pub const SHIPPED_FOCUS_TIERS: &[(&str, ExternalAccess)] = &[
    ("api-chat", ExternalAccess::Unrestricted),
    ("qr-admin", ExternalAccess::LocalOnly),
    ("quiet-rabbit-chat", ExternalAccess::LocalOnly),
    ("research-and-buy", ExternalAccess::AnonymousRequired),
    ("role-assessment", ExternalAccess::AnonymousRequired),
    ("writing-assistant", ExternalAccess::AnonymousRequired),
];

/// items.id=762 (PLAN_762 C2): the user ceiling each Focus that create_persona
/// seeds starts at, per Focus instead of one literal shared by all of them.
/// focus_settings.max_permitted_tier of a new Persona is seeded from this. Every
/// value is what the literal was (anonymous_required): no default changes value.
/// The authoring home of a YAML Focus's value is its .focus file's
/// default_user_ceiling key, which the loader does not read; this compiled table
/// is what seeds, because the .focus files are editable resources at run time
/// (decision D1 (a), built on recommendation). cloud-chat is a settings key with
/// no Focus and no .focus file: its entry lives here only. A drift test holds
/// table, files and SEEDED_FOCUS_IDS together. Keep sorted by focus_id.
pub const SHIPPED_DEFAULT_USER_CEILINGS: &[(&str, ExternalAccess)] = &[
    ("cloud-chat", ExternalAccess::AnonymousRequired),
    ("quiet-rabbit-chat", ExternalAccess::AnonymousRequired),
    ("research-and-buy", ExternalAccess::AnonymousRequired),
    ("writing-assistant", ExternalAccess::AnonymousRequired),
];

/// The user ceiling a new Persona's focus_settings row for `focus_id` starts at:
/// its entry, or LocalOnly for any other id (fail closed).
pub fn default_user_ceiling(focus_id: &str) -> ExternalAccess {
    #[cfg(test)]
    if let Some(tier) = test_override::get(focus_id) {
        return tier;
    }
    SHIPPED_DEFAULT_USER_CEILINGS
        .iter()
        .find(|(id, _)| *id == focus_id)
        .map_or(ExternalAccess::LocalOnly, |(_, tier)| *tier)
}

/// Test-only: a per-thread table that default_user_ceiling consults first, so a
/// test can prove the seed follows the table (every shipped value is the same,
/// so the real table cannot).
#[cfg(test)]
pub(crate) mod test_override {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use crate::conductor::tokens::ExternalAccess;

    thread_local! {
        static TABLE: RefCell<HashMap<String, ExternalAccess>> = RefCell::new(HashMap::new());
    }

    pub(crate) fn get(focus_id: &str) -> Option<ExternalAccess> {
        TABLE.with(|t| t.borrow().get(focus_id).copied())
    }

    /// Set for this thread until the guard drops.
    pub(crate) fn set(focus_id: &str, tier: ExternalAccess) -> Guard {
        TABLE.with(|t| t.borrow_mut().insert(focus_id.to_owned(), tier));
        Guard
    }

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            TABLE.with(|t| t.borrow_mut().clear());
        }
    }
}

/// The manifest's entry for `focus_id`, if any.
pub fn manifest_tier(focus_id: &str) -> Option<ExternalAccess> {
    SHIPPED_FOCUS_TIERS
        .iter()
        .find(|(id, _)| *id == focus_id)
        .map(|(_, tier)| *tier)
}

/// The ceiling the manifest allows `focus_id`: its entry, or DEFAULT_TIER.
pub fn manifest_ceiling(focus_id: &str) -> ExternalAccess {
    manifest_tier(focus_id).unwrap_or(DEFAULT_TIER)
}

/// A database row's max_routing_tier held against the manifest: the stricter.
pub fn apply_manifest(focus_id: &str, db_tier: ExternalAccess) -> ExternalAccess {
    ExternalAccess::min(db_tier, manifest_ceiling(focus_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_cannot_widen_a_shipped_focus() {
        assert_eq!(
            apply_manifest("writing-assistant", ExternalAccess::Unrestricted),
            ExternalAccess::AnonymousRequired
        );
        assert_eq!(
            apply_manifest("writing-assistant", ExternalAccess::AnonymousPreferred),
            ExternalAccess::AnonymousRequired
        );
    }

    #[test]
    fn a_stricter_row_narrows() {
        assert_eq!(
            apply_manifest("writing-assistant", ExternalAccess::LocalOnly),
            ExternalAccess::LocalOnly
        );
        assert_eq!(
            apply_manifest("writing-assistant", ExternalAccess::AnonymousRequired),
            ExternalAccess::AnonymousRequired
        );
    }

    #[test]
    fn a_missing_entry_does_not_widen() {
        assert_eq!(manifest_tier("not-a-shipped-focus"), None);
        assert_eq!(
            apply_manifest("not-a-shipped-focus", ExternalAccess::Unrestricted),
            ExternalAccess::LocalOnly
        );
        assert_eq!(
            apply_manifest("not-a-shipped-focus", ExternalAccess::LocalOnly),
            ExternalAccess::LocalOnly
        );
    }

    #[test]
    fn the_default_ceiling_table_is_sorted_and_unknown_ids_fail_closed() {
        let ids: Vec<&str> = SHIPPED_DEFAULT_USER_CEILINGS
            .iter()
            .map(|(id, _)| *id)
            .collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(ids, sorted);
        assert_eq!(
            default_user_ceiling("not-a-seeded-focus"),
            ExternalAccess::LocalOnly
        );
        assert_eq!(
            default_user_ceiling("role-assessment"),
            ExternalAccess::LocalOnly
        );
    }

    /// The seeded set, the table and the .focus files agree (PLAN_762 C3). No
    /// default changes value: every entry is still anonymous_required.
    #[test]
    fn the_default_ceilings_match_the_seeded_set_and_the_focus_files() {
        use crate::persistence::persona_store::{CLOUD_CHAT_SETTINGS_ID, SEEDED_FOCUS_IDS};
        let mut seeded: Vec<&str> = SEEDED_FOCUS_IDS.to_vec();
        seeded.sort_unstable();
        let table: Vec<&str> = SHIPPED_DEFAULT_USER_CEILINGS
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(
            table, seeded,
            "every seeded id has an entry, and only those"
        );
        for (_, tier) in SHIPPED_DEFAULT_USER_CEILINGS {
            assert_eq!(
                *tier,
                ExternalAccess::AnonymousRequired,
                "no default changes value"
            );
        }

        #[derive(serde::Deserialize)]
        struct Key {
            id: String,
            default_user_ceiling: Option<String>,
        }
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("app")
            .join("core_artifacts")
            .join("focuses");
        for (id, tier) in SHIPPED_DEFAULT_USER_CEILINGS {
            let path = dir.join(format!("{id}.focus"));
            if *id == CLOUD_CHAT_SETTINGS_ID {
                assert!(!path.exists(), "cloud-chat is a settings key, not a Focus");
                continue;
            }
            let key: Key = serde_saphyr::from_str(&std::fs::read_to_string(&path).unwrap())
                .unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(key.id, *id);
            assert_eq!(
                key.default_user_ceiling.as_deref(),
                Some(tier.as_str()),
                "{id}.focus default_user_ceiling differs from the table"
            );
        }
        // A .focus file that states one must be in the table.
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("focus") {
                continue;
            }
            let key: Key = serde_saphyr::from_str(&std::fs::read_to_string(&path).unwrap())
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            if key.default_user_ceiling.is_some() {
                assert!(table.contains(&key.id.as_str()), "{} is not seeded", key.id);
            }
        }
    }

    #[test]
    fn the_table_is_sorted_and_has_no_duplicates() {
        let ids: Vec<&str> = SHIPPED_FOCUS_TIERS.iter().map(|(id, _)| *id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(ids, sorted);
    }
}
