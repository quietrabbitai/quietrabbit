// src-tauri/src/spend/model_updates.rs
//
// items.id=1085 U6 (plan chat_session_handoffs.id=1003, item B, parts c and e;
// Jason's rulings of 2026-12-24 on the item). What changed for a model the user
// uses, as ONE summary per model, worst first. Pure: the commands in
// commands/model_updates.rs read the rows and write the answers.
//
// TWO KINDS
//   new_version  a live model of the same provider names the used one in
//                `replaces` (shared_062.sql), directly or along a chain (A to
//                C gives one summary, to the newest). Answers: update (what was
//                decided for the old one carries over), review everything, or
//                keep the old one for good. A new version alone blocks
//                nothing: the old model stays in use until answered. When the
//                vendor ended the old model (status retired, or its row is
//                gone), runs that need it wait (`blocked`).
//   own_change   the used model itself is now worse than what the user agreed
//                to (any privacy term worse, or any price higher; compared with
//                its own baseline, never with the previous catalog). Answers:
//                accept, review everything, not now. Blocked until answered:
//                spend/consent_terms.rs already refuses to send it (rule 6),
//                unattended runs included.
//
// WHAT IS COMPARED. Privacy and price of the old side come from the model's
// BASELINE (what was agreed, chosen or first used), else from its row; the
// limits (context window, output limit) from the rows, because a baseline holds
// no limits. Abilities have no data yet and are not listed. Limits are listed,
// never asked about; a price drop or better privacy is listed as better.
//
// A KEEP is stored with the version it answered: a later version asks once,
// and so does the same version once the vendor has ended the kept model.
//
// NO PROVIDER OR MODEL IS NAMED HERE.

use std::collections::BTreeMap;

use crate::persistence::provider_store::{ModelStatus, ProviderModel};
use crate::spend::consent_terms::{CatalogRows, ModelTerms};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UpdateKind {
    NewVersion,
    OwnChange,
}

impl UpdateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateKind::NewVersion => "new_version",
            UpdateKind::OwnChange => "own_change",
        }
    }
}

/// One line of a summary. In this order when equally bad.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeKind {
    Training,
    Retention,
    RetentionDays,
    RequestOptions,
    PriceInput,
    PriceOutput,
    PriceTiers,
    ContextWindow,
    OutputLimit,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeKind::Training => "privacy_training",
            ChangeKind::Retention => "privacy_retention",
            ChangeKind::RetentionDays => "privacy_retention_days",
            ChangeKind::RequestOptions => "privacy_request_options",
            ChangeKind::PriceInput => "price_input",
            ChangeKind::PriceOutput => "price_output",
            ChangeKind::PriceTiers => "price_tiers",
            ChangeKind::ContextWindow => "context_window",
            ChangeKind::OutputLimit => "output_limit",
        }
    }

    pub fn is_privacy(self) -> bool {
        matches!(
            self,
            ChangeKind::Training
                | ChangeKind::Retention
                | ChangeKind::RetentionDays
                | ChangeKind::RequestOptions
        )
    }
}

/// One change, old and new as plain values: "true"/"false", a whole number
/// (days, tokens, micro-USD per million tokens), "unstated" or "none".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub kind: ChangeKind,
    pub worse: bool,
    pub old: String,
    pub new: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUpdate {
    pub provider_id: String,
    pub kind: UpdateKind,
    pub from_model: String,
    /// The same as from_model for an own change.
    pub to_model: String,
    /// Worst first.
    pub changes: Vec<Change>,
    /// A privacy term got worse: Update and Accept need their own tick.
    pub privacy_worse: bool,
    pub price_higher: bool,
    /// The vendor's announced end of the old model.
    pub from_retires_at: Option<String>,
    /// Runs that need the old model wait for the answer.
    pub blocked: bool,
}

/// What the user answered for one used model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredChoice {
    /// "keep" or "update".
    pub answer: String,
    pub to_model: String,
}

/// The inputs of one provider.
pub struct ProviderInputs<'a> {
    pub rows: CatalogRows<'a>,
    /// model_id -> the model it replaces (shared_062.sql).
    pub replaces: &'a BTreeMap<String, String>,
    /// The models this user uses at the provider (selections and the followed
    /// model), each once.
    pub used: &'a [String],
    /// model_id -> its baseline terms.
    pub baselines: &'a BTreeMap<String, ModelTerms>,
    /// from_model -> the stored answer.
    pub choices: &'a BTreeMap<String, StoredChoice>,
}

fn live(m: &ProviderModel) -> bool {
    m.status != ModelStatus::Retired
}

/// The newest live model that replaces `model`, following the chain. None
/// when none does. A loop (refused by catalog apply) ends the walk.
/// Jason's D3 (b) of 2027-01-01 (task 229): the walk goes through a retired
/// model in the middle of the chain to the newest live one, since the vendor's
/// statement still names the line of succession; a retired model is never the
/// answer itself.
pub fn successor<'a>(
    models: &'a [ProviderModel],
    replaces: &BTreeMap<String, String>,
    model: &str,
) -> Option<&'a ProviderModel> {
    let mut at = model.to_owned();
    let mut found = None;
    for _ in 0..=models.len() {
        // At most one live successor per model (catalog apply); prefer it, else
        // walk on through a retired one.
        let replacing =
            |m: &&ProviderModel| replaces.get(&m.model_id).map(String::as_str) == Some(at.as_str());
        let next = models
            .iter()
            .filter(replacing)
            .find(|m| live(m))
            .or_else(|| models.iter().find(replacing));
        match next {
            Some(n) if n.model_id != model => {
                at = n.model_id.clone();
                if live(n) {
                    found = Some(n);
                }
            }
            _ => break,
        }
    }
    found
}

fn push(out: &mut Vec<Change>, kind: ChangeKind, worse: bool, old: String, new: String) {
    if old != new {
        out.push(Change {
            kind,
            worse,
            old,
            new,
        });
    }
}

fn flag(b: bool) -> String {
    if b { "true" } else { "false" }.to_owned()
}

fn days(d: Option<u32>) -> String {
    d.map_or_else(|| "unstated".to_owned(), |d| d.to_string())
}

/// The lines between `old` and `new` terms, worst first. Limits only when both
/// rows are given.
pub fn compare(
    old: &ModelTerms,
    new: &ModelTerms,
    limits: Option<(&ProviderModel, &ProviderModel)>,
) -> Vec<Change> {
    let mut out = Vec::new();
    push(
        &mut out,
        ChangeKind::Training,
        new.trains && !old.trains,
        flag(old.trains),
        flag(new.trains),
    );
    push(
        &mut out,
        ChangeKind::Retention,
        new.retains && !old.retains,
        flag(old.retains),
        flag(new.retains),
    );
    if old.retains && new.retains {
        let worse = match (new.retention_days, old.retention_days) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(n), Some(o)) => n > o,
        };
        push(
            &mut out,
            ChangeKind::RetentionDays,
            worse,
            days(old.retention_days),
            days(new.retention_days),
        );
    }
    if old.options != new.options {
        // Not comparable: treated as worse, as consent_terms does.
        out.push(Change {
            kind: ChangeKind::RequestOptions,
            worse: true,
            old: old.options.to_string(),
            new: new.options.to_string(),
        });
    }
    match (&old.price, &new.price) {
        (Some(o), Some(n)) => {
            push(
                &mut out,
                ChangeKind::PriceInput,
                n.input > o.input,
                o.input.to_string(),
                n.input.to_string(),
            );
            push(
                &mut out,
                ChangeKind::PriceOutput,
                n.output > o.output,
                o.output.to_string(),
                n.output.to_string(),
            );
            if o.tiers != n.tiers {
                out.push(Change {
                    kind: ChangeKind::PriceTiers,
                    worse: n.higher_than(o),
                    old: o.tiers.len().to_string(),
                    new: n.tiers.len().to_string(),
                });
            }
        }
        (Some(o), None) => out.push(Change {
            kind: ChangeKind::PriceInput,
            worse: true,
            old: o.input.to_string(),
            new: "unstated".to_owned(),
        }),
        (None, Some(n)) => out.push(Change {
            kind: ChangeKind::PriceInput,
            worse: false,
            old: "unstated".to_owned(),
            new: n.input.to_string(),
        }),
        (None, None) => {}
    }
    if let Some((o, n)) = limits {
        // Limits are told, never asked: shorter is marked worse for the order.
        push(
            &mut out,
            ChangeKind::ContextWindow,
            n.context_window_tokens < o.context_window_tokens,
            o.context_window_tokens.to_string(),
            n.context_window_tokens.to_string(),
        );
        let limit = |m: &ProviderModel| {
            m.request_options
                .as_ref()
                .and_then(|r| {
                    ["max_completion_tokens", "max_tokens"]
                        .iter()
                        .find_map(|k| r.get(*k).and_then(serde_json::Value::as_u64))
                })
                .map_or_else(|| "none".to_owned(), |t| t.to_string())
        };
        let (lo, ln) = (limit(o), limit(n));
        let shorter = matches!((lo.parse::<u64>(), ln.parse::<u64>()), (Ok(a), Ok(b)) if b < a);
        push(&mut out, ChangeKind::OutputLimit, shorter, lo, ln);
    }
    out.sort_by_key(|c| (!c.worse, c.kind));
    out
}

/// Every summary for one provider. See the module comment.
pub fn updates_for(input: &ProviderInputs<'_>) -> Vec<ModelUpdate> {
    let rows = input.rows;
    let provider_id = rows.provider.id.clone();
    let mut out = Vec::new();
    for used in input.used {
        let row = rows.models.iter().find(|m| &m.model_id == used);
        let baseline = input.baselines.get(used);
        let old_terms = baseline
            .cloned()
            .or_else(|| row.map(|r| rows.model_terms(r)));

        if let Some(next) = successor(rows.models, input.replaces, used) {
            // A keep holds while the vendor offers the old model. Once it is
            // ended the runs that need it wait, so the summary comes back
            // (update only) whatever was kept (task 229).
            let ended = row.is_none_or(|r| !live(r));
            let kept = !ended
                && input
                    .choices
                    .get(used)
                    .is_some_and(|c| c.answer == "keep" && c.to_model == next.model_id);
            if !kept {
                if let Some(old) = &old_terms {
                    let new = rows.model_terms(next);
                    let changes = compare(old, &new, row.map(|r| (r, next)));
                    out.push(ModelUpdate {
                        provider_id: provider_id.clone(),
                        kind: UpdateKind::NewVersion,
                        from_model: used.clone(),
                        to_model: next.model_id.clone(),
                        privacy_worse: new.privacy_worse_than(old),
                        price_higher: new.price_higher_than(old),
                        changes,
                        from_retires_at: row.and_then(|r| r.retires_at.clone()),
                        blocked: ended,
                    });
                }
            }
        }

        // The used model's own terms against what was agreed.
        if let (Some(row), Some(base)) = (row, baseline) {
            let now = rows.model_terms(row);
            let (privacy_worse, price_higher) =
                (now.privacy_worse_than(base), now.price_higher_than(base));
            if privacy_worse || price_higher {
                out.push(ModelUpdate {
                    provider_id: provider_id.clone(),
                    kind: UpdateKind::OwnChange,
                    from_model: used.clone(),
                    to_model: used.clone(),
                    changes: compare(base, &now, None),
                    privacy_worse,
                    price_higher,
                    from_retires_at: row.retires_at.clone(),
                    blocked: true,
                });
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "model_updates_tests.rs"]
mod tests;
