// Tests of conductor::run_duration (items.id=1064 P2). Pure: hand-built plans
// from run_plan's own fixtures and hand-made speeds.

use std::collections::HashMap;

use super::*;
use crate::conductor::model_capability::AttainedBar;
use crate::conductor::run_plan::tests::{
    cell, guarded, hosted_cand, hosted_req, inputs_for, launch, local_cand, local_req, plan_of,
    planned, step, with_output,
};
use crate::conductor::run_plan::{OfferStrategy, Pin, RunPlan};

/// A speed of `low` to `high` tokens a second, loading in `load_ms`.
fn speed(low: f64, high: f64, load_ms: Option<u64>) -> SpeedSummary {
    SpeedSummary {
        samples: 5,
        reply_median: (low + high) / 2.0,
        reply_low: low,
        reply_high: high,
        prompt_median: None,
        load_ms,
    }
}

fn speeds(entries: &[(&str, SpeedSummary)]) -> HashMap<String, SpeedSummary> {
    speeds_by_name(entries.iter().map(|(n, s)| ((*n).to_owned(), *s)).collect())
}

fn with_predict(
    mut s: crate::conductor::tokens::ActionDefinition,
    n: u64,
) -> crate::conductor::tokens::ActionDefinition {
    s.options_override
        .insert("num_predict".to_owned(), serde_json::json!(n));
    s
}

/// Steps a and b, each picking local model `model_a` / `model_b` (each the
/// only measured candidate of its step).
fn two_local_steps(model_a: &str, model_b: &str) -> RunPlan {
    let a = local_cand(model_a);
    let b = local_cand(model_b);
    let mut inputs = inputs_for(
        &["a"],
        std::slice::from_ref(&a),
        &[cell(&a, AttainedBar::High)],
    );
    inputs.extend(inputs_for(
        &["b"],
        std::slice::from_ref(&b),
        &[cell(&b, AttainedBar::High)],
    ));
    plan_of(
        vec![
            with_predict(planned("a", local_req()), 100),
            with_predict(planned("b", local_req()), 200),
        ],
        &launch(None),
        &inputs,
    )
    .unwrap()
}

#[test]
fn the_predicted_tokens_are_the_steps_output_limit_or_the_default() {
    let plan = two_local_steps("l-one", "l-one");
    assert_eq!(plan.steps[0].predicted_output_tokens, 100);
    assert_eq!(plan.steps[1].predicted_output_tokens, 200);
    let c = local_cand("l-one");
    let plain = plan_of(
        vec![planned("a", local_req())],
        &launch(None),
        &inputs_for(
            &["a"],
            std::slice::from_ref(&c),
            &[cell(&c, AttainedBar::High)],
        ),
    )
    .unwrap();
    assert_eq!(plain.steps[0].predicted_output_tokens, 1024);
}

#[test]
fn one_model_loads_at_most_once_and_only_in_the_high_end() {
    let plan = two_local_steps("l-one", "l-one");
    // 300 tokens at 50/s (low end) and at 10/s (high end), plus one load.
    let got = estimate(
        &plan,
        &[],
        &speeds(&[("l-one", speed(10.0, 50.0, Some(4_000)))]),
    );
    assert_eq!(
        got,
        RunDuration::Range {
            low_ms: 6_000,
            high_ms: 30_000 + 4_000
        }
    );
}

#[test]
fn a_change_of_model_adds_its_load_time_to_both_ends() {
    let plan = two_local_steps("l-one", "l-two");
    let got = estimate(
        &plan,
        &[],
        &speeds(&[
            ("l-one", speed(10.0, 50.0, Some(1_000))),
            ("l-two", speed(20.0, 40.0, Some(3_000))),
        ]),
    );
    // a: 100 tokens: 2,000 to 10,000 ms, its load (1,000) in the high end only.
    // b: 200 tokens: 5,000 to 10,000 ms, its load (3,000) in both.
    assert_eq!(
        got,
        RunDuration::Range {
            low_ms: 2_000 + 5_000 + 3_000,
            high_ms: 10_000 + 1_000 + 10_000 + 3_000
        }
    );
}

#[test]
fn a_model_whose_samples_never_loaded_it_adds_no_load() {
    let plan = two_local_steps("l-one", "l-two");
    let got = estimate(
        &plan,
        &[],
        &speeds(&[
            ("l-one", speed(10.0, 10.0, None)),
            ("l-two", speed(10.0, 10.0, None)),
        ]),
    );
    assert_eq!(
        got,
        RunDuration::Range {
            low_ms: 30_000,
            high_ms: 30_000
        }
    );
}

#[test]
fn a_step_with_no_measured_speed_makes_the_run_not_measured_yet() {
    let plan = two_local_steps("l-one", "l-two");
    let got = estimate(&plan, &[], &speeds(&[("l-one", speed(10.0, 50.0, None))]));
    assert_eq!(got, RunDuration::NotMeasuredYet { steps: 1 });
    assert_eq!(
        estimate(&plan, &[], &HashMap::new()),
        RunDuration::NotMeasuredYet { steps: 2 }
    );
    assert_eq!(
        step_model(&plan.steps[1], &[]),
        Ok("l-two"),
        "the step has a model; only its speed is missing"
    );
}

#[test]
fn speeds_are_found_ignoring_case() {
    let plan = two_local_steps("L-One", "l-one");
    let got = estimate(&plan, &[], &speeds(&[("l-ONE", speed(10.0, 10.0, None))]));
    assert_eq!(
        got,
        RunDuration::Range {
            low_ms: 30_000,
            high_ms: 30_000
        }
    );
}

#[test]
fn a_hosted_pick_or_pin_and_a_step_with_no_model_are_not_measured() {
    // The resolver picks the only qualifying candidate, a hosted one.
    let h = hosted_cand("host-a", "h-model", 500);
    let plan = plan_of(
        vec![planned("a", hosted_req())],
        &launch(None),
        &inputs_for(
            &["a"],
            std::slice::from_ref(&h),
            &[cell(&h, AttainedBar::High)],
        ),
    )
    .unwrap();
    assert_eq!(step_model(&plan.steps[0], &[]), Err(NotMeasured::Hosted));
    let all = speeds(&[("h-model", speed(10.0, 10.0, None))]);
    assert_eq!(
        estimate(&plan, &[], &all),
        RunDuration::NotMeasuredYet { steps: 1 }
    );

    // Nothing qualifies: the step has no model.
    let l = local_cand("l-weak");
    let weak = plan_of(
        vec![planned("a", local_req())],
        &launch(None),
        &inputs_for(
            &["a"],
            std::slice::from_ref(&l),
            &[cell(&l, AttainedBar::BelowBasic)],
        ),
    )
    .unwrap();
    assert_eq!(step_model(&weak.steps[0], &[]), Err(NotMeasured::NoModel));
}

#[test]
fn a_pin_decides_the_steps_model() {
    // A measured local pick and an unmeasured local model the user pins.
    let ok = local_cand("l-basic");
    let new = local_cand("l-unmeasured");
    let h = hosted_cand("host-a", "h-unmeasured", 500);
    let plan = plan_of(
        vec![planned("a", hosted_req())],
        &launch(None),
        &inputs_for(
            &["a"],
            &[ok.clone(), new.clone(), h.clone()],
            &[cell(&ok, AttainedBar::Basic)],
        ),
    )
    .unwrap();
    let pin_local = Pin {
        action_id: "a".to_owned(),
        strategy: OfferStrategy::LocalUnmeasured,
        provider_id: String::new(),
        model_id: "l-unmeasured".to_owned(),
    };
    assert_eq!(step_model(&plan.steps[0], &[]), Ok("l-basic"));
    assert_eq!(
        step_model(&plan.steps[0], std::slice::from_ref(&pin_local)),
        Ok("l-unmeasured")
    );
    let all = speeds(&[
        ("l-basic", speed(100.0, 100.0, None)),
        ("l-unmeasured", speed(8.0, 8.0, None)),
    ]);
    assert_eq!(
        estimate(&plan, std::slice::from_ref(&pin_local), &all),
        RunDuration::Range {
            low_ms: 128_000,
            high_ms: 128_000
        }
    );
    let pin_hosted = Pin {
        action_id: "a".to_owned(),
        strategy: OfferStrategy::PaidApi,
        provider_id: "host-a".to_owned(),
        model_id: "h-unmeasured".to_owned(),
    };
    assert_eq!(
        step_model(&plan.steps[0], &[pin_hosted]),
        Err(NotMeasured::Hosted)
    );
    let stale = Pin {
        model_id: "gone".to_owned(),
        ..pin_local
    };
    assert_eq!(
        step_model(&plan.steps[0], &[stale]),
        Err(NotMeasured::NoModel)
    );
}

#[test]
fn the_range_spans_the_shortest_and_the_longest_reachable_path() {
    // A guard on a runtime output keeps both branches: one path runs a then b, the
    // other a then c, and c writes ten times as much.
    let one = local_cand("l-one");
    let inputs = inputs_for(
        &["a", "b", "c"],
        std::slice::from_ref(&one),
        &[cell(&one, AttainedBar::High)],
    );
    let plan = plan_of(
        vec![
            with_output(step("route"), "route"),
            with_predict(planned("a", local_req()), 100),
            guarded(
                with_predict(planned("b", local_req()), 100),
                "route",
                "eq",
                "x",
            ),
            guarded(
                with_predict(planned("c", local_req()), 1_000),
                "route",
                "ne",
                "x",
            ),
        ],
        &launch(None),
        &inputs,
    )
    .unwrap();
    assert_eq!(plan.path_steps.len(), 2, "{:?}", plan.path_steps);
    let got = estimate(&plan, &[], &speeds(&[("l-one", speed(100.0, 100.0, None))]));
    assert_eq!(
        got,
        RunDuration::Range {
            low_ms: 2_000,
            high_ms: 11_000
        }
    );
}

/// A path that runs no planned step does not pull the low end to nothing.
#[test]
fn a_path_with_no_planned_step_is_left_out_of_the_range() {
    let one = local_cand("l-one");
    let inputs = inputs_for(
        &["b"],
        std::slice::from_ref(&one),
        &[cell(&one, AttainedBar::High)],
    );
    let plan = plan_of(
        vec![
            with_output(step("route"), "route"),
            guarded(
                with_predict(planned("b", local_req()), 100),
                "route",
                "eq",
                "x",
            ),
            guarded(step("other"), "route", "ne", "x"),
        ],
        &launch(None),
        &inputs,
    )
    .unwrap();
    assert!(plan.path_steps.contains(&vec![]), "{:?}", plan.path_steps);
    let got = estimate(&plan, &[], &speeds(&[("l-one", speed(100.0, 100.0, None))]));
    assert_eq!(
        got,
        RunDuration::Range {
            low_ms: 1_000,
            high_ms: 1_000
        }
    );
}

#[test]
fn a_zero_or_odd_speed_saturates_instead_of_panicking() {
    let plan = two_local_steps("l-one", "l-one");
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let got = estimate(
            &plan,
            &[],
            &speeds(&[("l-one", speed(bad, bad, Some(u64::MAX)))]),
        );
        match got {
            RunDuration::Range { high_ms, .. } => assert_eq!(high_ms, u64::MAX, "{bad}"),
            other => panic!("{other:?}"),
        }
    }
}

/// Pure: no database, clock, log or await, and no model id named.
#[test]
fn the_module_calls_nothing_and_names_no_model() {
    let src = include_str!("run_duration.rs");
    let code = &src[..src.find("#[cfg(test)]").unwrap()];
    for banned in [
        "sqlx",
        "log::",
        ".await",
        "Utc::now",
        "Local::now",
        "std::fs",
        "llama",
        "qwen",
    ] {
        assert!(!code.contains(banned), "'{banned}' in run_duration.rs");
    }
}
