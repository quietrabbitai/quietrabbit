// src-tauri/src/providers/plan_inclusion.rs
//
// items.id=926: THE one rule for "the user's plan at this provider includes API
// use". The recommender (recommendation.rs, decisions.id=872 ranking) and the model
// resolver's gatherer (conductor::model_resolver_input, the run plan's cost tier)
// both call it, so the two can never disagree about which provider is plan-included.
//
// THE RULE. A provider is plan-included for a user when the user's ACCOUNT-WIDE
// user_provider_preference row at that provider carries a plan_key, and that key is,
// by exact string match, one of the strings in the provider's plan_inclusion JSON
// array (decisions.id=875 point 2, items.id=708). A Persona- or Focus-scoped row
// never counts (the plan belongs to the account). A missing, null or malformed
// plan_inclusion, or a non-string entry, includes nothing.
//
// WHAT IT MEANS. Plan-included changes the order of choices and the label only. It
// is never a statement that a call costs nothing: every real plan is a dollar
// allowance per billing cycle, and nothing in QR reads how much of it is left. The
// estimate, the plan ceiling, the spend gate, caps and the ledger all count the list
// price (items.id=710); a test pins that nothing under spend/ reads this module.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::persistence::provider_store::Provider;
use crate::persistence::user_provider_preference_store::UserProviderPreference;

/// True when `plan_key` is one of the plans the provider lists in `plan_inclusion`.
pub fn plan_includes(provider: &Provider, plan_key: Option<&str>) -> bool {
    let Some(key) = plan_key else {
        return false;
    };
    provider
        .plan_inclusion
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|plans| plans.iter().any(|p| p.as_str() == Some(key)))
}

/// provider id -> the user's plan_key there, from the ACCOUNT-WIDE rows only (persona_id
/// and focus_id both NULL). A row with no plan_key contributes nothing.
pub fn account_plan_keys(
    prefs: impl IntoIterator<Item = UserProviderPreference>,
) -> BTreeMap<String, String> {
    prefs
        .into_iter()
        .filter(|p| p.persona_id.is_none() && p.focus_id.is_none())
        .filter_map(|p| p.plan_key.map(|k| (p.provider_id, k)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::user_provider_preference_store::UserPreference;
    use serde_json::json;

    fn provider(plan_inclusion: Option<Value>) -> Provider {
        let mut p = crate::spend::fixtures::provider();
        p.plan_inclusion = plan_inclusion;
        p
    }

    fn pref(
        provider_id: &str,
        persona: Option<&str>,
        focus: Option<&str>,
        plan_key: Option<&str>,
    ) -> UserProviderPreference {
        UserProviderPreference {
            id: format!("{provider_id}-{persona:?}-{focus:?}"),
            user_id: "u1".to_owned(),
            persona_id: persona.map(str::to_owned),
            focus_id: focus.map(str::to_owned),
            provider_id: provider_id.to_owned(),
            login_available: true,
            user_preference: UserPreference::Allowed,
            enabled_at: None,
            declined_at: None,
            local_model_version: None,
            installed_at: None,
            last_verified_at: None,
            subscription_status: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            plan_key: plan_key.map(str::to_owned),
            model_id: None,
        }
    }

    #[test]
    fn the_matching_table() {
        let listed = Some(json!(["fixture-plan", "fixture-team"]));
        let cases: Vec<(Option<Value>, Option<&str>, bool, &str)> = vec![
            (listed.clone(), None, false, "no plan recorded"),
            (listed.clone(), Some("fixture-plan"), true, "exact match"),
            (listed.clone(), Some("fixture-team"), true, "second entry"),
            (listed.clone(), Some("Fixture-Plan"), false, "case differs"),
            (
                listed.clone(),
                Some("fixture-plan "),
                false,
                "trailing space",
            ),
            (
                listed.clone(),
                Some("fixture-other"),
                false,
                "key not listed",
            ),
            (listed, Some(""), false, "empty key"),
            (None, Some("fixture-plan"), false, "plan_inclusion null"),
            (Some(json!([])), Some("fixture-plan"), false, "empty list"),
            (
                Some(json!("fixture-plan")),
                Some("fixture-plan"),
                false,
                "not an array",
            ),
            (
                Some(json!({"fixture-plan": true})),
                Some("fixture-plan"),
                false,
                "an object",
            ),
            (
                Some(json!([1, null, {"id": "fixture-plan"}])),
                Some("fixture-plan"),
                false,
                "no string entries",
            ),
        ];
        for (inclusion, key, want, why) in cases {
            assert_eq!(plan_includes(&provider(inclusion), key), want, "{why}");
        }
    }

    #[test]
    fn only_account_wide_rows_give_a_plan_key() {
        let keys = account_plan_keys(vec![
            pref("fixture-host-a", None, None, Some("plan-a")),
            pref("fixture-host-b", Some("persona-1"), None, Some("plan-b")),
            pref("fixture-host-c", None, Some("focus-1"), Some("plan-c")),
            pref("fixture-host-d", None, None, None),
        ]);
        assert_eq!(keys.len(), 1);
        assert_eq!(
            keys.get("fixture-host-a").map(String::as_str),
            Some("plan-a")
        );
    }

    /// plan_inclusion is parsed for its meaning in exactly one non-test place: here. The
    /// store, the catalogue and the residual check only carry it as data.
    #[test]
    fn plan_inclusion_is_matched_in_one_place() {
        let carriers = [
            "persistence/provider_store.rs",
            "persistence/shared_db_residual.rs",
            "providers/plan_inclusion.rs",
        ];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let rel = path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if carriers.contains(&rel.as_str())
                    || rel.starts_with("provider_catalog/")
                    || rel.ends_with("_tests.rs")
                    || rel.ends_with("/tests.rs")
                    || rel == "bindings.rs"
                {
                    continue;
                }
                let src = std::fs::read_to_string(&path).unwrap();
                let cut = src.find("#[cfg(test)]").unwrap_or(src.len());
                let code: String = src[..cut]
                    .lines()
                    .map(|l| l.find("//").map_or(l, |i| &l[..i]))
                    .collect::<Vec<_>>()
                    .join("\n");
                if code.contains(".plan_inclusion") {
                    offenders.push(rel);
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "plan_inclusion must be matched only by providers::plan_inclusion: {offenders:?}"
        );
    }
}
