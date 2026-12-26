// items.id=1087 part one (decisions.id=1012 and its addendum of 2026-12-26): the
// shared review raises every high-risk detail of an outgoing text and asks about it
// every time. Every value here is invented or a published test number.
//
// The Privacy Filter path of gate3 needs an AppHandle, so these drive the three
// steps it runs, in its order, with the filter's spans given: the pattern spans
// added, the merge, the partition.

use super::*;
use crate::api_chat::redact::{apply, SpanDecision};
use crate::conductor::privacy::logger::TestLogger;

const KEY: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const USER: &str = "h1-user";
const PERSONA: &str = "h1-persona";
const RUN: &str = "clipboard-copy-chat-h1";
const CARD: &str = "4111 1111 1111 1111";
const SENTENCE: &str = "Please process payment for order #______ using test card number \
                        4111 1111 1111 1111.";

struct Root {
    _dir: tempfile::TempDir,
    saved: Option<String>,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Root {
    fn drop(&mut self) {
        match self.saved.take() {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

async fn root() -> Root {
    let lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", dir.path());
    crate::persistence::output_store::test_seed_focus_run(
        USER,
        PERSONA,
        KEY,
        RUN,
        "quiet-rabbit-chat",
    )
    .await
    .expect("seed focus_run");
    Root {
        _dir: dir,
        saved,
        _lock: lock,
    }
}

fn found(content: &str, text: &str, label: &str) -> PfEntityDecoded {
    let start = content.find(text).expect("text in content");
    PfEntityDecoded {
        start_byte: start,
        end_byte: start + text.len(),
        score: 0.99,
        label: label.to_owned(),
        span_text: text.to_owned(),
    }
}

fn saved_detail(content: &str, text: &str) -> SourceSpan {
    SourceSpan {
        entity: found(content, text, CARRIED_FIELD_CATEGORY),
        suggestion: None,
        allowed: AllowedAnswers::ALL,
        fact_key: Some("device_fact:saved".to_owned()),
        members: vec![],
    }
}

/// What the Privacy Filter path does with `content`: what is asked and what is
/// settled.
async fn review(
    content: &str,
    filter: Vec<PfEntityDecoded>,
    saved: &[SourceSpan],
) -> (Vec<ConsentSpanItem>, Vec<AutoResolvedSpan>) {
    let raised = with_high_risk(content, saved).await.expect("pattern check");
    let (entities, sources) = merge_source_spans(content, filter, &raised);
    let outcome = partition_with_rule(
        &TestLogger::new(),
        USER,
        PERSONA,
        KEY,
        "chat-copy",
        RUN,
        1,
        entities,
        false,
        KeptPrivate::RemovesSpans,
        &sources,
        None,
    )
    .await
    .expect("partition");
    (
        build_consent_spans(&outcome.needs_review, 1, 3, &sources),
        outcome.auto_resolved,
    )
}

/// The text with every asked span removed.
fn removed(content: &str, asked: &[ConsentSpanItem]) -> String {
    let spans = asked
        .iter()
        .map(|s| SpanDecision::unresolved(s.start_byte, s.end_byte))
        .collect();
    apply(content, spans).expect("spans apply")
}

#[tokio::test]
async fn the_sentence_copied_on_2026_12_26_is_asked_about() {
    let _root = root().await;
    let (asked, settled) = review(SENTENCE, vec![], &[]).await;
    assert!(settled.is_empty());
    assert_eq!(asked.len(), 1);
    let span = &asked[0];
    assert_eq!(span.original_text, CARD);
    assert_eq!(span.user_label, "Card number");
    assert_eq!(span.suggestion.as_deref(), Some("[card number]"));
    assert_eq!(span.fact_key, None, "so no remember box is offered");
    assert!(matches!(span.review_tier, ReviewTier::High));
    assert_eq!(span.allowed, AllowedAnswers::ALL);
}

#[tokio::test]
async fn every_detail_is_asked_about() {
    let _root = root().await;
    let text = "Card 4111 1111 1111 1111, other card 5555555555554444, and my passport \
                number is 123456789.";
    let (asked, _) = review(text, vec![], &[]).await;
    assert_eq!(asked.len(), 3);
    let left = removed(text, &asked);
    assert!(!left.contains(|c: char| c.is_ascii_digit()), "{left}");
}

#[tokio::test]
async fn an_order_number_is_not_asked_about() {
    let _root = root().await;
    let (asked, _) = review("Order number: 4111 1111 1111 1111, thanks.", vec![], &[]).await;
    assert!(asked.is_empty());
}

#[tokio::test]
async fn an_overlapping_span_leaves_one_question_and_no_digit() {
    let _root = root().await;
    let text = SENTENCE;
    let others = [
        "4111 1111",
        "number 4111 11",
        "1111.",
        "test card number 4111 1111 1111 1111.",
        CARD,
    ];
    for other in others {
        for label in ["account_number", "secret", "private_date"] {
            let (asked, settled) = review(text, vec![found(text, other, label)], &[]).await;
            assert!(settled.is_empty(), "{other}");
            assert_eq!(asked.len(), 1, "{other} {label}: {}", asked.len());
            assert_eq!(asked[0].user_label, "Card number");
            assert_eq!(asked[0].fact_key, None);
            let left = removed(text, &asked);
            assert!(
                !left.contains(|c: char| c.is_ascii_digit()),
                "{other}: {left}"
            );
        }
        let (asked, _) = review(text, vec![], &[saved_detail(text, other)]).await;
        assert_eq!(asked.len(), 1, "saved {other}");
        assert_eq!(asked[0].fact_key, None);
        assert!(!removed(text, &asked).contains(|c: char| c.is_ascii_digit()));
    }
}

fn key_of(label: &str, text: &str) -> String {
    let canonical = fact_identity::canonicalize_fact(label, text).expect("canonical");
    fact_identity::fact_hash(label, &canonical)
}

async fn standing(fact_key: &str, decision: &str) {
    crate::persistence::personal_store::write_standing_preference(
        USER,
        PERSONA,
        KEY,
        fact_key,
        "account_number",
        decision,
        Some("[account number]"),
        None,
    )
    .await
    .expect("standing preference");
}

#[tokio::test]
async fn a_saved_release_or_replacement_is_never_reapplied() {
    let _root = root().await;
    let fact_key = key_of("account_number", CARD);
    for decision in ["release_original", "generalize"] {
        standing(&fact_key, decision).await;
        for filter in [vec![], vec![found(SENTENCE, CARD, "account_number")]] {
            let (asked, settled) = review(SENTENCE, filter, &[]).await;
            assert_eq!((asked.len(), settled.len()), (1, 0), "{decision}");
        }
    }
}

#[tokio::test]
async fn an_older_keep_private_still_applies() {
    let _root = root().await;
    standing(&key_of("account_number", CARD), "keep_private").await;
    for filter in [vec![], vec![found(SENTENCE, CARD, "account_number")]] {
        let (asked, settled) = review(SENTENCE, filter, &[]).await;
        assert!(asked.is_empty());
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].decision, "keep_private");
        let at = SENTENCE.find(CARD).unwrap();
        assert_eq!(
            (settled[0].start_byte as usize, settled[0].end_byte as usize),
            (at, at + CARD.len())
        );
    }
}

#[tokio::test]
async fn an_answer_is_not_remembered_for_the_next_review() {
    let _root = root().await;
    let (asked, _) = review(SENTENCE, vec![], &[]).await;
    for decision in ["release_original", "keep_private"] {
        // What the review window sends for a span with no identity; "remember"
        // cannot be ticked, and is sent here as if it had been.
        let json = serde_json::json!([{
            "span_id": asked[0].span_id,
            "decision": decision,
            "suggestion_text": asked[0].suggestion,
            "user_modified_text": null,
            "category": asked[0].category,
            "fact_key": asked[0].fact_key,
            "remember": "this",
        }])
        .to_string();
        crate::persistence::output_store::write_chat_copy_consent_decisions(
            USER, PERSONA, KEY, RUN, &json, None,
        )
        .await
        .expect("answer");
        let (again, settled) = review(SENTENCE, vec![], &[]).await;
        assert_eq!((again.len(), settled.len()), (1, 0), "{decision}");
    }
}

async fn gate(content: &str, kept: KeptPrivate) -> (Gate3Result, Vec<String>) {
    let logger = TestLogger::new();
    let result = gate3(
        &logger,
        "chat-copy",
        RUN,
        "Quiet Rabbit Chat",
        RUN,
        content,
        1,
        1,
        ExternalAccess::LocalOnly,
        1,
        None,
        Some(3),
        false,
        USER,
        PERSONA,
        KEY,
        kept,
        &[],
        None,
    )
    .await
    .expect("gate3");
    let events = logger.entries().into_iter().map(|e| e.event_type).collect();
    (result, events)
}

/// Off the Privacy Filter path (no AppHandle) a raised detail cannot be asked
/// about, so the content does not pass. A local step's promotion is as before.
#[cfg(debug_assertions)]
#[tokio::test]
async fn gate3_itself_raises_them_for_an_outgoing_review_only() {
    let _root = root().await;
    let (result, events) = gate(SENTENCE, KeptPrivate::RemovesSpans).await;
    assert!(result.blocked && !result.approved);
    assert_eq!(events, ["gate3_source_spans_unreviewed"]);

    let (result, events) = gate(SENTENCE, KeptPrivate::StopsContent).await;
    assert!(result.approved && !result.blocked);
    assert_eq!(events, ["gate3_promotion_approved"]);

    let (result, _) = gate("an ordinary sentence", KeptPrivate::RemovesSpans).await;
    assert!(result.approved);
}

// items.id=1087 round two (c): the same detail twice is one question.

/// The groups of `asked`: spans sharing same_as, in order of first appearance.
fn questions(asked: &[ConsentSpanItem]) -> Vec<Vec<&str>> {
    let mut groups: Vec<(Option<&str>, Vec<&str>)> = Vec::new();
    for s in asked {
        let id = s.same_as.as_deref();
        match groups.iter_mut().find(|(g, _)| id.is_some() && *g == id) {
            Some((_, list)) => list.push(&s.original_text),
            None => groups.push((id, vec![&s.original_text])),
        }
    }
    groups.into_iter().map(|(_, list)| list).collect()
}

#[tokio::test]
async fn the_same_detail_in_other_spacing_is_one_question() {
    let _root = root().await;
    let text = "Card 4111 1111 1111 1111, again 4111-1111-1111-1111 and 4111111111111111.";
    let (asked, _) = review(text, vec![], &[]).await;
    assert_eq!(
        questions(&asked),
        [[CARD, "4111-1111-1111-1111", "4111111111111111"]]
    );
    assert!(asked.iter().all(|s| s.fact_key.is_none()));
    assert!(!removed(text, &asked).contains(|c: char| c.is_ascii_digit()));
}

/// The second place has no naming word, so the patterns alone would miss it.
#[tokio::test]
async fn a_repeat_without_its_naming_word_is_covered_by_the_one_answer() {
    let _root = root().await;
    for text in [
        "My passport number is 123456789. Please quote 123 456 789 on the form.",
        "Please quote 123456789. My passport number is 123456789.",
        "My PIN is 4821. Type 4821 twice.",
        "password: blue monkey river\nAgain, blue monkey  river.",
        "password: Rm4!vexed9 and once more Rm4!vexed9.",
    ] {
        let (asked, _) = review(text, vec![], &[]).await;
        assert_eq!((questions(&asked).len(), asked.len()), (1, 2), "{text:?}");
        let left = removed(text, &asked);
        for part in ["123", "4821", "monkey", "vexed"] {
            assert!(!left.contains(part), "{text:?}: {left}");
        }
    }
}

#[tokio::test]
async fn different_details_never_share_an_answer() {
    let _root = root().await;
    for text in [
        "Card 4111 1111 1111 1111 and card 5555555555554444.",
        "My PIN is 4821 and the CVV is 4821.",
        "password: Sunflower9 and later the password is sunflower9",
    ] {
        let (asked, _) = review(text, vec![], &[]).await;
        assert_eq!((questions(&asked).len(), asked.len()), (2, 2), "{text:?}");
    }
    // A span that holds more than the detail is its own question.
    let text = "Card 4111 1111 1111 1111 expires, card 4111 1111 1111 1111 again.";
    let wider = found(text, "4111 1111 1111 1111 expires", "secret");
    let (asked, _) = review(text, vec![wider], &[]).await;
    assert_eq!((questions(&asked).len(), asked.len()), (2, 2));
}

#[tokio::test]
async fn part_of_a_longer_number_is_not_a_repeat() {
    let _root = root().await;
    for text in [
        "My PIN is 4821. The meter reads 148210.",
        "The CVV is 123. We live at 123 Elm Road.",
    ] {
        let (asked, _) = review(text, vec![], &[]).await;
        assert_eq!(asked.len(), 1, "{text:?}");
    }
}

#[tokio::test]
async fn an_older_keep_private_covers_every_spacing() {
    let _root = root().await;
    standing(&key_of("account_number", CARD), "keep_private").await;
    let text = "Card 4111 1111 1111 1111, again 4111-1111-1111-1111.";
    let (asked, settled) = review(text, vec![], &[]).await;
    assert_eq!((asked.len(), settled.len()), (0, 2));
}
