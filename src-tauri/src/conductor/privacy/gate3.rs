// src-tauri/src/conductor/privacy/gate3.rs
//
// PG_GATE_3: cross-tier content promotion guardian with Privacy Filter integration.
//
// Gate ordering is load-bearing — do NOT reorder:
//   1. External-access ceiling block (items.id=439, Part 6e): blocked when
//      the candidate destination requires leaving the device
//      (target_tier != 1, i.e. not LocalOnly's legacy value) AND the
//      Focus's own ceiling is LocalOnly. Deliberate behavior change at one
//      edge vs. the old target_tier > space_max_permitted_tier ordinal
//      check (e.g. ceiling=anonymous_required/target=unrestricted no longer
//      blocks here) — Part 6a's root-cause finding is that no live code
//      anywhere distinguishes old "Tier 2" from "Tier 3" as a real
//      capability difference; the only real gate is local-vs-not, and any
//      finer-grained provider selection happens downstream via
//      focus_provider_criteria/user_provider_preference, not this
//      structural comparison.
//   1b. Release builds only (items.id=618): when the Privacy Filter cannot run
//       and the content leaves the device (target_tier >= 2, or a destination
//       risk rating >= 2 such as the chat copy review's; audit M-7), block with
//       gate3_pf_unavailable_block. Debug and test builds skip this and keep 2b.
//   2a. Privacy Filter path (compiled in + app_handle present):
//       - spawn_blocking FFI calls, one chunk of at most CHUNK_TARGET_BYTES at a
//         time, each with the 10s timeout (non-negotiable); spans are mapped to
//         whole-text offsets and merged across chunk overlaps (items.id=923)
//       - Text over MAX_REVIEW_BYTES → gate3_pf_too_long + blocked, nothing classified
//       - Any chunk timing out, panicking or failing ends the review at once
//         through the arm below; later chunks are not classified
//       - Timeout           → gate_timeout disclosure event + blocked result
//       - spawn_blocking panic → same as timeout (conservative)
//       - PF error          → gate3_pf_error_block disclosure event + blocked result
//                             (fail closed, items.id=613; not a timeout, no gate_timeout)
//       - Zero spans, severity < 3 AND target_tier < 3 → gate3_pf_no_spans + approved (no modal)
//       - Zero spans, severity >= 3 OR target_tier >= 3 → NOT auto-approved:
//         gate3_pf_no_spans_forced_review written and pending_consent returned
//         with an empty review_spans, but NO consent_request is emitted (an
//         empty review cannot be answered). The executor's Step 13 stops the
//         step with promotion.sensitive_blocked (items.id=923, F2); see the
//         D6-362/decisions.id=405 note below.
//       - Non-zero spans    → gate3_consent_pending written THEN consent_request emit
//   2b. Legacy sensitivity block fallback (no PF or no handle — dev/test builds;
//       a release build without PF never reaches it for target_tier >= 2):
//       - severity >= 3 AND target_tier >= 2 → gate3_sensitivity_block + blocked
//       - Otherwise → gate3_promotion_approved + approved
//
// WHAT A GATE 3 RESULT CHANGES (items.id=923, F3). In the executor's Step 13 only
// `blocked` (the step fails) and `pending_consent` (the run parks for the review)
// have an effect. An approval, the user's span decisions and the auto_resolved
// spans do NOT alter the text the next step receives: the next step renders the
// producer's output variable or {previous_output} as the model wrote it. The
// "promotion" Step 13 records (SharedStateTrack::promote_content) is an audit
// record carried in the checkpoint, with no production reader; it is not a
// redacted hand-over. A hosted next step is reviewed again by the outbound review
// (step_review.rs), which applies the decisions to the text it sends; a cb-15
// starter has only the copy-time review.
//
// D6-362: PG_GATE_3 fires unconditionally when the just-completed step's own severity > 0 AND
// content is about to cross a tier boundary. Fallback path preserves existing
// golden-vector behavior for builds where Privacy Filter library is not compiled in.
//
// decisions.id=405 (Q2): High tier always applies to Medical/Financial content
// and to any content where Privacy Filter confidence is low, regardless of PF
// confidence. Zero PF detections is the extreme case of low confidence — it
// must NOT be treated as "nothing to review." Content whose sensitivity comes
// from context outside PF's base taxonomy (financial figures, medical history)
// routinely returns zero spans; auto-approving on span count alone bypasses
// the severity-forced-High rule for exactly the content it's meant to protect.
// See items.id=36 / PRIVACY_FILTER_THRESHOLD_CALIBRATION.md finding #5.
//
// Write-before-surface invariant: disclosure_log write MUST precede any emit()
// call. If the log write fails (fatal DisclosureLogWriteError), the frontend
// must not have received the event.

use std::time::Duration;

use indexmap::IndexMap;
use tauri::Emitter;
use uuid::Uuid;

use crate::conductor::tokens::ExternalAccess;
use crate::persistence::personal_store::Destination;

use super::{
    allowed_answers::{admit_remembered, Admission, AllowedAnswers, Remembered},
    coref,
    errors::DisclosureLogWriteError,
    fact_identity,
    high_risk::{self, Kind},
    logger::{DisclosureLogEntry, DisclosureLogger},
    privacy_filter::{self, join_error_reason, ChunkedOutcome, PfEntityDecoded},
    types::{AutoResolvedSpan, ConsentRequestPayload, ConsentSpanItem, Gate3Result, ReviewTier},
    PF_TIMEOUT_SECS,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Minimum confidence score for Low tier. The span must meet this threshold
/// AND be in LOW_TIER_CATEGORIES. items.id=406: renamed from
/// EASY_SCORE_THRESHOLD (ReviewTier::Easy -> Low, decisions.id=754).
const LOW_SCORE_THRESHOLD: f32 = 0.90;

/// Minimum confidence for Medium tier. Any span below this forces High.
/// Errs toward High per D6-362.
const MEDIUM_SCORE_THRESHOLD: f32 = 0.70;

/// Categories that qualify for Low tier when a span exceeds LOW_SCORE_THRESHOLD.
/// Contextual categories (private_date, private_url, secret) default to Medium
/// even at high confidence. items.id=406: renamed from EASY_TIER_CATEGORIES.
const LOW_TIER_CATEGORIES: &[&str] = &["private_email", "private_phone", "account_number"];

/// items.id=923 (F14): what a pass does when EVERY flagged span was settled by an
/// earlier keep_private decision (a standing preference or a decision in this run).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptPrivate {
    /// The interactive Gate 3 promotion rule (PRIVACY_GUARDIAN_GATE_SPEC.md: "Run
    /// stops if all content is kept private"): blocked. Step 13.
    StopsContent,
    /// The text is sent with those spans removed, exactly as a live keep_private
    /// answer is: approved, with the spans in auto_resolved for the caller to
    /// remove. The outbound review and API Chat, which build the sent text from the
    /// decisions server side, and the copy review, which builds the clipboard text
    /// from them (items.id=498, decisions.id=1011).
    RemovesSpans,
}

/// items.id=933 (M2): the category of a span QuietRabbit raises by SOURCE, not
/// because the Privacy Filter found it: a bridged personal fact's value carried into a
/// hosted step's prompt inside an earlier step's output (executor.rs carry scan).
pub const CARRIED_FIELD_CATEGORY: &str = "qr_personal_field";

/// items.id=924: the category of a Focus-owned device value raised by source (an ask
/// value the pass seeded, found anywhere in a hosted step's prompt: carry_scan).
pub const DEVICE_FIELD_CATEGORY: &str = "qr_device_field";

/// items.id=933 (M2): a span raised by source. Merged into the filter's spans BEFORE
/// the partition, so a remembered answer, the step_reviews record, the consent
/// request and the removal all take the ordinary path. `suggestion` is the field's
/// abstraction at the step's tier (a summarize label), or None. Only the outbound
/// review passes any (a scan pins it). Debug never prints the text.
/// items.id=924: `allowed` is the answers the span allows (allowed_answers.rs); the
/// partition and the outbound review's application both apply it. `fact_key`, when
/// the source gives one (a device value: device_fact:...), is the span's identity in
/// place of the Layer 1 to 3 cascade.
#[derive(Clone)]
pub struct SourceSpan {
    pub entity: PfEntityDecoded,
    pub suggestion: Option<String>,
    pub allowed: AllowedAnswers,
    pub fact_key: Option<String>,
    /// items.id=1089: the details joined into this span, the Privacy Filter's
    /// among them; else empty. A keep-private saved for any of them keeps all of it.
    pub members: Vec<SourceMember>,
}

/// One detail inside a joined span. Debug never prints the text.
#[derive(Clone)]
pub struct SourceMember {
    pub label: String,
    pub text: String,
    pub fact_key: Option<String>,
}

/// items.id=1089: the key prefix of a joined span. It groups identical joined texts
/// in one review; it is never remembered.
pub const JOINED_KEY_PREFIX: &str = "joined:";

/// The identity of a span joined from details of which none covers all of it.
pub fn joined_key(text: &str) -> String {
    format!(
        "{JOINED_KEY_PREFIX}{}",
        fact_identity::fact_hash("joined", &text.to_lowercase())
    )
}

/// items.id=924: the source span that raised `e` (same offsets and label), if any.
fn source_of<'a>(e: &PfEntityDecoded, source_spans: &'a [SourceSpan]) -> Option<&'a SourceSpan> {
    source_spans.iter().find(|s| {
        s.entity.start_byte == e.start_byte
            && s.entity.end_byte == e.end_byte
            && s.entity.label == e.label
    })
}

/// items.id=924: the answers `e` allows: its source span's, else every answer (a
/// span the Privacy Filter found).
fn allowed_of(e: &PfEntityDecoded, source_spans: &[SourceSpan]) -> AllowedAnswers {
    source_of(e, source_spans).map_or(AllowedAnswers::ALL, |s| s.allowed)
}

impl std::fmt::Debug for SourceSpan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceSpan")
            .field("start_byte", &self.entity.start_byte)
            .field("end_byte", &self.entity.end_byte)
            .field("label", &self.entity.label)
            .field("allowed", &self.allowed)
            .finish_non_exhaustive()
    }
}

// items.id=1087 part one (decisions.id=1012 addendum of 2026-12-26): a review of
// text that leaves raises every high-risk detail the fixed patterns find, as a
// source span, so no caller can forget it. Its category starts with this prefix, and
// that is what marks the span, joined or not: it has no identity, so nothing about
// it is remembered, and no remembered answer but keep private settles it.
const HIGH_RISK_PREFIX: &str = "qr_high_risk:";

/// The filter's categories a keep-private for such a detail may have been saved
/// under before.
const HIGH_RISK_EARLIER_LABELS: [&str; 2] = ["account_number", "secret"];

/// items.id=1087: a saved fact kept on this computer, standing in copied text
/// (held_copy). Asked every time, like a high-risk detail.
pub const HELD_FACT_CATEGORY: &str = "qr_held_fact";

/// A span that has no identity: nothing about it is remembered.
fn asked_every_time(category: &str) -> bool {
    category == HELD_FACT_CATEGORY || high_risk_kind(category).is_some()
}

fn high_risk_kind(category: &str) -> Option<Kind> {
    let id = category.strip_prefix(HIGH_RISK_PREFIX)?;
    Kind::ALL.into_iter().find(|k| k.id() == id)
}

/// The name in the review window and the general wording. The names are Export to
/// Word's (en.json library.export.kind). CHAT-BRAND REVIEW: the general wording.
pub(crate) fn high_risk_words(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::CardNumber => ("Card number", "[card number]"),
        Kind::BankAccount => ("Bank account number", "[bank account number]"),
        Kind::Iban => ("IBAN", "[IBAN]"),
        Kind::Passport => ("Passport number", "[passport number]"),
        Kind::DriversLicence => ("Driver's licence number", "[driver's licence number]"),
        Kind::NationalId | Kind::NationalIdentityNumber => {
            ("National ID number", "[national ID number]")
        }
        Kind::VisaNumber => ("Visa number", "[visa number]"),
        Kind::Password => ("Password", "[password]"),
        Kind::Pin => ("PIN", "[PIN]"),
        Kind::ApiKey => ("API key", "[API key]"),
        Kind::RecoveryPhrase => ("Recovery phrase", "[recovery phrase]"),
        Kind::SecurityCode => ("Card security code", "[card security code]"),
    }
}

/// `source_spans` with one span added for every high-risk detail in `content`.
/// Off the async threads: a long text takes a while. Err when the check did not
/// finish, and the caller must then block.
async fn with_high_risk(
    content: &str,
    source_spans: &[SourceSpan],
) -> Result<Vec<SourceSpan>, tokio::task::JoinError> {
    let owned = content.to_owned();
    let hits = tokio::task::spawn_blocking(move || high_risk::locate_all(&owned)).await?;
    let mut all = source_spans.to_vec();
    all.extend(hits.into_iter().map(|h| SourceSpan {
        entity: PfEntityDecoded {
            start_byte: h.start,
            end_byte: h.end,
            score: 1.0,
            label: format!("{HIGH_RISK_PREFIX}{}", h.kind.id()),
            span_text: content.get(h.start..h.end).unwrap_or_default().to_owned(),
        },
        suggestion: Some(high_risk_words(h.kind).1.to_owned()),
        allowed: AllowedAnswers::ALL,
        fact_key: None,
        members: Vec::new(),
    }));
    Ok(all)
}

/// The filter's spans with the source spans added, ordered by start, and the source
/// spans as they now stand.
///
/// items.id=1089: a filter span that overlaps a source span is never dropped (that
/// sent its uncovered part unasked). Inside a source span it is covered. Otherwise
/// the two are joined: a filter span that covers the whole keeps its identity, with
/// the source details as members; a partial overlap is one joined span.
fn merge_source_spans(
    content_text: &str,
    filter_spans: Vec<PfEntityDecoded>,
    source_spans: &[SourceSpan],
) -> (Vec<PfEntityDecoded>, Vec<SourceSpan>) {
    let ranges: Vec<(usize, usize)> = source_spans
        .iter()
        .map(|s| (s.entity.start_byte, s.entity.end_byte))
        .chain(filter_spans.iter().map(|e| (e.start_byte, e.end_byte)))
        .collect();
    let mut entities = Vec::new();
    let mut sources = Vec::new();
    for cluster in crate::conductor::carry_scan::clusters(&ranges) {
        let from_source: Vec<&SourceSpan> = cluster
            .members
            .iter()
            .filter_map(|&i| source_spans.get(i))
            .collect();
        let from_filter: Vec<&PfEntityDecoded> = cluster
            .members
            .iter()
            .filter_map(|&i| {
                i.checked_sub(source_spans.len())
                    .and_then(|j| filter_spans.get(j))
            })
            .collect();
        if from_source.is_empty() {
            entities.extend(from_filter.into_iter().cloned());
            continue;
        }
        let whole =
            |e: &PfEntityDecoded| e.start_byte == cluster.start && e.end_byte == cluster.end;
        // The filter's details stay members whatever the span's shape: a
        // keep-private saved for one of them must still be found.
        let found = from_filter.iter().map(|e| SourceMember {
            label: e.label.clone(),
            text: e.span_text.clone(),
            fact_key: None,
        });
        // One source span covers everything: the filter adds nothing to what is
        // asked.
        if from_source.len() == 1 && whole(&from_source[0].entity) {
            let mut source = from_source[0].clone();
            source.members.extend(found);
            entities.push(source.entity.clone());
            sources.push(source);
            continue;
        }
        let covering = from_filter.iter().find(|e| whole(e));
        // items.id=1087: a span holding a high-risk detail is one of its kind.
        // A pattern's kind names the span before a held fact does.
        let pattern = from_source
            .iter()
            .find(|s| high_risk_kind(&s.entity.label).is_some())
            .or_else(|| {
                from_source
                    .iter()
                    .find(|s| asked_every_time(&s.entity.label))
            });
        let text = content_text
            .get(cluster.start..cluster.end)
            .unwrap_or_default()
            .to_owned();
        let label = match (pattern, covering) {
            (Some(p), _) => p.entity.label.clone(),
            (None, Some(e)) => e.label.clone(),
            (None, None) => from_source[0].entity.label.clone(),
        };
        let entity = PfEntityDecoded {
            start_byte: cluster.start,
            end_byte: cluster.end,
            score: from_filter.iter().fold(1.0_f32, |m, e| m.min(e.score)),
            label: label.clone(),
            span_text: text.clone(),
        };
        let mut members = Vec::new();
        for s in &from_source {
            if s.members.is_empty() {
                members.push(SourceMember {
                    label: s.entity.label.clone(),
                    text: s.entity.span_text.clone(),
                    fact_key: s.fact_key.clone(),
                });
            } else {
                members.extend(s.members.iter().cloned());
            }
        }
        members.extend(found);
        sources.push(SourceSpan {
            entity: entity.clone(),
            suggestion: match pattern {
                Some(p) => p.suggestion.clone(),
                None => covering.and_then(|e| generalization_suggestion(&e.label)),
            },
            allowed: from_source
                .iter()
                .fold(AllowedAnswers::ALL, |a, s| a.meet(s.allowed)),
            fact_key: match (pattern, covering) {
                (Some(_), _) | (None, Some(_)) => None,
                (None, None) => Some(joined_key(&text)),
            },
            members,
        });
        entities.push(entity);
    }
    (entities, sources)
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub async fn gate3<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    focus_name: &str,
    content_key: &str,
    content_text: &str,
    content_sensitivity_severity: u8,
    // items.id=439 (Part 6e): stays u8, NOT retyped to ExternalAccess --
    // genuinely dual-purpose today: Check 1's ceiling comparison below AND
    // gate3_with_pf's destination_risk_rating.unwrap_or(target_tier)
    // fallback (an unrelated risk-rating axis, item 406's territory).
    // Retyping would break that fallback's only source of a u8 when no live
    // per-provider rating is known. items.id=529 retired
    // ExternalAccess::from_legacy_tier() entirely (storage is string-native
    // now) -- Check 1 below no longer converts through the enum at all,
    // just compares target_tier directly against 1 (LocalOnly's legacy
    // value, the only mapping that conversion was ever doing here).
    target_tier: u8,
    // items.id=439 (Part 6e): retyped from the former space_max_permitted_tier: u8.
    // Unlike target_tier below, this param has exactly one other use besides
    // Check 1 -- echoing into Gate3Result.space_max_permitted_tier, itself
    // retyped to Option<ExternalAccess> by items.id=448 -- so this value now
    // passes straight through with no conversion at either end.
    focus_external_access: ExternalAccess,
    execution_tier: u8,
    app_handle: Option<&tauri::AppHandle<tauri::Wry>>,
    // items.id=406 (decisions.id=753): live per-provider destination risk
    // (1=Low/2=Medium/3=High, from providers.risk_rating -- items.id=427
    // generalized tier3_providers into providers, column unchanged), MAX across
    // whatever destinations are currently active/selected. None when the
    // caller has no specific-provider context (e.g. executor.rs's generic
    // Focus-step promotion) -- falls back to target_tier itself, exactly
    // today's behavior. Replaces the old category-only "target_tier >= 3
    // always means High" assumption for callers that DO know their actual
    // destination set; the OR-condition structure itself is unchanged.
    destination_risk_rating: Option<u8>,
    // items.id=458 (corrected scope of the earlier decisions.id=799, per
    // decisions.id=804): true for
    // every caller with a real content_sensitivity_severity to consult --
    // false only for callers with no PersonalTrack (request_chat_copy_gate3_review
    // in commands/consent.rs) that hardcode content_sensitivity_severity=1 as a placeholder. When false, a live
    // destination_risk alone no longer forces the High-tier consent gate on
    // zero PF spans -- see zero_spans_safe_to_auto_approve's own doc comment.
    // Only affects the gate3_with_pf path; Check 1 and Check 2b below never
    // reference destination_risk and are unaffected either way.
    severity_authoritative: bool,
    // items.id=406 (decisions.id=756/757): identity needed to open
    // outputs.db/personal.db for the fact-identity persistence cascade
    // (prior-decision query, pf_fact_mentions, pf_remembered_answers).
    // Neither was available inside gate3 before this -- only inside the
    // DisclosureLogger passed in as `logger`, which stays scoped to just
    // disclosure_log writes. Both real call sites (request_chat_copy_gate3_review
    // and executor.rs's Step 13, via StepContext) always have real values;
    // an empty key_hex gracefully degrades the persistence cascade to
    // "always ask" (see partition_by_prior_decision), never a hard error.
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    // items.id=923 (F14): see KeptPrivate. Read only when every flagged span was
    // settled by an earlier keep_private decision.
    kept_private: KeptPrivate,
    // items.id=933 (M2): spans raised by source (SourceSpan). Empty from every caller
    // but the outbound and copy reviews; the high-risk details are added here
    // (items.id=1087). Read only on the Privacy Filter path; any other path that
    // would approve with one present blocks instead (Check 2c).
    source_spans: &[SourceSpan],
    provider: Option<&str>,
) -> Result<Gate3Result, DisclosureLogWriteError> {
    // Check 1: external-access ceiling block — fires first, before any other
    // check. See this function's header comment for why this is a
    // deliberate behavior change at one edge vs. the old ordinal comparison.
    // items.id=529: target_tier != 1 replaces the retired
    // ExternalAccess::from_legacy_tier(target_tier) != LocalOnly -- 1 was
    // and remains LocalOnly's only legacy value, so this is not a behavior
    // change, just dropping the now-defunct enum round-trip.
    let candidate_requires_external = target_tier != 1;
    if candidate_requires_external && focus_external_access == ExternalAccess::LocalOnly {
        logger
            .write(DisclosureLogEntry {
                action_id: action_id.to_string(),
                focus_run_id: focus_run_id.to_string(),
                execution_tier,
                abstraction_tier: None,
                provider: provider.map(str::to_owned),
                fields_shared: vec![],
                fields_abstracted: IndexMap::new(),
                fields_withheld: vec![content_key.to_string()],
                override_declined: true,
                event_type: "gate3_tier_ceiling_block".to_string(),
                category: None,
                fact_key: None,
            })
            .await?;

        return Ok(Gate3Result {
            blocked: true,
            plain_language: Some(
                "This content can't be shared with a higher-tier service \
                 from this Focus. You can change the Focus settings or use the local AI only."
                    .to_string(),
            ),
            target_tier: Some(target_tier),
            space_max_permitted_tier: Some(focus_external_access),
            ..Gate3Result::default()
        });
    }

    // Check 1b (items.id=618): fail closed when the Privacy Filter cannot run.
    // Keyed on is_available(), NOT on the handle: no handle with a working
    // filter is still the 2b path below (unit tests, golden vectors). The
    // fail_closed guard comes first so debug builds never call is_available()
    // here (its first call loads the model).
    //
    // Audit M-7: the destination counts too. The chat copy review passes
    // target_tier 1 (so a LocalOnly Persona can still copy) with destination
    // risk 3, and before this it skipped 1b and approved with nothing scanned.
    // Executor promotions pass no destination risk and are unchanged.
    let fail_closed = privacy_filter::fail_closed_when_unavailable();
    if fail_closed
        && leaves_the_device(target_tier, destination_risk_rating)
        && privacy_filter::unavailable_action(
            privacy_filter::is_available_off_executor().await,
            fail_closed,
        ) == privacy_filter::UnavailableAction::Block
    {
        return pf_unavailable_block(
            logger,
            action_id,
            focus_run_id,
            execution_tier,
            content_key,
            provider,
        )
        .await;
    }

    // items.id=1087: the two reviews that build the outgoing text from the answers
    // (copy, the outbound step review, API Chat: KeptPrivate::RemovesSpans) raise
    // every high-risk detail. A step's promotion (StopsContent) changes nothing the
    // next step receives and is left alone; a hosted step is reviewed again by the
    // outbound review. After Check 1b, so a missing filter blocks as before; off the
    // Privacy Filter path Check 2c blocks a detail that cannot be asked about.
    let raised;
    let source_spans = if kept_private == KeptPrivate::RemovesSpans {
        raised = match with_high_risk(content_text, source_spans).await {
            Ok(spans) => spans,
            Err(e) => {
                return pf_error_block(
                    logger,
                    action_id,
                    focus_run_id,
                    execution_tier,
                    content_key,
                    &format!("high-risk details check did not finish: {e}"),
                    provider,
                )
                .await;
            }
        };
        raised.as_slice()
    } else {
        source_spans
    };

    // Check 2a: Privacy Filter path.
    // Requires PF compiled in, model loaded, and AppHandle for emit.
    // if let: idiomatic; avoids is_some() + unwrap() pattern.
    if content_sensitivity_severity > 0 && privacy_filter::is_available_off_executor().await {
        if let Some(handle) = app_handle {
            return gate3_with_pf(
                logger,
                action_id,
                focus_run_id,
                focus_name,
                content_key,
                content_text,
                content_sensitivity_severity,
                target_tier,
                execution_tier,
                handle,
                destination_risk_rating,
                severity_authoritative,
                user_id,
                persona_id,
                key_hex,
                kept_private,
                source_spans,
                provider,
            )
            .await;
        }
    }

    // Check 2c (items.id=933): a span raised by source is answered only on the
    // Privacy Filter path above. Anywhere else it would be approved unseen, so the
    // content is blocked. The outbound review never reaches here (it parks when the
    // filter is unavailable); this is the backstop.
    if !source_spans.is_empty() {
        logger
            .write(DisclosureLogEntry {
                action_id: action_id.to_string(),
                focus_run_id: focus_run_id.to_string(),
                execution_tier,
                abstraction_tier: None,
                provider: provider.map(str::to_owned),
                fields_shared: vec![],
                fields_abstracted: IndexMap::new(),
                fields_withheld: vec![content_key.to_string()],
                override_declined: true,
                event_type: "gate3_source_spans_unreviewed".to_string(),
                category: None,
                fact_key: None,
            })
            .await?;
        return Ok(Gate3Result {
            blocked: true,
            plain_language: Some(
                "This content holds personal details that could not be reviewed. \
                 Content blocked."
                    .to_string(),
            ),
            ..Gate3Result::default()
        });
    }

    // Check 2b: Legacy sensitivity block fallback.
    // Active when PF is not compiled in (dev/test) or no app_handle (unit tests).
    // Preserves gate3 golden-vector behavior.
    if content_sensitivity_severity >= 3 && target_tier >= 2 {
        logger
            .write(DisclosureLogEntry {
                action_id: action_id.to_string(),
                focus_run_id: focus_run_id.to_string(),
                execution_tier,
                abstraction_tier: None,
                provider: provider.map(str::to_owned),
                fields_shared: vec![],
                fields_abstracted: IndexMap::new(),
                fields_withheld: vec![content_key.to_string()],
                override_declined: true,
                event_type: "gate3_sensitivity_block".to_string(),
                category: None,
                fact_key: None,
            })
            .await?;

        return Ok(Gate3Result {
            blocked: true,
            plain_language: Some(
                "This content contains medical or financial information \
                 and can't be shared with external services. \
                 You can use the local AI only."
                    .to_string(),
            ),
            ..Gate3Result::default()
        });
    }

    // Approved.
    logger
        .write(DisclosureLogEntry {
            action_id: action_id.to_string(),
            focus_run_id: focus_run_id.to_string(),
            execution_tier,
            abstraction_tier: None,
            provider: provider.map(str::to_owned),
            fields_shared: vec![content_key.to_string()],
            fields_abstracted: IndexMap::new(),
            fields_withheld: vec![],
            override_declined: false,
            event_type: "gate3_promotion_approved".to_string(),
            category: None,
            fact_key: None,
        })
        .await?;

    Ok(Gate3Result {
        approved: true,
        ..Gate3Result::default()
    })
}

// ---------------------------------------------------------------------------
// Privacy Filter path
// ---------------------------------------------------------------------------

/// The classifier failed (not a timeout, not a panic): the content was not
/// reviewed, so it does not pass. `reason` is offsets / return codes /
/// library error text only, never the classified text. Takes no AppHandle and
/// emits nothing: this is not a gate_timeout.
async fn pf_error_block<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    content_key: &str,
    reason: &str,
    provider: Option<&str>,
) -> Result<Gate3Result, DisclosureLogWriteError> {
    log::error!("gate3: Privacy Filter error, content blocked (fail closed): {reason}");
    logger
        .write(DisclosureLogEntry {
            action_id: action_id.to_string(),
            focus_run_id: focus_run_id.to_string(),
            execution_tier,
            abstraction_tier: None,
            provider: provider.map(str::to_owned),
            fields_shared: vec![],
            fields_abstracted: IndexMap::new(),
            fields_withheld: vec![content_key.to_string()],
            override_declined: true,
            event_type: "gate3_pf_error_block".to_string(),
            category: None,
            fact_key: None,
        })
        .await?;
    Ok(Gate3Result {
        blocked: true,
        plain_language: Some(
            "Privacy review failed. Content blocked. Please try again.".to_string(),
        ),
        ..Gate3Result::default()
    })
}

/// items.id=923: the content is longer than MAX_REVIEW_BYTES, so it was not
/// reviewed and does not pass. Nothing was classified. Takes no AppHandle and
/// emits nothing, like pf_error_block. The outbound review refuses such a
/// prompt itself, with its own code, before gate3 is called; this is the
/// backstop for every other caller.
///
/// CHAT-BRAND REVIEW: placeholder plain_language, mirroring its neighbours.
async fn pf_too_long_block<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    content_key: &str,
    provider: Option<&str>,
) -> Result<Gate3Result, DisclosureLogWriteError> {
    log::warn!(
        "gate3: content over {} bytes, blocked without review (fail closed)",
        crate::conductor::privacy::MAX_REVIEW_BYTES
    );
    logger
        .write(DisclosureLogEntry {
            action_id: action_id.to_string(),
            focus_run_id: focus_run_id.to_string(),
            execution_tier,
            abstraction_tier: None,
            provider: provider.map(str::to_owned),
            fields_shared: vec![],
            fields_abstracted: IndexMap::new(),
            fields_withheld: vec![content_key.to_string()],
            override_declined: true,
            event_type: "gate3_pf_too_long".to_string(),
            category: None,
            fact_key: None,
        })
        .await?;
    Ok(Gate3Result {
        blocked: true,
        plain_language: Some(
            "This content is too long for the privacy review. Content blocked.".to_string(),
        ),
        ..Gate3Result::default()
    })
}

/// Check 1b's destination test (items.id=618, audit M-7): content is bound
/// off the device when its target tier is external OR the caller names a
/// destination of Medium risk or above. The second half is what the chat copy
/// review relies on (target tier 1, destination risk 3): the clipboard's
/// destination is unknown, so it is treated as leaving the device. Pure, so a
/// debug build can test what a release build does.
pub(crate) fn leaves_the_device(target_tier: u8, destination_risk_rating: Option<u8>) -> bool {
    target_tier >= 2 || destination_risk_rating.is_some_and(|r| r >= 2)
}

/// Release build, Privacy Filter unavailable, content bound for an external
/// tier: nothing was reviewed, so nothing is promoted (items.id=618). Takes no
/// AppHandle and emits nothing, like pf_error_block.
///
/// CHAT-BRAND REVIEW: the plain_language text below is a placeholder that
/// mirrors the neighbouring hardcoded strings.
async fn pf_unavailable_block<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    content_key: &str,
    provider: Option<&str>,
) -> Result<Gate3Result, DisclosureLogWriteError> {
    log::error!("gate3: Privacy Filter unavailable in a release build, content blocked");
    logger
        .write(DisclosureLogEntry {
            action_id: action_id.to_string(),
            focus_run_id: focus_run_id.to_string(),
            execution_tier,
            abstraction_tier: None,
            provider: provider.map(str::to_owned),
            fields_shared: vec![],
            fields_abstracted: IndexMap::new(),
            fields_withheld: vec![content_key.to_string()],
            override_declined: true,
            event_type: "gate3_pf_unavailable_block".to_string(),
            category: None,
            fact_key: None,
        })
        .await?;
    Ok(Gate3Result {
        blocked: true,
        plain_language: Some(
            "The privacy check is unavailable, so this content was not shared.".to_string(),
        ),
        ..Gate3Result::default()
    })
}

#[allow(clippy::too_many_arguments)]
async fn gate3_with_pf<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    focus_name: &str,
    content_key: &str,
    content_text: &str,
    content_sensitivity_severity: u8,
    target_tier: u8,
    execution_tier: u8,
    handle: &tauri::AppHandle<tauri::Wry>,
    destination_risk_rating: Option<u8>,
    severity_authoritative: bool,
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    kept_private: KeptPrivate,
    source_spans: &[SourceSpan],
    provider: Option<&str>,
) -> Result<Gate3Result, DisclosureLogWriteError> {
    // items.id=406: the value that actually feeds the High-forcing side of
    // assign_review_tier_for_span's OR-condition -- a live per-provider risk
    // rating when the caller knows its destination set, else target_tier
    // itself (today's exact behavior, unchanged).
    let destination_risk = destination_risk_rating.unwrap_or(target_tier);
    // items.id=923: the text is classified in chunks of CHUNK_TARGET_BYTES, one
    // after another, each under PF_TIMEOUT_SECS, with the spans mapped back to
    // whole-text offsets. The first chunk that times out or fails ends the
    // review through the same arm a single call took; nothing partial is used.
    // Text over MAX_REVIEW_BYTES is refused before any chunk is classified.
    // run_classify_blocking spawn_blocking's internally (items.id=479) —
    // FFI call is a synchronous C library and must not block the async executor.
    let pf_outcome = privacy_filter::classify_chunked(
        content_text,
        Duration::from_secs(PF_TIMEOUT_SECS),
        |chunk| privacy_filter::run_classify_blocking(chunk, 0.0),
    )
    .await;

    let entities: Vec<PfEntityDecoded> = match pf_outcome {
        // Timeout: write gate_timeout to disclosure_log (IPC flag — distinct event type).
        ChunkedOutcome::TimedOut => {
            log::warn!("gate3: Privacy Filter timed out after {PF_TIMEOUT_SECS}s");
            logger
                .write(DisclosureLogEntry {
                    action_id: action_id.to_string(),
                    focus_run_id: focus_run_id.to_string(),
                    execution_tier,
                    abstraction_tier: None,
                    provider: provider.map(str::to_owned),
                    fields_shared: vec![],
                    fields_abstracted: IndexMap::new(),
                    fields_withheld: vec![content_key.to_string()],
                    override_declined: true,
                    event_type: "gate_timeout".to_string(),
                    category: None,
                    fact_key: None,
                })
                .await?;
            let _ = handle.emit(
                "gate_timeout",
                serde_json::json!({ "focus_run_id": focus_run_id }),
            );
            return Ok(Gate3Result {
                blocked: true,
                timeout: true,
                plain_language: Some(
                    "Privacy review timed out. Content blocked. Please try again.".to_string(),
                ),
                ..Gate3Result::default()
            });
        }

        // spawn_blocking panicked: treat conservatively — same path as timeout.
        ChunkedOutcome::Joined(join_err) => {
            log::error!("gate3: {}", join_error_reason(&join_err));
            logger
                .write(DisclosureLogEntry {
                    action_id: action_id.to_string(),
                    focus_run_id: focus_run_id.to_string(),
                    execution_tier,
                    abstraction_tier: None,
                    provider: provider.map(str::to_owned),
                    fields_shared: vec![],
                    fields_abstracted: IndexMap::new(),
                    fields_withheld: vec![content_key.to_string()],
                    override_declined: true,
                    event_type: "gate_timeout".to_string(),
                    category: None,
                    fact_key: None,
                })
                .await?;
            let _ = handle.emit(
                "gate_timeout",
                serde_json::json!({ "focus_run_id": focus_run_id }),
            );
            return Ok(Gate3Result {
                blocked: true,
                timeout: true,
                plain_language: Some(
                    "Privacy review failed. Content blocked. Please try again.".to_string(),
                ),
                ..Gate3Result::default()
            });
        }

        // PF returned an error (model unavailable, bad GGUF, poisoned mutex,
        // bad span, rc != 0): fail closed (items.id=613). The panic arm above
        // is matched first, so the mapper only sees a non-panic result here.
        // Not a timeout: no gate_timeout event, timeout stays false.
        // (classify_chunked maps each chunk's result through classify_outcome.)
        ChunkedOutcome::Entities(entities) => entities,
        ChunkedOutcome::Failed { reason } => {
            return pf_error_block(
                logger,
                action_id,
                focus_run_id,
                execution_tier,
                content_key,
                &reason,
                provider,
            )
            .await;
        }

        // items.id=923: over MAX_REVIEW_BYTES. Nothing was classified, so
        // nothing passes. Not a timeout and not a classifier error.
        ChunkedOutcome::TooLong => {
            return pf_too_long_block(
                logger,
                action_id,
                focus_run_id,
                execution_tier,
                content_key,
                provider,
            )
            .await;
        }
    };

    // items.id=933 (M2): the spans raised by source join the filter's spans here,
    // before the partition, so they are settled, asked and removed exactly as the
    // filter's are.
    let (entities, merged_sources) = merge_source_spans(content_text, entities, source_spans);
    let source_spans = merged_sources.as_slice();

    // items.id=406 (decisions.id=756/757): partition entities into those
    // with an already-made prior decision (silently reapplied, still
    // disclosure-logged) and those that genuinely need interactive review.
    // Must happen BEFORE the zero-spans check and span/tier assembly below
    // -- only the needs-review subset should ever become a ConsentSpanItem
    // in the emitted payload, and an all-auto-resolved batch may mean
    // nothing left to review even when PF returned entities.
    // items.id=923 (F1): the severity and destination rule decided BEFORE the
    // partition, so a span on content this rule forces to High is settled only by
    // the user's answer to this review, never by a standing preference.
    let forced_high = !zero_spans_safe_to_auto_approve(
        content_sensitivity_severity,
        destination_risk,
        severity_authoritative,
    );
    let partition = partition_with_rule(
        logger,
        user_id,
        persona_id,
        key_hex,
        action_id,
        focus_run_id,
        execution_tier,
        entities,
        forced_high,
        kept_private,
        source_spans,
        provider,
    )
    .await?;
    if let Some(result) = partition.early_result {
        return Ok(result);
    }
    let entities = partition.needs_review;
    let auto_resolved = partition.auto_resolved;

    // Zero spans, NOT severity/tier-forced: PF found nothing identifiable and
    // there's no independent reason to force review — approve directly.
    // D6-362: gate still fired (field-tracking trigger), nothing to surface to user.
    //
    // FIX (items.id=36): this branch previously fired on `entities.is_empty()`
    // alone, auto-approving BEFORE assign_review_tier's severity/target_tier
    // check ever ran. That silently shipped severity>=3 content (e.g. financial
    // figures outside PF's base taxonomy) with no consent modal at all —
    // contradicting decisions.id=405 Q2's "Medical/Financial always High
    // regardless of PF confidence" rule. The severity/target_tier guard below
    // must stay in sync with assign_review_tier's forced-High condition.
    if entities.is_empty()
        && zero_spans_safe_to_auto_approve(
            content_sensitivity_severity,
            destination_risk,
            severity_authoritative,
        )
    {
        logger
            .write(DisclosureLogEntry {
                action_id: action_id.to_string(),
                focus_run_id: focus_run_id.to_string(),
                execution_tier,
                abstraction_tier: None,
                provider: provider.map(str::to_owned),
                fields_shared: vec![content_key.to_string()],
                fields_abstracted: IndexMap::new(),
                fields_withheld: vec![],
                override_declined: false,
                event_type: "gate3_pf_no_spans".to_string(),
                category: None,
                fact_key: None,
            })
            .await?;
        return Ok(Gate3Result {
            approved: true,
            ..Gate3Result::default()
        });
    }

    // Non-zero spans, OR zero spans that severity/target_tier force to High:
    // write the audit record, THEN emit the consent payload when it has a span.
    // items.id=923 (F2): a forced-High review with NO span emits nothing. There
    // is no question to answer, so a modal would be an empty interrupt the user
    // could never pass. The result is still pending_consent with empty
    // review_spans and the gate3_pf_no_spans_forced_review row is still written;
    // the executor's Step 13 reads that shape as a block
    // (promotion.sensitive_blocked). No other caller reaches it: the copy
    // review, the outbound review and API Chat pass a placeholder severity with
    // severity_authoritative false, so they are never forced High on zero spans.
    // Write-before-surface invariant: log write must precede emit() — if the write
    // fails (fatal DisclosureLogWriteError), the frontend must not receive the event.
    let spans = build_consent_spans(
        &entities,
        content_sensitivity_severity,
        destination_risk,
        source_spans,
    );
    let no_spans_forced_high = spans.is_empty();

    // items.id=406: payload-level review_tier is now only meaningful for the
    // empty-spans-forced-High case above (no span exists to carry a tier).
    // When spans is non-empty, this is just the worst (most restrictive)
    // tier among them -- the frontend groups rows by each span's own
    // review_tier, not this field, for everything except that edge case.
    let overall_review_tier = spans
        .iter()
        .map(|s| tier_rank(&s.review_tier))
        .max()
        .map(rank_to_tier)
        .unwrap_or(ReviewTier::High); // reaching here with empty spans is always forced-High

    let review_spans = spans.clone();
    let payload = ConsentRequestPayload {
        focus_run_id: focus_run_id.to_owned(),
        focus_name: focus_name.to_owned(),
        review_tier: overall_review_tier,
        spans,
    };

    logger
        .write(DisclosureLogEntry {
            action_id: action_id.to_string(),
            focus_run_id: focus_run_id.to_string(),
            execution_tier,
            abstraction_tier: None,
            provider: provider.map(str::to_owned),
            fields_shared: vec![],
            fields_abstracted: IndexMap::new(),
            fields_withheld: vec![content_key.to_string()],
            override_declined: false,
            event_type: if no_spans_forced_high {
                "gate3_pf_no_spans_forced_review".to_string()
            } else {
                "gate3_consent_pending".to_string()
            },
            category: None,
            fact_key: None,
        })
        .await?;

    if emits_consent_request(&payload) {
        let _ = handle.emit("consent_request", &payload);
    }

    Ok(Gate3Result {
        pending_consent: true,
        // items.id=501 slice 2: the spans NOT in this payload because they
        // were silently resolved. A caller that SENDS the text (the outbound
        // review, API Chat) applies them with the user's answers. The executor's
        // Step 13 does not: a Gate 3 decision changes nothing the next step
        // receives (items.id=923, F3; see the header).
        auto_resolved,
        review_spans,
        ..Gate3Result::default()
    })
}

// ---------------------------------------------------------------------------
// items.id=406 (decisions.id=756/757): fact-identity persistence cascade
// ---------------------------------------------------------------------------

/// Result of partitioning one PF pass's entities by prior-decision lookup.
struct PartitionOutcome {
    /// Entities that still need interactive review, paired with whatever
    /// fact_key (if any) gate3 resolved for them -- carried into
    /// `ConsentSpanItem.fact_key` so a future decision can be found again.
    needs_review: Vec<(PfEntityDecoded, Option<String>)>,
    /// `Some` only when EVERY entity in this pass was silently reapplied
    /// (never `Some` when `entities` was empty to begin with -- that case
    /// is left to gate3_with_pf's existing zero-spans handling unchanged).
    early_result: Option<Gate3Result>,
    /// items.id=501 slice 2: every span silently reapplied in this pass, with
    /// offsets -- attached to whatever Gate3Result the caller returns
    /// (early_result already carries it; the pending_consent path attaches
    /// it itself).
    auto_resolved: Vec<AutoResolvedSpan>,
}

/// Resolves one entity's stable fact identity via the three-layer
/// deterministic cascade (decisions.id=757): Layer 1 content-hash -> Layer 2
/// within-conversation coreference -> Layer 3 entity_facts match. `None` if
/// none of the three resolve it -- the fact is treated as brand new
/// (unchanged fallback: always ask).
/// How a fact key was found. `CorefOtherText` (M-8, handoff 4 task 10): Layer 2
/// merged this span with an earlier mention whose text is a different value, so
/// a remembered release must not be reapplied to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyOrigin {
    SameValue,
    CorefOtherText,
}

async fn resolve_fact_key(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    entity: &PfEntityDecoded,
    prior_mentions: &[coref::PfFactMention],
) -> Option<(String, KeyOrigin)> {
    // Layer 1: stable content-hash identity (fact_identity.rs).
    if let Some(canonical) = fact_identity::canonicalize_fact(&entity.label, &entity.span_text) {
        return Some((
            fact_identity::fact_hash(&entity.label, &canonical),
            KeyOrigin::SameValue,
        ));
    }

    // Layer 2: within-conversation coreference (coref.rs), scoped to this
    // focus_run_id via `prior_mentions` (already loaded by the caller).
    if let Some((fact_key, same)) =
        coref::resolve_within_conversation_checked(prior_mentions, &entity.label, &entity.span_text)
    {
        let origin = if same {
            KeyOrigin::SameValue
        } else {
            KeyOrigin::CorefOtherText
        };
        return Some((fact_key, origin));
    }

    // Layer 3: entity_facts value match (fact_identity.rs). Gracefully
    // degrades to unresolved on any DB error -- this is an optimization
    // layer, not a privacy control; "ask" is always the safe fallback.
    match fact_identity::resolve_against_entity_facts(
        user_id,
        persona_id,
        key_hex,
        &entity.label,
        &entity.span_text,
    )
    .await
    {
        Ok(resolved) => resolved.map(|k| (k, KeyOrigin::SameValue)),
        Err(e) => {
            log::warn!(
                "gate3: Layer 3 entity_facts resolution failed, treating as unresolved: {e}"
            );
            None
        }
    }
}

/// items.id=1089: where this review's text goes. The copy review is known by its
/// run key, which the server mints; every other review by the provider it named.
fn destination_of<'a>(focus_run_id: &str, provider: Option<&'a str>) -> Destination<'a> {
    if focus_run_id.starts_with(crate::persistence::output_store::COPY_REVIEW_RUN_ID_PREFIX) {
        Destination::Copy
    } else {
        provider.map_or(Destination::Unnamed, Destination::Provider)
    }
}

/// The Persona's saved answer for `fact_key` at `destination`. items.id=1089: for
/// a slash date of unknown order, a keep-private saved under either ISO reading
/// counts too.
async fn saved_answer(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    fact_key: &str,
    entity: &PfEntityDecoded,
    destination: Destination<'_>,
) -> Result<
    Option<crate::persistence::personal_store::StandingPreference>,
    crate::persistence::personal_store::PersonalStoreError,
> {
    use crate::persistence::personal_store::find_remembered_answer;
    let found = find_remembered_answer(user_id, persona_id, key_hex, fact_key, destination).await?;
    if found.is_some() {
        return Ok(found);
    }
    for other in fact_identity::both_date_readings(&entity.label, &entity.span_text) {
        let found =
            find_remembered_answer(user_id, persona_id, key_hex, &other, destination).await?;
        if found.as_ref().is_some_and(|f| is_keep_private(&f.decision)) {
            return Ok(found);
        }
    }
    Ok(None)
}

/// items.id=1089: true when a saved answer or an answer of this run keeps any of
/// `members` private. A failed lookup counts as no (the span is then asked).
async fn any_member_kept_private(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    members: &[SourceMember],
    prior_mentions: &[coref::PfFactMention],
) -> bool {
    for m in members {
        let entity = PfEntityDecoded {
            start_byte: 0,
            end_byte: m.text.len(),
            score: 1.0,
            label: m.label.clone(),
            span_text: m.text.clone(),
        };
        let key = match &m.fact_key {
            Some(k) => k.clone(),
            None => {
                match resolve_fact_key(user_id, persona_id, key_hex, &entity, prior_mentions).await
                {
                    Some((k, _)) => k,
                    None => continue,
                }
            }
        };
        if let Ok(Some(p)) = saved_answer(
            user_id,
            persona_id,
            key_hex,
            &key,
            &entity,
            Destination::Unnamed,
        )
        .await
        {
            if is_keep_private(&p.decision) {
                return true;
            }
        }
        if let Ok(Some(p)) = crate::persistence::output_store::find_consent_decision_for_fact(
            user_id,
            persona_id,
            key_hex,
            focus_run_id,
            &key,
        )
        .await
        {
            if is_keep_private(&p.decision) {
                return true;
            }
        }
    }
    false
}

/// True if `decision` is the blocking choice ("nothing leaves for this
/// fact"). Matches the string values write_element_consent_decisions_conn
/// and this module's own auto-reapply writer both use.
fn is_keep_private(decision: &str) -> bool {
    decision == "keep_private"
}

/// A remembered answer: decision, suggestion, the user's text, and where it
/// came from.
type PriorAnswer = (String, Option<String>, Option<String>, Remembered);

/// What was answered before for this fact. In order (items.id=1089): keep private,
/// saved or given in this run; the user's answer in this run for this destination;
/// the saved answer for it; a saved answer this run already reapplied.
/// items.id=1035: a release given in this run goes only to the provider it was
/// given for. A lookup that fails means ask.
async fn prior_answer(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    fact_key: &str,
    entity: &PfEntityDecoded,
    destination: Destination<'_>,
) -> Option<PriorAnswer> {
    let saved =
        match saved_answer(user_id, persona_id, key_hex, fact_key, entity, destination).await {
            Ok(found) => found,
            Err(e) => {
                log::warn!("gate3: saved-answer query failed, treating as unresolved: {e}");
                return None;
            }
        };
    let saved: Option<PriorAnswer> = saved.map(|p| {
        (
            p.decision,
            p.suggestion_text,
            p.user_modified_text,
            Remembered::Standing,
        )
    });
    if let Some(p) = saved.as_ref().filter(|p| is_keep_private(&p.0)) {
        if let Err(e) = crate::persistence::personal_store::note_answer_detail(
            user_id,
            persona_id,
            key_hex,
            fact_key,
            &entity.span_text,
        )
        .await
        {
            log::warn!("gate3: could not record the kept detail's text: {e}");
        }
        return Some(p.clone());
    }

    let run = match crate::persistence::output_store::find_consent_decision_for_fact(
        user_id,
        persona_id,
        key_hex,
        focus_run_id,
        fact_key,
    )
    .await
    {
        Ok(found) => found,
        Err(e) => {
            log::warn!("gate3: conversation-scoped prior-decision query failed: {e}");
            return saved;
        }
    };
    // items.id=924: a row of this run the user did not write (an auto-reapplied
    // one) is a remembered decision, not the user's answer.
    let run: Option<PriorAnswer> = run.map(|p| {
        let origin = if p.user_written {
            Remembered::ThisRun
        } else {
            Remembered::Standing
        };
        (p.decision, p.suggestion_text, p.user_modified_text, origin)
    });
    let run = match (destination, run) {
        (Destination::Provider(to), Some(p)) if !is_keep_private(&p.0) => {
            match crate::persistence::output_store::list_user_answers_for_fact(
                user_id,
                persona_id,
                key_hex,
                focus_run_id,
                fact_key,
            )
            .await
            {
                Ok(answers) => release_for_provider(answers, to),
                Err(e) => {
                    log::warn!("gate3: run-answer query failed, asking again: {e}");
                    return None;
                }
            }
        }
        (_, run) => run,
    };
    match run {
        Some(p) if p.3 == Remembered::ThisRun => Some(p),
        run => saved.or(run),
    }
}

/// The newest of the user's answers in this run that was given for `provider`.
fn release_for_provider(
    answers: Vec<(
        Option<String>,
        crate::persistence::output_store::PriorFactDecision,
    )>,
    provider: &str,
) -> Option<PriorAnswer> {
    answers
        .into_iter()
        .find(|(given_for, _)| given_for.as_deref() == Some(provider))
        .map(|(_, a)| {
            (
                a.decision,
                a.suggestion_text,
                a.user_modified_text,
                Remembered::ThisRun,
            )
        })
}

/// Today's rule, for the tests that pin it: not forced to High, and the
/// interactive keep-private rule.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn partition_by_prior_decision<L: DisclosureLogger>(
    logger: &L,
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    entities: Vec<PfEntityDecoded>,
) -> Result<PartitionOutcome, DisclosureLogWriteError> {
    partition_with_rule(
        logger,
        user_id,
        persona_id,
        key_hex,
        action_id,
        focus_run_id,
        execution_tier,
        entities,
        false,
        KeptPrivate::StopsContent,
        &[],
        None,
    )
    .await
}

/// items.id=923: the early result of one partition, for tests in other modules
/// (API Chat) that must feed a Gate3Result gate3 really returns.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn partition_early_result_for_test<L: DisclosureLogger>(
    logger: &L,
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    action_id: &str,
    focus_run_id: &str,
    entities: Vec<PfEntityDecoded>,
    forced_high: bool,
    kept_private: KeptPrivate,
) -> Option<Gate3Result> {
    partition_with_rule(
        logger,
        user_id,
        persona_id,
        key_hex,
        action_id,
        focus_run_id,
        1,
        entities,
        forced_high,
        kept_private,
        &[],
        None,
    )
    .await
    .expect("partition")
    .early_result
}

/// Partition one pass's entities by prior decision.
///
/// `forced_high` (items.id=923, F1): the severity and destination rule
/// (zero_spans_safe_to_auto_approve is false) forces this content to the High
/// review. A span is then settled ONLY by the user's answer to this review
/// (output_store::find_review_answer_for_fact); a standing preference never
/// settles it and an auto-reapplied row never counts. Otherwise the standing
/// preference first, then a decision in this run, as before.
#[allow(clippy::too_many_arguments)]
async fn partition_with_rule<L: DisclosureLogger>(
    logger: &L,
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    entities: Vec<PfEntityDecoded>,
    forced_high: bool,
    kept_private: KeptPrivate,
    source_spans: &[SourceSpan],
    provider: Option<&str>,
) -> Result<PartitionOutcome, DisclosureLogWriteError> {
    if entities.is_empty() {
        return Ok(PartitionOutcome {
            needs_review: vec![],
            early_result: None,
            auto_resolved: vec![],
        });
    }

    let prior_mentions = crate::persistence::output_store::load_fact_mentions_for_run(
        user_id,
        persona_id,
        key_hex,
        focus_run_id,
    )
    .await
    .unwrap_or_else(|e| {
        log::warn!("gate3: failed to load prior fact mentions, Layer 2 has nothing to resolve against this call: {e}");
        vec![]
    });

    let mut needs_review = Vec::with_capacity(entities.len());
    let mut auto_resolved_decisions: Vec<String> = Vec::new();
    let mut auto_resolved: Vec<AutoResolvedSpan> = Vec::new();

    for entity in entities {
        // items.id=1087: a span holding a high-risk detail has no identity, so no
        // saved or earlier answer is looked up for it and none can be filed. Only
        // an older keep-private still counts, through its members below.
        let every_time = asked_every_time(&entity.label);
        // items.id=924: a source span that carries its own identity (a device value)
        // uses it; every other span takes the cascade.
        let (mut fact_key, key_origin) = match source_of(&entity, source_spans)
            .and_then(|s| s.fact_key.clone())
        {
            Some(fk) => (Some(fk), KeyOrigin::SameValue),
            None if every_time => (None, KeyOrigin::SameValue),
            None => {
                match resolve_fact_key(user_id, persona_id, key_hex, &entity, &prior_mentions).await
                {
                    Some((fk, origin)) => (Some(fk), origin),
                    None => (None, KeyOrigin::SameValue),
                }
            }
        };

        let destination = destination_of(focus_run_id, provider);
        let prior_decision = match &fact_key {
            None => None,
            // items.id=923 (F1): forced-High content. Only the user's answer to
            // this review settles a span; no saved answer is consulted.
            Some(fk) if forced_high => {
                match crate::persistence::output_store::find_review_answer_for_fact(
                    user_id,
                    persona_id,
                    key_hex,
                    focus_run_id,
                    action_id,
                    fk,
                )
                .await
                {
                    Ok(found) => found.map(|p| {
                        (
                            p.decision,
                            p.suggestion_text,
                            p.user_modified_text,
                            Remembered::ThisRun,
                        )
                    }),
                    Err(e) => {
                        log::warn!(
                            "gate3: review-answer query failed, treating as unresolved: {e}"
                        );
                        None
                    }
                }
            }
            Some(fk) => {
                prior_answer(
                    user_id,
                    persona_id,
                    key_hex,
                    focus_run_id,
                    fk,
                    &entity,
                    destination,
                )
                .await
            }
        };

        // M-8 (handoff 4 task 10): coreference merged this span with a different
        // value ("Mary Smith" with "John Smith", "40 Oak Street" with "12 Main
        // Street"). Only keep-private carries over, because withholding more
        // never sends anything; any other remembered answer is dropped, and so is
        // the borrowed key, so the user is asked about this value and the answer
        // is not filed under the other value's key.
        let prior_decision = if key_origin == KeyOrigin::CorefOtherText {
            match prior_decision {
                Some(p) if is_keep_private(&p.0) => Some(p),
                _ => {
                    log::info!(
                        "gate3: coreference matched a different value in category {}; asking again",
                        entity.label
                    );
                    fact_key = None;
                    None
                }
            }
        } else {
            prior_decision
        };

        // items.id=924: the span's allowed answers decide what a remembered decision
        // may do (allowed_answers::admit_remembered): applied, applied as keep
        // private (no release allowed), or not applied and the span asked again.
        let allowed = allowed_of(&entity, source_spans);
        // items.id=1089: a joined span holding a detail the user keeps private is
        // kept private whole. Never under forced-High, where only the user's answer
        // to this review settles a span (and no source span reaches it).
        let mut members =
            source_of(&entity, source_spans).map_or_else(Vec::new, |s| s.members.clone());
        if every_time {
            members.extend(HIGH_RISK_EARLIER_LABELS.map(|label| SourceMember {
                label: label.to_owned(),
                text: entity.span_text.clone(),
                fact_key: None,
            }));
        }
        let member_keeps_private = !forced_high
            && any_member_kept_private(
                user_id,
                persona_id,
                key_hex,
                focus_run_id,
                &members,
                &prior_mentions,
            )
            .await;
        let prior_decision = if member_keeps_private {
            Some(("keep_private".to_owned(), None, None, Remembered::Standing))
        } else {
            prior_decision
        };
        let prior_decision = prior_decision.and_then(|(decision, suggestion, modified, origin)| {
            match admit_remembered(
                allowed,
                origin,
                &decision,
                suggestion.as_deref(),
                modified.as_deref(),
                &entity.span_text,
            ) {
                Admission::Apply => Some((decision, suggestion, modified)),
                Admission::KeepPrivate => Some(("keep_private".to_owned(), None, None)),
                Admission::AskAgain => None,
            }
        });

        match prior_decision {
            Some((decision, suggestion_text, user_modified_text)) => {
                // Silent reapplication -- still logged, every time (D6-198
                // append-only invariant; NOT skipping the check).
                logger
                    .write(DisclosureLogEntry {
                        action_id: action_id.to_string(),
                        focus_run_id: focus_run_id.to_string(),
                        execution_tier,
                        abstraction_tier: None,
                        provider: provider.map(str::to_owned),
                        fields_shared: vec![],
                        fields_abstracted: IndexMap::new(),
                        fields_withheld: vec![],
                        override_declined: false,
                        event_type: "gate3_fact_reapplied".to_string(),
                        category: Some(entity.label.clone()),
                        fact_key: fact_key.clone(),
                    })
                    .await?;

                // Best-effort audit row -- disclosure_log above is the
                // fatal-path write; a failure here doesn't block the gate.
                // items.id=1089: not when a member decided. The row is filed
                // under the whole span's key, and would keep the outer value
                // private where the kept detail is not in it.
                if let Some(fk) = fact_key.as_ref().filter(|_| !member_keeps_private) {
                    if let Err(e) =
                        crate::persistence::output_store::write_auto_reapplied_consent_decision(
                            user_id,
                            persona_id,
                            key_hex,
                            focus_run_id,
                            &decision,
                            suggestion_text.as_deref(),
                            user_modified_text.as_deref(),
                            &entity.label,
                            fk,
                            &entity.span_text,
                        )
                        .await
                    {
                        log::warn!("gate3: failed to write auto-reapplied consent_decisions audit row: {e}");
                    }
                }

                auto_resolved.push(AutoResolvedSpan {
                    start_byte: u32::try_from(entity.start_byte).unwrap_or(u32::MAX),
                    end_byte: u32::try_from(entity.end_byte).unwrap_or(u32::MAX),
                    decision: decision.clone(),
                    suggestion_text: suggestion_text.clone(),
                    user_modified_text: user_modified_text.clone(),
                    allowed,
                });
                auto_resolved_decisions.push(decision);
            }
            None => {
                // Genuinely new (or unresolved) fact -- record a mention
                // (best-effort) so a LATER span in this same conversation
                // can coref against it even before this one is decided,
                // then surface it for interactive review.
                if let Some(fk) = &fact_key {
                    if let Err(e) = crate::persistence::output_store::insert_fact_mention(
                        user_id,
                        persona_id,
                        key_hex,
                        focus_run_id,
                        &entity.label,
                        fk,
                        &entity.span_text,
                    )
                    .await
                    {
                        log::warn!("gate3: failed to record pf_fact_mentions row: {e}");
                    }
                }
                needs_review.push((entity, fact_key));
            }
        }
    }

    let early_result = if needs_review.is_empty() {
        // Every entity in this pass was silently reapplied. Mirrors the
        // interactive flow's own "run stops if ALL kept private, continues
        // otherwise" rule (PRIVACY_GUARDIAN_GATE_SPEC.md post-decision
        // state) -- applied here since there is no interactive summary to
        // show for an all-auto-resolved pass.
        // items.id=923 (F14): a caller that removes kept-private spans from the
        // text it sends (KeptPrivate::RemovesSpans) gets them as an approval to
        // apply, exactly as a live keep_private answer is applied.
        let all_kept_private = auto_resolved_decisions.iter().all(|d| is_keep_private(d));
        Some(
            if all_kept_private && kept_private == KeptPrivate::StopsContent {
                Gate3Result {
                    blocked: true,
                    plain_language: Some(
                        "This content was kept private based on your earlier decision for this \
                     information. You can use the local AI only."
                            .to_string(),
                    ),
                    auto_resolved: auto_resolved.clone(),
                    ..Gate3Result::default()
                }
            } else {
                Gate3Result {
                    approved: true,
                    auto_resolved: auto_resolved.clone(),
                    ..Gate3Result::default()
                }
            },
        )
    } else {
        None
    };

    Ok(PartitionOutcome {
        needs_review,
        early_result,
        auto_resolved,
    })
}

// ---------------------------------------------------------------------------
// Span assembly helpers
// ---------------------------------------------------------------------------

fn build_consent_spans(
    entities: &[(PfEntityDecoded, Option<String>)],
    content_sensitivity_severity: u8,
    destination_risk: u8,
    source_spans: &[SourceSpan],
) -> Vec<ConsentSpanItem> {
    // items.id=933: a span raised by source carries its own suggestion (the field's
    // abstraction at the step's tier); a filter span keeps the category's.
    // items.id=924: looked up by offsets AND label (source_of), so a source span of
    // any category carries its own suggestion and allowed answers.
    let suggestion = |e: &PfEntityDecoded| -> Option<String> {
        match source_of(e, source_spans) {
            Some(s) => s.suggestion.clone(),
            None => generalization_suggestion(&e.label),
        }
    };
    let mut spans: Vec<ConsentSpanItem> = entities
        .iter()
        .map(|(e, fact_key)| ConsentSpanItem {
            span_id: Uuid::new_v4().to_string(),
            category: e.label.clone(),
            user_label: taxonomy_label(&e.label),
            original_text: e.span_text.clone(),
            suggestion: suggestion(e),
            start_byte: e.start_byte,
            end_byte: e.end_byte,
            score: e.score,
            review_tier: assign_review_tier_for_span(
                e,
                content_sensitivity_severity,
                destination_risk,
            ),
            // items.id=406: resolved by partition_by_prior_decision before
            // this span was ever created (a resolved-and-matched fact would
            // have been auto-reapplied there instead, never reaching here)
            // -- echoed to the frontend so a future decision can be found.
            fact_key: fact_key.clone(),
            allowed: allowed_of(e, source_spans),
            same_as: None,
        })
        .collect();
    mark_same_details(&mut spans);
    spans
}

/// items.id=1087: spans holding one high-risk detail are one question. The mark is a
/// number inside this review, made from no value, and nothing is filed under it. A
/// span that holds more than the detail differs and is asked by itself.
fn mark_same_details(spans: &mut [ConsentSpanItem]) {
    let keys: Vec<Option<(&str, String)>> = spans
        .iter()
        .map(|s| {
            if s.category == HELD_FACT_CATEGORY {
                return Some((HELD_FACT_CATEGORY, s.original_text.to_lowercase()));
            }
            high_risk_kind(&s.category).map(|kind| {
                (
                    kind.id(),
                    high_risk::same_detail_key(kind, &s.original_text),
                )
            })
        })
        .collect();
    let mut places: IndexMap<&(&str, String), Vec<usize>> = IndexMap::new();
    for (i, key) in keys.iter().enumerate() {
        if let Some(key) = key {
            places.entry(key).or_default().push(i);
        }
    }
    let repeated = places.values().filter(|at| at.len() > 1);
    for (n, at) in repeated.enumerate() {
        for &i in at {
            spans[i].same_as = Some(format!("same:{n}"));
        }
    }
}

/// items.id=923 (F2): whether gate3 surfaces a consent_request for this
/// payload. Only a payload with at least one span asks the user anything; the
/// forced-High review with no span is returned as pending_consent with empty
/// review_spans and never emitted.
fn emits_consent_request(payload: &ConsentRequestPayload) -> bool {
    !payload.spans.is_empty()
}

/// True only when PF returning zero spans is safe to auto-approve without a
/// consent gate: severity and destination_risk must both be below the
/// High-forcing thresholds used by `assign_review_tier_for_span`. Kept in
/// sync with that function's `destination_risk >= 3 ||
/// content_sensitivity_severity >= 3` condition — this is the
/// entities-independent half of the same rule (items.id=36).
///
/// `severity_authoritative` is false only for callers with no PersonalTrack
/// to consult -- content_sensitivity_severity is a fixed placeholder value
/// for them, not a real assessment (see request_chat_copy_gate3_review in
/// commands/consent.rs). For those
/// callers, a live destination_risk alone must not force the High-tier
/// consent gate on zero PF spans -- that produced an empty, uninformative
/// interrupt (items.id=458, corrected scope of the earlier decisions.id=799,
/// per decisions.id=804).
/// The severity check stays live regardless of this flag, as a defensive
/// floor. The main Focus-execution path (executor.rs, real per-field
/// severity from compute_step_sensitivity) always passes true and is
/// unaffected.
fn zero_spans_safe_to_auto_approve(
    content_sensitivity_severity: u8,
    destination_risk: u8,
    severity_authoritative: bool,
) -> bool {
    !(content_sensitivity_severity >= 3 || (severity_authoritative && destination_risk >= 3))
}

/// items.id=406 (decisions.id=754): assigns ONE span's own review tier,
/// independent of every other span in the same batch. Previously
/// (`assign_review_tier`) this was computed once for the whole entity slice
/// -- Low tier required EVERY span to individually clear the threshold, so
/// one Medium-confidence span silently downgraded every other span's
/// section too. The three-section review screen needs each fact
/// independently assigned (fact profile x destination profile), so each
/// span is now evaluated entirely on its own, sharing only the two
/// call-level inputs (content severity, destination risk) that are
/// genuinely shared across the whole piece of content.
fn assign_review_tier_for_span(
    entity: &PfEntityDecoded,
    content_sensitivity_severity: u8,
    destination_risk: u8,
) -> ReviewTier {
    // High: Medical/Financial context, high-risk destination, or low-confidence span.
    if destination_risk >= 3 || content_sensitivity_severity >= 3 {
        return ReviewTier::High;
    }
    if entity.score < MEDIUM_SCORE_THRESHOLD {
        return ReviewTier::High;
    }
    // Low: high-confidence AND a structural PII category.
    if entity.score >= LOW_SCORE_THRESHOLD && LOW_TIER_CATEGORIES.contains(&entity.label.as_str()) {
        return ReviewTier::Low;
    }
    ReviewTier::Medium
}

/// Ordering helper for `ConsentRequestPayload.review_tier`'s "worst tier
/// across all spans" fallback (items.id=406) -- Low < Medium < High.
fn tier_rank(tier: &ReviewTier) -> u8 {
    match tier {
        ReviewTier::Low => 0,
        ReviewTier::Medium => 1,
        ReviewTier::High => 2,
    }
}

fn rank_to_tier(rank: u8) -> ReviewTier {
    match rank {
        0 => ReviewTier::Low,
        1 => ReviewTier::Medium,
        _ => ReviewTier::High,
    }
}

/// Human-readable display label for a Privacy Filter category. Must match
/// PRIVACY_GUARDIAN_GATE_SPEC.md's taxonomy table verbatim — that spec is
/// locked/authoritative; this function conforms to it, not the reverse.
fn taxonomy_label(category: &str) -> String {
    if let Some(kind) = high_risk_kind(category) {
        return high_risk_words(kind).0.to_owned();
    }
    match category {
        "private_person" => "Name or identity",
        "private_address" => "Address or location",
        "private_email" => "Email address",
        "private_phone" => "Phone number",
        "private_url" => "Personal web address",
        "private_date" => "Personal date",
        "account_number" => "Account number",
        "secret" => "Sensitive value",
        // items.id=933: placeholder wording, Chat-BRAND's. items.id=952: "Saved"
        // tells it apart from what the user typed in this request.
        CARRIED_FIELD_CATEGORY => "Saved personal detail",
        // items.id=1087: CHAT-BRAND REVIEW.
        HELD_FACT_CATEGORY => "Kept on this computer",
        // items.id=924: placeholder wording, Chat-BRAND's.
        DEVICE_FIELD_CATEGORY => "Device detail",
        _ => "Sensitive information",
    }
    .to_owned()
}

/// Pre-populated generalization suggestion for a category.
/// None → no rule matches → frontend renders editable placeholder (IPC flag 3).
fn generalization_suggestion(category: &str) -> Option<String> {
    let s = match category {
        "private_person" => "[person]",
        "private_address" => "[address]",
        "private_email" => "[email address]",
        "private_phone" => "[phone number]",
        "private_url" => "[web address]",
        "private_date" => "[date]",
        "account_number" => "[account number]",
        "secret" => "[sensitive value]",
        _ => return None,
    };
    Some(s.to_owned())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conductor::privacy::privacy_filter::{classify_outcome, PfEntityDecoded, PfOutcome};

    fn entity(score: f32, label: &str) -> PfEntityDecoded {
        PfEntityDecoded {
            start_byte: 0,
            end_byte: 5,
            score,
            label: label.to_owned(),
            span_text: "test".to_owned(),
        }
    }

    // -- PF classifier error fails closed (items.id=613) ----------------------
    // gate3_with_pf needs a tauri::AppHandle, so the arm is tested through the
    // mapper and the handle-free helper it dispatches to.

    #[tokio::test]
    async fn classifier_error_goes_through_the_mapper_to_a_fail_closed_block() {
        use crate::conductor::privacy::logger::TestLogger;

        // The shapes run_classify_blocking_sync returns on failure.
        for msg in [
            "Privacy Filter unavailable",
            "Privacy Filter mutex poisoned: poisoned lock",
            "pf_classify failed (rc=-1): bad model",
            "span end 4 is before start 5",
        ] {
            let PfOutcome::Failed { reason } = classify_outcome(Ok(Err(msg.to_owned()))) else {
                panic!("classifier error must map to Failed: {msg}");
            };

            let logger = TestLogger::new();
            let result = pf_error_block(&logger, "step-1", "run-1", 2, "msg-1", &reason, None)
                .await
                .unwrap();

            assert!(result.blocked);
            assert!(!result.approved);
            assert!(!result.pending_consent);
            assert!(!result.timeout, "a classifier error is not a timeout");
            assert_eq!(
                result.plain_language.as_deref(),
                Some("Privacy review failed. Content blocked. Please try again.")
            );

            let entries = logger.entries();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].event_type, "gate3_pf_error_block");
            assert_eq!(entries[0].fields_withheld, vec!["msg-1".to_string()]);
            assert!(entries[0].fields_shared.is_empty());
            assert!(entries[0].override_declined);
            assert!(
                entries
                    .iter()
                    .all(|e| e.event_type != "gate3_promotion_approved"
                        && e.event_type != "gate_timeout"),
                "the old fail-open approval and the timeout event must not be written"
            );
        }
    }

    #[tokio::test]
    async fn pf_error_block_does_not_depend_on_severity_or_tier() {
        // The old arm approved below severity 3 / target tier 2; the helper
        // takes neither, so no input can reach an approval.
        use crate::conductor::privacy::logger::TestLogger;
        let logger = TestLogger::new();
        let result = pf_error_block(&logger, "s", "r", 1, "k", "rc=-1", None)
            .await
            .unwrap();
        assert!(result.blocked && !result.approved);
    }

    #[tokio::test]
    async fn pf_unavailable_block_blocks_and_logs_without_approving() {
        use crate::conductor::privacy::logger::TestLogger;
        let logger = TestLogger::new();
        let result = pf_unavailable_block(&logger, "step-1", "run-1", 2, "msg-1", None)
            .await
            .unwrap();
        assert!(result.blocked && !result.approved && !result.pending_consent);
        assert!(!result.timeout);
        assert_eq!(
            result.plain_language.as_deref(),
            Some("The privacy check is unavailable, so this content was not shared.")
        );
        let entries = logger.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event_type, "gate3_pf_unavailable_block");
        assert_eq!(entries[0].fields_withheld, vec!["msg-1".to_string()]);
        assert!(entries[0].fields_shared.is_empty());
        assert!(entries[0].override_declined);
    }

    #[tokio::test]
    async fn pf_unavailable_block_propagates_log_write_failure() {
        use crate::conductor::privacy::logger::FailLogger;
        let result = pf_unavailable_block(&FailLogger, "s", "r", 2, "k", None).await;
        assert!(result.is_err());
    }

    // -- Release wiring (items.id=618) ---------------------------------------
    // Run with: QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1 cargo test --release --lib
    // They prove gate3() itself reaches the block, not just the helper.

    #[cfg(all(not(debug_assertions), not(privacy_filter_available)))]
    async fn release_gate3(
        logger: &crate::conductor::privacy::logger::TestLogger,
        target_tier: u8,
    ) -> Gate3Result {
        gate3(
            logger,
            "step-1",
            "run-1",
            "Test Focus",
            "msg-1",
            "test content",
            0,
            target_tier,
            ExternalAccess::Unrestricted,
            2,
            None,
            None,
            true,
            "",
            "",
            "",
            crate::conductor::privacy::gate3::KeptPrivate::StopsContent,
            &[],
            None,
        )
        .await
        .unwrap()
    }

    #[cfg(all(not(debug_assertions), not(privacy_filter_available)))]
    #[tokio::test]
    async fn release_without_pf_blocks_external_promotion_with_no_handle() {
        use crate::conductor::privacy::logger::TestLogger;
        let logger = TestLogger::new();
        let result = release_gate3(&logger, 2).await;
        assert!(result.blocked && !result.approved && !result.pending_consent);
        let entries = logger.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event_type, "gate3_pf_unavailable_block");
        assert!(entries[0].fields_shared.is_empty());
        assert!(entries
            .iter()
            .all(|e| e.event_type != "gate3_promotion_approved"));
    }

    /// A step promotion that stays local (target tier 1, no destination named)
    /// still passes without the filter: nothing leaves the device. Before audit
    /// M-7 this test also stood for the chat copy review, which passes target
    /// tier 1 too; the copy review names destination risk 3 and is now blocked
    /// (release_without_pf_blocks_a_chat_copy_review below).
    #[cfg(all(not(debug_assertions), not(privacy_filter_available)))]
    #[tokio::test]
    async fn release_without_pf_still_approves_a_local_step_promotion() {
        use crate::conductor::privacy::logger::TestLogger;
        let logger = TestLogger::new();
        let result = release_gate3(&logger, 1).await;
        assert!(result.approved && !result.blocked);
        let entries = logger.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event_type, "gate3_promotion_approved");
    }

    /// Audit M-7: the chat copy review's own parameters (target tier 1,
    /// destination risk 3, severity not authoritative) block with
    /// gate3_pf_unavailable_block in a release build without the filter, and
    /// nothing is approved.
    #[cfg(all(not(debug_assertions), not(privacy_filter_available)))]
    #[tokio::test]
    async fn release_without_pf_blocks_a_chat_copy_review() {
        use crate::commands::consent::{COPY_REVIEW_DESTINATION_RISK, COPY_REVIEW_TARGET_TIER};
        use crate::conductor::privacy::logger::TestLogger;
        let logger = TestLogger::new();
        let result = gate3(
            &logger,
            "chat-copy",
            "copy-run",
            "Quiet Rabbit Chat",
            "copy-run",
            "My SSN is 078-05-1120",
            1,
            COPY_REVIEW_TARGET_TIER,
            ExternalAccess::LocalOnly,
            1,
            None,
            Some(COPY_REVIEW_DESTINATION_RISK),
            false,
            "",
            "",
            "",
            crate::conductor::privacy::gate3::KeptPrivate::StopsContent,
            &[],
            None,
        )
        .await
        .unwrap();
        assert!(result.blocked && !result.approved && !result.pending_consent);
        let entries = logger.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event_type, "gate3_pf_unavailable_block");
    }

    /// Audit M-7, in every build: Check 1b's destination test treats the copy
    /// review as leaving the device, and an executor step that stays local
    /// (no destination named) as not.
    #[test]
    fn check_1b_counts_a_named_risky_destination_as_leaving_the_device() {
        use crate::commands::consent::{COPY_REVIEW_DESTINATION_RISK, COPY_REVIEW_TARGET_TIER};
        assert!(leaves_the_device(
            COPY_REVIEW_TARGET_TIER,
            Some(COPY_REVIEW_DESTINATION_RISK)
        ));
        assert!(leaves_the_device(1, Some(2)));
        assert!(leaves_the_device(2, None));
        assert!(leaves_the_device(3, Some(1)));
        assert!(!leaves_the_device(1, None));
        assert!(!leaves_the_device(1, Some(1)));
    }

    #[tokio::test]
    async fn pf_error_block_propagates_log_write_failure() {
        use crate::conductor::privacy::logger::FailLogger;
        let result = pf_error_block(&FailLogger, "s", "r", 2, "k", "rc=-1", None).await;
        assert!(result.is_err());
    }

    // -- zero_spans_safe_to_auto_approve -------------------------------------
    // items.id=36: zero-span PF results must NOT bypass the severity/target_tier
    // forced-High rule. Repro case from calibration testing: financial content
    // ("household income is around $85,000", "$12,000 in credit card debt")
    // tagged content_sensitivity_severity=3 returns zero PF spans because
    // financial/medical context is outside PF's base taxonomy (decisions.id=405
    // Q2) -- that must still force a High-tier consent gate, not auto-approve.

    #[test]
    fn zero_spans_auto_approve_allowed_when_low_severity_and_tier() {
        assert!(zero_spans_safe_to_auto_approve(1, 2, true));
        assert!(zero_spans_safe_to_auto_approve(2, 2, true));
    }

    #[test]
    fn zero_spans_auto_approve_blocked_by_severity_financial_repro() {
        // Repro: "$85,000 household income" / "$12,000 credit card debt" --
        // severity=3 (financial), zero PF spans. Must NOT be auto-approved.
        assert!(!zero_spans_safe_to_auto_approve(3, 2, true));
    }

    #[test]
    fn zero_spans_auto_approve_blocked_by_medical_severity() {
        assert!(!zero_spans_safe_to_auto_approve(4, 2, true));
    }

    #[test]
    fn zero_spans_auto_approve_blocked_by_target_tier() {
        assert!(!zero_spans_safe_to_auto_approve(1, 3, true));
    }

    // items.id=458: callers with no PersonalTrack (request_chat_copy_gate3_review)
    // hardcode content_sensitivity_severity=1
    // and pass severity_authoritative=false -- a live destination_risk alone
    // must no longer force the High-tier gate on zero PF spans for them.
    #[test]
    fn zero_spans_auto_approve_ignores_destination_risk_when_severity_not_authoritative() {
        assert!(zero_spans_safe_to_auto_approve(1, 3, false));
        assert!(zero_spans_safe_to_auto_approve(1, 4, false));
    }

    // The severity check is a defensive floor that stays live regardless of
    // severity_authoritative -- even a placeholder severity of 3+ still blocks.
    #[test]
    fn zero_spans_auto_approve_still_blocked_by_severity_when_not_authoritative() {
        assert!(!zero_spans_safe_to_auto_approve(3, 1, false));
    }

    // -- assign_review_tier_for_span ------------------------------------------
    // items.id=406: refactored from a whole-batch assign_review_tier(entities)
    // to a per-entity assign_review_tier_for_span(entity) -- each span is now
    // evaluated entirely on its own, sharing only the two call-level inputs
    // (content severity, destination risk). "target_tier" in the old tests
    // below is now "destination_risk" -- same >= 3 forced-High semantics,
    // just fed a live per-provider rating instead of a raw category constant.

    #[test]
    fn high_destination_risk_forces_high() {
        let e = entity(0.99, "private_email");
        assert!(matches!(
            assign_review_tier_for_span(&e, 1, 3),
            ReviewTier::High
        ));
    }

    #[test]
    fn medical_severity_forces_high() {
        let e = entity(0.99, "private_email");
        assert!(matches!(
            assign_review_tier_for_span(&e, 3, 2),
            ReviewTier::High
        ));
    }

    #[test]
    fn low_confidence_forces_high() {
        let e = entity(0.65, "private_email");
        assert!(matches!(
            assign_review_tier_for_span(&e, 1, 2),
            ReviewTier::High
        ));
    }

    #[test]
    fn high_confidence_low_tier_category_is_low() {
        let e = entity(0.95, "private_email");
        assert!(matches!(
            assign_review_tier_for_span(&e, 1, 2),
            ReviewTier::Low
        ));
    }

    #[test]
    fn each_span_independent_one_medium_score_does_not_downgrade_a_sibling() {
        // items.id=406's core behavior change: under the old whole-batch
        // assign_review_tier, one Medium-confidence sibling span silently
        // pulled a High-confidence Low-tier-category span down to Medium too
        // (entities.iter().all(...) required EVERY span to individually
        // clear the Low threshold). Each span must now be judged only on its
        // own score/category -- a High-confidence email is Low regardless of
        // what else is in the same PF pass.
        let high_conf_email = entity(0.95, "private_email");
        let medium_conf_phone = entity(0.75, "private_phone");
        assert!(matches!(
            assign_review_tier_for_span(&high_conf_email, 1, 2),
            ReviewTier::Low
        ));
        assert!(matches!(
            assign_review_tier_for_span(&medium_conf_phone, 1, 2),
            ReviewTier::Medium
        ));
    }

    #[test]
    fn contextual_category_is_medium_even_at_high_confidence() {
        let e = entity(0.99, "private_date");
        assert!(matches!(
            assign_review_tier_for_span(&e, 1, 2),
            ReviewTier::Medium
        ));
    }

    #[test]
    fn low_destination_risk_does_not_force_high() {
        // items.id=406 (decisions.id=753): a Low-rated destination (e.g. a
        // cloud_anonymous provider) must not force High the way the old
        // hardcoded target_tier>=3 assumption did for every cloud_frontier provider
        // regardless of its actual posture.
        let e = entity(0.95, "private_email");
        assert!(matches!(
            assign_review_tier_for_span(&e, 1, 1),
            ReviewTier::Low
        ));
    }

    // -- taxonomy_label ------------------------------------------------------

    #[test]
    fn taxonomy_known_categories() {
        assert_eq!(taxonomy_label("private_person"), "Name or identity");
        assert_eq!(taxonomy_label("private_address"), "Address or location");
        assert_eq!(taxonomy_label("private_email"), "Email address");
        assert_eq!(taxonomy_label("private_phone"), "Phone number");
        assert_eq!(taxonomy_label("private_url"), "Personal web address");
        assert_eq!(taxonomy_label("private_date"), "Personal date");
        assert_eq!(taxonomy_label("account_number"), "Account number");
        assert_eq!(taxonomy_label("secret"), "Sensitive value");
    }

    #[test]
    fn taxonomy_unknown_category_fallback() {
        assert_eq!(taxonomy_label("private_ssn"), "Sensitive information");
    }

    // -- generalization_suggestion -------------------------------------------

    #[test]
    fn suggestion_known_categories() {
        assert_eq!(
            generalization_suggestion("private_person"),
            Some("[person]".to_owned())
        );
        assert_eq!(
            generalization_suggestion("private_email"),
            Some("[email address]".to_owned())
        );
        assert_eq!(
            generalization_suggestion("account_number"),
            Some("[account number]".to_owned())
        );
    }

    #[test]
    fn suggestion_unknown_category_is_none() {
        assert_eq!(generalization_suggestion("private_ssn"), None);
    }

    // -- partition_by_prior_decision (items.id=442) ---------------------------
    // Integration-style tests against a real SQLCipher fixture DB (tempdir +
    // QR_DATA_ROOT, same pattern output_store.rs/personal_store.rs already
    // use). partition_by_prior_decision is called directly with a plain
    // Vec<PfEntityDecoded> -- it bypasses PF/AppHandle entirely, so none of
    // the PF-in-CI harness (items.id=451, deferred) is needed here.

    use crate::conductor::privacy::logger::TestLogger;

    const TEST_KEY_HEX: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

    fn entity_with(label: &str, span_text: &str) -> PfEntityDecoded {
        PfEntityDecoded {
            start_byte: 0,
            end_byte: span_text.len(),
            score: 0.95,
            label: label.to_owned(),
            span_text: span_text.to_owned(),
        }
    }

    /// Only valid for Layer-1-hashable categories (private_email,
    /// private_phone, ...) -- see fact_identity.rs. Every fixture entity in
    /// this test group uses one of those, so fact_key is fully deterministic
    /// and never touches Layer 3 (entity_facts).
    fn expected_fact_key(category: &str, span_text: &str) -> String {
        let canonical = fact_identity::canonicalize_fact(category, span_text)
            .expect("test fixtures use Layer-1-hashable categories only");
        fact_identity::fact_hash(category, &canonical)
    }

    #[tokio::test]
    async fn standing_preference_wins_over_conversation_scoped_decision() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "partition-case1-user";
        let persona_id = "partition-case1-persona";
        let focus_run_id = "run-partition-case1";
        let span_text = "case1@example.com";
        let fact_key = expected_fact_key("private_email", span_text);

        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");

        // Standing preference: generalize. Conversation-scoped: keep_private
        // -- deliberately opposite decisions, so whichever wins is provable
        // from early_result (approved vs blocked) alone.
        crate::persistence::personal_store::write_standing_preference(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            &fact_key,
            "private_email",
            "generalize",
            Some("[email address]"),
            None,
        )
        .await
        .expect("write_standing_preference must succeed");

        crate::persistence::output_store::write_auto_reapplied_consent_decision(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "keep_private",
            None,
            None,
            "private_email",
            &fact_key,
            span_text,
        )
        .await
        .expect("write_auto_reapplied_consent_decision must succeed");

        let logger = TestLogger::new();
        let outcome = partition_by_prior_decision(
            &logger,
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            focus_run_id,
            1,
            vec![entity_with("private_email", span_text)],
        )
        .await
        .expect("partition_by_prior_decision must succeed");

        assert!(outcome.needs_review.is_empty());
        let result = outcome
            .early_result
            .expect("all entities were auto-resolved");
        assert!(
            result.approved,
            "standing preference's 'generalize' must win over the conversation-scoped 'keep_private'"
        );
        assert!(!result.blocked);

        assert_eq!(logger.entry_count(), 1);
        let entries = logger.entries();
        assert_eq!(entries[0].event_type, "gate3_fact_reapplied");
        assert_eq!(entries[0].category.as_deref(), Some("private_email"));
        assert_eq!(entries[0].fact_key.as_deref(), Some(fact_key.as_str()));

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // items.id=1089: a keep-private saved under one reading of a slash date (the
    // old month-first key) still counts; a release saved there does not.
    #[tokio::test]
    async fn an_old_date_key_keeps_private_and_never_releases() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let (user_id, persona_id, run) = ("date-user", "date-persona", "run-date");
        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            run,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run");

        for (saved, text, settled) in [
            ("keep_private", "03/04/2026", true),
            ("release_original", "05/06/2026", false),
        ] {
            let iso = if settled { "2026-03-04" } else { "2026-05-06" };
            crate::persistence::personal_store::write_standing_preference(
                user_id,
                persona_id,
                TEST_KEY_HEX,
                &expected_fact_key("private_date", iso),
                "private_date",
                saved,
                None,
                None,
            )
            .await
            .expect("write");
            let outcome = partition_by_prior_decision(
                &TestLogger::new(),
                user_id,
                persona_id,
                TEST_KEY_HEX,
                "step-1",
                run,
                1,
                vec![entity_with("private_date", text)],
            )
            .await
            .expect("partition");
            assert_eq!(outcome.needs_review.is_empty(), settled, "{saved}");
            if settled {
                assert_eq!(outcome.auto_resolved[0].decision, "keep_private");
            }
        }

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    #[tokio::test]
    async fn only_conversation_scoped_decision_is_also_reapplied() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "partition-case2-user";
        let persona_id = "partition-case2-persona";
        let focus_run_id = "run-partition-case2";
        let span_text = "case2@example.com";
        let fact_key = expected_fact_key("private_email", span_text);

        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");

        // No standing preference -- only a conversation-scoped decision.
        crate::persistence::output_store::write_auto_reapplied_consent_decision(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "keep_private",
            None,
            None,
            "private_email",
            &fact_key,
            span_text,
        )
        .await
        .expect("write_auto_reapplied_consent_decision must succeed");

        let logger = TestLogger::new();
        let outcome = partition_by_prior_decision(
            &logger,
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            focus_run_id,
            1,
            vec![entity_with("private_email", span_text)],
        )
        .await
        .expect("partition_by_prior_decision must succeed");

        assert!(outcome.needs_review.is_empty());
        let result = outcome
            .early_result
            .expect("all entities were auto-resolved");
        assert!(result.blocked, "keep_private must reapply as blocked");
        assert!(result.plain_language.is_some());
        assert!(!result.approved);

        assert_eq!(logger.entry_count(), 1);
        assert_eq!(logger.entries()[0].event_type, "gate3_fact_reapplied");

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn neither_exists_routes_to_needs_review_and_records_fact_mention() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "partition-case3-user";
        let persona_id = "partition-case3-persona";
        let focus_run_id = "run-partition-case3";
        let span_text = "case3@example.com";
        let fact_key = expected_fact_key("private_email", span_text);

        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");

        let logger = TestLogger::new();
        let outcome = partition_by_prior_decision(
            &logger,
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            focus_run_id,
            1,
            vec![entity_with("private_email", span_text)],
        )
        .await
        .expect("partition_by_prior_decision must succeed");

        assert!(outcome.early_result.is_none());
        assert_eq!(outcome.needs_review.len(), 1);
        let (returned_entity, returned_fact_key) = &outcome.needs_review[0];
        assert_eq!(returned_entity.label, "private_email");
        assert_eq!(returned_entity.span_text, span_text);
        assert_eq!(returned_fact_key.as_deref(), Some(fact_key.as_str()));
        assert_eq!(logger.entry_count(), 0);

        let mut conn =
            crate::persistence::output_store::open_outputs_db(user_id, persona_id, TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
        let row: (String, String) = sqlx::query_as(
            "SELECT category, original_text FROM pf_fact_mentions \
             WHERE focus_run_id = ? AND fact_key = ?",
        )
        .bind(focus_run_id)
        .bind(&fact_key)
        .fetch_one(&mut conn)
        .await
        .expect("pf_fact_mentions row must exist");
        assert_eq!(row.0, "private_email");
        assert_eq!(row.1, span_text);

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn all_auto_resolved_and_all_keep_private_blocks_early() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "partition-case4-user";
        let persona_id = "partition-case4-persona";
        let focus_run_id = "run-partition-case4";
        let email_text = "case4@example.com";
        let phone_text = "555-100-2000";
        let email_key = expected_fact_key("private_email", email_text);
        let phone_key = expected_fact_key("private_phone", phone_text);

        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");

        for (fact_key, category) in [(&email_key, "private_email"), (&phone_key, "private_phone")] {
            crate::persistence::personal_store::write_standing_preference(
                user_id,
                persona_id,
                TEST_KEY_HEX,
                fact_key,
                category,
                "keep_private",
                None,
                None,
            )
            .await
            .expect("write_standing_preference must succeed");
        }

        let logger = TestLogger::new();
        let outcome = partition_by_prior_decision(
            &logger,
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            focus_run_id,
            1,
            vec![
                entity_with("private_email", email_text),
                entity_with("private_phone", phone_text),
            ],
        )
        .await
        .expect("partition_by_prior_decision must succeed");

        assert!(outcome.needs_review.is_empty());
        let result = outcome
            .early_result
            .expect("all entities were auto-resolved");
        assert!(result.blocked);
        assert!(!result.approved);
        assert_eq!(logger.entry_count(), 2);

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn all_auto_resolved_but_not_all_keep_private_approves_early() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "partition-case5-user";
        let persona_id = "partition-case5-persona";
        let focus_run_id = "run-partition-case5";
        let email_text = "case5@example.com";
        let phone_text = "555-100-3000";
        let email_key = expected_fact_key("private_email", email_text);
        let phone_key = expected_fact_key("private_phone", phone_text);

        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");

        crate::persistence::personal_store::write_standing_preference(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            &email_key,
            "private_email",
            "keep_private",
            None,
            None,
        )
        .await
        .expect("write_standing_preference must succeed");

        crate::persistence::personal_store::write_standing_preference(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            &phone_key,
            "private_phone",
            "generalize",
            Some("[phone number]"),
            None,
        )
        .await
        .expect("write_standing_preference must succeed");

        let logger = TestLogger::new();
        let outcome = partition_by_prior_decision(
            &logger,
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            focus_run_id,
            1,
            vec![
                entity_with("private_email", email_text),
                entity_with("private_phone", phone_text),
            ],
        )
        .await
        .expect("partition_by_prior_decision must succeed");

        assert!(outcome.needs_review.is_empty());
        let result = outcome
            .early_result
            .expect("all entities were auto-resolved");
        assert!(
            result.approved,
            "a mixed auto-resolved batch (not all keep_private) must approve, not block"
        );
        assert!(!result.blocked);
        assert_eq!(logger.entry_count(), 2);

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn mixed_resolved_and_unresolved_only_surfaces_the_unresolved_entity() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "partition-case6-user";
        let persona_id = "partition-case6-persona";
        let focus_run_id = "run-partition-case6";
        let resolved_text = "case6-resolved@example.com";
        let unresolved_text = "case6-unresolved@example.com";
        let resolved_key = expected_fact_key("private_email", resolved_text);
        let unresolved_key = expected_fact_key("private_email", unresolved_text);

        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");

        crate::persistence::personal_store::write_standing_preference(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            &resolved_key,
            "private_email",
            "generalize",
            Some("[email address]"),
            None,
        )
        .await
        .expect("write_standing_preference must succeed");

        let logger = TestLogger::new();
        let outcome = partition_by_prior_decision(
            &logger,
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            focus_run_id,
            1,
            vec![
                entity_with("private_email", resolved_text),
                entity_with("private_email", unresolved_text),
            ],
        )
        .await
        .expect("partition_by_prior_decision must succeed");

        assert!(outcome.early_result.is_none());
        assert_eq!(outcome.needs_review.len(), 1);
        let (returned_entity, returned_fact_key) = &outcome.needs_review[0];
        assert_eq!(returned_entity.span_text, unresolved_text);
        assert_eq!(returned_fact_key.as_deref(), Some(unresolved_key.as_str()));

        assert_eq!(logger.entry_count(), 1);
        assert_eq!(
            logger.entries()[0].fact_key.as_deref(),
            Some(resolved_key.as_str())
        );

        let mut conn =
            crate::persistence::output_store::open_outputs_db(user_id, persona_id, TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM pf_fact_mentions WHERE focus_run_id = ?")
                .bind(focus_run_id)
                .fetch_one(&mut conn)
                .await
                .expect("count query must succeed");
        assert_eq!(
            count.0, 1,
            "only the unresolved entity should get a pf_fact_mentions row"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn partition_by_prior_decision_degrades_gracefully_when_standing_preference_query_fails()
    {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "partition-case7a-user";
        let persona_id = "partition-case7a-persona";
        let focus_run_id = "run-partition-case7a";
        let span_text = "case7a@example.com";

        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");

        // Force personal.db to exist in valid (migrated) form first, then
        // corrupt it on disk -- the next open must fail with a genuine
        // "file is not a database" error, exactly as real disk corruption
        // would, without touching production code.
        crate::persistence::personal_store::find_standing_preference(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "throwaway",
        )
        .await
        .expect("initial query must self-heal-create personal.db");

        let personal_db_path = crate::persistence::migrations::get_data_root()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("personal.db");
        std::fs::write(&personal_db_path, b"not a valid sqlite file").expect("corrupt personal.db");

        let logger = TestLogger::new();
        let outcome = partition_by_prior_decision(
            &logger,
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            focus_run_id,
            1,
            vec![entity_with("private_email", span_text)],
        )
        .await
        .expect("a standing-preference query failure must not be fatal");

        assert!(outcome.early_result.is_none());
        assert_eq!(outcome.needs_review.len(), 1);
        assert_eq!(logger.entry_count(), 0);

        // outputs.db was never touched -- the personal.db failure must not
        // cascade into losing the pf_fact_mentions bookkeeping write.
        let mut conn =
            crate::persistence::output_store::open_outputs_db(user_id, persona_id, TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM pf_fact_mentions WHERE focus_run_id = ?")
                .bind(focus_run_id)
                .fetch_one(&mut conn)
                .await
                .expect("count query must succeed");
        assert_eq!(count.0, 1);

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn partition_by_prior_decision_degrades_gracefully_when_consent_decision_query_fails() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "partition-case7b-user";
        let persona_id = "partition-case7b-persona";
        let focus_run_id = "run-partition-case7b";
        let span_text = "case7b@example.com";

        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");

        // Corrupt outputs.db on disk after it was validly created+migrated.
        // No standing preference is seeded -- personal.db doesn't need to
        // pre-exist, find_standing_preference self-heals it fresh and
        // correctly returns Ok(None). This also exercises
        // load_fact_mentions_for_run's own degradation at the top of the
        // function and insert_fact_mention's best-effort failure, since both
        // hit this same corrupted file.
        let outputs_db_path = crate::persistence::migrations::get_data_root()
            .join("users")
            .join(user_id)
            .join("personas")
            .join(persona_id)
            .join("outputs.db");
        std::fs::write(&outputs_db_path, b"not a valid sqlite file").expect("corrupt outputs.db");

        let logger = TestLogger::new();
        let outcome = partition_by_prior_decision(
            &logger,
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            focus_run_id,
            1,
            vec![entity_with("private_email", span_text)],
        )
        .await
        .expect("a conversation-decision query failure must not be fatal");

        assert!(outcome.early_result.is_none());
        assert_eq!(outcome.needs_review.len(), 1);
        assert_eq!(logger.entry_count(), 0);

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// Entity at explicit offsets, for the auto_resolved-offset tests below.
    fn entity_at(label: &str, span_text: &str, start: usize) -> PfEntityDecoded {
        PfEntityDecoded {
            start_byte: start,
            end_byte: start + span_text.len(),
            score: 0.95,
            label: label.to_owned(),
            span_text: span_text.to_owned(),
        }
    }

    // -- items.id=923: F1 (forced-High provenance) and F14 (kept-private rule) ---

    /// One run with a QR_DATA_ROOT of its own; restores the variable on drop.
    struct Root {
        _dir: tempfile::TempDir,
        saved: Option<String>,
    }
    impl Drop for Root {
        fn drop(&mut self) {
            match self.saved.take() {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }
    fn fresh_root() -> Root {
        let saved = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", dir.path());
        Root { _dir: dir, saved }
    }

    const F_USER: &str = "f1-user";
    const F_PERSONA: &str = "f1-persona";
    const F_RUN: &str = "run-f1";
    const F_ACTION: &str = "draft";
    const F_EMAIL: &str = "case9@example.com";

    async fn f_seed_run() {
        crate::persistence::output_store::test_seed_focus_run(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_RUN,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run");
    }

    fn f_key() -> String {
        expected_fact_key("private_email", F_EMAIL)
    }

    /// The checkpoint lifecycle writes when the run parks at this step (a
    /// parking checkpoint carries purge_after; a periodic one does not).
    async fn f_park_snapshot(action: &str, created_at: &str) {
        let mut c =
            crate::persistence::output_store::open_outputs_db(F_USER, F_PERSONA, TEST_KEY_HEX)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO focus_run_snapshots
             (id, focus_run_id, action_id, phase, checkpoint_hash, purge_after, created_at)
             VALUES (?, ?, ?, 4, 'h', '2099-01-01T00:00:00Z', ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(F_RUN)
        .bind(action)
        .bind(created_at)
        .execute(&mut c)
        .await
        .unwrap();
    }

    /// The user's answer in the review modal (submit_element_consent_decision).
    async fn f_user_answer(span_id: &str, decision: &str) {
        let json = serde_json::json!([{
            "span_id": span_id,
            "decision": decision,
            "suggestion_text": "[email address]",
            "user_modified_text": null,
            "category": "private_email",
            "fact_key": f_key(),
        }])
        .to_string();
        crate::persistence::output_store::write_element_consent_decisions(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_RUN,
            &json,
        )
        .await
        .expect("user answer");
    }

    async fn f_standing(decision: &str) {
        crate::persistence::personal_store::write_standing_preference(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            &f_key(),
            "private_email",
            decision,
            Some("[email address]"),
            None,
        )
        .await
        .expect("standing preference");
    }

    async fn f_partition(forced_high: bool, kept: KeptPrivate) -> PartitionOutcome {
        partition_with_rule(
            &TestLogger::new(),
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_ACTION,
            F_RUN,
            1,
            vec![entity_with("private_email", F_EMAIL)],
            forced_high,
            kept,
            &[],
            None,
        )
        .await
        .expect("partition")
    }

    fn unsettled(o: &PartitionOutcome) -> bool {
        o.early_result.is_none() && o.needs_review.len() == 1 && o.auto_resolved.is_empty()
    }

    // -- M-8 (handoff 4 task 10): a coreference match is not the same value ----

    /// Seeds an earlier mention of `text` in this run and the user's `decision`
    /// on it, then partitions `new_text` of the same category.
    async fn m8_partition(
        category: &str,
        text: &str,
        decision: &str,
        new_text: &str,
    ) -> PartitionOutcome {
        f_seed_run().await;
        crate::persistence::output_store::insert_fact_mention(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_RUN,
            category,
            "fact-m8",
            text,
        )
        .await
        .expect("mention");
        let json = serde_json::json!([{
            "span_id": "s-m8",
            "decision": decision,
            "suggestion_text": null,
            "user_modified_text": null,
            "category": category,
            "fact_key": "fact-m8",
        }])
        .to_string();
        crate::persistence::output_store::write_element_consent_decisions(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_RUN,
            &json,
        )
        .await
        .expect("answer");
        partition_with_rule(
            &TestLogger::new(),
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_ACTION,
            F_RUN,
            1,
            vec![entity_with(category, new_text)],
            false,
            KeptPrivate::StopsContent,
            &[],
            None,
        )
        .await
        .expect("partition")
    }

    #[tokio::test]
    async fn m8_a_release_for_one_surname_holder_does_not_cover_another() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        let o = m8_partition(
            "private_person",
            "John Smith",
            "release_original",
            "Mary Smith",
        )
        .await;
        assert!(
            unsettled(&o),
            "Mary Smith must be asked about: {:?}",
            o.auto_resolved
        );
    }

    #[tokio::test]
    async fn m8_a_release_for_one_street_address_does_not_cover_another() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        let o = m8_partition(
            "private_address",
            "12 Main Street",
            "release_original",
            "40 Oak Street",
        )
        .await;
        assert!(
            unsettled(&o),
            "40 Oak Street must be asked about: {:?}",
            o.auto_resolved
        );
    }

    #[tokio::test]
    async fn m8_the_same_value_again_is_still_reapplied() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        let o = m8_partition(
            "private_person",
            "John Smith",
            "release_original",
            "john  smith",
        )
        .await;
        let r = o
            .early_result
            .expect("the same person, written again, is settled");
        assert_eq!(r.auto_resolved.len(), 1);
        assert_eq!(r.auto_resolved[0].decision, "release_original");
    }

    #[tokio::test]
    async fn m8_keep_private_still_carries_over_a_coreference_match() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        let o = m8_partition("private_person", "John Smith", "keep_private", "Mary Smith").await;
        let r = o.early_result.expect("withholding more is never a leak");
        assert_eq!(r.auto_resolved.len(), 1);
        assert_eq!(r.auto_resolved[0].decision, "keep_private");
    }

    // -- items.id=1035: a remembered release goes only to the provider it was
    // given for (decisions.id=866 point 1) ----------------------------------

    /// The step review's answer for F_EMAIL, as production records it: a review of
    /// `action` for `provider` that asked span "s-given", then the user's answer.
    async fn p_answer(action: &str, provider: &str, decision: &str, remember: bool) {
        use crate::persistence::step_review_store as store;
        let fact_key = p_fact_key();
        let mut conn = crate::persistence::output_store::open_outputs_db_retrying(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
        )
        .await
        .expect("outputs.db");
        let spans = store::StoredSpans {
            asked: vec![store::AskedSpan {
                span_id: "s-given".to_owned(),
                start_byte: 0,
                end_byte: F_EMAIL.len(),
                category: "private_email".to_owned(),
                review_tier: "high".to_owned(),
                allowed: AllowedAnswers::ALL,
            }],
            settled: vec![],
        };
        store::insert_review(
            &mut conn,
            &store::NewReview {
                focus_run_id: F_RUN,
                action_id: action,
                prompt_sha: &"0".repeat(64),
                prompt_len: F_EMAIL.len(),
                spans: &spans,
                counts: store::Counts::default(),
                outcome: store::ReviewOutcome::Pending,
                reason: None,
                outbound_sha: None,
                outbound_len: None,
                provider_id: Some(provider),
            },
        )
        .await
        .expect("review row");
        drop(conn);
        let json = serde_json::json!([{
            "span_id": "s-given",
            "decision": decision,
            "suggestion_text": null,
            "user_modified_text": null,
            "category": "private_email",
            "fact_key": fact_key,
            "remember": if remember { "this" } else { "no" },
        }])
        .to_string();
        crate::persistence::output_store::write_element_consent_decisions(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_RUN,
            &json,
        )
        .await
        .expect("answer");
    }

    fn p_fact_key() -> String {
        let canonical =
            fact_identity::canonicalize_fact("private_email", F_EMAIL).expect("canonical");
        fact_identity::fact_hash("private_email", &canonical)
    }

    /// The step review's partition of F_EMAIL for `action` going to `provider`.
    async fn p_partition(action: &str, provider: &str) -> PartitionOutcome {
        partition_with_rule(
            &TestLogger::new(),
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            action,
            F_RUN,
            3,
            vec![entity_with("private_email", F_EMAIL)],
            false,
            KeptPrivate::RemovesSpans,
            &[],
            Some(provider),
        )
        .await
        .expect("partition")
    }

    fn settled_as(o: &PartitionOutcome) -> Option<&str> {
        o.early_result
            .as_ref()
            .and_then(|r| r.auto_resolved.first())
            .map(|a| a.decision.as_str())
    }

    macro_rules! provider_case {
        ($name:ident, $answered:expr, $remember:expr, $action:expr, $provider:expr, $want:expr) => {
            #[tokio::test]
            async fn $name() {
                let _lock = crate::test_support::ENV_MUTEX.lock().await;
                let _root = fresh_root();
                f_seed_run().await;
                p_answer(F_ACTION, "prov-a", $answered, $remember).await;
                let o = p_partition($action, $provider).await;
                match $want {
                    Some(decision) => {
                        assert_eq!(settled_as(&o), Some(decision), "{:?}", o.auto_resolved)
                    }
                    None => assert!(unsettled(&o), "must ask: {:?}", o.auto_resolved),
                }
            }
        };
    }

    /// items.id=1089: a remembered release from an EARLIER conversation is for the
    /// provider it was given for (the row is what a later run reads).
    #[tokio::test]
    async fn a_remembered_release_from_an_earlier_run_is_for_one_provider() {
        use crate::persistence::personal_store::{find_remembered_answer, Destination};
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        p_answer(F_ACTION, "prov-a", "release_original", true).await;
        for (to, want) in [
            (Destination::Provider("prov-a"), true),
            (Destination::Provider("prov-b"), false),
            (Destination::Copy, false),
            (Destination::Unnamed, false),
        ] {
            let found = find_remembered_answer(F_USER, F_PERSONA, TEST_KEY_HEX, &p_fact_key(), to)
                .await
                .unwrap();
            assert_eq!(found.is_some(), want, "{to:?}");
        }
    }

    /// items.id=1089: the copy review is told apart by its own run key and uses
    /// only keep private and copy answers.
    #[tokio::test]
    async fn a_copy_uses_only_keep_private_and_copy_answers() {
        use crate::persistence::output_store::COPY_REVIEW_RUN_ID_PREFIX;
        use crate::persistence::personal_store::{remember_answer, RememberScope};
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        let copy_run = format!("{COPY_REVIEW_RUN_ID_PREFIX}t");
        for (decision, scope, want) in [
            ("release_original", RememberScope::Online, None),
            ("generalize", RememberScope::Provider("prov-a"), None),
            (
                "release_original",
                RememberScope::Copy,
                Some("release_original"),
            ),
            ("keep_private", RememberScope::Online, Some("keep_private")),
        ] {
            remember_answer(
                F_USER,
                F_PERSONA,
                TEST_KEY_HEX,
                &p_fact_key(),
                "private_email",
                decision,
                None,
                None,
                None,
                scope,
            )
            .await
            .expect("saved");
            let o = partition_with_rule(
                &TestLogger::new(),
                F_USER,
                F_PERSONA,
                TEST_KEY_HEX,
                F_ACTION,
                &copy_run,
                3,
                vec![entity_with("private_email", F_EMAIL)],
                false,
                KeptPrivate::RemovesSpans,
                &[],
                None,
            )
            .await
            .expect("partition");
            assert_eq!(settled_as(&o), want, "{decision} {scope:?}");
        }
    }

    /// The hand-off review between Focus steps names no provider (the next
    /// step's model isn't chosen yet), so what was answered there is not
    /// carried to a hosted provider: the step review asks again, remembered or
    /// not. Another review with no provider still reuses it.
    #[tokio::test]
    async fn a_release_given_at_the_hand_off_is_asked_again_for_a_hosted_provider() {
        for remember in [false, true] {
            let _lock = crate::test_support::ENV_MUTEX.lock().await;
            let _root = fresh_root();
            f_seed_run().await;
            // No step_reviews row: only the step review writes one.
            let json = serde_json::json!([{
                "span_id": "s-hand-off",
                "decision": "release_original",
                "suggestion_text": null,
                "user_modified_text": null,
                "category": "private_email",
                "fact_key": p_fact_key(),
                "remember": if remember { "this" } else { "no" },
            }])
            .to_string();
            crate::persistence::output_store::write_element_consent_decisions(
                F_USER,
                F_PERSONA,
                TEST_KEY_HEX,
                F_RUN,
                &json,
            )
            .await
            .expect("answer");

            let hosted = p_partition("later", "prov-a").await;
            assert!(
                unsettled(&hosted),
                "remember={remember}: {:?}",
                hosted.auto_resolved
            );

            let hand_off = partition_with_rule(
                &TestLogger::new(),
                F_USER,
                F_PERSONA,
                TEST_KEY_HEX,
                "later",
                F_RUN,
                3,
                vec![entity_with("private_email", F_EMAIL)],
                false,
                KeptPrivate::StopsContent,
                &[],
                None,
            )
            .await
            .expect("partition");
            assert_eq!(
                settled_as(&hand_off),
                Some("release_original"),
                "remember={remember}"
            );
        }
    }

    // (a) the provider changes while the review is parked: same step.
    provider_case!(
        a_release_parked_for_one_provider_is_asked_again_for_another,
        "release_original",
        false,
        F_ACTION,
        "prov-b",
        None::<&str>
    );
    provider_case!(
        a_remembered_release_of_this_run_is_asked_again_for_another_provider,
        "release_original",
        true,
        F_ACTION,
        "prov-b",
        None::<&str>
    );
    provider_case!(
        a_replacement_given_for_one_provider_is_asked_again_for_another,
        "generalize",
        false,
        F_ACTION,
        "prov-b",
        None::<&str>
    );
    // (b) a later step of the same run goes to another provider.
    provider_case!(
        a_later_step_to_another_provider_asks_again,
        "release_original",
        false,
        "later",
        "prov-b",
        None::<&str>
    );
    // Controls: the same provider, and keep private.
    provider_case!(
        the_same_provider_reapplies_the_release,
        "release_original",
        false,
        F_ACTION,
        "prov-a",
        Some("release_original")
    );
    provider_case!(
        a_later_step_to_the_same_provider_reapplies_the_release,
        "release_original",
        false,
        "later",
        "prov-a",
        Some("release_original")
    );
    provider_case!(
        keep_private_carries_to_another_provider,
        "keep_private",
        false,
        "later",
        "prov-b",
        Some("keep_private")
    );

    // -- items.id=924: allowed answers on a span raised by source ---------------

    /// The email entity of these fixtures raised by source with `allowed`.
    fn f_source(allowed: AllowedAnswers) -> SourceSpan {
        SourceSpan {
            entity: entity_with("private_email", F_EMAIL),
            suggestion: Some("[email address]".to_owned()),
            allowed,
            fact_key: None,
            members: vec![],
        }
    }

    async fn f_partition_allowed(
        forced_high: bool,
        kept: KeptPrivate,
        allowed: AllowedAnswers,
    ) -> PartitionOutcome {
        partition_with_rule(
            &TestLogger::new(),
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_ACTION,
            F_RUN,
            1,
            vec![entity_with("private_email", F_EMAIL)],
            forced_high,
            kept,
            &[f_source(allowed)],
            None,
        )
        .await
        .expect("partition")
    }

    /// Every way a release can be remembered for the fixture fact.
    #[derive(Debug, Clone, Copy)]
    enum RememberedRelease {
        Standing,
        StandingEditCarryingTheValue,
        UserAnswerThisRun,
        AutoReappliedThisRun,
    }

    async fn f_remember(how: RememberedRelease) {
        match how {
            RememberedRelease::Standing => f_standing("release_original").await,
            RememberedRelease::StandingEditCarryingTheValue => {
                crate::persistence::personal_store::write_standing_preference(
                    F_USER,
                    F_PERSONA,
                    TEST_KEY_HEX,
                    &f_key(),
                    "private_email",
                    "generalize",
                    Some("[email address]"),
                    Some(F_EMAIL),
                )
                .await
                .expect("standing preference");
            }
            RememberedRelease::UserAnswerThisRun => f_user_answer("s-g3", "release_original").await,
            RememberedRelease::AutoReappliedThisRun => {
                crate::persistence::output_store::write_auto_reapplied_consent_decision(
                    F_USER,
                    F_PERSONA,
                    TEST_KEY_HEX,
                    F_RUN,
                    "release_original",
                    None,
                    None,
                    "private_email",
                    &f_key(),
                    F_EMAIL,
                )
                .await
                .unwrap();
            }
        }
    }

    const ALL_REMEMBERED: [RememberedRelease; 4] = [
        RememberedRelease::Standing,
        RememberedRelease::StandingEditCarryingTheValue,
        RememberedRelease::UserAnswerThisRun,
        RememberedRelease::AutoReappliedThisRun,
    ];

    #[tokio::test]
    async fn a_span_that_allows_no_release_is_never_released_by_a_remembered_decision() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        for how in ALL_REMEMBERED {
            for forced_high in [false, true] {
                for kept in [KeptPrivate::RemovesSpans, KeptPrivate::StopsContent] {
                    let _root = fresh_root();
                    f_seed_run().await;
                    f_park_snapshot(F_ACTION, LONG_AGO).await;
                    f_remember(how).await;
                    let o =
                        f_partition_allowed(forced_high, kept, AllowedAnswers::NO_RELEASE).await;
                    let case = format!("{how:?} forced_high={forced_high} {kept:?}");
                    // Forced High is settled only by the user's answer to this review;
                    // otherwise every remembered decision settles, as keep private.
                    let settles =
                        !forced_high || matches!(how, RememberedRelease::UserAnswerThisRun);
                    assert_eq!(o.early_result.is_some(), settles, "{case}");
                    for a in &o.auto_resolved {
                        assert_eq!(a.decision, "keep_private", "{case}");
                        assert_eq!(a.allowed, AllowedAnswers::NO_RELEASE, "{case}");
                    }
                    match o.early_result {
                        // Settled: only ever as keep private.
                        Some(r) => {
                            assert_eq!(r.auto_resolved.len(), 1, "{case}");
                            assert!(
                                r.auto_resolved.iter().all(|a| a.decision == "keep_private"),
                                "{case}"
                            );
                            match kept {
                                KeptPrivate::RemovesSpans => assert!(r.approved, "{case}"),
                                KeptPrivate::StopsContent => assert!(r.blocked, "{case}"),
                            }
                        }
                        // Forced High with no answer of the user's to THIS review:
                        // asked, as before this item.
                        None => assert!(unsettled(&o), "{case}"),
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_remembered_release_is_asked_again_where_only_a_live_release_is_allowed() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        for how in ALL_REMEMBERED {
            let _root = fresh_root();
            f_seed_run().await;
            f_park_snapshot(F_ACTION, LONG_AGO).await;
            f_remember(how).await;
            let o = f_partition_allowed(
                false,
                KeptPrivate::RemovesSpans,
                AllowedAnswers::NO_STANDING_RELEASE,
            )
            .await;
            match how {
                // The user's own answer in this run still counts (D3).
                RememberedRelease::UserAnswerThisRun => {
                    let r = o.early_result.expect("settled by the user's answer");
                    assert_eq!(r.auto_resolved[0].decision, "release_original");
                }
                // A standing generalization stands: it is not a release.
                RememberedRelease::StandingEditCarryingTheValue => {
                    let r = o.early_result.expect("settled");
                    assert_eq!(r.auto_resolved[0].decision, "generalize");
                }
                // A standing release, and a row of this run the user did not write.
                _ => assert!(unsettled(&o), "{how:?}"),
            }
        }
    }

    /// items.id=924 D3: a device span carries its own key (device_fact:...), which
    /// replaces the cascade. decisions.id=956: the serial is an ordinary ask field, so a
    /// standing release under its key APPLIES on a later use without a new question; a
    /// field with the access-credential flag (a fixture span here) still asks again;
    /// a standing generalization applies; a preference under any other key is not its.
    #[tokio::test]
    async fn a_device_span_is_remembered_by_its_own_key() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let serial = "C02XK1ZZJGH5";
        let key =
            crate::conductor::device_seeding::device_fact_key("ent-1", "serial_number", serial);
        let src = SourceSpan {
            entity: entity_with(DEVICE_FIELD_CATEGORY, serial),
            suggestion: Some("[serial number]".to_owned()),
            allowed: AllowedAnswers::ALL,
            fact_key: Some(key.clone()),
            members: vec![],
        };
        let flagged = SourceSpan {
            allowed: AllowedAnswers::NO_STANDING_RELEASE,
            ..src.clone()
        };
        let part_of = |src: SourceSpan| async move {
            partition_with_rule(
                &TestLogger::new(),
                F_USER,
                F_PERSONA,
                TEST_KEY_HEX,
                F_ACTION,
                F_RUN,
                1,
                vec![src.entity.clone()],
                false,
                KeptPrivate::RemovesSpans,
                std::slice::from_ref(&src),
                None,
            )
            .await
            .expect("partition")
        };
        let part = || part_of(src.clone());
        let standing = |fk: String, decision: &'static str, sugg: Option<&'static str>| async move {
            crate::persistence::personal_store::write_standing_preference(
                F_USER,
                F_PERSONA,
                TEST_KEY_HEX,
                &fk,
                DEVICE_FIELD_CATEGORY,
                decision,
                sugg,
                None,
            )
            .await
            .unwrap();
        };
        // Nothing remembered: asked, under the device key.
        {
            let _root = fresh_root();
            f_seed_run().await;
            let o = part().await;
            assert!(unsettled(&o));
            assert_eq!(o.needs_review[0].1.as_deref(), Some(key.as_str()));
        }
        // A standing release under the key: applied on a later use, no new question.
        {
            let _root = fresh_root();
            f_seed_run().await;
            standing(key.clone(), "release_original", None).await;
            let r = part()
                .await
                .early_result
                .expect("settled by the remembered release");
            assert_eq!(r.auto_resolved[0].decision, "release_original");
            assert_eq!(r.auto_resolved[0].allowed, AllowedAnswers::ALL);
        }
        // The same standing release under a flagged field (a fixture): asked again.
        {
            let _root = fresh_root();
            f_seed_run().await;
            standing(key.clone(), "release_original", None).await;
            assert!(unsettled(&part_of(flagged.clone()).await));
        }
        // A standing generalization under the key: applied.
        {
            let _root = fresh_root();
            f_seed_run().await;
            standing(key.clone(), "generalize", Some("[serial number]")).await;
            let r = part().await.early_result.expect("settled");
            assert_eq!(r.auto_resolved[0].decision, "generalize");
            assert_eq!(r.auto_resolved[0].allowed, AllowedAnswers::ALL);
        }
        // A preference under another key (the same text of another device) is not its.
        {
            let _root = fresh_root();
            f_seed_run().await;
            let other =
                crate::conductor::device_seeding::device_fact_key("ent-2", "serial_number", serial);
            standing(other, "generalize", Some("[serial number]")).await;
            assert!(unsettled(&part().await));
        }
    }

    #[tokio::test]
    async fn a_span_that_allows_every_answer_is_settled_as_before() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_remember(RememberedRelease::Standing).await;
        let o = f_partition_allowed(false, KeptPrivate::RemovesSpans, AllowedAnswers::ALL).await;
        let r = o.early_result.expect("settled");
        assert_eq!(r.auto_resolved[0].decision, "release_original");
        assert!(r.auto_resolved[0].allowed.is_all());
    }

    #[test]
    fn a_consent_span_carries_the_answers_its_source_allows() {
        let e = entity_with("private_email", F_EMAIL);
        let spans = build_consent_spans(
            &[(e.clone(), None)],
            1,
            3,
            &[f_source(AllowedAnswers::NO_RELEASE)],
        );
        assert_eq!(spans[0].allowed, AllowedAnswers::NO_RELEASE);
        assert_eq!(spans[0].suggestion.as_deref(), Some("[email address]"));
        // A filter span, and a source span of another label at the same offsets, are
        // not the source's: every answer.
        assert!(build_consent_spans(&[(e.clone(), None)], 1, 3, &[])[0]
            .allowed
            .is_all());
        let other = SourceSpan {
            entity: entity_with("private_phone", F_EMAIL),
            suggestion: None,
            allowed: AllowedAnswers::NO_RELEASE,
            fact_key: None,
            members: vec![],
        };
        assert!(build_consent_spans(&[(e, None)], 1, 3, &[other])[0]
            .allowed
            .is_all());
    }

    const LONG_AGO: &str = "2020-01-01T00:00:00+00:00";

    #[tokio::test]
    async fn forced_high_a_standing_preference_leaves_the_span_unsettled() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_park_snapshot(F_ACTION, LONG_AGO).await;
        f_standing("generalize").await;
        let o = f_partition(true, KeptPrivate::StopsContent).await;
        assert!(
            unsettled(&o),
            "a standing preference must not settle forced-High content"
        );
        // Not forced: the standing preference is reapplied, as before.
        let o = f_partition(false, KeptPrivate::StopsContent).await;
        assert!(o.early_result.expect("settled").approved);
    }

    #[tokio::test]
    async fn forced_high_an_auto_reapplied_same_run_row_leaves_the_span_unsettled() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_park_snapshot(F_ACTION, LONG_AGO).await;
        crate::persistence::output_store::write_auto_reapplied_consent_decision(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_RUN,
            "release_original",
            None,
            None,
            "private_email",
            &f_key(),
            F_EMAIL,
        )
        .await
        .unwrap();
        let o = f_partition(true, KeptPrivate::StopsContent).await;
        assert!(
            unsettled(&o),
            "a silently reapplied row is not the user's answer"
        );
    }

    #[tokio::test]
    async fn forced_high_the_users_answer_after_the_park_settles_and_passes() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_park_snapshot(F_ACTION, LONG_AGO).await;
        f_user_answer("s-g3", "generalize").await;
        let o = f_partition(true, KeptPrivate::StopsContent).await;
        let r = o.early_result.expect("the user's answer settles the span");
        assert!(r.approved && !r.blocked);
        assert_eq!(r.auto_resolved.len(), 1);
        assert_eq!(r.auto_resolved[0].decision, "generalize");
    }

    #[tokio::test]
    async fn forced_high_an_answer_given_before_this_park_does_not_settle() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_user_answer("s-earlier", "release_original").await;
        let later = (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
        f_park_snapshot(F_ACTION, &later).await;
        let o = f_partition(true, KeptPrivate::StopsContent).await;
        assert!(
            unsettled(&o),
            "an earlier answer in the run is not an answer to this review"
        );
    }

    /// A periodic checkpoint (no purge_after) written after the park, as a resume
    /// may write before the step runs again, does not move the park.
    #[tokio::test]
    async fn forced_high_a_periodic_checkpoint_does_not_move_the_park() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_park_snapshot(F_ACTION, LONG_AGO).await;
        f_user_answer("s-g3", "generalize").await;
        let later = (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
        let mut c =
            crate::persistence::output_store::open_outputs_db(F_USER, F_PERSONA, TEST_KEY_HEX)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO focus_run_snapshots
             (id, focus_run_id, action_id, phase, checkpoint_hash, purge_after, created_at)
             VALUES ('periodic', ?, ?, 4, 'h', NULL, ?)",
        )
        .bind(F_RUN)
        .bind(F_ACTION)
        .bind(&later)
        .execute(&mut c)
        .await
        .unwrap();
        drop(c);
        let o = f_partition(true, KeptPrivate::StopsContent).await;
        assert!(o.early_result.expect("still settled").approved);
    }

    /// gate3_with_pf decides forced_high with the same rule as the zero-span
    /// forced-High review and hands both rules to the partition (gate3_with_pf
    /// needs a Wry AppHandle, so no unit test can drive it).
    /// items.id=923 (F2, Chat-PM change): a forced-High review with no span
    /// emits no consent_request; a review with a span still does.
    #[test]
    fn a_forced_high_review_with_no_span_emits_nothing() {
        let empty = ConsentRequestPayload {
            focus_run_id: "run".to_owned(),
            focus_name: "Focus".to_owned(),
            review_tier: ReviewTier::High,
            spans: build_consent_spans(&[], 3, 1, &[]),
        };
        assert!(empty.spans.is_empty());
        assert!(!emits_consent_request(&empty));
        let one = ConsentRequestPayload {
            spans: build_consent_spans(&[(entity(0.9, "private_person"), None)], 3, 1, &[]),
            ..empty
        };
        assert_eq!(one.spans.len(), 1);
        assert!(emits_consent_request(&one));
    }

    /// The emit is the only one in gate3_with_pf, it sits behind
    /// emits_consent_request, and the disclosure row (including
    /// gate3_pf_no_spans_forced_review) is written before it, unconditionally,
    /// and the result is still pending_consent.
    #[test]
    fn the_consent_request_emit_is_behind_the_span_check_and_after_the_log() {
        let src = include_str!("gate3.rs");
        let body = src
            .split("async fn gate3_with_pf<")
            .nth(1)
            .and_then(|r| r.split("\n}\n").next())
            .unwrap();
        assert_eq!(body.matches("handle.emit(\"consent_request\"").count(), 1);
        let guarded = "    if emits_consent_request(&payload) {\n        \
                       let _ = handle.emit(\"consent_request\", &payload);\n    }\n";
        assert!(body.contains(guarded));
        let log = body.find("\"gate3_pf_no_spans_forced_review\"").unwrap();
        let emit = body.find(guarded).unwrap();
        assert!(log < emit);
        assert!(body[emit..].contains("pending_consent: true,"));
    }

    #[test]
    fn the_partition_gets_the_forced_high_rule_and_the_kept_private_rule() {
        let src = include_str!("gate3.rs");
        let body = src
            .split("async fn gate3_with_pf<")
            .nth(1)
            .and_then(|r| r.split("\n}\n").next())
            .unwrap();
        assert!(body.contains(
            "let forced_high = !zero_spans_safe_to_auto_approve(\n        \
             content_sensitivity_severity,\n        destination_risk,\n        \
             severity_authoritative,\n    );"
        ));
        // items.id=924: and the source spans, whose allowed answers it applies.
        assert!(body.contains(
            "        forced_high,\n        kept_private,\n        source_spans,\n        provider,\n    )\n    .await?;"
        ));
        let gate3_body = src
            .split("pub async fn gate3<")
            .nth(1)
            .and_then(|r| r.split("\n}\n").next())
            .unwrap();
        // items.id=933: the source spans travel with it, to the filter path only.
        assert!(gate3_body.contains(
            "                kept_private,\n                source_spans,\n                provider,\n            )\n            .await;"
        ));
    }

    #[tokio::test]
    async fn forced_high_with_no_park_at_this_step_nothing_settles() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_park_snapshot("another-step", LONG_AGO).await;
        f_user_answer("s-g3", "generalize").await;
        let o = f_partition(true, KeptPrivate::StopsContent).await;
        assert!(unsettled(&o), "the first Gate 3 pass of a step always asks");
    }

    #[tokio::test]
    async fn forced_high_an_outbound_review_answer_does_not_settle() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_park_snapshot(F_ACTION, LONG_AGO).await;
        // The step's outbound review asked about span s-out (step_reviews).
        let mut c =
            crate::persistence::output_store::open_outputs_db(F_USER, F_PERSONA, TEST_KEY_HEX)
                .await
                .unwrap();
        use crate::persistence::step_review_store as srs;
        srs::insert_review(
            &mut c,
            &srs::NewReview {
                focus_run_id: F_RUN,
                action_id: F_ACTION,
                prompt_sha: &"a".repeat(64),
                prompt_len: 10,
                spans: &srs::StoredSpans {
                    asked: vec![srs::AskedSpan {
                        span_id: "s-out".into(),
                        start_byte: 0,
                        end_byte: 3,
                        category: "private_email".into(),
                        review_tier: "high".into(),
                        allowed: Default::default(),
                    }],
                    settled: vec![],
                },
                counts: srs::Counts::default(),
                outcome: srs::ReviewOutcome::Pending,
                reason: None,
                outbound_sha: None,
                outbound_len: None,
                provider_id: None,
            },
        )
        .await
        .unwrap();
        drop(c);
        f_user_answer("s-out", "release_original").await;
        let o = f_partition(true, KeptPrivate::StopsContent).await;
        assert!(
            unsettled(&o),
            "an answer to the outbound review is not one to Gate 3"
        );
    }

    #[tokio::test]
    async fn forced_high_a_standing_preference_never_overrides_the_users_answer() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_park_snapshot(F_ACTION, LONG_AGO).await;
        f_standing("keep_private").await;
        f_user_answer("s-g3", "release_original").await;
        let r = f_partition(true, KeptPrivate::StopsContent)
            .await
            .early_result
            .expect("the answer settles it");
        assert!(r.approved);
        assert_eq!(r.auto_resolved[0].decision, "release_original");
    }

    /// The user's own answer and a silently reapplied row are told apart by data
    /// both writers have always written: the answer binds save_preference (0 or 1)
    /// and never names original_text; the reapplied row writes save_preference
    /// NULL and the span text.
    #[test]
    fn the_two_consent_writers_stay_distinguishable() {
        let src = include_str!("../../persistence/output_store.rs");
        let user = src
            .split("async fn write_element_consent_decisions_conn(")
            .nth(1)
            .and_then(|r| r.split("\n}\n").next())
            .unwrap();
        assert!(user.contains(".bind((d.remember != RememberChoice::No) as i64)"));
        assert!(!user.contains("original_text"));
        let auto = src
            .split("pub async fn write_auto_reapplied_consent_decision(")
            .nth(1)
            .and_then(|r| r.split("\n}\n").next())
            .unwrap();
        assert!(auto.contains("VALUES (?, ?, 'element_consent', ?, NULL, NULL, ?"));
        assert!(auto.contains("category, fact_key, original_text)"));
        let reader = src
            .split("pub async fn find_review_answer_for_fact(")
            .nth(1)
            .and_then(|r| r.split("\n}\n").next())
            .expect("the bound reader");
        assert!(reader.contains("save_preference IS NOT NULL AND original_text IS NULL"));
    }

    /// items.id=923 (F14): only the two callers that build the sent text from the
    /// decisions remove kept-private spans; every other gate3 caller keeps the
    /// promotion rule (the run stops if all is kept private).
    #[test]
    fn which_callers_remove_kept_private_spans_is_fixed() {
        fn production(src: &str) -> &str {
            src.split("#[cfg(test)]\nmod tests {").next().unwrap()
        }
        let removes = [
            (
                "conductor/step_review.rs",
                include_str!("../step_review.rs"),
            ),
            (
                "commands/api_chat.rs",
                include_str!("../../commands/api_chat.rs"),
            ),
            (
                "commands/consent.rs",
                include_str!("../../commands/consent.rs"),
            ),
        ];
        for (name, src) in removes {
            let p = production(src);
            assert_eq!(p.matches("KeptPrivate::RemovesSpans").count(), 1, "{name}");
            assert_eq!(p.matches("KeptPrivate::StopsContent").count(), 0, "{name}");
        }
        let stops = [("conductor/executor.rs", include_str!("../executor.rs"))];
        for (name, src) in stops {
            let p = production(src);
            assert_eq!(p.matches("KeptPrivate::StopsContent").count(), 1, "{name}");
            assert_eq!(p.matches("KeptPrivate::RemovesSpans").count(), 0, "{name}");
        }
    }

    #[tokio::test]
    async fn removes_spans_sends_an_all_kept_private_pass_and_stops_content_blocks_it() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        f_standing("keep_private").await;
        let r = f_partition(false, KeptPrivate::RemovesSpans)
            .await
            .early_result
            .expect("settled");
        assert!(r.approved && !r.blocked, "removed, not refused");
        assert_eq!(r.auto_resolved[0].decision, "keep_private");
        let r = f_partition(false, KeptPrivate::StopsContent)
            .await
            .early_result
            .expect("settled");
        assert!(r.blocked && !r.approved, "the promotion rule is unchanged");
    }

    async fn seed_run_and_prefs(
        user_id: &str,
        persona_id: &str,
        focus_run_id: &str,
        prefs: &[(&str, &str, &str)], // (category, span_text, decision)
    ) {
        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");
        for (category, span_text, decision) in prefs {
            crate::persistence::personal_store::write_standing_preference(
                user_id,
                persona_id,
                TEST_KEY_HEX,
                &expected_fact_key(category, span_text),
                category,
                decision,
                None,
                None,
            )
            .await
            .expect("write_standing_preference must succeed");
        }
    }

    // items.id=501 slice 2: silently resolved spans must be reported WITH
    // their offsets and decisions so the copy review can apply them. Three
    // shapes: all-auto mixed, partly auto + partly interactive, all kept
    // private (still blocked).

    #[tokio::test]
    async fn all_auto_mixed_reports_every_resolved_span_with_offsets() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let (user_id, persona_id, run) =
            ("auto-mixed-user", "auto-mixed-persona", "run-auto-mixed");
        let (email, phone) = ("mixed@example.com", "555-100-4000");
        seed_run_and_prefs(
            user_id,
            persona_id,
            run,
            &[
                ("private_email", email, "keep_private"),
                ("private_phone", phone, "release_original"),
            ],
        )
        .await;

        let outcome = partition_by_prior_decision(
            &TestLogger::new(),
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            run,
            1,
            vec![
                entity_at("private_email", email, 6),
                entity_at("private_phone", phone, 40),
            ],
        )
        .await
        .expect("partition must succeed");

        assert!(outcome.needs_review.is_empty());
        let result = outcome.early_result.expect("all auto-resolved");
        assert!(result.approved, "not all kept private -> approved");
        assert!(!result.blocked);
        // The result itself carries the resolved spans (it is what the copy
        // command returns), and so does the outcome.
        for resolved in [&result.auto_resolved, &outcome.auto_resolved] {
            assert_eq!(resolved.len(), 2);
            let e = &resolved[0];
            assert_eq!(
                (e.start_byte as usize, e.end_byte as usize),
                (6, 6 + email.len())
            );
            assert_eq!(e.decision, "keep_private");
            let p = &resolved[1];
            assert_eq!(
                (p.start_byte as usize, p.end_byte as usize),
                (40, 40 + phone.len())
            );
            assert_eq!(p.decision, "release_original");
        }

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn partly_auto_partly_interactive_reports_the_auto_spans_and_defers_the_rest() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let (user_id, persona_id, run) = ("auto-part-user", "auto-part-persona", "run-auto-part");
        let (known, fresh) = ("known@example.com", "fresh@example.com");
        seed_run_and_prefs(
            user_id,
            persona_id,
            run,
            &[("private_email", known, "keep_private")],
        )
        .await;

        let outcome = partition_by_prior_decision(
            &TestLogger::new(),
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            run,
            1,
            vec![
                entity_at("private_email", known, 0),
                entity_at("private_email", fresh, 30),
            ],
        )
        .await
        .expect("partition must succeed");

        assert!(
            outcome.early_result.is_none(),
            "one span still needs review"
        );
        assert_eq!(outcome.needs_review.len(), 1);
        assert_eq!(outcome.needs_review[0].0.span_text, fresh);
        assert_eq!(
            outcome.auto_resolved.len(),
            1,
            "the known span must be reported, not dropped"
        );
        assert_eq!(outcome.auto_resolved[0].decision, "keep_private");
        assert_eq!(
            (
                outcome.auto_resolved[0].start_byte as usize,
                outcome.auto_resolved[0].end_byte as usize
            ),
            (0, known.len())
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn all_auto_kept_private_is_still_blocked_and_still_reports_spans() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let (user_id, persona_id, run) =
            ("auto-block-user", "auto-block-persona", "run-auto-block");
        let (a, b) = ("blocka@example.com", "555-100-5000");
        seed_run_and_prefs(
            user_id,
            persona_id,
            run,
            &[
                ("private_email", a, "keep_private"),
                ("private_phone", b, "keep_private"),
            ],
        )
        .await;

        let outcome = partition_by_prior_decision(
            &TestLogger::new(),
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            run,
            1,
            vec![
                entity_at("private_email", a, 2),
                entity_at("private_phone", b, 25),
            ],
        )
        .await
        .expect("partition must succeed");

        let result = outcome.early_result.expect("all auto-resolved");
        assert!(
            result.blocked && !result.approved,
            "all kept private must stay blocked"
        );
        assert_eq!(result.auto_resolved.len(), 2);
        assert!(result
            .auto_resolved
            .iter()
            .all(|s| s.decision == "keep_private"));

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- items.id=933 (M2): spans raised by source -----------------------------------

    fn source(start: usize, text: &str, suggestion: Option<&str>) -> SourceSpan {
        SourceSpan {
            entity: PfEntityDecoded {
                start_byte: start,
                end_byte: start + text.len(),
                score: 1.0,
                label: CARRIED_FIELD_CATEGORY.to_owned(),
                span_text: text.to_owned(),
            },
            suggestion: suggestion.map(str::to_owned),
            allowed: Default::default(),
            fact_key: None,
            members: vec![],
        }
    }

    fn filter_span(start: usize, end: usize, label: &str) -> PfEntityDecoded {
        PfEntityDecoded {
            start_byte: start,
            end_byte: end,
            score: 0.9,
            label: label.to_owned(),
            span_text: "x".to_owned(),
        }
    }

    /// items.id=1089: a filter span that overlaps a source span is joined with it,
    /// never dropped, so none of it leaves unasked. Others are kept, ordered by start.
    #[test]
    fn source_spans_merge_before_the_partition_and_lose_nothing() {
        let text = "To Dana Okafor, Northfield Dental. Also Mo.";
        let at = |needle: &str| text.find(needle).expect("present");
        // Partial overlap: the filter's name runs into the employer.
        let employer = source(at("Northfield"), "Northfield Dental", None);
        let person = filter_span(at("Dana"), at(" Dental"), "private_person");
        let other = filter_span(at("Mo"), at("Mo") + 2, "private_person");
        let (merged, sources) =
            merge_source_spans(text, vec![other, person], std::slice::from_ref(&employer));
        let got: Vec<&str> = merged
            .iter()
            .map(|e| &text[e.start_byte..e.end_byte])
            .collect();
        assert_eq!(got, ["Dana Okafor, Northfield Dental", "Mo"]);
        assert_eq!(sources.len(), 1);
        assert!(sources[0]
            .fact_key
            .as_deref()
            .is_some_and(|k| k.starts_with(JOINED_KEY_PREFIX)));
        assert_eq!(sources[0].members.len(), 2);

        // A filter span that covers the source keeps its own label and identity.
        let whole = filter_span(at("Dana"), at(". Also"), "private_address");
        let (merged, sources) =
            merge_source_spans(text, vec![whole], std::slice::from_ref(&employer));
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].label, "private_address");
        assert_eq!(sources[0].fact_key, None);
        assert_eq!(sources[0].members.len(), 2);

        // A filter span inside the source span adds nothing to what is asked, and
        // is still a detail whose keep-private is looked up.
        let inside = filter_span(at("Dental"), at("Dental") + 6, "private_person");
        let (merged, sources) =
            merge_source_spans(text, vec![inside], std::slice::from_ref(&employer));
        assert_eq!(merged[0].label, CARRIED_FIELD_CATEGORY);
        assert_eq!((merged.len(), sources[0].members.len()), (1, 1));

        assert_eq!(merge_source_spans(text, vec![], &[]).0.len(), 0);
    }

    // items.id=1087: a held fact joined with a filter span has no identity: the
    // filter's saved release does not settle it and nothing can be filed for it. A
    // keep-private saved for the fact still does.
    #[tokio::test]
    async fn a_held_fact_is_asked_every_time_also_joined_with_a_filter_span() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        p_answer(F_ACTION, "prov-a", "release_original", true).await;
        let held = SourceSpan {
            entity: PfEntityDecoded {
                start_byte: 0,
                end_byte: 3,
                score: 1.0,
                label: HELD_FACT_CATEGORY.to_owned(),
                span_text: F_EMAIL[..3].to_owned(),
            },
            suggestion: Some("[private detail]".to_owned()),
            allowed: AllowedAnswers::ALL,
            fact_key: None,
            members: vec![SourceMember {
                label: HELD_FACT_CATEGORY.to_owned(),
                text: F_EMAIL[..3].to_owned(),
                fact_key: Some("entity_facts:held-one".to_owned()),
            }],
        };
        for content in [vec![entity_with("private_email", F_EMAIL)], Vec::new()] {
            let (entities, sources) =
                merge_source_spans(F_EMAIL, content, std::slice::from_ref(&held));
            assert_eq!(entities[0].label, HELD_FACT_CATEGORY);
            assert_eq!(sources[0].fact_key, None);
            let outcome = partition_with_rule(
                &TestLogger::new(),
                F_USER,
                F_PERSONA,
                TEST_KEY_HEX,
                "chat-copy",
                F_RUN,
                1,
                entities,
                false,
                KeptPrivate::RemovesSpans,
                &sources,
                None,
            )
            .await
            .expect("partition");
            assert!(outcome.auto_resolved.is_empty());
            let spans = build_consent_spans(&outcome.needs_review, 1, 3, &sources);
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0].fact_key, None);
            assert_eq!(spans[0].user_label, "Kept on this computer");
        }
    }

    // items.id=1087: as for a high-risk detail, a keep-private saved for the same
    // text under the filter's "secret" keeps a held span private.
    #[tokio::test]
    async fn an_earlier_keep_private_under_the_filters_label_keeps_a_held_span() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        let run = format!(
            "{}held",
            crate::persistence::output_store::COPY_REVIEW_RUN_ID_PREFIX
        );
        let text = "quiet harbour lane";
        let canonical = fact_identity::canonicalize_fact("secret", text).expect("canonical");
        let json = serde_json::json!([{
            "span_id": "s",
            "decision": "keep_private",
            "suggestion_text": null,
            "user_modified_text": null,
            "category": "secret",
            "fact_key": fact_identity::fact_hash("secret", &canonical),
            "remember": "all",
        }])
        .to_string();
        crate::persistence::output_store::write_chat_copy_consent_decisions(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            &run,
            &json,
            None,
        )
        .await
        .expect("answer");
        let held = SourceSpan {
            entity: PfEntityDecoded {
                start_byte: 0,
                end_byte: text.len(),
                score: 1.0,
                label: HELD_FACT_CATEGORY.to_owned(),
                span_text: text.to_owned(),
            },
            suggestion: None,
            allowed: AllowedAnswers::ALL,
            fact_key: None,
            members: Vec::new(),
        };
        let outcome = partition_with_rule(
            &TestLogger::new(),
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            "chat-copy",
            &run,
            1,
            vec![held.entity.clone()],
            false,
            KeptPrivate::RemovesSpans,
            std::slice::from_ref(&held),
            None,
        )
        .await
        .expect("partition");
        assert!(outcome.needs_review.is_empty());
        assert_eq!(settled_as(&outcome), Some("keep_private"));
    }

    #[test]
    fn a_pattern_kind_names_a_span_before_a_held_fact() {
        let text = "4111 1111 1111 1111";
        let span = |label: String| SourceSpan {
            entity: PfEntityDecoded {
                start_byte: 0,
                end_byte: text.len(),
                score: 1.0,
                label,
                span_text: text.to_owned(),
            },
            suggestion: None,
            allowed: AllowedAnswers::ALL,
            fact_key: None,
            members: Vec::new(),
        };
        let card = format!("{HIGH_RISK_PREFIX}{}", Kind::ALL[0].id());
        let (entities, _) = merge_source_spans(
            text,
            vec![],
            &[span(HELD_FACT_CATEGORY.to_owned()), span(card.clone())],
        );
        assert_eq!(entities[0].label, card);
    }

    // items.id=1089: a joined span holding a detail the user keeps private is kept
    // private whole; without that answer it is asked, under one joined key.
    #[tokio::test]
    async fn a_joined_span_with_a_kept_private_member_is_kept_private() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let (user_id, persona_id, run) = ("join-user", "join-persona", "run-join");
        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            run,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run");

        let text = "mail kingston@example.com now";
        let email = filter_span(5, 25, "private_email");
        let email = PfEntityDecoded {
            span_text: text[5..25].to_owned(),
            ..email
        };
        let city = source(5, "kingston", None);
        let (entities, sources) = merge_source_spans(text, vec![email], &[city]);

        let partition = || async {
            partition_with_rule(
                &TestLogger::new(),
                user_id,
                persona_id,
                TEST_KEY_HEX,
                "step-1",
                run,
                1,
                entities.clone(),
                false,
                KeptPrivate::RemovesSpans,
                &sources,
                None,
            )
            .await
            .expect("partition")
        };
        assert_eq!(partition().await.needs_review.len(), 1);

        // The city alone is kept private (its key is the mention's cascade key).
        crate::persistence::personal_store::write_standing_preference(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "device_fact:city",
            CARRIED_FIELD_CATEGORY,
            "keep_private",
            None,
            None,
        )
        .await
        .expect("write");
        let mut sources = sources.clone();
        sources[0].members[0].fact_key = Some("device_fact:city".to_owned());
        let outcome = partition_with_rule(
            &TestLogger::new(),
            user_id,
            persona_id,
            TEST_KEY_HEX,
            "step-1",
            run,
            1,
            entities.clone(),
            false,
            KeptPrivate::RemovesSpans,
            &sources,
            None,
        )
        .await
        .expect("partition");
        assert!(outcome.needs_review.is_empty());
        assert_eq!(outcome.auto_resolved[0].decision, "keep_private");
        assert_eq!(
            (
                outcome.auto_resolved[0].start_byte,
                outcome.auto_resolved[0].end_byte
            ),
            (5, 25)
        );

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    // items.id=1089: a filter detail inside a saved value, or running into it. Its
    // keep-private keeps the whole span, a remembered release of the outer value
    // notwithstanding; with no saved answer it adds no question.
    #[tokio::test]
    async fn a_kept_private_filter_detail_keeps_the_saved_value_around_it() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        let text = "Ship to desk ana@example.com or sam@example.org today";
        let saved_value = "desk ana@example.com or sam";
        let detail = |needle: &str, label: &str| {
            let start = text.find(needle).expect("present");
            PfEntityDecoded {
                span_text: needle.to_owned(),
                ..filter_span(start, start + needle.len(), label)
            }
        };
        let outer = SourceSpan {
            fact_key: Some("device_fact:address".to_owned()),
            ..source(8, saved_value, None)
        };
        let partition = |filter: Vec<PfEntityDecoded>| {
            let (entities, sources) =
                merge_source_spans(text, filter, std::slice::from_ref(&outer));
            async move {
                partition_with_rule(
                    &TestLogger::new(),
                    F_USER,
                    F_PERSONA,
                    TEST_KEY_HEX,
                    "step-1",
                    F_RUN,
                    1,
                    entities,
                    false,
                    KeptPrivate::RemovesSpans,
                    &sources,
                    None,
                )
                .await
                .expect("partition")
            }
        };
        let answers = |o: &PartitionOutcome| {
            (
                o.needs_review.len(),
                o.auto_resolved
                    .iter()
                    .map(|s| (s.decision.clone(), s.start_byte, s.end_byte))
                    .collect::<Vec<_>>(),
            )
        };
        let save = |key: String, category: &'static str, decision: &'static str| async move {
            crate::persistence::personal_store::write_standing_preference(
                F_USER,
                F_PERSONA,
                TEST_KEY_HEX,
                &key,
                category,
                decision,
                None,
                None,
            )
            .await
            .expect("write");
        };
        save(
            "device_fact:address".to_owned(),
            CARRIED_FIELD_CATEGORY,
            "release_original",
        )
        .await;
        let inside = detail("ana@example.com", "private_email");
        let overlap = detail("sam@example.org", "private_email");
        let released = (0, vec![("release_original".to_owned(), 8, 35)]);

        // No answer saved for the inner detail: the release applies, no question.
        assert_eq!(answers(&partition(vec![inside.clone()]).await), released);

        save(
            expected_fact_key("private_email", "ana@example.com"),
            "private_email",
            "keep_private",
        )
        .await;
        assert_eq!(
            answers(&partition(vec![inside]).await),
            (0, vec![("keep_private".to_owned(), 8, 35)])
        );
        // That keep-private is the inner detail's: none is filed under the outer
        // value's key, where it would keep the value private on its own.
        let filed = crate::persistence::output_store::find_consent_decision_for_fact(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_RUN,
            "device_fact:address",
        )
        .await
        .expect("query")
        .expect("the release was filed");
        assert_eq!(filed.decision, "release_original");
        assert_eq!(answers(&partition(vec![]).await), released);

        // Running past the saved value: asked while nothing is saved for it, then
        // kept private whole.
        assert_eq!(partition(vec![overlap.clone()]).await.needs_review.len(), 1);
        save(
            expected_fact_key("private_email", "sam@example.org"),
            "private_email",
            "keep_private",
        )
        .await;
        assert_eq!(
            answers(&partition(vec![overlap]).await),
            (0, vec![("keep_private".to_owned(), 8, 47)])
        );

        // A keep-private given in this run, nothing saved, counts the same.
        let given = "desk ana@example.com";
        crate::persistence::output_store::write_auto_reapplied_consent_decision(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            F_RUN,
            "keep_private",
            None,
            None,
            "private_email",
            &expected_fact_key("private_email", given),
            given,
        )
        .await
        .expect("row");
        assert_eq!(
            answers(&partition(vec![detail(given, "private_email")]).await),
            (0, vec![("keep_private".to_owned(), 8, 35)])
        );

        // Forced High is as it was: no member's answer settles the span.
        let (entities, sources) = merge_source_spans(
            text,
            vec![detail("ana@example.com", "private_email")],
            std::slice::from_ref(&outer),
        );
        let forced = partition_with_rule(
            &TestLogger::new(),
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            "step-1",
            F_RUN,
            1,
            entities,
            true,
            KeptPrivate::RemovesSpans,
            &sources,
            None,
        )
        .await
        .expect("partition");
        assert_eq!(answers(&forced), (1, vec![]));
    }

    /// A carried span is asked with its own label and suggestion (the field's
    /// abstraction at the step's tier), a filter span keeps its category's.
    #[test]
    fn a_carried_span_is_asked_with_its_own_suggestion() {
        let sources = [
            source(0, "Leeds", Some("[a city]")),
            source(10, "Acme", None),
        ];
        let entities: Vec<(PfEntityDecoded, Option<String>)> = vec![
            (sources[0].entity.clone(), None),
            (sources[1].entity.clone(), None),
            (filter_span(20, 25, "private_email"), None),
        ];
        let spans = build_consent_spans(&entities, 1, 2, &sources);
        assert_eq!(spans[0].category, CARRIED_FIELD_CATEGORY);
        assert_eq!(spans[0].user_label, "Saved personal detail");
        assert_eq!(spans[0].suggestion.as_deref(), Some("[a city]"));
        assert_eq!(spans[1].suggestion, None);
        assert_eq!(spans[2].suggestion.as_deref(), Some("[email address]"));
    }

    /// Check 2c: off the Privacy Filter path a source span is never approved unseen.
    /// Target tier 1 so Check 1b does not fire first in a release build without the
    /// filter; the same call with no source span is approved.
    #[tokio::test]
    async fn a_source_span_off_the_filter_path_blocks() {
        use crate::conductor::privacy::logger::TestLogger;
        async fn call(logger: &TestLogger, spans: &[SourceSpan]) -> Gate3Result {
            gate3(
                logger,
                "step-1",
                "run-1",
                "Test Focus",
                "msg-1",
                "in Leeds",
                1,
                1,
                ExternalAccess::Unrestricted,
                2,
                None,
                None,
                false,
                "",
                "",
                "",
                KeptPrivate::RemovesSpans,
                spans,
                None,
            )
            .await
            .unwrap()
        }
        let logger = TestLogger::new();
        let r = call(&logger, &[source(3, "Leeds", None)]).await;
        assert!(r.blocked && !r.approved && !r.pending_consent);
        assert_eq!(
            logger.entries()[0].event_type,
            "gate3_source_spans_unreviewed"
        );
        let logger = TestLogger::new();
        let r = call(&logger, &[]).await;
        assert!(r.approved && !r.blocked);
    }

    /// A remembered answer applies to a carried span: the span's text equals the
    /// stored bridged fact, Layer 3 resolves it to that fact, and a standing
    /// generalize keyed on the fact settles it (not forced High). Another case of the
    /// same text does not match Layer 3 (exact text) and is asked: errs toward asking.
    #[tokio::test]
    async fn a_remembered_answer_settles_a_carried_span() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = fresh_root();
        f_seed_run().await;
        let fact_id = crate::persistence::personal_store::create_entity_fact_with_provenance(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            None,
            "location_city",
            "Leeds",
            "personal",
            "user",
            F_PERSONA,
            false,
            None,
            None,
        )
        .await
        .expect("fact");
        crate::persistence::personal_store::write_standing_preference(
            F_USER,
            F_PERSONA,
            TEST_KEY_HEX,
            &format!("entity_facts:{fact_id}"),
            CARRIED_FIELD_CATEGORY,
            "generalize",
            Some("[a city]"),
            None,
        )
        .await
        .expect("standing preference");
        let run = |text: &'static str| async move {
            partition_with_rule(
                &TestLogger::new(),
                F_USER,
                F_PERSONA,
                TEST_KEY_HEX,
                F_ACTION,
                F_RUN,
                2,
                vec![entity_with(CARRIED_FIELD_CATEGORY, text)],
                false,
                KeptPrivate::RemovesSpans,
                &[],
                None,
            )
            .await
            .expect("partition")
        };
        let o = run("Leeds").await;
        let early = o.early_result.expect("settled by the remembered answer");
        assert!(early.approved);
        assert_eq!(early.auto_resolved.len(), 1);
        assert_eq!(early.auto_resolved[0].decision, "generalize");
        let o = run("LEEDS").await;
        assert!(unsettled(&o), "a different case is asked again");
    }

    /// Scan: only the outbound review's scanner passes source spans; every other gate3
    /// call passes none.
    #[test]
    fn only_the_outbound_and_copy_reviews_pass_source_spans() {
        fn production(src: &str) -> String {
            src.split("#[cfg(test)]\nmod tests {")
                .next()
                .unwrap()
                .to_owned()
        }
        for (name, src) in [
            ("executor.rs", production(include_str!("../executor.rs"))),
            (
                "consent.rs",
                production(include_str!("../../commands/consent.rs")),
            ),
            (
                "api_chat.rs",
                production(include_str!("../../commands/api_chat.rs")),
            ),
        ] {
            let calls: Vec<&str> = src.split(".gate3(").skip(1).collect();
            assert!(!calls.is_empty(), "{name}");
            for c in calls {
                let args = c.split(".await").next().unwrap();
                // items.id=1089: the copy review passes the saved details.
                let want = if name == "consent.rs" {
                    "&saved,"
                } else {
                    "&[],"
                };
                assert!(args.contains(want), "{name}: {args}");
                assert!(!args.contains("source_spans"), "{name}");
            }
        }
        let review = production(include_str!("../step_review.rs"));
        let scanner = review
            .split("impl<L: DisclosureLogger> ReviewScanner for Gate3Scanner")
            .nth(1)
            .unwrap();
        let args = scanner
            .split(".gate3(")
            .nth(1)
            .unwrap()
            .split(".await")
            .next()
            .unwrap();
        assert!(
            args.contains("RemovesSpans,\n                source_spans,"),
            "{args}"
        );
    }

    // -- items.id=958: the provider on a gate3 row ------------------------------
    // A row carries the provider the caller names and nothing else changes. The
    // rows written inside gate3_with_pf (gate_timeout, gate3_pf_no_spans, the
    // consent-pending and forced-review rows) need the Privacy Filter and an app
    // handle, so they are pinned by a source scan and not driven here.

    const P: &str = "provider-958";

    async fn gate3_call(
        logger: &crate::conductor::privacy::logger::TestLogger,
        severity: u8,
        target_tier: u8,
        access: ExternalAccess,
        spans: &[SourceSpan],
        provider: Option<&str>,
    ) -> Gate3Result {
        gate3(
            logger,
            "step-958",
            "run-958",
            "Test Focus",
            "msg-958",
            "in Leeds",
            severity,
            target_tier,
            access,
            2,
            None,
            None,
            false,
            "",
            "",
            "",
            KeptPrivate::RemovesSpans,
            spans,
            provider,
        )
        .await
        .unwrap()
    }

    /// (event type the case must write, severity, target tier, ceiling, spans)
    fn stamped_cases() -> Vec<(&'static str, u8, u8, ExternalAccess, Vec<SourceSpan>)> {
        vec![
            (
                "gate3_tier_ceiling_block",
                1,
                2,
                ExternalAccess::LocalOnly,
                vec![],
            ),
            (
                "gate3_source_spans_unreviewed",
                1,
                1,
                ExternalAccess::Unrestricted,
                vec![source(3, "Leeds", None)],
            ),
            (
                "gate3_sensitivity_block",
                3,
                2,
                ExternalAccess::Unrestricted,
                vec![],
            ),
            (
                "gate3_promotion_approved",
                1,
                1,
                ExternalAccess::Unrestricted,
                vec![],
            ),
        ]
    }

    #[tokio::test]
    async fn gate3_stamps_the_provider_on_the_row_each_of_these_writers_writes() {
        use crate::conductor::privacy::logger::TestLogger;
        for (event, severity, tier, access, spans) in stamped_cases() {
            let logger = TestLogger::new();
            gate3_call(&logger, severity, tier, access, &spans, Some(P)).await;
            let entries = logger.entries();
            assert_eq!(entries.len(), 1, "{event}");
            assert_eq!(entries[0].event_type, event);
            assert_eq!(entries[0].provider.as_deref(), Some(P), "{event}");

            let logger = TestLogger::new();
            gate3_call(&logger, severity, tier, access, &spans, None).await;
            assert_eq!(
                logger.entries()[0].provider,
                None,
                "{event}: None stays None"
            );
        }
    }

    #[tokio::test]
    async fn the_pf_block_helpers_stamp_the_provider() {
        use crate::conductor::privacy::logger::TestLogger;
        let logger = TestLogger::new();
        pf_error_block(&logger, "s", "r", 2, "k", "rc=-1", Some(P))
            .await
            .unwrap();
        pf_too_long_block(&logger, "s", "r", 2, "k", Some(P))
            .await
            .unwrap();
        pf_unavailable_block(&logger, "s", "r", 2, "k", Some(P))
            .await
            .unwrap();
        let entries = logger.entries();
        let types: Vec<&str> = entries.iter().map(|e| e.event_type.as_str()).collect();
        assert_eq!(
            types,
            [
                "gate3_pf_error_block",
                "gate3_pf_too_long",
                "gate3_pf_unavailable_block"
            ]
        );
        assert!(entries.iter().all(|e| e.provider.as_deref() == Some(P)));
        let logger = TestLogger::new();
        pf_error_block(&logger, "s", "r", 2, "k", "rc=-1", None)
            .await
            .unwrap();
        assert_eq!(logger.entries()[0].provider, None);
    }

    /// The provider changes the row and nothing else: every outcome the gate
    /// reaches without the filter, and each block helper, returns the same result
    /// with and without a provider.
    #[tokio::test]
    async fn a_provider_changes_no_outcome() {
        use crate::conductor::privacy::logger::TestLogger;
        for (event, severity, tier, access, spans) in stamped_cases() {
            let with =
                gate3_call(&TestLogger::new(), severity, tier, access, &spans, Some(P)).await;
            let without =
                gate3_call(&TestLogger::new(), severity, tier, access, &spans, None).await;
            assert_eq!(format!("{with:?}"), format!("{without:?}"), "{event}");
        }
        let a = pf_error_block(&TestLogger::new(), "s", "r", 2, "k", "x", Some(P))
            .await
            .unwrap();
        let b = pf_error_block(&TestLogger::new(), "s", "r", 2, "k", "x", None)
            .await
            .unwrap();
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
        let a = pf_too_long_block(&TestLogger::new(), "s", "r", 2, "k", Some(P))
            .await
            .unwrap();
        let b = pf_too_long_block(&TestLogger::new(), "s", "r", 2, "k", None)
            .await
            .unwrap();
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
        let a = pf_unavailable_block(&TestLogger::new(), "s", "r", 2, "k", Some(P))
            .await
            .unwrap();
        let b = pf_unavailable_block(&TestLogger::new(), "s", "r", 2, "k", None)
            .await
            .unwrap();
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
        // The fail-closed behaviour on a failing logger is the same too.
        use crate::conductor::privacy::logger::FailLogger;
        assert!(pf_error_block(&FailLogger, "s", "r", 2, "k", "x", Some(P))
            .await
            .is_err());
    }

    /// gate3_fact_reapplied is written by partition_with_rule: it takes the provider.
    #[tokio::test]
    async fn a_reapplied_choice_row_carries_the_provider() {
        use crate::conductor::privacy::logger::TestLogger;
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let (user_id, persona_id, run_id) = ("p958-user", "p958-persona", "run-p958");
        let span_text = "p958@example.com";
        let fact_key = expected_fact_key("private_email", span_text);
        crate::persistence::output_store::test_seed_focus_run(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");
        crate::persistence::personal_store::write_standing_preference(
            user_id,
            persona_id,
            TEST_KEY_HEX,
            &fact_key,
            "private_email",
            "generalize",
            Some("[email address]"),
            None,
        )
        .await
        .expect("write_standing_preference must succeed");

        for (provider, expected) in [(Some(P), Some(P)), (None, None)] {
            let logger = TestLogger::new();
            let outcome = partition_with_rule(
                &logger,
                user_id,
                persona_id,
                TEST_KEY_HEX,
                "step-1",
                run_id,
                2,
                vec![entity_with("private_email", span_text)],
                false,
                KeptPrivate::StopsContent,
                &[],
                provider,
            )
            .await
            .expect("partition must succeed");
            assert!(outcome.early_result.expect("auto-resolved").approved);
            let entries = logger.entries();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].event_type, "gate3_fact_reapplied");
            assert_eq!(entries[0].provider.as_deref(), expected);
        }

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// Source pin for what the drivable tests cannot reach: no gate3 writer writes
    /// `provider: None` (every row takes the caller's value), the two callers that
    /// know their destination pass it, the two that do not pass None, and the four
    /// output_scan writers are untouched.
    #[test]
    fn every_gate3_writer_takes_the_callers_provider_and_the_callers_pass_the_right_one() {
        fn production(src: &str) -> String {
            src.split("#[cfg(test)]\nmod tests {")
                .next()
                .unwrap()
                .to_owned()
        }
        let gate3_src = production(include_str!("gate3.rs"));
        assert!(!gate3_src.contains("provider: None"));
        let rows = gate3_src.matches("DisclosureLogEntry {").count();
        assert_eq!(rows, 12, "12 writers");
        assert_eq!(
            gate3_src
                .matches("provider: provider.map(str::to_owned),")
                .count(),
            12
        );

        // The outbound review: the attempt's provider.
        let review = production(include_str!("../step_review.rs"));
        let scanner = review
            .split("impl<L: DisclosureLogger> ReviewScanner for Gate3Scanner")
            .nth(1)
            .unwrap();
        let args = scanner
            .split(".gate3(")
            .nth(1)
            .unwrap()
            .split(".await")
            .next()
            .unwrap();
        assert!(
            args.contains("source_spans,\n                self.provider_id,\n            )"),
            "{args}"
        );
        assert!(review.contains("        provider_id,\n    };\n    let input = ReviewInput"));
        // API Chat: the bound destination.
        let chat = production(include_str!("../../commands/api_chat.rs"));
        assert!(chat.contains("Some(provider_id),\n        )\n        .await\n}"));
        assert!(chat.contains("&destination.provider_id,\n            )\n            .await;\n            match result"));
        // Step 13 and the copy review name no provider.
        for src in [
            production(include_str!("../executor.rs")),
            production(include_str!("../../commands/consent.rs")),
        ] {
            for c in src.split(".gate3(").skip(1) {
                let args = c.split(".await").next().unwrap();
                let last = args.trim_end().trim_end_matches(')').trim_end();
                assert!(last.ends_with("None,"), "{args}");
            }
        }
        // output_scan keeps its four None writers.
        let scan = production(include_str!("output_scan.rs"));
        assert_eq!(scan.matches("provider: None,").count(), 4);
    }
}

#[cfg(test)]
#[path = "gate3_high_risk_tests.rs"]
mod high_risk_tests;
