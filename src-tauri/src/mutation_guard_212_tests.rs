// Handoff 28 task 212: one test for each privacy-rule mutation that no existing
// test noticed (main 5995cc97). Each names the mutation it catches; the survey
// table is task212-results-table.txt. Every value is invented.

/// The production part of a source file: the text before its test module.
fn production(src: &str) -> &str {
    src.split("#[cfg(test)]\nmod tests").next().unwrap()
}

/// H19 (conductor/privacy/gate3.rs, the high-risk check of a review that builds
/// outgoing text): if the check does not finish, the review blocks. It cannot be
/// made to fail from a test (it fails only when the blocking task panics), so the
/// error arm is pinned in the source: it must return a block, never go on with
/// the spans it has.
#[test]
fn h19_an_unfinished_high_risk_check_blocks_the_review() {
    let src = production(include_str!("conductor/privacy/gate3.rs"));
    let calls: Vec<&str> = src
        .split("with_high_risk(content_text, source_spans)")
        .skip(1)
        .collect();
    assert_eq!(calls.len(), 1, "one call of the high-risk check in gate3");
    let arm = calls[0].split("raised.as_slice()").next().unwrap();
    assert!(
        arm.trim_start().starts_with(".await {"),
        "the call's result is matched: {arm}"
    );
    let err = arm.split("Err(").nth(1).expect("an Err arm");
    let err = err.trim_start_matches(|c: char| c != '{');
    assert!(
        err.trim_start_matches('{')
            .trim_start()
            .starts_with("return pf_error_block("),
        "the Err arm returns a block: {err}"
    );
    for open in ["unwrap_or", ".ok()", "unwrap()", "Err(_) => source_spans"] {
        assert!(!arm.contains(open), "no way past the error: {open}");
    }
}

// ---------------------------------------------------------------------------
// Behaviour tests (each proved against its mutation by the QR_MUT switch build
// and passing on main).
// ---------------------------------------------------------------------------

use crate::conductor::privacy::high_risk::{self, Kind};

fn kinds_in(text: &str) -> Vec<Kind> {
    high_risk::locate_all(text)
        .into_iter()
        .map(|h| h.kind)
        .collect()
}

/// H04 (high_risk.rs card_brand): a 19-digit Visa number is a card number.
/// Written as one word, so no shorter prefix can be taken for it.
#[test]
fn h04_a_19_digit_visa_number_is_found() {
    assert!(kinds_in("Charge it to 4539148803436460003 please").contains(&Kind::CardNumber));
}

/// H10 (high_risk.rs uk_ni_at): a UK National Insurance number may end in D.
#[test]
fn h10_a_national_insurance_number_ending_in_d_is_found() {
    let text = "my NI is JM123456D, thanks";
    let at = text.find("JM").unwrap();
    assert!(
        high_risk::locate_all(text)
            .iter()
            .any(|h| h.start == at && h.end == at + 9),
        "{:?}",
        high_risk::locate_all(text)
    );
}

/// H12 (high_risk.rs secret_value_after): "my password was X" names a password.
#[test]
fn h12_a_password_after_was_is_found() {
    assert!(
        kinds_in("my old password was Rm4vexed2031 but I changed it").contains(&Kind::Password)
    );
}

/// H13 (high_risk.rs pin_at): a PIN of 7 or 8 digits in one group is a PIN.
#[test]
fn h13_a_seven_and_an_eight_digit_pin_are_found() {
    for text in ["my bank PIN is 4827193", "the door PIN is 48271936"] {
        assert!(kinds_in(text).contains(&Kind::Pin), "{text}");
    }
}

/// F05 (high_risk.rs check_fact): a value saved under "password" is a password
/// whatever its length, so it is not saved.
#[test]
fn f05_a_short_password_is_still_a_password() {
    assert_eq!(
        high_risk::check_fact("password", "Qx7a").count(Kind::Password),
        1
    );
}

/// F08 (held_fact_store judge): the strictest treatment wins, so a value that
/// holds a card number and a password is not saved at all.
#[test]
fn f08_a_value_with_a_card_and_a_password_is_not_saved() {
    use crate::persistence::held_fact_store::{judge, Typed};
    let value = "card 4716038315000007 and its password: Rm4vexed2031";
    let found = high_risk::check_fact("note", value);
    assert!(
        found.count(Kind::CardNumber) > 0 && found.count(Kind::Password) > 0,
        "{found:?}"
    );
    assert!(matches!(
        judge("note", value, false),
        Typed::NotSaved(Kind::Password)
    ));
}

/// C12 (types.rs From<Gate3Result>): the copy review's result carries the
/// silently resolved spans the screen must take out of the copied text.
#[test]
fn c12_the_copy_reviews_result_keeps_the_silently_resolved_spans() {
    use crate::conductor::privacy::allowed_answers::AllowedAnswers;
    use crate::conductor::privacy::types::{AutoResolvedSpan, Gate3Result, Gate3ReviewResult};
    let span = AutoResolvedSpan {
        start_byte: 6,
        end_byte: 9,
        decision: "keep_private".to_owned(),
        suggestion_text: None,
        user_modified_text: None,
        allowed: AllowedAnswers::ALL,
    };
    let r: Gate3ReviewResult = Gate3Result {
        approved: true,
        auto_resolved: vec![span],
        ..Gate3Result::default()
    }
    .into();
    assert_eq!(r.auto_resolved.len(), 1);
    assert_eq!(r.auto_resolved[0].decision, "keep_private");
    assert_eq!(
        (r.auto_resolved[0].start_byte, r.auto_resolved[0].end_byte),
        (6, 9)
    );
}

/// W03 (web_search/check.rs): a filter span that does not fit the text fails
/// the check; it is never skipped so the search goes on unchecked.
#[tokio::test]
async fn w03_a_span_that_does_not_fit_fails_the_search_check() {
    use crate::conductor::privacy::privacy_filter::PfEntityDecoded;
    use crate::conductor::web_search::check::{check, CheckError, Classifier};
    use std::future::Future;
    use std::pin::Pin;
    struct Bad(usize, usize);
    impl Classifier for Bad {
        fn classify<'a>(
            &'a self,
            _: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<PfEntityDecoded>, CheckError>> + Send + 'a>>
        {
            let (start_byte, end_byte) = (self.0, self.1);
            Box::pin(async move {
                Ok(vec![PfEntityDecoded {
                    start_byte,
                    end_byte,
                    score: 0.9,
                    label: "private_person".to_owned(),
                    span_text: String::new(),
                }])
            })
        }
    }
    // End before start; and an end inside the two bytes of "é".
    assert_eq!(
        check("Anne Moreau weather", &[], &Bad(5, 2)).await,
        Err(CheckError::Failed)
    );
    assert_eq!(
        check("café near Anne", &[], &Bad(0, 4)).await,
        Err(CheckError::Failed)
    );
}

// ---------------------------------------------------------------------------
// Source pins: these rules sit in Tauri command bodies or in code that runs only
// with the Privacy Filter model or in a release build, which no unit test
// reaches. Each was proved with the real hand edit of its mutation.
// ---------------------------------------------------------------------------

/// O16 (commands/api_chat.rs send): no Privacy Filter, no API Chat send; the
/// check stops the send before the outbound review.
#[test]
fn o16_api_chat_stops_without_the_privacy_filter_before_the_review() {
    let src = production(include_str!("commands/api_chat.rs"));
    let check = "if !privacy_filter::is_available_off_executor().await {";
    let at = src.find(check).expect("the filter check");
    let after = src[at + check.len()..].trim_start();
    assert!(
        after.starts_with("return Err(stop(Code::ApiChatPrivacyFilterUnavailable));"),
        "{}",
        &after[..80.min(after.len())]
    );
    let review = src.find("let step = match review_key").expect("the review");
    assert!(at < review, "the check comes before the review");
}

/// O20 (privacy_filter.rs): a release build fails closed when the filter is not
/// there. Debug test builds cannot see the release value; a release-profile test
/// lane would be the behaviour test.
#[test]
fn o20_release_builds_fail_closed_without_the_filter() {
    let src = production(include_str!("conductor/privacy/privacy_filter.rs"));
    assert!(
        src.contains("fn fail_closed_when_unavailable() -> bool {\n    !cfg!(debug_assertions)\n}")
    );
}

/// C04 (commands/consent.rs copy review): the copy review takes gate3's
/// Privacy Filter path, which needs a severity above 0.
#[test]
fn c04_the_copy_review_passes_a_severity_above_zero() {
    let src = production(include_str!("commands/consent.rs"));
    let call = src
        .split(".gate3(")
        .nth(1)
        .expect("the copy review's gate3 call");
    let mark = call
        .find("// content_sensitivity_severity")
        .expect("the severity argument");
    let value = call[..mark]
        .trim_end()
        .trim_end_matches(',')
        .rsplit(char::is_whitespace)
        .next()
        .unwrap();
    assert!(value.parse::<u8>().expect(value) > 0, "severity {value}");
}

/// C11 (gate3.rs gate3_with_pf): a review that asks about some spans still
/// returns the spans it resolved silently, so the copied or sent text removes them.
#[test]
fn c11_a_partly_asked_review_returns_the_silently_resolved_spans() {
    let src = production(include_str!("conductor/privacy/gate3.rs"));
    let body = src.split("async fn gate3_with_pf<").nth(1).unwrap();
    let body = body.split("\nasync fn ").next().unwrap();
    assert!(body.contains("let auto_resolved = partition.auto_resolved;"));
    let pending = body.split("pending_consent: true,").last().unwrap();
    assert!(pending
        .split("..Gate3Result::default()")
        .next()
        .unwrap()
        .contains("auto_resolved,"));
}

/// W02 (web_search/check.rs PrivacyFilterClassifier): a filter call that does
/// not finish is a failed check, never zero spans.
#[test]
fn w02_a_filter_call_that_does_not_finish_fails_the_search_check() {
    let src = production(include_str!("conductor/web_search/check.rs"));
    let imp = src
        .split("impl Classifier for PrivacyFilterClassifier")
        .nth(1)
        .unwrap();
    let imp = imp.split("\n}\n").next().unwrap();
    assert!(imp.contains("ChunkedOutcome::Entities(found) => Ok(found),"));
    assert!(imp.contains("_ => Err(CheckError::Failed),"));
    assert_eq!(
        imp.matches("=> Ok(").count(),
        1,
        "only the finished call is Ok"
    );
}

// ---------------------------------------------------------------------------
// Step 4: the mutations run last (P12, P16, W10).
// ---------------------------------------------------------------------------

/// P12 (persistence/persona_store.rs list_personas_for_user): a user's Persona
/// list holds only the Personas that user belongs to.
#[tokio::test]
async fn p12_the_persona_list_holds_only_the_users_own_personas() {
    use crate::persistence::persona_store::{
        create_persona_for_test, list_personas_for_user, TEST_PERSONA_KEY_HEX,
    };
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", dir.path());
    let listed = async {
        crate::persistence::migrations::migrate_shared_db()
            .await
            .unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .unwrap();
        for (id, name, primary, key) in [
            ("u-ines", "Ines", true, 1u8),
            ("u-tomas", "Tomas", false, 2u8),
        ] {
            crate::auth::user_store::create_user(
                &pool,
                id,
                name,
                "admin",
                primary,
                b"salt1234",
                1024,
                1,
                1,
                &[key; 32],
            )
            .await
            .unwrap();
        }
        create_persona_for_test(&pool, "p-ines", "Home", "standard", "u-ines", None)
            .await
            .unwrap();
        create_persona_for_test(&pool, "p-tomas", "Work", "standard", "u-tomas", None)
            .await
            .unwrap();
        list_personas_for_user(&pool, "u-ines", TEST_PERSONA_KEY_HEX)
            .await
            .unwrap()
    }
    .await;
    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
    let ids: Vec<&str> = listed.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, vec!["p-ines"]);
}

/// P16 (commands/persona.rs) and W10 (commands/web_search.rs): every command
/// that takes a Persona id from the webview checks that the session's account
/// belongs to it before it opens anything. A source pin: these are Tauri command
/// bodies.
#[test]
fn p16_w10_persona_commands_check_membership_first() {
    for (file, src) in [
        (
            "commands/persona.rs",
            production(include_str!("commands/persona.rs")),
        ),
        (
            "commands/web_search.rs",
            production(include_str!("commands/web_search.rs")),
        ),
    ] {
        for cmd in src.split("#[tauri::command]").skip(1) {
            let name = cmd.split("fn ").nth(1).unwrap().split('(').next().unwrap();
            let body = cmd.split("\n}\n").next().unwrap();
            // list_personas takes no Persona id; create_persona makes a new one.
            if !body.contains("persona_id") || name == "create_persona" {
                continue;
            }
            let check = body
                .find("require_persona_of(")
                .unwrap_or_else(|| panic!("{file} {name}: no membership check"));
            for later in ["writer_gate::command(", "session_key(", ".with_key("] {
                if let Some(at) = body.find(later) {
                    assert!(check < at, "{file} {name}: the check comes before {later}");
                }
            }
        }
    }
}
