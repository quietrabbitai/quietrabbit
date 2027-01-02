// src-tauri/src/conductor/run_duration.rs
//
// items.id=1064 P2 (part of items.id=1040): how long a run may take, as a
// range, from the run plan (conductor/run_plan.rs) and the user's measured
// model speeds (providers/model_speed.rs). It computes, nothing more: it reads
// no database, has no clock and changes no plan, digest or approval.
//
// THE RULE (the item: steps x predicted tokens / measured speed, plus a load
// time per model change, as a range):
//   - A step's model is the one the run would use: the user's pin when the
//     step has one, else the resolver's local pick. A hosted model, a step the
//     resolver could not fill and a local model with no measured speed are
//     NOT MEASURED.
//   - A step's predicted tokens are its output limit (num_predict, else the
//     executor's default), the most it can write.
//   - Its range is those tokens at the model's upper-quartile speed (low) to
//     its lower-quartile speed (high).
//   - A change of model along a path adds the new model's measured load time
//     to both ends. The FIRST model of a path may already be loaded, so its
//     load counts in the high end only. A model whose samples never saw a real
//     load adds nothing.
//   - Each reachable path is summed in order; the run's range is the shortest
//     path's low to the longest path's high. A path that runs no planned step
//     is left out: it adds no model time this module can estimate, and a range
//     starting at nothing would read as "this may take no time".
//   - ONLY PLANNED STEPS. The plan covers model-block steps; any other model
//     call of the Focus (a router, an ordinary step) is not in it, so neither
//     is its time. Load times are counted between planned steps only.
//   - One step not measured on any reachable path makes the whole run "not
//     measured yet", with the count of such steps: a partial sum would read as
//     the whole.
//
// THE RESOLVER STAYS PURE (Jason's ruling D6 on items.id=1040): nothing here
// feeds a choice of model; which model is loaded never changes a pick.
//
// PRIVACY. Ids and numbers only; this module logs nothing.

use std::collections::HashMap;

use crate::conductor::model_capability::CapabilitySubject;
use crate::conductor::run_plan::{OfferStrategy, Pin, PlanStep, ResolverAnswer, RunPlan};
use crate::providers::model_speed::SpeedSummary;

/// The run's duration, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunDuration {
    Range {
        low_ms: u64,
        high_ms: u64,
    },
    /// `steps` reachable steps have no measured speed.
    NotMeasuredYet {
        steps: usize,
    },
    /// The plan has no step that calls a model.
    NoModelStep,
}

/// Why one step has no measured duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotMeasured {
    Hosted,
    NoModel,
    NoSpeed,
}

impl NotMeasured {
    pub fn as_str(self) -> &'static str {
        match self {
            NotMeasured::Hosted => "hosted",
            NotMeasured::NoModel => "no_model",
            NotMeasured::NoSpeed => "no_speed",
        }
    }
}

/// The local model a step would run on, or why it has none to measure.
pub fn step_model<'a>(step: &'a PlanStep, pins: &[Pin]) -> Result<&'a str, NotMeasured> {
    if let Some(pin) = pins.iter().find(|p| p.action_id == step.action_id) {
        let offer = step.offers.iter().find(|o| {
            o.strategy == pin.strategy
                && o.provider_id == pin.provider_id
                && o.model_id == pin.model_id
        });
        return match offer {
            Some(o) if o.strategy == OfferStrategy::PaidApi => Err(NotMeasured::Hosted),
            Some(o) => Ok(o.model_id.as_str()),
            None => Err(NotMeasured::NoModel),
        };
    }
    match &step.answer {
        ResolverAnswer::Selected {
            subject: CapabilitySubject::Local,
            model_id,
            ..
        } => Ok(model_id.as_str()),
        ResolverAnswer::Selected { .. } => Err(NotMeasured::Hosted),
        ResolverAnswer::TooWeak { .. } | ResolverAnswer::NoCandidate(_) => {
            Err(NotMeasured::NoModel)
        }
    }
}

/// Speeds by model name in lower case (one model has one speed whatever its
/// spelling, keys_008.sql).
pub fn speeds_by_name(all: Vec<(String, SpeedSummary)>) -> HashMap<String, SpeedSummary> {
    all.into_iter()
        .map(|(name, s)| (name.to_ascii_lowercase(), s))
        .collect()
}

fn ms_for(tokens: u32, tokens_per_s: f64) -> u64 {
    if tokens_per_s <= 0.0 || !tokens_per_s.is_finite() {
        return u64::MAX;
    }
    let ms = f64::from(tokens) * 1000.0 / tokens_per_s;
    if ms >= u64::MAX as f64 {
        u64::MAX
    } else {
        ms.ceil() as u64
    }
}

/// See the module comment.
pub fn estimate(
    plan: &RunPlan,
    pins: &[Pin],
    speeds: &HashMap<String, SpeedSummary>,
) -> RunDuration {
    if plan.steps.is_empty() || plan.path_steps.iter().all(Vec::is_empty) {
        return RunDuration::NoModelStep;
    }
    let mut unmeasured = vec![false; plan.steps.len()];
    let mut low_best = u64::MAX;
    let mut high_worst = 0u64;
    for path in plan.path_steps.iter().filter(|p| !p.is_empty()) {
        let (mut low, mut high) = (0u64, 0u64);
        let mut previous: Option<String> = None;
        for &i in path {
            let step = &plan.steps[i];
            let speed = step_model(step, pins).and_then(|m| {
                let key = m.to_ascii_lowercase();
                speeds
                    .get(&key)
                    .map(|s| (key, *s))
                    .ok_or(NotMeasured::NoSpeed)
            });
            let Ok((model, s)) = speed else {
                unmeasured[i] = true;
                continue;
            };
            let tokens = step.predicted_output_tokens;
            low = low.saturating_add(ms_for(tokens, s.reply_high));
            high = high.saturating_add(ms_for(tokens, s.reply_low));
            let load = s.load_ms.unwrap_or(0);
            match previous.as_deref() {
                None => high = high.saturating_add(load),
                Some(p) if p != model => {
                    low = low.saturating_add(load);
                    high = high.saturating_add(load);
                }
                Some(_) => {}
            }
            previous = Some(model);
        }
        low_best = low_best.min(low);
        high_worst = high_worst.max(high);
    }
    let steps = unmeasured.iter().filter(|u| **u).count();
    if steps > 0 {
        return RunDuration::NotMeasuredYet { steps };
    }
    RunDuration::Range {
        low_ms: low_best,
        high_ms: high_worst,
    }
}

#[cfg(test)]
#[path = "run_duration_tests.rs"]
mod tests;
