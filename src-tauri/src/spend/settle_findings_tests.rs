// src-tauri/src/spend/settle_findings_tests.rs
//
// items.id=1034 riders S-1, S-2 and S-3 (handoff 3 task 9 report, handoff 5
// task 20). Each test was first written as the attack test that passed while
// the flaw existed (handoff3/task9-spend-keys), then turned around here.
//
// Child of spend/gate_tests.rs: it reuses that file's rig (Rig, with_store,
// preflight helpers, reserved(), attempt(), ok_outcome(), usage()).
// Neutral fixtures only. Every key is fake. Nothing leaves 127.0.0.1.

use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::persistence::provider_store::ModelStatus;
use crate::providers::hosted_call::{CallContext, HostedRoute};
use crate::providers::hosted_client::{HostedClient, HostedRequest};
use crate::providers::hosted_stream::{NullSink, StreamLimits};
use crate::providers::loopback_test_server::{Canned, LoopbackServer, StreamStep};

/// A fake provider key. Never a real one.
const FAKE_KEY: &str = "sk-fake-h5-task20-000000000000000000000000";

fn chat_route(
    base: &str,
    request_options: serde_json::Value,
    required: Option<serde_json::Value>,
) -> HostedRoute {
    HostedRoute {
        provider_id: "fixture-host".to_owned(),
        display_name: "Fixture Host".to_owned(),
        api_dialect: Some("openai_chat".to_owned()),
        base_url_template: Some(format!("{base}/v1")),
        auth_scheme: Some("bearer".to_owned()),
        extra_headers: Some(json!({})),
        models_path: Some("/models".to_owned()),
        user_variables: Some(json!([])),
        model_id: "fixture-model".to_owned(),
        model_status: ModelStatus::Active,
        request_options: Some(request_options),
        required_request_options: required,
    }
}

fn hosted_request() -> HostedRequest {
    HostedRequest {
        system: None,
        prompt: "hello".to_owned(),
        temperature: Some(0.5),
        max_output_tokens: None,
    }
}

fn sse(v: serde_json::Value) -> Vec<u8> {
    format!("data: {v}\n\n").into_bytes()
}

async fn stream_attempt(steps: Vec<StreamStep>) -> HostedAttempt {
    let server = LoopbackServer::start(vec![Canned::sse(steps)]);
    let route = chat_route(&server.base(), json!({"max_completion_tokens": 512}), None);
    let ctx = CallContext::build_for_loopback(&route, FAKE_KEY, &json!({})).expect("route");
    let client = HostedClient::for_loopback_tests(
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(2),
        1024 * 1024,
    )
    .with_stream_limits(StreamLimits {
        headers_timeout: std::time::Duration::from_secs(5),
        idle_timeout: std::time::Duration::from_secs(5),
        max_event_bytes: crate::providers::sse::MAX_EVENT_BYTES,
        ..StreamLimits::default()
    });
    client
        .generate_stream_metered(
            &ctx,
            &hosted_request(),
            &NullSink,
            &CancellationToken::new(),
        )
        .await
        .attempt
}

// ---------------------------------------------------------------------------
// S-1. A successful reply with no usage figure is charged the reserved worst
//      case, not its visible text.
// ---------------------------------------------------------------------------

/// The model row says output is 2x the visible text (hidden reasoning is
/// billed as output). A reply with no usage object may have used the whole
/// output limit, so it settles at the reserved worst case and says it is an
/// estimate.
#[test]
fn s1_a_success_with_no_usage_settles_at_the_reserved_worst_case() {
    let mut r = reserved();
    r.row_overhead_permille = 2000;
    for truncated in [false, true] {
        let a = attempt(Ok(ok_outcome("ok", truncated)), None, Some(200), true);
        let s = match settlement_for(&r, &a) {
            SettleAction::Settle(s) => s,
            other => panic!("expected a settlement, got {other:?}"),
        };
        assert_eq!(s.usage_source, UsageSource::Estimated);
        assert_eq!(s.tokens_in, 1000);
        assert_eq!(s.tokens_out, 1000, "the whole output limit");
        assert_eq!(s.cost_micros, r.worst_case_micros);
        assert_eq!(
            s.outcome,
            if truncated {
                LedgerOutcome::Truncated
            } else {
                LedgerOutcome::Ok
            }
        );
    }
}

/// End to end through the real pre-flight and settlement on an encrypted
/// store: a $0.005 monthly cap stops calls whose replies carried no usage
/// once their worst cases reach it. Before the fix it cleared six calls
/// (handoff 3 task 9), whose worst cases summed to 2.4 times the cap.
#[tokio::test]
async fn s1_a_cap_stops_calls_whose_replies_carried_no_usage() {
    with_store(|mut conn| async move {
        let mut rig = Rig::new(Some(PRICE_TEXT));
        rig.models[0].output_overhead = 2.0;
        consent_now(&mut conn, &rig, false).await;
        let cap: i64 = 5000;
        set_limit(
            &mut conn,
            spec(
                LimitMetric::CostUsd,
                LimitPeriod::Month,
                ScopeKind::All,
                None,
                cap,
            ),
        )
        .await;
        let call = rig.call(RunAttendance::Attended, Some("run-1"));

        let mut cleared = 0;
        let mut worst_total = 0;
        for _ in 0..10 {
            let Ok(r) = preflight(&mut conn, &call, PROMPT_BYTES, OUT_LIMIT, &utc_tz(), t0()).await
            else {
                break;
            };
            cleared += 1;
            worst_total += r.worst_case_micros;
            let a = attempt(Ok(ok_outcome("ok", false)), None, Some(200), true);
            finish(&mut conn, &r, "fixture-host-a", &a, t0()).await;
        }
        let recorded = store::usage_totals_conn(&mut conn, &UsageFilter::default())
            .await
            .unwrap()
            .cost_micros;
        assert!(cleared >= 1, "the first call fits the cap");
        assert_eq!(
            recorded, worst_total,
            "each call is recorded at its worst case"
        );
        assert!(
            worst_total <= cap,
            "the calls the cap let through cannot cost more than the cap: \
             cleared={cleared} recorded={recorded} cap={cap}"
        );
    })
    .await;
}

// ---------------------------------------------------------------------------
// S-2. A streamed reply's usage counts only when it is final.
// ---------------------------------------------------------------------------

/// A server that sends a running usage object on every chunk, then the
/// connection is cut before the reply finishes. The early figure is not
/// final, so it is dropped and the call keeps its reserved worst case.
#[tokio::test]
async fn s2_a_cut_stream_with_an_early_usage_frame_keeps_the_worst_case() {
    let a = stream_attempt(vec![
        StreamStep::Chunk(sse(json!({
            "choices": [{"index": 0, "delta": {"content": "Hel"}, "finish_reason": null}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 1}
        }))),
        StreamStep::Chunk(sse(json!({
            "choices": [{"index": 0, "delta": {"content": "lo"}, "finish_reason": null}]
        }))),
        StreamStep::Cut,
    ])
    .await;
    assert!(
        matches!(a.result, Err(ProviderError::StreamInterrupted { .. })),
        "{:?}",
        a.result
    );
    assert!(a.usage.is_none(), "a running figure is not final usage");
    assert!(matches!(
        settlement_for(&reserved(), &a),
        SettleAction::Interrupt
    ));
}

/// An error frame after an early usage figure: the same, the worst case is
/// kept.
#[tokio::test]
async fn s2_an_error_frame_after_an_early_usage_frame_keeps_the_worst_case() {
    let a = stream_attempt(vec![
        StreamStep::Chunk(sse(json!({
            "choices": [{"index": 0, "delta": {"content": "Hel"}, "finish_reason": null}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 1}
        }))),
        StreamStep::Chunk(sse(json!({"error": {"type": "server_error"}}))),
    ])
    .await;
    assert!(a.result.is_err());
    assert!(a.usage.is_none());
    assert!(matches!(
        settlement_for(&reserved(), &a),
        SettleAction::Interrupt
    ));
}

/// Running usage on every chunk of a reply that completes: the figure that
/// arrives with the finish reason (or after it) is the one charged, never an
/// earlier running one.
#[tokio::test]
async fn s2_a_completed_stream_is_charged_its_final_usage_not_a_running_one() {
    // Usage on the finish chunk, then [DONE].
    let a = stream_attempt(vec![
        StreamStep::Chunk(sse(json!({
            "choices": [{"index": 0, "delta": {"content": "Hel"}, "finish_reason": null}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 1}
        }))),
        StreamStep::Chunk(sse(json!({
            "choices": [{"index": 0, "delta": {"content": "lo"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 40}
        }))),
        StreamStep::Chunk(b"data: [DONE]\n\n".to_vec()),
    ])
    .await;
    assert!(a.result.is_ok(), "{:?}", a.result);
    let u = a.usage.expect("the finish chunk's usage is final");
    assert_eq!((u.prompt_tokens, u.completion_tokens), (11, 40));

    // Running usage only before the finish reason, a trailing usage frame
    // after it.
    let a = stream_attempt(vec![
        StreamStep::Chunk(sse(json!({
            "choices": [{"index": 0, "delta": {"content": "Hel"}, "finish_reason": null}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 1}
        }))),
        StreamStep::Chunk(sse(json!({
            "choices": [{"index": 0, "delta": {"content": "lo"}, "finish_reason": "stop"}]
        }))),
        StreamStep::Chunk(sse(json!({
            "choices": [],
            "usage": {"prompt_tokens": 11, "completion_tokens": 52}
        }))),
        StreamStep::Chunk(b"data: [DONE]\n\n".to_vec()),
    ])
    .await;
    assert!(a.result.is_ok(), "{:?}", a.result);
    let u = a.usage.expect("the trailing usage frame is final");
    assert_eq!((u.prompt_tokens, u.completion_tokens), (11, 52));

    // Running usage before the finish reason and none after: no final
    // figure, so the reply is an estimate (which S-1 charges at the worst
    // case), never the early figure.
    let a = stream_attempt(vec![
        StreamStep::Chunk(sse(json!({
            "choices": [{"index": 0, "delta": {"content": "Hel"}, "finish_reason": null}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 1}
        }))),
        StreamStep::Chunk(sse(json!({
            "choices": [{"index": 0, "delta": {"content": "lo"}, "finish_reason": "stop"}]
        }))),
        StreamStep::Chunk(b"data: [DONE]\n\n".to_vec()),
    ])
    .await;
    assert!(a.result.is_ok(), "{:?}", a.result);
    assert!(a.usage.is_none());
    match settlement_for(&reserved(), &a) {
        SettleAction::Settle(s) => {
            assert_eq!(s.usage_source, UsageSource::Estimated);
            assert_eq!(s.cost_micros, reserved().worst_case_micros);
        }
        other => panic!("expected an estimate, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// S-3. A row option that multiplies billed output is refused, not sent.
// ---------------------------------------------------------------------------

/// `n` (several completions per request, each billed) and `best_of` multiply
/// what one call costs, and the worst case is priced for one completion. A
/// row (or a provider's required options) that sets either above 1 is
/// refused before anything is sent. `n: 1` (the default) stays allowed.
#[tokio::test]
async fn s3_a_row_option_that_multiplies_output_is_refused() {
    // One canned answer only so the server starts; nothing may reach it.
    let server = LoopbackServer::start(vec![Canned::json(200, "{}")]);
    for (opts, required) in [
        (json!({"max_completion_tokens": 512, "n": 8}), None),
        (json!({"max_completion_tokens": 512, "n": "8"}), None),
        (json!({"max_completion_tokens": 512, "best_of": 3}), None),
        (json!({"max_completion_tokens": 512}), Some(json!({"n": 2}))),
    ] {
        let route = chat_route(&server.base(), opts.clone(), required.clone());
        let built = CallContext::build_for_loopback(&route, FAKE_KEY, &json!({}));
        assert!(
            built.is_err(),
            "a row with {opts} / required {required:?} must be refused"
        );
    }
    assert!(server.captured().is_empty(), "nothing was sent");

    for opts in [
        json!({"max_completion_tokens": 512, "n": 1}),
        json!({"max_completion_tokens": 512, "n": null}),
    ] {
        let route = chat_route(&server.base(), opts.clone(), None);
        assert!(
            CallContext::build_for_loopback(&route, FAKE_KEY, &json!({})).is_ok(),
            "{opts} asks for one answer"
        );
    }
}
