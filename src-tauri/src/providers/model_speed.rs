// src-tauri/src/providers/model_speed.rs
//
// items.id=1064 P1 (decisions.id=1001 D5, part of items.id=1040): how fast a
// local model runs for this user, from Ollama's own figures on each finished
// call, kept in the account's integration_keys.db (model_speed, keys_008.sql).
//
// WHAT A SAMPLE IS. The final NDJSON line of /api/generate and /api/chat carries
// eval_count and eval_duration (the reply), prompt_eval_count and
// prompt_eval_duration (reading the prompt) and load_duration (loading the
// model), durations in nanoseconds. One sample is those five numbers from one
// call that reached that line. A call that never got there (stopped, cut,
// failed) gives none. A call with fewer than MIN_TIMED_TOKENS reply tokens, or
// no reply time, gives none either: a rate from a handful of tokens is noise.
//
// ROLLING WINDOW. The last WINDOW (20) samples per model, newest last. The
// speed is their median (Jason's ruling on items.id=1064: a rolling median of
// 20 per model, per user). The range the run plan shows uses the quartiles.
//
// LOAD TIME. Ollama reports a load time on every call, a few milliseconds when
// the model was already in memory. Only a load at or above COLD_LOAD_MS counts
// as loading the model; their median is the model's load time.
//
// samples_json, version 1 (the column is at most 4096 characters; WINDOW
// samples of five numbers each capped at MAX_FIGURE stay under 1,600, the pin
// adds 71):
//   {"v":1,"p":"<pin>","s":[[eval_count, eval_us, prompt_eval_count, prompt_eval_us, load_us], ...]}
// A value that is not this (another version, damaged) reads as no samples, and
// the next sample starts the window again.
//
// ONE SET OF WEIGHTS (task 229). "p" is the digest pin the model had when the
// samples were taken (providers::pin_set; absent for a name with no pin). When
// the model's pin is another now (an app update pins new weights under the
// same tag, or a compiled pin now covers a name the user had added), its
// samples read as none and the next sample starts the window again. Until the
// account's pins are read after sign-in, an added model has no pin here, so its
// speed reads as not measured for that moment.
//
// PRIVACY. Numbers and the model name only. A user's model name is never
// written to a log (pin_set::log_name).
//
// PURE except record(), which opens the account's keys database once.

use serde::{Deserialize, Serialize};

use crate::persistence::{integration_keys_store, user_local_model_store};
use crate::providers::library_model_name::LibraryModelName;
use crate::providers::pin_set;

/// Samples kept per model.
pub const WINDOW: usize = 20;
/// Fewer reply tokens than this give no sample.
pub const MIN_TIMED_TOKENS: u64 = 8;
/// A load time at or above this is a real load of the model.
pub const COLD_LOAD_MS: u64 = 500;
/// Any one figure is capped here (about eleven days in microseconds), so the
/// stored text has a fixed upper size whatever Ollama sends.
pub const MAX_FIGURE: u64 = 999_999_999_999;

const VERSION: u32 = 1;

/// Ollama's figures of one finished call, durations in nanoseconds as sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OllamaFigures {
    pub eval_count: Option<u64>,
    pub eval_duration_ns: Option<u64>,
    pub prompt_eval_count: Option<u64>,
    pub prompt_eval_duration_ns: Option<u64>,
    pub load_duration_ns: Option<u64>,
}

impl OllamaFigures {
    /// The figures of a final line (`"done": true`).
    pub fn from_done_line(v: &serde_json::Value) -> Self {
        let n = |key: &str| v[key].as_u64();
        Self {
            eval_count: n("eval_count"),
            eval_duration_ns: n("eval_duration"),
            prompt_eval_count: n("prompt_eval_count"),
            prompt_eval_duration_ns: n("prompt_eval_duration"),
            load_duration_ns: n("load_duration"),
        }
    }

    /// The sample these figures give, or None (see the module comment).
    pub fn sample(&self) -> Option<SpeedSample> {
        let eval_count = self.eval_count?;
        let eval_us = self.eval_duration_ns? / 1_000;
        if eval_count < MIN_TIMED_TOKENS || eval_us == 0 {
            return None;
        }
        let cap = |v: u64| v.min(MAX_FIGURE);
        Some(SpeedSample {
            eval_count: cap(eval_count),
            eval_us: cap(eval_us),
            prompt_eval_count: cap(self.prompt_eval_count.unwrap_or(0)),
            prompt_eval_us: cap(self.prompt_eval_duration_ns.unwrap_or(0) / 1_000),
            load_us: cap(self.load_duration_ns.unwrap_or(0) / 1_000),
        })
    }
}

/// One call's figures, durations in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "[u64; 5]", into = "[u64; 5]")]
pub struct SpeedSample {
    pub eval_count: u64,
    pub eval_us: u64,
    pub prompt_eval_count: u64,
    pub prompt_eval_us: u64,
    pub load_us: u64,
}

impl From<[u64; 5]> for SpeedSample {
    fn from(a: [u64; 5]) -> Self {
        Self {
            eval_count: a[0],
            eval_us: a[1],
            prompt_eval_count: a[2],
            prompt_eval_us: a[3],
            load_us: a[4],
        }
    }
}

impl From<SpeedSample> for [u64; 5] {
    fn from(s: SpeedSample) -> Self {
        [
            s.eval_count,
            s.eval_us,
            s.prompt_eval_count,
            s.prompt_eval_us,
            s.load_us,
        ]
    }
}

impl SpeedSample {
    fn reply_rate(&self) -> Option<f64> {
        (self.eval_us > 0 && self.eval_count > 0)
            .then(|| self.eval_count as f64 * 1_000_000.0 / self.eval_us as f64)
    }

    fn prompt_rate(&self) -> Option<f64> {
        (self.prompt_eval_us > 0 && self.prompt_eval_count > 0)
            .then(|| self.prompt_eval_count as f64 * 1_000_000.0 / self.prompt_eval_us as f64)
    }

    fn cold_load_ms(&self) -> Option<u64> {
        let ms = self.load_us / 1_000;
        (ms >= COLD_LOAD_MS).then_some(ms)
    }
}

#[derive(Serialize, Deserialize)]
struct Stored {
    v: u32,
    /// The digest pin of the weights the samples were taken on (task 229).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    p: Option<String>,
    s: Vec<SpeedSample>,
}

/// The pin `model` must have now (compiled, else the account's), as the
/// samples store it.
fn current_pin(model: &str) -> Option<String> {
    pin_set::pin_for(model).map(|p| p.digest().to_owned())
}

/// The samples of a stored value taken under `pin`, oldest first. Samples of
/// other weights, or of none known, read as none: they never speak for the
/// model as it is now.
pub fn decode_for(samples_json: &str, pin: Option<&str>) -> Vec<SpeedSample> {
    match serde_json::from_str::<Stored>(samples_json) {
        Ok(stored) if stored.v == VERSION && stored.p.as_deref() == pin => {
            let skip = stored.s.len().saturating_sub(WINDOW);
            stored.s.into_iter().skip(skip).collect()
        }
        _ => Vec::new(),
    }
}

/// [`encode`] with the pin the samples were taken under.
pub fn encode_for(samples: &[SpeedSample], pin: Option<&str>) -> String {
    let skip = samples.len().saturating_sub(WINDOW);
    serde_json::to_string(&Stored {
        v: VERSION,
        p: pin.map(str::to_owned),
        s: samples[skip..].to_vec(),
    })
    .expect("numbers always serialize")
}

/// The samples of a stored value, oldest first. Anything unreadable is none.
pub fn decode(samples_json: &str) -> Vec<SpeedSample> {
    match serde_json::from_str::<Stored>(samples_json) {
        Ok(stored) if stored.v == VERSION => {
            let skip = stored.s.len().saturating_sub(WINDOW);
            stored.s.into_iter().skip(skip).collect()
        }
        _ => Vec::new(),
    }
}

pub fn encode(samples: &[SpeedSample]) -> String {
    encode_for(samples, None)
}

/// `samples` with `sample` added as the newest, the oldest dropped past WINDOW.
pub fn push(mut samples: Vec<SpeedSample>, sample: SpeedSample) -> Vec<SpeedSample> {
    samples.push(sample);
    let skip = samples.len().saturating_sub(WINDOW);
    samples.drain(..skip);
    samples
}

/// What the stored samples of one model say.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeedSummary {
    pub samples: usize,
    /// Reply tokens per second: the median and the lower and upper quartiles.
    pub reply_median: f64,
    pub reply_low: f64,
    pub reply_high: f64,
    /// Prompt tokens per second, median, when any sample timed the prompt.
    pub prompt_median: Option<f64>,
    /// Median time to load the model, over the samples that loaded it.
    pub load_ms: Option<u64>,
}

fn sorted(mut v: Vec<f64>) -> Vec<f64> {
    v.sort_by(f64::total_cmp);
    v
}

fn median(v: &[f64]) -> f64 {
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// None when there is no sample.
pub fn summarize(samples: &[SpeedSample]) -> Option<SpeedSummary> {
    let reply = sorted(samples.iter().filter_map(SpeedSample::reply_rate).collect());
    if reply.is_empty() {
        return None;
    }
    let n = reply.len();
    let prompt = sorted(
        samples
            .iter()
            .filter_map(SpeedSample::prompt_rate)
            .collect(),
    );
    let mut loads: Vec<u64> = samples
        .iter()
        .filter_map(SpeedSample::cold_load_ms)
        .collect();
    loads.sort_unstable();
    let load_ms = (!loads.is_empty()).then(|| {
        let m = loads.len();
        if m % 2 == 1 {
            loads[m / 2]
        } else {
            (loads[m / 2 - 1] + loads[m / 2]) / 2
        }
    });
    Some(SpeedSummary {
        samples: n,
        reply_median: median(&reply),
        reply_low: reply[(n - 1) / 4],
        reply_high: reply[(3 * (n - 1)).div_ceil(4)],
        prompt_median: (!prompt.is_empty()).then(|| median(&prompt)),
        load_ms,
    })
}

/// Adds `figures`' sample to `model`'s window in the account's keys database.
/// Best effort: nothing to record, a name the parser refuses, no unlocked
/// session or a failed write records nothing and logs it, and never fails the
/// call it came from.
pub async fn record(user_id: &str, key_hex: &str, model: &str, figures: &OllamaFigures) {
    let Some(sample) = figures.sample() else {
        return;
    };
    if key_hex.is_empty() {
        return;
    }
    let Ok(name) = LibraryModelName::parse(model) else {
        return;
    };
    let written = async {
        let mut conn = integration_keys_store::open_integration_keys_db(user_id, key_hex).await?;
        // One transaction from the read to the write, so two calls that end
        // together each add their sample.
        sqlx::query("BEGIN IMMEDIATE").execute(&mut conn).await?;
        let result = add_sample_conn(&mut conn, &name, sample).await;
        let end = if result.is_ok() { "COMMIT" } else { "ROLLBACK" };
        sqlx::query(end).execute(&mut conn).await?;
        result
    }
    .await;
    if let Err(e) = written {
        log::warn!(
            "model_speed: the speed of {} was not recorded: {e}",
            pin_set::log_name(model)
        );
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Read, push and write on an open connection (the caller's transaction).
pub(crate) async fn add_sample_conn(
    conn: &mut sqlx::SqliteConnection,
    name: &LibraryModelName,
    sample: SpeedSample,
) -> Result<(), BoxError> {
    // Task 229: a window holds one set of weights. Samples taken under
    // another pin are dropped, so the window starts again.
    let pin = current_pin(name.as_str());
    let stored = user_local_model_store::speed_get_conn(conn, name).await?;
    let samples = stored
        .map(|s| decode_for(&s.samples_json, pin.as_deref()))
        .unwrap_or_default();
    let samples = push(samples, sample);
    user_local_model_store::speed_put_conn(
        conn,
        name,
        &encode_for(&samples, pin.as_deref()),
        chrono::Utc::now(),
    )
    .await?;
    Ok(())
}

/// The summary of every model with a stored speed, by name as stored. Read
/// failures are logged and give none.
pub async fn read_all_conn(conn: &mut sqlx::SqliteConnection) -> Vec<(String, SpeedSummary)> {
    let rows: Vec<(String, String)> =
        match sqlx::query_as("SELECT model, samples_json FROM model_speed ORDER BY model")
            .fetch_all(&mut *conn)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                log::warn!("model_speed: the stored speeds could not be read: {e}");
                return Vec::new();
            }
        };
    rows.into_iter()
        .filter_map(|(model, json)| {
            let pin = current_pin(&model);
            summarize(&decode_for(&json, pin.as_deref())).map(|s| (model, s))
        })
        .collect()
}

/// [`read_all_conn`] for the signed-in account. None for no session or a
/// database that cannot be opened (logged).
pub async fn read_all(user_id: &str, key_hex: &str) -> Vec<(String, SpeedSummary)> {
    if key_hex.is_empty() {
        return Vec::new();
    }
    match integration_keys_store::open_integration_keys_db(user_id, key_hex).await {
        Ok(mut conn) => read_all_conn(&mut conn).await,
        Err(e) => {
            log::warn!("model_speed: the keys database could not be opened: {e}");
            Vec::new()
        }
    }
}

#[cfg(test)]
#[path = "model_speed_tests.rs"]
mod tests;
