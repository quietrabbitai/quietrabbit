//! Ollama qr_local HTTP client.
//!
//! Ollama is qr_local — it is not routed through the generic hosted client.
//! Inference-call errors map directly to [`ConductorError`] at every raise
//! site. No [`ProviderError`] intermediary — qr_local maps directly.
//! EXCEPTION (items.id=436): `pull_model`/`delete_model` map to
//! [`OllamaModelError`] instead — model install/delete has no
//! action_id/FocusRun context, so it isn't a fit for `ConductorError`'s
//! Conductor step-execution failure taxonomy. See that type's own doc
//! comment.
//!
//! Inference calls (`/api/generate`, `/api/chat`) always ask Ollama for a
//! streamed reply and put its NDJSON lines together (NET-3), whatever the
//! request's own `stream` says. They have no total time limit, only a stall
//! limit: [`FIRST_OUTPUT_WAIT`] for the first line (loading the model and
//! reading the prompt) and [`STALL_WAIT`] between lines after it. A slow
//! machine that keeps producing tokens is never cut off.
//!
//! Every generate and chat call sends `"think": false` (items.id=1100): a model that
//! thinks before it answers can otherwise spend its whole `num_predict` on
//! hidden thinking and return an empty reply. On the bundled Ollama (0.40.19,
//! server/routes.go) the field is refused only when true for a model without
//! thinking; false is accepted for every model and turns thinking off where the
//! model allows it, so it is sent always, with no `/api/show` lookup. Ollama
//! puts any thinking text in its own `thinking` field, which nothing here
//! reads: only `response` and `message.content` become reply text. `embed`
//! writes no text and sends no such field.
//!
//! `generate_streamed` (items.id=1080) is the same call with each piece also
//! handed to a `StreamSink` as it arrives, and a token that stops it. The
//! sink gets reply text: nothing here logs or Debug-prints it.
//!
//! Three [`reqwest::Client`] instances are held:
//! - `client` (connect limit only): inference calls (`/api/generate`, `/api/chat`)
//! - `health_client` (5s): health, model enumeration, modelfile show
//! - `pull_client` (no timeout): model pull/delete (items.id=436)
//!
//! Model pulls are limited to the curated set (items.id=856, decisions.id=840):
//! `pull_model` refuses any tag that is not exactly one of
//! `providers::curated_models::CURATED_LOCAL_MODEL_TAGS`, and `apply_modelfile`
//! (`/api/create`, which can pull or load unreviewed weights) is disabled.
//!
//! # Sidecar trust gate (items.id=586)
//! Every method that makes an HTTP call gets its address from
//! `trusted_base_url()` (one read of `ollama_sidecar::trusted_port()`, so the
//! trust check and the port can never disagree, NET-7) and short-circuits to the same shape each already returns for a
//! real network failure, never making the call at all, if it's false.
//! `OllamaClient` itself has no notion of *why* -- the gate is a single
//! process-wide flag `ollama_sidecar.rs` owns, fail-closed by default, set
//! true only once that module has itself confirmed the sidecar it started
//! is ready, and false again the moment it observes that sidecar has died.
//! That observation can be late, so each new connection is also proven to end
//! in the sidecar's process before anything is written to it, and none is
//! reused (items.id=1075, `sidecar_client_builder`).
//! Without this, `OllamaClient` would otherwise independently re-probe
//! the sidecar port (`ollama_sidecar::port()`) on every call with no
//! knowledge of whether QR started what's answering there -- confirmed concretely this session
//! (not hypothetically): after a `cargo tauri dev` watcher restart left an
//! old `ollama serve` instance still bound to the port, the *new* process's
//! own `ensure_available()` correctly logged "sidecar failed to start or
//! become ready" (the port was taken), but prior to this gate, `generate`/
//! `chat` calls against that same new process would still have silently
//! talked to the stale instance regardless, since nothing connected the
//! two. `check_modelfile_version` makes no HTTP call of its own (only
//! calls the already-gated `get_applied_modelfile_version`), so it needs
//! no separate check.

use std::time::Duration;

use futures_util::{Stream, StreamExt};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::auth::registry::KeyRegistry;
use crate::auth::writer_gate;
use crate::conductor::failure::ConductorError;
use crate::ollama_sidecar::conn_proof::{refused_connection, ProveSidecarConnection};
use crate::providers::hosted_stream::{sleep_until_opt, Coalescer, StreamSink};
use crate::providers::model_speed::OllamaFigures;
use crate::providers::pin_set::{self, Pin};
use crate::providers::types::{
    ChatMessage, ContextWindowStatus, ContextWindowStatusKind, GenerateOptions, GenerateRequest,
    GenerateResponse, ModelfileVersion, ProviderHealth, ProviderStatus, RecommendedAction,
};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

const OLLAMA_CONNECT_TIMEOUT_SECS: u64 = 5;

/// How long an inference call may wait for the first line of its reply:
/// loading the model and reading the prompt. Ollama sends nothing while it
/// does either, and on a CPU both take minutes for a large model and a long
/// prompt (NET-3, decisions.id=997).
pub const FIRST_OUTPUT_WAIT: Duration = Duration::from_secs(900);

/// How long a reply may then go without a new line before the local AI is
/// taken to have stopped (NET-3). There is no limit on the whole reply.
pub const STALL_WAIT: Duration = Duration::from_secs(60);

/// The whole of one embed call, a cold load included.
const EMBED_WAIT: Duration = Duration::from_secs(120);

/// Review R34-3: the most reply text a streamed local reply may put together,
/// the same as a hosted reply's cap (hosted_client MAX_RESPONSE_BYTES). There
/// is still no time limit on the whole reply (NET-3); this bounds its memory.
pub const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

/// Review R34-3: the longest one NDJSON line of a streamed local reply may
/// be. Above the hosted per-event cap (256 KiB) on purpose: `/api/generate`'s
/// final line carries the `context` token list, which grows with `num_ctx`.
pub const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;

/// What a local reply past [`MAX_REPLY_BYTES`] or [`MAX_LINE_BYTES`] ends with.
const REPLY_TOO_LONG: &str = "The local AI's reply grew too long, so it was stopped.";

const CONTEXT_WARNING_THRESHOLD_DEFAULT: f64 = 0.75;
const CONTEXT_HARD_LIMIT_DEFAULT: f64 = 0.95;

/// Task types that receive a 20% safety buffer in token estimation.
///
/// These types produce denser token output than the 4-char/token heuristic
/// assumes, increasing the risk of silent context window overflow.
/// Over-estimation is safe (triggers compaction earlier, never fails hard).
///
/// Python oracle: `_BUFFERED_TASK_TYPES` frozenset in ollama_client.py
const BUFFERED_TASK_TYPES: &[&str] = &["code", "research", "creative_writing", "prose"];

/// Always `http://127.0.0.1:{port}`, where the port is the one QR's own
/// sidecar is bound to (`ollama_sidecar::port()`).
///
/// The process environment is deliberately NOT consulted. QR talks only to its
/// own sidecar and never to any other Ollama, however the user has set one up
/// (decisions.id=840: stock Ollama has exploitable GGUF/registry
/// vulnerabilities, so a user-configured instance is not a trust boundary QR
/// can accept). A user's own `OLLAMA_HOST`/`OLLAMA_PORT` (often a LAN address,
/// or `0.0.0.0:11434`) therefore has no effect here; the sidecar gets its
/// address from QR, not from that environment. Do not hard-code the port in
/// this file: items.id=668 turns it into sidecar state. The sidecar trust gate
/// (items.id=586) is separate and checks that the sidecar is up, not where
/// requests go.
///
/// Calls use [`trusted_base_url`], which reads trust and port together; this
/// unconditional form is kept for the tests that pin the address shape.
#[cfg(test)]
fn base_url() -> String {
    format!("http://127.0.0.1:{}", crate::ollama_sidecar::port())
}

/// NET-9: Ollama ends an answer it cut off at `num_predict` (or at the context window)
/// with `done_reason: "length"`. Such an answer is Truncated (the text is whole as far
/// as it goes), like a hosted one cut at its output limit (items.id=716); any other
/// reason, or none, is Complete.
fn completion_status_of(data: &Value) -> crate::providers::types::CompletionStatus {
    if data["done_reason"].as_str() == Some("length") {
        crate::providers::types::CompletionStatus::Truncated
    } else {
        crate::providers::types::CompletionStatus::Complete
    }
}

/// The one way to build a reqwest client that talks to QR's own sidecar on
/// 127.0.0.1 (audit M-4). reqwest reads the system proxy settings
/// (`HTTP_PROXY`, `ALL_PROXY`, the macOS and Windows system proxy) by default
/// and has no loopback exception, so without `.no_proxy()` a user's or an
/// employer's proxy would receive every local prompt, OCR page and extraction
/// prompt in plain HTTP. Redirects are refused too: the sidecar never
/// redirects, and a 3xx from something on its port must not send the request
/// anywhere else. Every loopback client in this file and in ollama_sidecar.rs
/// starts here (pinned by `loopback_clients_are_all_built_by_the_helper`).
pub(crate) fn loopback_client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
}

/// The one way to build a client that sends QR's requests to its sidecar
/// (items.id=1075): a [`loopback_client_builder`] whose every new connection
/// is proven to end in the sidecar's process before a byte is written to it
/// (`ollama_sidecar::conn_proof`). No connection is kept for reuse: a kept one
/// could outlive the sidecar that was proven. Pinned by
/// `sidecar_clients_are_all_built_with_the_connection_check`.
fn sidecar_client_builder() -> reqwest::ClientBuilder {
    loopback_client_builder()
        .connector_layer(ProveSidecarConnection)
        .pool_max_idle_per_host(0)
}

fn context_warning_threshold() -> f64 {
    std::env::var("QR_CONTEXT_WARNING_THRESHOLD")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(CONTEXT_WARNING_THRESHOLD_DEFAULT)
}

fn context_hard_limit() -> f64 {
    std::env::var("QR_CONTEXT_HARD_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(CONTEXT_HARD_LIMIT_DEFAULT)
}

// ---------------------------------------------------------------------------
// External-model guard (items.id=714)
// ---------------------------------------------------------------------------

/// Whether a model tag names a model Ollama serves from a remote service
/// instead of running on this computer.
///
/// QR's sidecar is the "local" route: a step with a local-only ceiling is
/// allowed to use it precisely because nothing leaves the machine. Ollama can
/// forward a cloud-suffixed model name to ollama.com when the Ollama instance
/// is signed in, which would send the prompt off the machine while still
/// looking local. QR never signs its sidecar in (Chat-PM ruling, items.id=714),
/// but the sidecar keeps the user's HOME (its environment is an allowlist,
/// items.id=616, and HOME is on it), so this guard refuses such a tag whatever
/// the sign-in state.
///
/// The final `:`-segment (the tag) is `cloud` or ends in `-cloud`,
/// case-insensitive. VERIFIED from Ollama's cloud docs (read by Chat-PM):
/// the `:cloud` suffix. ASSUMED, not read from docs: the older `-cloud` tag
/// form (for example `name:size-cloud`); it is treated as cloud so a mistake
/// fails closed. A name with no tag is never cloud. This is a name check
/// only; whether `/api/tags` or `/api/show` report a remote host is
/// unverified, so a structural check is left to the sidecar sign-in follow-up.
pub fn is_cloud_model_tag(tag: &str) -> bool {
    let t = tag.trim().to_ascii_lowercase();
    match t.rsplit_once(':') {
        Some((_, seg)) => seg == "cloud" || seg.ends_with("-cloud"),
        None => false,
    }
}

fn cloud_model_refusal(tag: &str) -> ConductorError {
    log::warn!(
        "ollama_client: refusing cloud-classified model tag '{tag}' on the local sidecar \
         (items.id=714)"
    );
    ConductorError::OllamaInvalidRequest {
        plain_language: "That model runs on a remote service, not on this computer, so Quiet \
            Rabbit will not run it as a local model."
            .to_owned(),
    }
}

/// The address to contact when the sidecar is trusted, `None` when it is not
/// (NET-7): the one place a call decides both whether and where to go.
pub(crate) fn trusted_base_url() -> Option<String> {
    match crate::ollama_sidecar::trusted_port() {
        Some(port) => Some(format!("http://127.0.0.1:{port}")),
        None => {
            log::warn!(
                "ollama_client: QR's own sidecar is not confirmed running -- refusing to \
                 contact it (items.id=586)"
            );
            None
        }
    }
}

// ---------------------------------------------------------------------------
// items.id=1035 (M-6): the digest pin
// ---------------------------------------------------------------------------

/// The `name` of one `/api/tags` entry.
fn listed_name(entry: &Value) -> Option<&str> {
    entry.get("name").and_then(Value::as_str)
}

/// What `/api/tags` says about one pinned model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinCheck {
    /// Installed, and its digest is the pinned one.
    Matches,
    /// QR has no pin for this tag, so it must not run it.
    NotPinned,
    /// Ollama does not list the tag.
    NotInstalled,
    /// Installed under a digest other than the pinned one (shown in the log).
    Mismatch(String),
    /// `/api/tags` could not be read.
    Unreadable,
}

/// Test seam: the check runs in production always. In tests it runs only
/// while a [`DigestCheckGuard`] is held, because the loopback test servers
/// answer requests in order and would otherwise all need an `/api/tags`
/// answer first. Tests that hold the guard hold `test_support::ENV_MUTEX`.
#[cfg(test)]
static DIGEST_CHECK_IN_TESTS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Turns the digest check on for one test.
#[cfg(test)]
pub(crate) struct DigestCheckGuard;

#[cfg(test)]
impl DigestCheckGuard {
    pub(crate) fn on() -> Self {
        DIGEST_CHECK_IN_TESTS.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

#[cfg(test)]
impl Drop for DigestCheckGuard {
    fn drop(&mut self) {
        DIGEST_CHECK_IN_TESTS.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

fn digest_check_on() -> bool {
    #[cfg(test)]
    {
        DIGEST_CHECK_IN_TESTS.load(std::sync::atomic::Ordering::SeqCst)
    }
    #[cfg(not(test))]
    {
        true
    }
}

/// items.id=598: one model as `/api/tags` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagEntry {
    /// The `name` field, which is what QR's own calls send as `model`.
    pub name: String,
    /// The `digest` field as Ollama wrote it (bare hex), if any.
    pub digest: Option<String>,
}

/// items.id=598: the models in a `/api/tags` body. `None` when the body has
/// no `models` array, so a malformed answer is never read as "no models".
/// An entry with no string `name` is skipped.
pub fn parse_tags(body: &Value) -> Option<Vec<TagEntry>> {
    let models = body.get("models")?.as_array()?;
    Some(
        models
            .iter()
            .filter_map(|m| {
                Some(TagEntry {
                    name: m.get("name")?.as_str()?.to_owned(),
                    digest: m.get("digest").and_then(Value::as_str).map(str::to_owned),
                })
            })
            .collect(),
    )
}

/// The plain-language refusal when a local model is not the checked one.
const MODEL_NOT_VERIFIED: &str = "This AI model on your computer isn't the version Quiet \
    Rabbit checked, so it wasn't used.";

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Ollama qr_local HTTP client.
///
/// Holds three `reqwest::Client` instances with different timeouts:
/// - `client` (connect limit only; stall limits per call, NET-3): inference
///   calls (`/api/generate`, `/api/chat`).
/// - `health_client` (5s): health check, tags, show.
/// - `pull_client` (no timeout): model pull/delete (`/api/pull`,
///   `/api/delete`, items.id=436) — a pull can legitimately run for many
///   minutes; cancellation is via `CancellationToken`
///   (`providers::ollama_install::run_install`), not a deadline.
///
/// Construct once per Conductor actor. Not `Clone` — single owner per actor.
pub struct OllamaClient {
    client: Client,
    health_client: Client,
    pull_client: Client,
    /// [`FIRST_OUTPUT_WAIT`] and [`STALL_WAIT`]; shortened by tests.
    first_output_wait: Duration,
    stall_wait: Duration,
    /// Sent as `keep_alive` with each generate call when set (items.id=1064
    /// P3, [`RUN_KEEP_ALIVE`]). None: Ollama's own default.
    keep_alive: Option<&'static str>,
}

/// items.id=1064 P3 (reload grouping; Jason's ruling D6 on items.id=1040: the
/// resolver stays pure, so grouping is by keep_alive only). How long Ollama
/// keeps a model loaded after a call of a Focus run. Ollama's default is five
/// minutes; a run's next step of the same model can come later than that (a
/// review, a park while the user approves, a long gate), and would then load
/// the model again. Ten minutes covers those gaps for one model's consecutive
/// steps. A step of another model is loaded as before, and Ollama's own
/// scheduler unloads an idle model when the new one needs the memory. The
/// models still unload when the key leaves (keep_alive 0, items.id=1029).
pub const RUN_KEEP_ALIVE: &str = "10m";

impl Default for OllamaClient {
    fn default() -> Self {
        Self::new()
    }
}

impl OllamaClient {
    pub fn new() -> Self {
        Self {
            client: sidecar_client_builder()
                .connect_timeout(Duration::from_secs(OLLAMA_CONNECT_TIMEOUT_SECS))
                .build()
                .expect("reqwest client build should never fail"),
            health_client: sidecar_client_builder()
                .timeout(Duration::from_secs(OLLAMA_CONNECT_TIMEOUT_SECS))
                .build()
                .expect("reqwest health client build should never fail"),
            pull_client: sidecar_client_builder()
                .build()
                .expect("reqwest pull client build should never fail"),
            first_output_wait: FIRST_OUTPUT_WAIT,
            stall_wait: STALL_WAIT,
            keep_alive: None,
        }
    }

    /// This client's generate calls ask Ollama to keep the model loaded for
    /// `keep_alive` (a duration Ollama reads, such as "10m").
    pub fn with_keep_alive(self, keep_alive: &'static str) -> Self {
        Self {
            keep_alive: Some(keep_alive),
            ..self
        }
    }

    /// Test-only: the three reqwest clients, by field name.
    #[cfg(test)]
    pub(crate) fn http_clients(&self) -> [(&'static str, &Client); 3] {
        [
            ("client", &self.client),
            ("health_client", &self.health_client),
            ("pull_client", &self.pull_client),
        ]
    }

    /// Test-only: shorter stall limits.
    #[cfg(test)]
    pub(crate) fn with_waits(first_output_wait: Duration, stall_wait: Duration) -> Self {
        Self {
            first_output_wait,
            stall_wait,
            ..Self::new()
        }
    }

    // -----------------------------------------------------------------------
    // Health
    // -----------------------------------------------------------------------

    /// Check Ollama connectivity and enumerate available models.
    ///
    /// Never raises — always returns a [`ProviderHealth`].
    /// Called at startup and periodically by the health monitor.
    ///
    /// Python oracle: `check_ollama_health()`
    pub async fn check_health(&self) -> ProviderHealth {
        let Some(base) = trusted_base_url() else {
            return ProviderHealth {
                provider: "ollama".to_owned(),
                status: ProviderStatus::Unavailable,
                checked_at: crate::providers::utils::now(),
                error: Some("sidecar_untrusted".to_owned()),
                available_models: vec![],
            };
        };

        let url = format!("{base}/api/tags");
        match self.health_client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                let available = resp
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("models").and_then(|m| m.as_array()).cloned())
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|m| m.get("name")?.as_str().map(str::to_owned))
                    .collect();
                ProviderHealth {
                    provider: "ollama".to_owned(),
                    status: ProviderStatus::Available,
                    checked_at: crate::providers::utils::now(),
                    error: None,
                    available_models: available,
                }
            }
            Ok(resp) => ProviderHealth {
                provider: "ollama".to_owned(),
                status: ProviderStatus::Degraded,
                checked_at: crate::providers::utils::now(),
                error: Some(format!("HTTP {}", resp.status())),
                available_models: vec![],
            },
            Err(e) if e.is_timeout() => ProviderHealth {
                provider: "ollama".to_owned(),
                status: ProviderStatus::Unavailable,
                checked_at: crate::providers::utils::now(),
                error: Some("timeout".to_owned()),
                available_models: vec![],
            },
            Err(_) => ProviderHealth {
                provider: "ollama".to_owned(),
                status: ProviderStatus::Unavailable,
                checked_at: crate::providers::utils::now(),
                error: Some("connection_refused".to_owned()),
                available_models: vec![],
            },
        }
    }

    // -----------------------------------------------------------------------
    // Single-turn generation
    // -----------------------------------------------------------------------

    /// Primary qr_local inference call.
    ///
    /// Latency is always tracked — never hardcoded to 0.
    /// `request.stream` is not used: the reply is always streamed from Ollama
    /// and returned whole (NET-3, [`STALL_WAIT`]).
    ///
    /// When `request.options` is `None`, all four fields fall back to
    /// the sane qr_local defaults. This matches the Python oracle's explicit
    /// fallback construction in `generate()`.
    ///
    /// Errors map directly to [`ConductorError`] — no `ProviderError` boundary.
    ///
    /// Python oracle: `generate()`
    pub async fn generate(
        &self,
        request: &GenerateRequest,
    ) -> Result<GenerateResponse, ConductorError> {
        self.generate_timed(request).await.0
    }

    /// [`Self::generate`], with what the call took (items.id=1064 P1): the
    /// timing is the final line's figures when the call reached it, also when
    /// it then failed.
    pub async fn generate_timed(
        &self,
        request: &GenerateRequest,
    ) -> (Result<GenerateResponse, ConductorError>, LocalTiming) {
        let mut reply = StreamedReply::default();
        let ended = self.generate_into(request, &mut reply, None, None).await;
        let timing = reply.timing;
        (
            ended.map(|latency_ms| reply.into_response(&request.model_id, latency_ms)),
            timing,
        )
    }

    /// [`Self::generate`], with Ollama asked to answer in the JSON shape `schema`
    /// (its `format` field), for a caller that reads the reply in code
    /// (items.id=263). `cancel` ends the call and closes the connection. A reply
    /// cut at the output budget comes back with `CompletionStatus::Truncated`:
    /// the caller must not read it as a whole answer.
    pub async fn generate_structured(
        &self,
        request: &GenerateRequest,
        schema: &Value,
        cancel: &CancellationToken,
    ) -> Result<GenerateResponse, ConductorError> {
        let mut reply = StreamedReply::default();
        let ended = {
            let call = self.generate_into(request, &mut reply, None, Some(schema));
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                ended = call => Some(ended),
            }
        };
        match ended {
            Some(Ok(latency_ms)) => Ok(reply.into_response(&request.model_id, latency_ms)),
            Some(Err(e)) => Err(e),
            None => Err(ConductorError::OllamaTimeout {
                plain_language: "This was stopped.".to_owned(),
            }),
        }
    }

    /// [`Self::generate`], with each piece of the reply passed to `sink` as it
    /// arrives, batched as a hosted reply's is (items.id=1080). `cancel` ends
    /// the call and closes the connection, which stops the model. However the
    /// call ends, `received_text` is exactly what the sink was given.
    pub async fn generate_streamed(
        &self,
        request: &GenerateRequest,
        sink: &dyn StreamSink,
        cancel: &CancellationToken,
    ) -> LocalStream {
        let mut reply = StreamedReply::default();
        let mut shown = Coalescer::new(sink);
        let ended = {
            let call = self.generate_into(request, &mut reply, Some(&mut shown), None);
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                ended = call => Some(ended),
            }
        };
        shown.flush();
        let cancelled = ended.is_none();
        let received_text = reply.content[..reply.shown].to_owned();
        let timing = reply.timing;
        let result = match ended {
            Some(Ok(latency_ms)) => Ok(reply.into_response(&request.model_id, latency_ms)),
            Some(Err(e)) => Err(e),
            None => Err(ConductorError::OllamaTimeout {
                plain_language: "This was stopped.".to_owned(),
            }),
        };
        LocalStream {
            result,
            received_text,
            cancelled,
            timing,
        }
    }

    /// The one `/api/generate` call behind both forms. Returns the latency;
    /// the reply is put together in `reply`, which the caller keeps even when
    /// this future is dropped or fails.
    async fn generate_into(
        &self,
        request: &GenerateRequest,
        reply: &mut StreamedReply,
        shown: Option<&mut Coalescer<'_>>,
        format: Option<&Value>,
    ) -> Result<f64, ConductorError> {
        if is_cloud_model_tag(&request.model_id) {
            return Err(cloud_model_refusal(&request.model_id));
        }
        let Some(base) = trusted_base_url() else {
            return Err(ConductorError::OllamaUnavailable {
                plain_language: "The local AI isn't responding. \
                    Please try again, or use an external service."
                    .to_owned(),
            });
        };
        self.require_pinned_model(&base, &request.model_id).await?;

        let options = request.options.clone().unwrap_or(GenerateOptions {
            temperature: 0.5,
            top_p: 0.90,
            num_ctx: 2048,
            num_predict: 2048,
        });

        let mut payload = serde_json::json!({
            "model": request.model_id,
            "prompt": request.prompt,
            "stream": true,
            // items.id=1100: see the module doc on thinking.
            "think": false,
            "options": {
                "temperature": options.temperature,
                "top_p": options.top_p,
                "num_ctx": options.num_ctx,
                "num_predict": options.num_predict,
            }
        });
        if let Some(images) = &request.images {
            if !images.is_empty() {
                payload["images"] = serde_json::json!(images);
            }
        }
        // items.id=263: a fixed answer shape, for generate_structured only.
        if let Some(schema) = format {
            payload["format"] = schema.clone();
        }
        if let Some(keep_alive) = self.keep_alive {
            payload["keep_alive"] = serde_json::json!(keep_alive);
        }

        let url = format!("{base}/api/generate");
        self.stream_reply(
            &url,
            &payload,
            |v| v["response"].as_str(),
            &ReplyMessages {
                unavailable: "The local AI isn't responding. \
                        Please try again, or use an external service.",
                stalled: "The local AI stopped responding. Please try again.",
                unexpected: "The local AI returned an unexpected response. \
                        Please try again.",
            },
            reply,
            shown,
        )
        .await
    }

    /// Sends one inference request asking for a streamed reply and puts its
    /// NDJSON lines together (NET-3). `text_of` picks a line's text. Waits up
    /// to `first_output_wait` for the headers and the first line, then up to
    /// `stall_wait` for each further piece; no time limit on the whole reply.
    /// Its size is capped (R34-3): one line at [`MAX_LINE_BYTES`], the reply
    /// text at [`MAX_REPLY_BYTES`]. Past either cap the read stops with
    /// `OllamaInvalidRequest`: the step stops with that message, with no retry
    /// and no offer of an external service.
    ///
    /// Once the reply has started, any failure (a stall, an `{"error": ...}`
    /// line, a broken body, a body that ends before its `done` line) is
    /// `OllamaTimeout`, which is never retried: the work already done would be
    /// started again from nothing. Before the first line, a stall is still
    /// `OllamaTimeout` and the other failures are `OllamaGeneration`.
    async fn stream_reply(
        &self,
        url: &str,
        payload: &Value,
        text_of: fn(&Value) -> Option<&str>,
        msg: &ReplyMessages,
        reply: &mut StreamedReply,
        mut shown: Option<&mut Coalescer<'_>>,
    ) -> Result<f64, ConductorError> {
        let start = std::time::Instant::now();
        let first_deadline = tokio::time::Instant::now() + self.first_output_wait;
        let stalled = || ConductorError::OllamaTimeout {
            plain_language: msg.stalled.to_owned(),
        };
        let unexpected = || ConductorError::OllamaGeneration {
            plain_language: msg.unexpected.to_owned(),
        };
        let too_long = || ConductorError::OllamaInvalidRequest {
            plain_language: REPLY_TOO_LONG.to_owned(),
        };
        // items.id=1105: the same words as `unexpected`, and the fact.
        let load_failed = || ConductorError::OllamaLoadFailed {
            plain_language: msg.unexpected.to_owned(),
        };

        let send = self.client.post(url).json(payload).send();
        let resp = match tokio::time::timeout_at(first_deadline, send).await {
            Err(_) => return Err(stalled()),
            Ok(Err(e)) if e.is_timeout() => return Err(stalled()),
            Ok(Err(_)) => {
                return Err(ConductorError::OllamaUnavailable {
                    plain_language: msg.unavailable.to_owned(),
                })
            }
            Ok(Ok(resp)) => resp,
        };

        let status = resp.status();
        if status == 400 {
            return Err(ConductorError::OllamaInvalidRequest {
                plain_language: "The local AI didn't understand the request. \
                    This is likely a configuration issue."
                    .to_owned(),
            });
        }
        // items.id=587: confirmed live against a real Ollama instance --
        // an unpulled model returns HTTP 404 {"error":"model '<name>' not
        // found"} on /api/generate and /api/chat, distinct from any other
        // generation fault. Checked before the generic !status.is_success()
        // branch below, which would otherwise swallow this into the generic
        // "returned an unexpected response" message.
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ConductorError::OllamaModelMissing {
                plain_language: "Quiet Rabbit's local models aren't installed yet.\
"
                .to_owned(),
            });
        }
        if !status.is_success() {
            return Err(if error_body_says_load_failed(resp, first_deadline).await {
                load_failed()
            } else {
                unexpected()
            });
        }

        let mut body = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut started = false;
        loop {
            // One wait per piece: a flush in the middle of it does not restart
            // the stall limit.
            let limit = if started {
                tokio::time::Instant::now() + self.stall_wait
            } else {
                first_deadline
            };
            let wait = tokio::time::timeout_at(limit, body.next());
            tokio::pin!(wait);
            let next = loop {
                let flush_at = shown.as_deref().and_then(Coalescer::deadline);
                tokio::select! {
                    biased;
                    () = sleep_until_opt(flush_at), if flush_at.is_some() => {
                        if let Some(out) = shown.as_deref_mut() {
                            out.flush();
                        }
                    }
                    next = &mut wait => break next,
                }
            };
            let chunk = match next {
                Err(_) => return Err(stalled()),
                Ok(None) => break,
                Ok(Some(Err(_))) => return Err(if started { stalled() } else { unexpected() }),
                Ok(Some(Ok(chunk))) => chunk,
            };
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                if pos > MAX_LINE_BYTES {
                    return Err(too_long());
                }
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let kind = reply.take_line(&line, text_of);
                if reply.content.len() > MAX_REPLY_BYTES {
                    return Err(too_long());
                }
                reply.pass_on(shown.as_deref_mut(), start);
                match kind {
                    Line::Blank => {}
                    Line::More => started = true,
                    Line::Done => return Ok(start.elapsed().as_secs_f64() * 1000.0),
                    Line::Failed { load } => {
                        return Err(if started {
                            stalled()
                        } else if load {
                            load_failed()
                        } else {
                            unexpected()
                        })
                    }
                }
            }
            // A line still without its newline may not grow past the cap.
            if buf.len() > MAX_LINE_BYTES {
                return Err(too_long());
            }
        }
        // The body ended. Its last line may lack the newline.
        let last = reply.take_line(&buf, text_of);
        if reply.content.len() > MAX_REPLY_BYTES {
            return Err(too_long());
        }
        reply.pass_on(shown, start);
        match last {
            Line::Done => Ok(start.elapsed().as_secs_f64() * 1000.0),
            Line::Failed { load: true } if !started => Err(load_failed()),
            _ => Err(if started || !buf.is_empty() {
                stalled()
            } else {
                unexpected()
            }),
        }
    }

    // -----------------------------------------------------------------------
    // Multi-turn chat
    // -----------------------------------------------------------------------

    /// Multi-turn chat for interview flows, Focus Builder, and disclosure dialogs.
    ///
    /// Latency is always tracked — never hardcoded to 0.
    /// The reply is always streamed from Ollama and returned whole (NET-3,
    /// [`STALL_WAIT`]).
    ///
    /// `_task_type` is required for oracle signature parity — it is used by
    /// routing and evaluation layers but is NOT part of the Ollama chat payload.
    ///
    /// Review R34-3: `num_predict` is sent, as `generate()` sends it, so a
    /// model that never stops is cut at the output budget (an answer cut there
    /// is Truncated, NET-9). The Python oracle's `chat()` left it out; with no
    /// total time limit since NET-3, that left only the context window.
    ///
    /// Python oracle: `chat()`
    pub async fn chat(
        &self,
        messages: &[ChatMessage],
        model: &str,
        _task_type: &str,
        options: Option<GenerateOptions>,
    ) -> Result<GenerateResponse, ConductorError> {
        if is_cloud_model_tag(model) {
            return Err(cloud_model_refusal(model));
        }
        let Some(base) = trusted_base_url() else {
            return Err(ConductorError::OllamaUnavailable {
                plain_language: "The local AI isn't responding. Please try again.".to_owned(),
            });
        };
        self.require_pinned_model(&base, model).await?;

        let opts = options.unwrap_or(GenerateOptions {
            temperature: 0.5,
            top_p: 0.90,
            num_ctx: 2048,
            num_predict: 2048,
        });

        let payload = serde_json::json!({
            "model": model,
            "messages": messages.iter().map(|m| serde_json::json!({
                "role": m.role,
                "content": m.content,
            })).collect::<Vec<_>>(),
            "stream": true,
            // items.id=1100: see the module doc on thinking.
            "think": false,
            "options": {
                "temperature": opts.temperature,
                "top_p": opts.top_p,
                "num_ctx": opts.num_ctx,
                "num_predict": opts.num_predict,
            }
        });

        let url = format!("{base}/api/chat");
        let mut reply = StreamedReply::default();
        let latency_ms = self
            .stream_reply(
                &url,
                &payload,
                |v| v["message"]["content"].as_str(),
                &ReplyMessages {
                    unavailable: "The local AI isn't responding. Please try again.",
                    stalled: "The local AI stopped responding. Please try again.",
                    unexpected: "The local AI returned an unexpected response. Please try again.",
                },
                &mut reply,
                None,
            )
            .await?;

        Ok(reply.into_response(model, latency_ms))
    }

    // -----------------------------------------------------------------------
    // Modelfile management
    // -----------------------------------------------------------------------

    /// Read the `QR-MODELFILE-VERSION` comment from the applied Modelfile.
    ///
    /// Returns `None` if the model is not found or the comment is absent.
    ///
    /// Python oracle: `get_applied_modelfile_version()`
    async fn get_applied_modelfile_version(&self, model_name: &str) -> Option<String> {
        let base = trusted_base_url()?;

        let url = format!("{base}/api/show");
        let resp = self
            .health_client
            .post(&url)
            .json(&serde_json::json!({ "name": model_name }))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let data: Value = resp.json().await.ok()?;
        let modelfile = data.get("modelfile")?.as_str()?;
        for line in modelfile.lines() {
            if let Some(rest) = line.strip_prefix("# QR-MODELFILE-VERSION:") {
                return Some(rest.trim().to_owned());
            }
        }
        None
    }

    /// Check whether the applied Modelfile matches the expected version.
    ///
    /// Python oracle: `check_modelfile_version()`
    pub async fn check_modelfile_version(
        &self,
        model_id: &str,
        expected_version: &str,
    ) -> ModelfileVersion {
        let applied = self.get_applied_modelfile_version(model_id).await;
        let is_current = applied.as_deref() == Some(expected_version);
        ModelfileVersion {
            model_id: model_id.to_owned(),
            expected_version: expected_version.to_owned(),
            applied_version: applied,
            is_current,
        }
    }

    /// DISABLED (items.id=856, decisions.id=840): always refuses and returns
    /// `false` without contacting the sidecar.
    ///
    /// A Modelfile can make Ollama pull from a registry host the user
    /// supplied (`FROM host/name:tag`) or load weights nobody reviewed
    /// (`FROM <path>`, `ADAPTER <path>`), which is exactly what the curated
    /// model boundary exists to prevent. Nothing calls this method, so it is
    /// closed rather than guarded: a check that mirrors Ollama's Modelfile
    /// parser could drift from it and let something through. Re-enabling it
    /// needs a caller, its own reviewed design and an approved change.
    ///
    /// The refusal comes before the sidecar trust check and before any
    /// request is built, so no connection is ever made. Returns `false`,
    /// never raises, as the original "infallible per oracle contract"
    /// signature required.
    ///
    /// Python oracle: `apply_modelfile()` (the oracle's behavior is
    /// intentionally not preserved here).
    pub async fn apply_modelfile(&self, model_name: &str, _modelfile_content: &str) -> bool {
        log::warn!(
            "ollama_client: apply_modelfile is disabled; refusing to create '{model_name}' \
             (items.id=856, decisions.id=840)"
        );
        false
    }

    // -----------------------------------------------------------------------
    // Model management (items.id=436)
    // -----------------------------------------------------------------------

    /// Pull a model via `/api/pull`, returning a stream of decoded NDJSON
    /// progress lines.
    ///
    /// This genuinely streams (unlike the old whole-body `/api/create` handling): each
    /// `Bytes` chunk from `reqwest::Response::bytes_stream()` is buffered
    /// and split on `\n` as it arrives, so a caller can report live
    /// progress on a pull that runs for minutes, rather than waiting for
    /// the whole body and inspecting only the last line. No
    /// `serde_json::Deserializer::from_reader`/`StreamDeserializer`
    /// precedent existed in this codebase to reuse — this is new
    /// streaming-parse code (`ndjson_lines` below).
    ///
    /// Resolves against Ollama's own configured default registry
    /// (`registry.ollama.ai`), never a user-suppliable host
    /// (decisions.id=840). This method enforces that itself (items.id=856):
    /// `tag` must be exactly one of
    /// `providers::curated_models::CURATED_LOCAL_MODEL_TAGS`, the search model
    /// or the image reader (items.id=1090), otherwise
    /// `OllamaModelError::ModelNotCurated` is returned before any
    /// connection is made. A host or path prefix, a digest, a different
    /// case or any tag nobody curated is refused. An accepted `tag` is
    /// passed through unchanged as `{"model": tag}`.
    ///
    /// A per-line `{"error": "..."}` (Ollama can report this mid-stream on
    /// an otherwise-200 response, e.g. a failed digest) is decoded into
    /// `PullProgressLine::error`, not raised here — the caller decides how
    /// to react, since this method's job is decoding, not orchestration.
    pub async fn pull_model(
        &self,
        tag: &str,
    ) -> Result<impl Stream<Item = Result<PullProgressLine, OllamaModelError>>, OllamaModelError>
    {
        if is_cloud_model_tag(tag) {
            log::warn!(
                "ollama_client: refusing to pull cloud-classified model tag '{tag}' (items.id=714)"
            );
            return Err(OllamaModelError::CloudModelRefused);
        }
        if !crate::providers::curated_models::is_curated_local_model_tag(tag)
            && tag != crate::providers::curated_models::SEARCH_MODEL_TAG
            && tag != crate::providers::curated_models::OCR_MODEL_TAG
        {
            log::warn!(
                "ollama_client: refusing to pull '{tag}': not in the curated local model set \
                 (items.id=856, decisions.id=840)"
            );
            return Err(OllamaModelError::ModelNotCurated);
        }
        let Some(base) = trusted_base_url() else {
            return Err(OllamaModelError::SidecarUntrusted);
        };

        let url = format!("{base}/api/pull");
        let resp = self
            .pull_client
            .post(&url)
            .json(&serde_json::json!({ "model": tag }))
            .send()
            .await
            .map_err(send_failure)?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(OllamaModelError::UnexpectedStatus { status, body });
        }

        Ok(ndjson_lines(resp.bytes_stream()))
    }

    /// Look up a model's content digest via `/api/tags`, matching on exact
    /// `name`. Returns `None` if the model isn't found or the request
    /// fails — never raises, matching `check_health()`'s own
    /// never-raises contract, since this is used only for the
    /// bug-report/support-tracing `providers.local_model_digest` column,
    /// not anything routing-critical.
    ///
    /// Deliberately re-queries `/api/tags` after a successful pull rather
    /// than reusing a digest seen mid-stream in `/api/pull`'s NDJSON lines
    /// — those digests identify individual manifest layers (e.g. the GGUF
    /// weights blob), not necessarily the same digest Ollama reports for
    /// the model as a whole via `/api/tags`.
    pub async fn get_model_digest(&self, tag: &str) -> Option<String> {
        let base = trusted_base_url()?;
        self.installed_digest(&base, tag, false)
            .await
            .ok()
            .flatten()
    }

    /// `Ok(Some(digest))` when `/api/tags` lists `tag`, `Ok(None)` when it
    /// does not, `Err(())` when the list could not be read. With `any_case` a
    /// spelling that differs only in case counts, after an exact one.
    async fn installed_digest(
        &self,
        base: &str,
        tag: &str,
        any_case: bool,
    ) -> Result<Option<String>, ()> {
        let url = format!("{base}/api/tags");
        let resp = self.health_client.get(&url).send().await.map_err(|_| ())?;
        if !resp.status().is_success() {
            return Err(());
        }
        let data: Value = resp.json().await.map_err(|_| ())?;
        let models = data.get("models").and_then(Value::as_array).ok_or(())?;
        Ok(models
            .iter()
            .find(|m| listed_name(m) == Some(tag))
            .or_else(|| {
                models.iter().find(|m| {
                    any_case && listed_name(m).is_some_and(|n| n.eq_ignore_ascii_case(tag))
                })
            })
            .and_then(|m| m.get("digest"))
            .and_then(|d| d.as_str())
            .map(str::to_owned))
    }

    /// items.id=598: every model the sidecar lists in `/api/tags`, with its
    /// digest, or `None` when the sidecar is not trusted or the list could not
    /// be read (a reader must then change nothing). Never raises.
    pub async fn list_tags(&self) -> Option<Vec<TagEntry>> {
        let base = trusted_base_url()?;
        let url = format!("{base}/api/tags");
        let resp = self.health_client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        parse_tags(&resp.json::<Value>().await.ok()?)
    }

    /// items.id=1035 (M-6): whether the installed `tag` has its pinned
    /// manifest digest, read from the sidecar at `base` now. The pin is the
    /// app's or the signed-in account's (items.id=1061, providers::pin_set).
    pub async fn check_pinned_digest(&self, base: &str, tag: &str) -> PinCheck {
        match pin_set::pin_for(tag) {
            Some(pin) => self.check_against(base, tag, &pin).await,
            None => PinCheck::NotPinned,
        }
    }

    async fn check_against(&self, base: &str, tag: &str, pin: &Pin) -> PinCheck {
        match self.installed_digest(base, tag, pin.any_case()).await {
            Err(()) => PinCheck::Unreadable,
            Ok(None) => PinCheck::NotInstalled,
            Ok(Some(d)) if crate::providers::curated_models::digest_is(pin.digest(), &d) => {
                PinCheck::Matches
            }
            Ok(Some(d)) => PinCheck::Mismatch(d),
        }
    }

    /// items.id=1035 (M-6): after a pull, the pulled model must have its
    /// pinned digest. Returns the digest to record. A different digest deletes
    /// the pulled copy (best effort); any other outcome keeps it. Either way
    /// the pull fails closed.
    pub async fn verify_pulled_model(&self, tag: &str) -> Result<Option<String>, OllamaModelError> {
        if !digest_check_on() {
            return Ok(self.get_model_digest(tag).await);
        }
        let Some(base) = trusted_base_url() else {
            return Err(OllamaModelError::SidecarUntrusted);
        };
        // Read once, so what is recorded is what was compared.
        let pin = pin_set::pin_for(tag);
        let checked = match &pin {
            Some(pin) => self.check_against(&base, tag, pin).await,
            None => PinCheck::NotPinned,
        };
        let shown = pin_set::log_name(tag);
        match checked {
            PinCheck::Matches => Ok(pin.map(|p| p.digest().to_owned())),
            PinCheck::Mismatch(_) => {
                log::warn!(
                    "ollama_client: pulled '{shown}' does not have its pinned digest; removing \
                     it (items.id=1035)"
                );
                if self.delete_model(tag).await.is_err() {
                    log::warn!("ollama_client: could not remove '{shown}' after the check");
                }
                Err(OllamaModelError::DigestMismatch)
            }
            other => {
                log::warn!(
                    "ollama_client: pulled '{shown}' could not be checked ({other:?}); the install \
                     fails and the copy is kept (items.id=1035)"
                );
                Err(OllamaModelError::ModelListUnreadable)
            }
        }
    }

    /// Refuses, before any inference call, a model QR has no pin for or one
    /// whose installed digest is not the pinned one (fail closed).
    async fn require_pinned_model(&self, base: &str, tag: &str) -> Result<(), ConductorError> {
        if !digest_check_on() {
            return Ok(());
        }
        match self.check_pinned_digest(base, tag).await {
            PinCheck::Matches => Ok(()),
            PinCheck::NotInstalled => Err(ConductorError::OllamaModelMissing {
                plain_language: "Quiet Rabbit's local models aren't installed yet.".to_owned(),
            }),
            PinCheck::Unreadable => Err(ConductorError::OllamaUnavailable {
                plain_language: "The local AI isn't responding. Please try again.".to_owned(),
            }),
            PinCheck::NotPinned => {
                log::warn!(
                    "ollama_client: refusing '{}': no digest pin (items.id=1035)",
                    pin_set::log_name(tag)
                );
                Err(ConductorError::OllamaInvalidRequest {
                    plain_language: MODEL_NOT_VERIFIED.to_owned(),
                })
            }
            PinCheck::Mismatch(_) => {
                log::warn!(
                    "ollama_client: refusing '{}': the installed digest is not the pinned one \
                     (items.id=1035)",
                    pin_set::log_name(tag)
                );
                Err(ConductorError::OllamaInvalidRequest {
                    plain_language: MODEL_NOT_VERIFIED.to_owned(),
                })
            }
        }
    }

    /// items.id=1098: one vector per input, from the sidecar's `/api/embed`.
    /// The model must have its pinned digest. `truncate: false`, so an input
    /// past the model's length is refused and not silently cut. The inputs are
    /// the user's text: neither they nor a response body are logged or
    /// returned in an error. Dropping the future closes the request.
    pub async fn embed(&self, tag: &str, inputs: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let Some(base) = trusted_base_url() else {
            return Err(EmbedError::Unavailable);
        };
        match self.check_pinned_digest(&base, tag).await {
            PinCheck::Matches => {}
            PinCheck::NotInstalled => return Err(EmbedError::NotInstalled),
            _ => return Err(EmbedError::Unavailable),
        }
        let resp = self
            .client
            .post(format!("{base}/api/embed"))
            .timeout(EMBED_WAIT)
            .json(&serde_json::json!({ "model": tag, "input": inputs, "truncate": false }))
            .send()
            .await
            .map_err(|_| EmbedError::Unavailable)?;
        if resp.status() == reqwest::StatusCode::BAD_REQUEST {
            return Err(EmbedError::Refused);
        }
        if !resp.status().is_success() {
            return Err(EmbedError::Unavailable);
        }
        #[derive(serde::Deserialize)]
        struct Embeddings {
            embeddings: Vec<Vec<f32>>,
        }
        let body: Embeddings = resp.json().await.map_err(|_| EmbedError::Unavailable)?;
        if body.embeddings.len() != inputs.len() {
            return Err(EmbedError::Unavailable);
        }
        Ok(body.embeddings)
    }

    /// Delete a locally installed model via `/api/delete`.
    ///
    /// Uses HTTP `DELETE`, not `POST` — confirmed live against the
    /// installed Ollama version (0.34.4): `POST /api/delete` returns
    /// `405 method not allowed`, `DELETE /api/delete` reaches the handler
    /// correctly. Resolves decisions.id=840's noted open compatibility
    /// question for that version.
    ///
    /// Treats `404 Not Found` ("model not found") as success — an
    /// already-absent model is not an error for an idempotent delete
    /// (the caller may be retrying after a partial failure, or the file
    /// was already removed by some other path).
    pub async fn delete_model(&self, tag: &str) -> Result<(), OllamaModelError> {
        let Some(base) = trusted_base_url() else {
            return Err(OllamaModelError::SidecarUntrusted);
        };

        let url = format!("{base}/api/delete");
        let resp = self
            .pull_client
            .delete(&url)
            .json(&serde_json::json!({ "model": tag }))
            .send()
            .await
            .map_err(send_failure)?;

        match resp.status() {
            s if s.is_success() => Ok(()),
            reqwest::StatusCode::NOT_FOUND => Ok(()),
            status => {
                let body = resp.text().await.unwrap_or_default();
                Err(OllamaModelError::UnexpectedStatus { status, body })
            }
        }
    }

    /// Gives a renamed model on disk its new name (`/api/copy`, items.id=1105).
    /// Only the name is written: both names then point at the same files, so
    /// nothing is downloaded and no space is used. The names come from
    /// `curated_models::RENAMED_MODELS` and nowhere else. The caller checks the
    /// digest under the new name.
    pub async fn copy_renamed(
        &self,
        renamed: &crate::providers::curated_models::RenamedModel,
    ) -> Result<(), OllamaModelError> {
        let Some(base) = trusted_base_url() else {
            return Err(OllamaModelError::SidecarUntrusted);
        };
        let resp = self
            .health_client
            .post(format!("{base}/api/copy"))
            .json(&serde_json::json!({ "source": renamed.was, "destination": renamed.now }))
            .send()
            .await
            .map_err(send_failure)?;
        if resp.status().is_success() {
            return Ok(());
        }
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        Err(OllamaModelError::UnexpectedStatus { status, body })
    }

    /// Efficiency review item 5: unload every model the sidecar holds in
    /// memory, so the last account's prompt context (the KV cache) does not
    /// stay in RAM after a lock, a logout or a change of account. Ollama's
    /// default keeps a model loaded for 5 minutes after its last use.
    ///
    /// Lists the loaded models (`/api/ps`) and sends each one a request with
    /// `keep_alive: 0`, which Ollama documents as "unload now". Returns how
    /// many models were asked to unload. Best effort: a failure is logged and
    /// skipped, never retried; an untrusted sidecar is not contacted.
    pub async fn unload_loaded_models(&self) -> usize {
        // One read of trust and port together (NET-7). Silent when untrusted:
        // a lock with no sidecar running is normal, not worth a warning.
        let Some(port) = crate::ollama_sidecar::trusted_port() else {
            return 0;
        };
        let base = format!("http://127.0.0.1:{port}");
        let url = format!("{base}/api/ps");
        let names: Vec<String> = match self.health_client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<serde_json::Value>().await {
                    Ok(body) => body
                        .get("models")
                        .and_then(|m| m.as_array())
                        .map(|models| {
                            models
                                .iter()
                                .filter_map(|m| {
                                    m.get("name")
                                        .or_else(|| m.get("model"))
                                        .and_then(|n| n.as_str())
                                        .map(str::to_owned)
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    Err(e) => {
                        log::warn!("[ollama] unload: could not read the loaded-model list: {e}");
                        return 0;
                    }
                }
            }
            Ok(resp) => {
                log::warn!("[ollama] unload: /api/ps answered {}", resp.status());
                return 0;
            }
            Err(e) => {
                log::warn!("[ollama] unload: could not list loaded models: {e}");
                return 0;
            }
        };

        let url = format!("{base}/api/generate");
        let mut unloaded = 0;
        for name in names {
            let sent = self
                .health_client
                .post(&url)
                .json(&serde_json::json!({ "model": name, "keep_alive": 0 }))
                .send()
                .await;
            match sent {
                Ok(resp) if resp.status().is_success() => unloaded += 1,
                Ok(resp) => log::warn!(
                    "[ollama] unload of {}: {}",
                    pin_set::log_name(&name),
                    resp.status()
                ),
                Err(e) => log::warn!(
                    "[ollama] unload of {} failed: {e}",
                    pin_set::log_name(&name)
                ),
            }
        }
        unloaded
    }

    /// What main.rs runs when `user_id`'s key leaves: unload now, and again
    /// once the account's running work has ended.
    ///
    /// An idle lock lets a run finish (items.id=576). Ollama does not cut off
    /// the answer in progress, but the run's next step can load the model
    /// again, which then stays for Ollama's default 5 minutes with that run's
    /// context. The second unload is skipped when the same account is signed
    /// in again (which a lock allows while old work still runs): the models
    /// are in use by their owner, and the next lock or sign-out unloads them.
    pub async fn unload_when_key_left(
        &self,
        key_registry: &KeyRegistry,
        user_id: &str,
        poll: Duration,
    ) -> usize {
        let mut unloaded = self.unload_loaded_models().await;
        if writer_gate::live_leases(user_id) == 0 {
            return unloaded;
        }
        loop {
            tokio::time::sleep(poll).await;
            let signed_in_again = key_registry.with_key(|k| k.user_id == user_id).await;
            if signed_in_again == Some(true) {
                return unloaded;
            }
            if writer_gate::live_leases(user_id) == 0 {
                break;
            }
        }
        unloaded += self.unload_loaded_models().await;
        unloaded
    }
}

/// Why [`OllamaClient::embed`] gave no vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EmbedError {
    #[error("the search model is not installed")]
    NotInstalled,
    /// The sidecar could not be asked, or answered something else.
    #[error("the local AI did not answer")]
    Unavailable,
    /// An input the model does not take (too long).
    #[error("the local AI refused the input")]
    Refused,
}

/// Errors from `pull_model`/`delete_model`. Deliberately NOT
/// `ConductorError`: that type's variants (`OllamaUnavailable`,
/// `OllamaTimeout`, etc.) are coupled to the Conductor step-execution
/// failure taxonomy (`conductor/failure.rs`'s F1/F_SYSTEM handling,
/// `action_id`/`focus_id`, retry-count branching) — a background model
/// install/delete has no action_id or FocusRun context and isn't a
/// candidate for that state machine's retry/tier-fallback semantics. This
/// is its own small error type instead, surfaced to the frontend as a
/// plain string by `commands::model_install`.
#[derive(Debug, thiserror::Error)]
pub enum OllamaModelError {
    #[error("request to Ollama failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Ollama returned HTTP {status}: {body}")]
    UnexpectedStatus {
        status: reqwest::StatusCode,
        body: String,
    },
    #[error("could not parse Ollama's response: {0}")]
    Decode(#[from] serde_json::Error),
    /// A mid-stream `{"error": "..."}` NDJSON line on an otherwise-200
    /// `/api/pull` response (e.g. a failed digest). Distinct from
    /// `UnexpectedStatus` — the HTTP status was fine, Ollama's own pull
    /// logic reported the failure inline.
    #[error("Ollama reported a pull failure: {0}")]
    Reported(String),
    /// items.id=586: refused before making any HTTP call, because QR's own
    /// sidecar trust gate (`ollama_sidecar::is_trusted()`) is false --
    /// distinct from `Http`/`UnexpectedStatus`, which both imply a call
    /// was actually attempted.
    #[error("QR's own sidecar is not confirmed running; refusing to contact it")]
    SidecarUntrusted,
    /// items.id=714: refused before making any HTTP call, because the tag
    /// names a model served from a remote service (`is_cloud_model_tag`).
    #[error("that model runs on a remote service; refusing to pull it on the local sidecar")]
    CloudModelRefused,
    /// items.id=856: refused before making any HTTP call, because the tag is
    /// not exactly one of `providers::curated_models::CURATED_LOCAL_MODEL_TAGS`
    /// (decisions.id=840: only curated models, only from registry.ollama.ai).
    #[error("that model is not in Quiet Rabbit's curated list; refusing to pull it")]
    ModelNotCurated,
    /// items.id=1035 (M-6): after a pull, the model Ollama lists does not
    /// have its pinned manifest digest. The pulled copy is removed.
    #[error("The downloaded model wasn't the version Quiet Rabbit checked, so it was removed.")]
    DigestMismatch,
    /// items.id=1035 (M-6): after a pull, the pulled model could not be
    /// checked: the model list could not be read, or does not show it. The
    /// install fails; nothing is removed, and `require_pinned_model` still
    /// refuses the model until its digest matches.
    #[error("The local AI isn't responding. Please try again.")]
    ModelListUnreadable,
}

/// A pull or delete whose connection was refused because it did not end in the
/// sidecar (items.id=1075) is the sidecar not being trusted, the error already
/// shown for that.
fn send_failure(e: reqwest::Error) -> OllamaModelError {
    if refused_connection(&e) {
        OllamaModelError::SidecarUntrusted
    } else {
        OllamaModelError::Http(e)
    }
}

/// The plain-language messages of one inference call's errors.
struct ReplyMessages {
    unavailable: &'static str,
    stalled: &'static str,
    unexpected: &'static str,
}

/// items.id=1105: the most of a failed request's body that is read.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// What the pinned Ollama (scripts/ollama/pin.json, 0.40.19) says when a model
/// cannot be started: llm/llama_server.go (WaitUntilRunning and the ping) and
/// the out-of-memory words of llm/status.go. Lowercase. Read at that tag's
/// source, not run. Re-read at a pin bump.
const LOAD_FAILURE_WORDS: &[&str] = &[
    "llama-server process has terminated",
    "llama-server process no longer running",
    "llama-server startup failed",
    "timed out waiting for llama-server to start",
    "out-of-memory during startup",
    "failed to load model",
    "error loading model",
    "out of memory",
    "out of device memory",
    "erroroutofmemory",
    "failed to allocate",
    "not enough memory",
    "insufficient memory",
];

/// Whether an `{"error": "..."}` value says the model could not load. The
/// server's text goes no further than this: it is not logged, stored or shown.
fn says_load_failed(v: &Value) -> bool {
    v.get("error").and_then(Value::as_str).is_some_and(|e| {
        let e = e.to_ascii_lowercase();
        LOAD_FAILURE_WORDS.iter().any(|w| e.contains(w))
    })
}

/// Whether the body of a failed request says so. Reads no more than
/// [`MAX_ERROR_BODY_BYTES`] and waits no longer than `deadline`.
async fn error_body_says_load_failed(
    resp: reqwest::Response,
    deadline: tokio::time::Instant,
) -> bool {
    let mut body = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Ok(Some(Ok(chunk))) = tokio::time::timeout_at(deadline, body.next()).await {
        if buf.len() + chunk.len() > MAX_ERROR_BODY_BYTES {
            return false;
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<Value>(&buf).is_ok_and(|v| says_load_failed(&v))
}

/// A streamed inference reply put together (NET-3). Holds reply text: never
/// printed.
#[derive(Default)]
struct StreamedReply {
    content: String,
    model: Option<String>,
    prompt_token_count: u32,
    output_token_count: u32,
    /// From the `done` line's `done_reason` (NET-9): Truncated for "length".
    completion_status: crate::providers::types::CompletionStatus,
    /// How much of `content` has been passed to a sink (items.id=1080).
    shown: usize,
    timing: LocalTiming,
}

/// What a streamed local reply took (items.id=1080). Numbers only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalTiming {
    /// From sending the request to the first piece of the reply.
    pub model_first_words_ms: Option<u64>,
    /// Ollama's own figures, from the final line: absent when the call did not
    /// reach it.
    pub load_ms: Option<u64>,
    pub generation_ms: Option<u64>,
    /// The final line's figures, for the model's speed (items.id=1064 P1).
    pub figures: OllamaFigures,
}

/// How a streamed local call ended. Holds reply text: never printed.
pub struct LocalStream {
    pub result: Result<GenerateResponse, ConductorError>,
    /// Exactly the text the sink was given, complete or not.
    pub received_text: String,
    pub cancelled: bool,
    pub timing: LocalTiming,
}

/// What one NDJSON line of an inference reply was.
enum Line {
    Blank,
    /// A piece of the reply; more follows.
    More,
    /// The final line (`"done": true`).
    Done,
    /// Not JSON, or an `{"error": ...}` line. `load`: the error says the
    /// model could not load.
    Failed {
        load: bool,
    },
}

impl StreamedReply {
    fn into_response(self, requested_model: &str, latency_ms: f64) -> GenerateResponse {
        GenerateResponse {
            content: self.content,
            model: self.model.unwrap_or_else(|| requested_model.to_owned()),
            prompt_token_count: self.prompt_token_count,
            output_token_count: self.output_token_count,
            latency_ms,
            completion_status: self.completion_status,
        }
    }

    /// Hand the sink whatever has arrived since the last call.
    fn pass_on(&mut self, shown: Option<&mut Coalescer<'_>>, sent: std::time::Instant) {
        let Some(out) = shown else { return };
        if self.shown == self.content.len() {
            return;
        }
        self.timing
            .model_first_words_ms
            .get_or_insert_with(|| sent.elapsed().as_millis() as u64);
        out.push(&self.content[self.shown..]);
        self.shown = self.content.len();
    }

    fn take_line(&mut self, line: &[u8], text_of: fn(&Value) -> Option<&str>) -> Line {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Line::Blank;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            return Line::Failed { load: false };
        };
        if v.get("error").is_some() {
            return Line::Failed {
                load: says_load_failed(&v),
            };
        }
        if let Some(text) = text_of(&v) {
            self.content.push_str(text);
        }
        if self.model.is_none() {
            self.model = v["model"].as_str().map(str::to_owned);
        }
        if v["done"].as_bool() == Some(true) {
            self.prompt_token_count = v["prompt_eval_count"].as_u64().unwrap_or(0) as u32;
            self.output_token_count = v["eval_count"].as_u64().unwrap_or(0) as u32;
            self.completion_status = completion_status_of(&v);
            let millis = |key: &str| v[key].as_u64().map(|ns| ns / 1_000_000);
            self.timing.load_ms = millis("load_duration");
            self.timing.generation_ms = millis("eval_duration");
            self.timing.figures = OllamaFigures::from_done_line(&v);
            return Line::Done;
        }
        Line::More
    }
}

/// One decoded line of Ollama's `/api/pull` NDJSON stream.
///
/// Field set matches Ollama's documented pull-progress shape. `error` is
/// `Some` only on a mid-stream failure line (e.g. a digest mismatch) —
/// `pull_model()` decodes it but leaves reacting to it to the caller.
#[derive(Debug, Clone, Deserialize)]
pub struct PullProgressLine {
    pub status: String,
    pub digest: Option<String>,
    pub total: Option<u64>,
    pub completed: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Adapts a raw `Stream<Item = reqwest::Result<Bytes>>` (as returned by
/// `Response::bytes_stream()`) into a stream of decoded NDJSON lines,
/// buffering partial lines across chunk boundaries. Blank lines are
/// skipped. On stream end, any remaining non-blank buffered content is
/// decoded as a final line (handles a response whose last line has no
/// trailing `\n`).
fn ndjson_lines<B: AsRef<[u8]>>(
    byte_stream: impl Stream<Item = reqwest::Result<B>> + Unpin,
) -> impl Stream<Item = Result<PullProgressLine, OllamaModelError>> {
    futures_util::stream::unfold(
        (byte_stream, Vec::<u8>::new(), false),
        |(mut byte_stream, mut buf, mut done)| async move {
            loop {
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    let line = &line[..line.len() - 1]; // strip the '\n'
                    if line.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    let parsed = serde_json::from_slice::<PullProgressLine>(line)
                        .map_err(OllamaModelError::from);
                    return Some((parsed, (byte_stream, buf, done)));
                }

                if done {
                    if !buf.is_empty() && !buf.iter().all(u8::is_ascii_whitespace) {
                        let parsed = serde_json::from_slice::<PullProgressLine>(&buf)
                            .map_err(OllamaModelError::from);
                        buf.clear();
                        return Some((parsed, (byte_stream, buf, done)));
                    }
                    return None;
                }

                match byte_stream.next().await {
                    Some(Ok(bytes)) => buf.extend_from_slice(bytes.as_ref()),
                    Some(Err(e)) => {
                        return Some((Err(OllamaModelError::from(e)), (byte_stream, buf, true)))
                    }
                    None => done = true,
                }
            }
        },
    )
}

// ---------------------------------------------------------------------------
// Free functions — no HTTP client required
// ---------------------------------------------------------------------------

/// Heuristic token count: ~4 chars per token.
///
/// Applies a 20% safety buffer for task types in `BUFFERED_TASK_TYPES`
/// that produce denser token output than the heuristic assumes.
/// Over-estimation is safe (triggers compaction earlier, never fails hard).
/// Under-estimation risks silent context window overflow.
///
/// Python oracle: `estimate_token_count()`
pub fn estimate_token_count(text: &str, task_type: &str) -> u32 {
    let base = (text.len() / 4) as u32;
    if BUFFERED_TASK_TYPES.contains(&task_type) {
        (base as f64 * 1.20) as u32
    } else {
        base
    }
}

/// Check whether a prompt fits within a model's context window.
///
/// `context_window` comes from the routing table model config.
/// Returns status and recommended action for `StepExecutor`.
/// Thresholds are env-tunable: `QR_CONTEXT_WARNING_THRESHOLD` (default 0.75)
/// and `QR_CONTEXT_HARD_LIMIT` (default 0.95).
///
/// `context_window == 0` triggers fail-safe: returns `Exceeded` with
/// `usage_fraction = 1.0` — matches Python oracle's missing-config guard.
///
/// Python oracle: `check_context_window()`
pub fn check_context_window(
    prompt: &str,
    task_type: &str,
    context_window: u32,
) -> ContextWindowStatus {
    if context_window == 0 {
        return ContextWindowStatus {
            status: ContextWindowStatusKind::Exceeded,
            token_estimate: estimate_token_count(prompt, task_type),
            context_window: 0,
            usage_fraction: 1.0,
            plain_language: Some(
                "Quiet Rabbit couldn't determine the model's capacity.".to_owned(),
            ),
            recommended_action: Some(RecommendedAction::CompactThenEscalate),
        };
    }

    let token_estimate = estimate_token_count(prompt, task_type);
    let usage_fraction = token_estimate as f64 / context_window as f64;
    let hard_limit = context_hard_limit();
    let warn_threshold = context_warning_threshold();

    if usage_fraction >= hard_limit {
        return ContextWindowStatus {
            status: ContextWindowStatusKind::Exceeded,
            token_estimate,
            context_window,
            usage_fraction,
            plain_language: Some(
                "This is too long for local processing. \
                You can use an external service or shorten the document."
                    .to_owned(),
            ),
            recommended_action: Some(RecommendedAction::CompactThenEscalate),
        };
    }

    if usage_fraction >= warn_threshold {
        let plain_language = if task_type == "long_context" {
            "This document is long. Local processing may miss details toward the end. \
            You can use an external service or continue locally."
                .to_owned()
        } else {
            "This is getting long — results may be less complete toward the end.".to_owned()
        };
        return ContextWindowStatus {
            status: ContextWindowStatusKind::Warn,
            token_estimate,
            context_window,
            usage_fraction,
            plain_language: Some(plain_language),
            recommended_action: Some(RecommendedAction::CompactThenEscalate),
        };
    }

    ContextWindowStatus {
        status: ContextWindowStatusKind::Ok,
        token_estimate,
        context_window,
        usage_fraction,
        plain_language: None,
        recommended_action: None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- sidecar trust gate (items.id=586) -----------------------------------

    /// Proves the gate actually stops the HTTP call from happening at all,
    /// not just that it returns an error -- a loopback listener standing in
    /// for "an unidentified process holds the port" must see zero
    /// connections while untrusted, even though `base_url()` points
    /// straight at it.
    #[tokio::test]
    async fn untrusted_sidecar_makes_zero_network_calls() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(false);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connection_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = connection_count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stream.is_ok() {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        });

        let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);

        let client = OllamaClient::new();

        let health = client.check_health().await;
        assert_eq!(health.status, ProviderStatus::Unavailable);
        assert_eq!(health.error.as_deref(), Some("sidecar_untrusted"));

        let request = GenerateRequest {
            provider_id: None,
            model_id: "test-model".to_owned(),
            prompt: "hi".to_owned(),
            images: None,
            task_type: "generic".to_owned(),
            stream: Some(false),
            options: None,
        };
        assert!(client.generate(&request).await.is_err());
        assert!(client.get_model_digest("test-model").await.is_none());

        // Give a real (if untrusted) call every chance to have landed.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            connection_count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no HTTP call should reach the port while the sidecar is untrusted"
        );
    }

    /// items.id=587: a real HTTP/1.1 404 response (confirmed live against a
    /// real Ollama instance to be the model-not-found shape) must map to
    /// OllamaModelMissing, not the generic OllamaGeneration branch. No HTTP-
    /// mocking crate exists in this project yet -- a raw std TcpListener
    /// writing the response by hand, same low-tech style as
    /// untrusted_sidecar_makes_zero_network_calls above, avoids adding one
    /// just for this.
    #[tokio::test]
    async fn generate_maps_a_404_not_found_response_to_model_missing() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = r#"{"error":"model 'definitely-not-a-real-model-xyz' not found"}"#;
                let response = format!(
                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);

        let client = OllamaClient::new();
        let request = GenerateRequest {
            provider_id: None,
            model_id: "definitely-not-a-real-model-xyz".to_owned(),
            prompt: "hi".to_owned(),
            images: None,
            task_type: "generic".to_owned(),
            stream: Some(false),
            options: None,
        };

        match client.generate(&request).await {
            Err(ConductorError::OllamaModelMissing { plain_language }) => {
                assert!(
                    plain_language.contains("aren't installed"),
                    "unexpected message: {plain_language}"
                );
            }
            other => panic!("expected OllamaModelMissing, got {other:?}"),
        }
    }

    // -- streamed replies (NET-3) -------------------------------------------

    use crate::auth::registry::{KeyRegistry, UnlockedKey};
    use crate::providers::loopback_test_server::{Canned, LoopbackServer, StreamStep};

    fn line(v: serde_json::Value) -> StreamStep {
        StreamStep::Chunk(format!("{v}\n").into_bytes())
    }

    fn ndjson(steps: Vec<StreamStep>) -> Canned {
        Canned::chunked(200, "application/x-ndjson", steps)
    }

    fn generate_request() -> GenerateRequest {
        GenerateRequest {
            provider_id: None,
            model_id: "local-model".to_owned(),
            prompt: "hi".to_owned(),
            images: None,
            task_type: "generic".to_owned(),
            stream: Some(false),
            options: None,
        }
    }

    /// NET-3: `/api/generate` is asked for a streamed reply, and its NDJSON
    /// lines are put together into one reply with the final line's counts.
    #[tokio::test]
    async fn generate_asks_for_a_streamed_reply_and_reads_its_lines() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![ndjson(vec![
            line(serde_json::json!({"model": "local-model", "response": "Hel", "done": false})),
            line(serde_json::json!({"model": "local-model", "response": "lo", "done": false})),
            line(
                serde_json::json!({"model": "local-model", "response": "", "done": true,
                                    "prompt_eval_count": 5, "eval_count": 2}),
            ),
        ])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let got = OllamaClient::new().generate(&generate_request()).await;
        crate::ollama_sidecar::force_trust_for_test(false);

        let sent = server.captured();
        assert_eq!(sent[0].json()["stream"], serde_json::json!(true));
        let reply = got.expect("a streamed reply");
        assert_eq!(reply.content, "Hello");
        assert_eq!(reply.prompt_token_count, 5);
        assert_eq!(reply.output_token_count, 2);
    }

    /// items.id=1064 P1: the final line's five figures come back with the
    /// reply, from the whole-body call too.
    #[tokio::test]
    async fn generate_timed_returns_the_final_lines_figures() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![ndjson(vec![
            line(serde_json::json!({"model": "local-model", "response": "Hi", "done": false})),
            line(
                serde_json::json!({"model": "local-model", "response": "", "done": true,
                "prompt_eval_count": 5, "prompt_eval_duration": 7_000_000u64,
                "eval_count": 40, "eval_duration": 2_000_000_000u64,
                "load_duration": 900_000_000u64}),
            ),
        ])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let (got, timing) = OllamaClient::new()
            .generate_timed(&generate_request())
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert_eq!(got.expect("a reply").content, "Hi");
        assert_eq!(
            timing.figures,
            crate::providers::model_speed::OllamaFigures {
                eval_count: Some(40),
                eval_duration_ns: Some(2_000_000_000),
                prompt_eval_count: Some(5),
                prompt_eval_duration_ns: Some(7_000_000),
                load_duration_ns: Some(900_000_000),
            }
        );
        assert_eq!(timing.load_ms, Some(900));
    }

    /// items.id=1064 P3: a run's client asks Ollama to keep the model loaded
    /// for the run; a plain client sends no keep_alive (Ollama's default).
    #[tokio::test]
    async fn a_run_client_sends_its_keep_alive_and_a_plain_one_sends_none() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let done = || {
            ndjson(vec![line(
                serde_json::json!({"model": "local-model", "response": "ok",
                "done": true, "eval_count": 1}),
            )])
        };
        let server = LoopbackServer::start(vec![done(), done()]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        OllamaClient::new()
            .with_keep_alive(RUN_KEEP_ALIVE)
            .generate(&generate_request())
            .await
            .unwrap();
        OllamaClient::new()
            .generate(&generate_request())
            .await
            .unwrap();
        crate::ollama_sidecar::force_trust_for_test(false);

        let sent = server.captured();
        assert_eq!(sent[0].json()["keep_alive"], serde_json::json!("10m"));
        assert!(sent[1].json().get("keep_alive").is_none());
    }

    /// items.id=1105: only the server's own load words, before any output,
    /// are a load failure, and they are not passed on.
    #[tokio::test]
    async fn a_load_failure_is_typed_and_the_servers_words_are_dropped() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let words = "llama-server process has terminated: SECRET-DETAIL";
        let error = serde_json::json!({ "error": words });
        let oversized = serde_json::json!({
            "error": format!("{words}{}", "x".repeat(MAX_ERROR_BODY_BYTES))
        });
        let piece = serde_json::json!({"response": "Hel", "done": false});
        let cases = [
            (Canned::json(500, &error.to_string()), "load"),
            (ndjson(vec![line(error.clone())]), "load"),
            // The last line without its newline.
            (Canned::json(200, &error.to_string()), "load"),
            (Canned::json(500, &oversized.to_string()), "general"),
            (Canned::json(500, r#"{"error":"bad thing"}"#), "general"),
            (Canned::json(500, words), "general"),
            (ndjson(vec![line(piece), line(error)]), "stalled"),
        ];
        for (canned, expected) in cases {
            let server = LoopbackServer::start(vec![canned]);
            let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
            let got = OllamaClient::new().generate(&generate_request()).await;
            let got = got.expect_err("a failure");
            let kind = match &got {
                ConductorError::OllamaLoadFailed { .. } => "load",
                ConductorError::OllamaGeneration { .. } => "general",
                ConductorError::OllamaTimeout { .. } => "stalled",
                _ => "other",
            };
            assert_eq!(kind, expected);
            assert!(!format!("{got:?}").contains("SECRET-DETAIL"), "{got:?}");
        }
        crate::ollama_sidecar::force_trust_for_test(false);
    }

    // -- items.id=1035 (M-6): the digest pin --------------------------------

    fn tags_listing(tag: &str, digest: &str) -> Canned {
        Canned::json(
            200,
            &serde_json::json!({"models": [{"name": tag, "model": tag, "digest": digest}]})
                .to_string(),
        )
    }

    fn pinned_request(tag: &str) -> GenerateRequest {
        GenerateRequest {
            model_id: tag.to_owned(),
            ..generate_request()
        }
    }

    fn a_reply() -> Canned {
        ndjson(vec![line(serde_json::json!({
            "model": "llama3.2:3b", "response": "ok", "done": true,
            "prompt_eval_count": 1, "eval_count": 1
        }))])
    }

    /// The model runs only when `/api/tags` shows its pinned digest, and the
    /// check is made before the inference request.
    #[tokio::test]
    async fn generate_and_chat_run_a_model_with_its_pinned_digest() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _check = DigestCheckGuard::on();
        crate::ollama_sidecar::force_trust_for_test(true);
        let pin = crate::providers::curated_models::pinned_digest("llama3.2:3b").unwrap();
        let server = LoopbackServer::start(vec![
            tags_listing("llama3.2:3b", pin),
            a_reply(),
            tags_listing("llama3.2:3b", &format!("sha256:{pin}")),
            ndjson(vec![line(serde_json::json!({
                "model": "llama3.2:3b", "message": {"role": "assistant", "content": "ok"},
                "done": true
            }))]),
        ]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let client = OllamaClient::new();
        let generated = client.generate(&pinned_request("llama3.2:3b")).await;
        let chatted = client
            .chat(
                &[ChatMessage {
                    role: crate::providers::types::ChatRole::User,
                    content: "hi".to_owned(),
                }],
                "llama3.2:3b",
                "generic",
                None,
            )
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert_eq!(generated.expect("pinned model runs").content, "ok");
        assert_eq!(chatted.expect("pinned model runs").content, "ok");
        let paths: Vec<String> = server.captured().into_iter().map(|c| c.path).collect();
        assert_eq!(
            paths,
            ["/api/tags", "/api/generate", "/api/tags", "/api/chat"]
        );
    }

    /// Fail closed: a different digest, a model Ollama does not list, a tag
    /// with no pin and an unreadable list all refuse, and no inference
    /// request is made.
    #[tokio::test]
    async fn generate_refuses_a_model_without_its_pinned_digest() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _check = DigestCheckGuard::on();
        crate::ollama_sidecar::force_trust_for_test(true);
        let other = "0".repeat(64);
        let ocr_pin = crate::providers::curated_models::pinned_digest(
            crate::providers::curated_models::OCR_MODEL_TAG,
        )
        .unwrap();
        let cases: Vec<(&str, Canned, &str)> = vec![
            (
                "llama3.2:3b",
                tags_listing("llama3.2:3b", &other),
                "invalid",
            ),
            // The OCR model's pin does not open a chat model.
            (
                "llama3.1:8b",
                tags_listing("llama3.1:8b", ocr_pin),
                "invalid",
            ),
            (
                "llama3.2:3b",
                tags_listing("llama3.1:8b", &other),
                "missing",
            ),
            ("llama3.2:3b", Canned::json(500, "{}"), "unavailable"),
            (
                "llama3.2:3b",
                Canned::json(200, "{\"nope\": 1}"),
                "unavailable",
            ),
        ];
        for (tag, tags, want) in cases {
            let server = LoopbackServer::start(vec![tags, a_reply()]);
            let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
            let got = OllamaClient::new().generate(&pinned_request(tag)).await;
            let kind = match got {
                Err(ConductorError::OllamaInvalidRequest { plain_language }) => {
                    assert_eq!(plain_language, MODEL_NOT_VERIFIED);
                    "invalid"
                }
                Err(ConductorError::OllamaModelMissing { .. }) => "missing",
                Err(ConductorError::OllamaUnavailable { .. }) => "unavailable",
                other => panic!("{tag}: expected a refusal, got {other:?}"),
            };
            assert_eq!(kind, want, "{tag}");
            let paths: Vec<String> = server.captured().into_iter().map(|c| c.path).collect();
            assert_eq!(paths, ["/api/tags"], "{tag}: no inference request");
        }

        // No pin at all: refused before any request.
        let server = LoopbackServer::start(vec![a_reply()]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let got = OllamaClient::new()
            .generate(&pinned_request("llama3.2:1b"))
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);
        assert!(
            matches!(got, Err(ConductorError::OllamaInvalidRequest { .. })),
            "{got:?}"
        );
        assert!(
            server.captured().is_empty(),
            "nothing is asked of the sidecar"
        );
    }

    // -- items.id=1061: a model the account added ---------------------------

    const ADDED_PIN: &str = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f";

    /// Signs an account in with `names` recorded at [`ADDED_PIN`]; the key
    /// leaving is the caller's `registry.clear()`.
    async fn signed_in_with(registry: &KeyRegistry, names: &[&str]) {
        let user_id = uuid::Uuid::new_v4().to_string();
        registry
            .replace(UnlockedKey {
                user_id: user_id.clone(),
                data_key: [7; 32],
                key_epoch: 1,
                sharing_private_key: [8; 32],
                unlocked_at: "2026-12-26T00:00:00Z".to_owned(),
            })
            .await;
        let ticket = registry.open_user_pins(&user_id).await.unwrap();
        pin_set::fill(
            ticket,
            names
                .iter()
                .map(|n| ((*n).to_owned(), ADDED_PIN.to_owned())),
        );
    }

    /// An added model runs only with its recorded digest, also when the list
    /// shows it under the spelling first pulled.
    #[tokio::test]
    async fn an_added_model_runs_only_with_its_recorded_digest() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _check = DigestCheckGuard::on();
        crate::ollama_sidecar::force_trust_for_test(true);
        let registry = KeyRegistry::default();
        signed_in_with(&registry, &["mistral:7b-Q4"]).await;
        let server = LoopbackServer::start(vec![
            tags_listing("mistral:7b-q4", ADDED_PIN),
            a_reply(),
            tags_listing("mistral:7b-Q4", &"0".repeat(64)),
        ]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let client = OllamaClient::new();

        let run = client.generate(&pinned_request("mistral:7b-Q4")).await;
        let other = client.generate(&pinned_request("mistral:7b-Q4")).await;
        registry.clear().await;
        let locked = client.generate(&pinned_request("mistral:7b-Q4")).await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert_eq!(run.expect("the recorded digest runs").content, "ok");
        for refused in [other, locked] {
            assert!(
                matches!(refused, Err(ConductorError::OllamaInvalidRequest { .. })),
                "{refused:?}"
            );
        }
        let paths: Vec<String> = server.captured().into_iter().map(|c| c.path).collect();
        assert_eq!(paths, ["/api/tags", "/api/generate", "/api/tags"]);
    }

    /// A user row under a compiled name changes nothing.
    #[tokio::test]
    async fn a_compiled_name_with_a_user_row_still_needs_the_compiled_digest() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _check = DigestCheckGuard::on();
        crate::ollama_sidecar::force_trust_for_test(true);
        let registry = KeyRegistry::default();
        signed_in_with(&registry, &["llama3.2:3b"]).await;
        let server = LoopbackServer::start(vec![tags_listing("llama3.2:3b", ADDED_PIN), a_reply()]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let got = OllamaClient::new()
            .generate(&pinned_request("llama3.2:3b"))
            .await;
        registry.clear().await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(
            matches!(got, Err(ConductorError::OllamaInvalidRequest { .. })),
            "{got:?}"
        );
        assert_eq!(server.captured().len(), 1);
    }

    /// A call made between an unlock and the end of its read is refused, and
    /// runs once the read has landed.
    #[tokio::test]
    async fn a_call_before_the_pins_are_read_is_refused() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _check = DigestCheckGuard::on();
        crate::ollama_sidecar::force_trust_for_test(true);
        let registry = KeyRegistry::default();
        signed_in_with(&registry, &[]).await;
        let user_id = registry.with_key(|k| k.user_id.clone()).await.unwrap();
        let ticket = registry.open_user_pins(&user_id).await.unwrap();
        let server = LoopbackServer::start(vec![tags_listing("mistral:7b", ADDED_PIN), a_reply()]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let client = OllamaClient::new();

        let early = client.generate(&pinned_request("mistral:7b")).await;
        assert!(server.captured().is_empty(), "nothing is asked of it");
        pin_set::fill(ticket, [("mistral:7b".to_owned(), ADDED_PIN.to_owned())]);
        let late = client.generate(&pinned_request("mistral:7b")).await;
        registry.clear().await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(
            matches!(early, Err(ConductorError::OllamaInvalidRequest { .. })),
            "{early:?}"
        );
        assert_eq!(late.expect("the read has landed").content, "ok");
    }

    /// The check after a pull records the added model's own pin.
    #[tokio::test]
    async fn a_pulled_added_model_is_checked_against_its_recorded_pin() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _check = DigestCheckGuard::on();
        crate::ollama_sidecar::force_trust_for_test(true);
        let registry = KeyRegistry::default();
        signed_in_with(&registry, &["mistral:7b"]).await;
        let server = LoopbackServer::start(vec![tags_listing("mistral:7b", ADDED_PIN)]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let got = OllamaClient::new().verify_pulled_model("mistral:7b").await;
        registry.clear().await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert_eq!(got.unwrap().as_deref(), Some(ADDED_PIN));
    }

    /// NET-3: the same for `/api/chat`, whose lines carry `message.content`.
    #[tokio::test]
    async fn chat_asks_for_a_streamed_reply_and_reads_its_lines() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![ndjson(vec![
            line(serde_json::json!({"model": "local-model",
                                    "message": {"role": "assistant", "content": "Hel"}, "done": false})),
            line(serde_json::json!({"model": "local-model",
                                    "message": {"role": "assistant", "content": "lo"}, "done": false})),
            line(serde_json::json!({"model": "local-model",
                                    "message": {"role": "assistant", "content": ""}, "done": true,
                                    "prompt_eval_count": 5, "eval_count": 2})),
        ])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let messages = [ChatMessage {
            role: crate::providers::types::ChatRole::User,
            content: "hi".to_owned(),
        }];

        let got = OllamaClient::new()
            .chat(&messages, "local-model", "generic", None)
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        let sent = server.captured();
        assert_eq!(sent[0].json()["stream"], serde_json::json!(true));
        let reply = got.expect("a streamed reply");
        assert_eq!(reply.content, "Hello");
        assert_eq!(reply.output_token_count, 2);
    }

    /// Review R34-3 (was `r34_3_a_streamed_local_reply_has_no_size_limit` in
    /// the PR #34 review, which passed while the flaw existed): a streamed
    /// local reply past MAX_REPLY_BYTES is stopped, not accepted whole, and
    /// is never retried.
    #[tokio::test]
    async fn r34_3_a_streamed_local_reply_past_the_size_cap_is_stopped() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let piece = "x".repeat(1024 * 1024);
        let mut steps = Vec::new();
        for _ in 0..9 {
            steps.push(line(
                serde_json::json!({"model": "local-model", "response": piece, "done": false}),
            ));
        }
        steps.push(line(
            serde_json::json!({"model": "local-model", "response": "", "done": true, "eval_count": 9}),
        ));
        let server = LoopbackServer::start(vec![ndjson(steps)]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let got = OllamaClient::new().generate(&generate_request()).await;
        crate::ollama_sidecar::force_trust_for_test(false);

        match got {
            // Not OllamaTimeout: that one is replaced by the "stopped
            // responding" text where an external service can be offered.
            Err(ConductorError::OllamaInvalidRequest { plain_language }) => {
                assert_eq!(plain_language, REPLY_TOO_LONG);
            }
            other => panic!(
                "a 9 MiB local reply must be stopped: {:?}",
                other.map(|r| r.content.len())
            ),
        }
    }

    /// R34-3: one line longer than MAX_LINE_BYTES is stopped while it is
    /// still arriving, with or without its newline.
    #[tokio::test]
    async fn r34_3_a_local_reply_line_past_the_line_cap_is_stopped() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let long = "y".repeat(MAX_LINE_BYTES + 1);
        for steps in [
            vec![StreamStep::Chunk(long.clone().into_bytes())],
            vec![StreamStep::Chunk(format!("{long}\n").into_bytes())],
        ] {
            let server = LoopbackServer::start(vec![ndjson(steps)]);
            let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
            let got = OllamaClient::new().generate(&generate_request()).await;
            assert!(
                matches!(&got, Err(ConductorError::OllamaInvalidRequest { plain_language }) if plain_language == REPLY_TOO_LONG),
                "{:?}",
                got.map(|r| r.content.len())
            );
        }
        crate::ollama_sidecar::force_trust_for_test(false);
    }

    /// R34-3: a reply just under both caps is read whole, final line included.
    #[tokio::test]
    async fn r34_3_a_large_reply_under_the_caps_is_read_whole() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let piece = "z".repeat(1024 * 1024);
        let mut steps = Vec::new();
        for _ in 0..7 {
            steps.push(line(
                serde_json::json!({"model": "local-model", "response": piece, "done": false}),
            ));
        }
        steps.push(line(
            serde_json::json!({"model": "local-model", "response": "", "done": true,
                                            "context": vec![1u32; 100_000], "eval_count": 7}),
        ));
        let server = LoopbackServer::start(vec![ndjson(steps)]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let got = OllamaClient::new().generate(&generate_request()).await;
        crate::ollama_sidecar::force_trust_for_test(false);
        assert_eq!(got.expect("under the caps").content.len(), 7 * 1024 * 1024);
    }

    /// R34-3: chat() sends an output budget, like generate(): the caller's
    /// num_predict, else 2048.
    #[tokio::test]
    async fn r34_3_chat_sends_num_predict() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let done = || {
            ndjson(vec![line(serde_json::json!({"model": "local-model",
                "message": {"role": "assistant", "content": "ok"}, "done": true}))])
        };
        let server = LoopbackServer::start(vec![done(), done()]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let messages = [ChatMessage {
            role: crate::providers::types::ChatRole::User,
            content: "hi".to_owned(),
        }];
        let client = OllamaClient::new();
        client
            .chat(&messages, "local-model", "generic", None)
            .await
            .expect("first");
        client
            .chat(
                &messages,
                "local-model",
                "generic",
                Some(GenerateOptions {
                    temperature: 0.2,
                    top_p: 0.9,
                    num_ctx: 4096,
                    num_predict: 300,
                }),
            )
            .await
            .expect("second");
        crate::ollama_sidecar::force_trust_for_test(false);
        let sent = server.captured();
        assert_eq!(
            sent[0].json()["options"]["num_predict"],
            serde_json::json!(2048)
        );
        assert_eq!(
            sent[1].json()["options"]["num_predict"],
            serde_json::json!(300)
        );
    }

    /// Stacking guard (handoff 3, task 8): NET-9 must survive NET-3's
    /// streamed reader. Ollama sends `done_reason` only on the final `done`
    /// line of a streamed reply, after the text pieces. "length" there makes
    /// the answer Truncated on both endpoints, whether the final line ends
    /// in a newline (read in the loop) or the body ends without one and the
    /// line is split across chunks (read after the loop). "stop" stays
    /// Complete. Fails if the streamed reader drops `done_reason`.
    #[tokio::test]
    async fn a_streamed_answer_cut_off_at_the_output_limit_is_truncated_not_complete() {
        use crate::providers::types::CompletionStatus;

        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let gen_piece = |t: &str| {
            line(serde_json::json!({"model": "local-model", "response": t, "done": false}))
        };
        let chat_piece = |t: &str| {
            line(serde_json::json!({"model": "local-model",
                                    "message": {"role": "assistant", "content": t}, "done": false}))
        };
        let gen_done = |reason: &str| {
            serde_json::json!({"model": "local-model", "response": "", "done": true,
                               "done_reason": reason, "eval_count": 260})
            .to_string()
        };
        let chat_done = |reason: &str| {
            serde_json::json!({"model": "local-model",
                               "message": {"role": "assistant", "content": ""}, "done": true,
                               "done_reason": reason, "eval_count": 260})
            .to_string()
        };
        // The final line split in two chunks, with no newline at the end.
        let split_tail = |done: String| {
            let (a, b) = done.split_at(done.len() / 2);
            vec![
                StreamStep::Chunk(a.as_bytes().to_vec()),
                StreamStep::Chunk(b.as_bytes().to_vec()),
            ]
        };
        let server = LoopbackServer::start(vec![
            ndjson(vec![
                gen_piece("cut off "),
                gen_piece("mid-sen"),
                StreamStep::Chunk(format!("{}\n", gen_done("length")).into_bytes()),
            ]),
            ndjson(
                [
                    vec![gen_piece("cut off "), gen_piece("mid-sen")],
                    split_tail(gen_done("length")),
                ]
                .concat(),
            ),
            ndjson(vec![
                gen_piece("whole."),
                StreamStep::Chunk(format!("{}\n", gen_done("stop")).into_bytes()),
            ]),
            ndjson(vec![
                chat_piece("cut off "),
                chat_piece("mid-sen"),
                StreamStep::Chunk(format!("{}\n", chat_done("length")).into_bytes()),
            ]),
            ndjson(
                [
                    vec![chat_piece("cut off "), chat_piece("mid-sen")],
                    split_tail(chat_done("length")),
                ]
                .concat(),
            ),
            ndjson(vec![
                chat_piece("whole."),
                StreamStep::Chunk(format!("{}\n", chat_done("stop")).into_bytes()),
            ]),
        ]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let client = OllamaClient::new();
        let messages = [ChatMessage {
            role: crate::providers::types::ChatRole::User,
            content: "hi".to_owned(),
        }];

        let mut got = Vec::new();
        for _ in 0..3 {
            got.push(client.generate(&generate_request()).await);
        }
        for _ in 0..3 {
            got.push(client.chat(&messages, "local-model", "generic", None).await);
        }
        crate::ollama_sidecar::force_trust_for_test(false);

        let got: Vec<_> = got
            .into_iter()
            .map(|r| r.expect("a streamed reply"))
            .collect();
        for (i, want) in [
            CompletionStatus::Truncated,
            CompletionStatus::Truncated,
            CompletionStatus::Complete,
            CompletionStatus::Truncated,
            CompletionStatus::Truncated,
            CompletionStatus::Complete,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(got[i].completion_status, want, "reply {i}");
        }
        for i in [0, 1, 3, 4] {
            assert_eq!(
                got[i].content, "cut off mid-sen",
                "reply {i}: text kept as it is"
            );
        }
        assert_eq!(got[0].output_token_count, 260);
    }

    /// NET-3: an error line part way through is not a reply, and is not
    /// started again from nothing.
    #[tokio::test]
    async fn an_error_line_after_output_started_is_not_retried() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![ndjson(vec![
            line(serde_json::json!({"model": "local-model", "response": "Hel", "done": false})),
            line(serde_json::json!({"error": "out of memory"})),
        ])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let got = OllamaClient::new().generate(&generate_request()).await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(
            matches!(got, Err(ConductorError::OllamaTimeout { .. })),
            "{got:?}"
        );
    }

    /// NET-3: a reply that keeps arriving is never cut off, however long it
    /// takes in total. Here it takes several times the stall limit.
    #[tokio::test]
    async fn a_long_reply_that_keeps_arriving_is_not_cut_off() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let mut steps = Vec::new();
        for _ in 0..8 {
            steps.push(line(
                serde_json::json!({"model": "local-model", "response": "x", "done": false}),
            ));
            steps.push(StreamStep::Pause(Duration::from_millis(250)));
        }
        steps.push(line(
            serde_json::json!({"model": "local-model", "response": "", "done": true,
                                           "prompt_eval_count": 1, "eval_count": 8}),
        ));
        let server = LoopbackServer::start(vec![ndjson(steps)]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let got = OllamaClient::with_waits(Duration::from_secs(10), Duration::from_millis(750))
            .generate(&generate_request())
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert_eq!(got.expect("the whole reply").content, "xxxxxxxx");
    }

    /// NET-3: a reply that stops part way times out at the stall limit, as a
    /// timeout (which is not retried).
    #[tokio::test]
    async fn a_reply_that_stalls_part_way_times_out() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![ndjson(vec![
            line(serde_json::json!({"model": "local-model", "response": "x", "done": false})),
            StreamStep::Pause(Duration::from_secs(20)),
        ])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let got = OllamaClient::with_waits(Duration::from_secs(10), Duration::from_millis(300))
            .generate(&generate_request())
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(
            matches!(got, Err(ConductorError::OllamaTimeout { .. })),
            "{got:?}"
        );
    }

    /// NET-3: a model that never starts its reply times out at the first
    /// output limit.
    #[tokio::test]
    async fn a_reply_that_never_starts_times_out() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![ndjson(vec![StreamStep::Pause(
            Duration::from_secs(20),
        )])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let got = OllamaClient::with_waits(Duration::from_millis(300), Duration::from_secs(10))
            .generate(&generate_request())
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(
            matches!(got, Err(ConductorError::OllamaTimeout { .. })),
            "{got:?}"
        );
    }

    /// NET-3: a body that ends before its `done` line is not a whole reply,
    /// and is not started again from nothing.
    #[tokio::test]
    async fn a_reply_cut_after_output_started_is_not_retried() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![ndjson(vec![line(
            serde_json::json!({"model": "local-model", "response": "x", "done": false}),
        )])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let got = OllamaClient::new().generate(&generate_request()).await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(
            matches!(got, Err(ConductorError::OllamaTimeout { .. })),
            "{got:?}"
        );
    }

    /// Before any output there is no work to throw away: the failure keeps
    /// its retryable class.
    #[tokio::test]
    async fn a_failure_before_any_output_can_still_be_retried() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        // A load failure is a type of its own and is retried the same way
        // (failure.rs).
        for (steps, load) in [
            (
                vec![line(serde_json::json!({"error": "out of memory"}))],
                true,
            ),
            (vec![], false),
        ] {
            let server = LoopbackServer::start(vec![ndjson(steps)]);
            let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
            let got = OllamaClient::new().generate(&generate_request()).await;
            let kept = match got {
                Err(ConductorError::OllamaLoadFailed { .. }) => load,
                Err(ConductorError::OllamaGeneration { .. }) => !load,
                _ => false,
            };
            assert!(kept, "{got:?}");
        }
        crate::ollama_sidecar::force_trust_for_test(false);
    }

    // -- items.id=1080: the reply passed on as it arrives ------------------

    /// A sink that keeps what it was given.
    #[derive(Default)]
    struct Heard(std::sync::Mutex<Vec<(u32, String)>>);

    impl Heard {
        fn text(&self) -> String {
            self.0.lock().unwrap().iter().map(|d| d.1.clone()).collect()
        }
        async fn wait_for(&self, text: &str) {
            for _ in 0..500 {
                if self.text() == text {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never heard {text:?}, only {:?}", self.text());
        }
    }

    impl StreamSink for Heard {
        fn delta(&self, seq: u32, text: &str) {
            self.0.lock().unwrap().push((seq, text.to_owned()));
        }
    }

    fn piece(text: &str) -> StreamStep {
        line(serde_json::json!({"model": "local-model", "response": text, "done": false}))
    }

    #[tokio::test]
    async fn streamed_pieces_reach_the_sink_in_order_and_equal_the_reply() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![ndjson(vec![
            piece("Hel"),
            StreamStep::Pause(Duration::from_millis(120)),
            piece("lo "),
            line(
                serde_json::json!({"model": "local-model", "response": "there", "done": true,
                                    "eval_count": 3, "load_duration": 2_000_000u64,
                                    "eval_duration": 5_000_000u64}),
            ),
        ])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let heard = Heard::default();

        let out = OllamaClient::new()
            .generate_streamed(&generate_request(), &heard, &CancellationToken::new())
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(!out.cancelled);
        let reply = out.result.expect("a reply");
        assert_eq!(reply.content, "Hello there");
        assert_eq!(out.received_text, "Hello there");
        assert_eq!(heard.text(), "Hello there");
        let seqs: Vec<u32> = heard.0.lock().unwrap().iter().map(|d| d.0).collect();
        assert_eq!(seqs, (0..seqs.len() as u32).collect::<Vec<_>>());
        assert!(seqs.len() >= 2, "the first piece did not wait for the rest");
        assert!(out.timing.model_first_words_ms.is_some());
        assert_eq!(out.timing.load_ms, Some(2));
        assert_eq!(out.timing.generation_ms, Some(5));
    }

    /// Words waiting in the batch go out while the model is quiet.
    #[tokio::test]
    async fn a_batched_piece_is_not_held_while_the_model_pauses() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![ndjson(vec![
            piece("one "),
            piece("two"),
            StreamStep::HoldLines(Duration::from_secs(20)),
        ])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let heard = std::sync::Arc::new(Heard::default());
        let cancel = CancellationToken::new();

        let (sink, stop) = (heard.clone(), cancel.clone());
        let call = tokio::spawn(async move {
            OllamaClient::new()
                .generate_streamed(&generate_request(), sink.as_ref(), &stop)
                .await
        });
        heard.wait_for("one two").await;
        assert!(!call.is_finished(), "heard while the reply was still open");
        cancel.cancel();
        let out = call.await.unwrap();
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(out.cancelled);
        assert_eq!(out.received_text, "one two");
        assert!(out.result.is_err());
    }

    /// Stop closes the connection (which is what stops the model), before the
    /// first word and after it.
    #[tokio::test]
    async fn a_cancel_closes_the_connection() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        for said in ["", "partial"] {
            let mut steps = Vec::new();
            if !said.is_empty() {
                steps.push(piece(said));
            }
            steps.push(StreamStep::HoldLines(Duration::from_secs(20)));
            let server = LoopbackServer::start(vec![ndjson(steps)]);
            let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
            let heard = std::sync::Arc::new(Heard::default());
            let cancel = CancellationToken::new();

            let (sink, stop) = (heard.clone(), cancel.clone());
            let call = tokio::spawn(async move {
                OllamaClient::new()
                    .generate_streamed(&generate_request(), sink.as_ref(), &stop)
                    .await
            });
            assert!(server.wait_for_request(Duration::from_secs(5)).await);
            heard.wait_for(said).await;
            cancel.cancel();
            let out = call.await.unwrap();

            assert!(out.cancelled, "{said:?}");
            assert_eq!(out.received_text, said);
            for _ in 0..200 {
                if server.client_closed() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(server.client_closed(), 1, "{said:?}");
        }
        crate::ollama_sidecar::force_trust_for_test(false);
    }

    #[tokio::test]
    async fn a_call_stopped_before_it_starts_sends_nothing() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let server = LoopbackServer::start(vec![a_reply()]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let cancel = CancellationToken::new();
        cancel.cancel();

        let out = OllamaClient::new()
            .generate_streamed(&generate_request(), &Heard::default(), &cancel)
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(out.cancelled);
        assert_eq!(server.connections(), 0);
    }

    /// An error line, a cut and a stall after the first word keep what was
    /// shown, and are the timeout class that is never retried.
    #[tokio::test]
    async fn a_reply_that_breaks_part_way_keeps_what_was_shown() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        for end in [
            line(serde_json::json!({"error": "out of memory"})),
            StreamStep::Cut,
            StreamStep::Pause(Duration::from_secs(20)),
        ] {
            let server =
                LoopbackServer::start(vec![ndjson(vec![piece("kept "), piece("too"), end])]);
            let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
            let heard = Heard::default();

            let out = OllamaClient::with_waits(Duration::from_secs(10), Duration::from_millis(400))
                .generate_streamed(&generate_request(), &heard, &CancellationToken::new())
                .await;

            assert!(!out.cancelled);
            assert!(
                matches!(out.result, Err(ConductorError::OllamaTimeout { .. })),
                "{:?}",
                out.result
            );
            assert_eq!(out.received_text, "kept too");
            assert_eq!(heard.text(), "kept too");
        }
        crate::ollama_sidecar::force_trust_for_test(false);
    }

    /// The piece that takes a reply over the size cap is never shown.
    #[tokio::test]
    async fn the_piece_over_the_size_cap_is_not_shown() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let big = "x".repeat(1024 * 1024);
        let steps = (0..9).map(|_| piece(&big)).collect();
        let server = LoopbackServer::start(vec![ndjson(steps)]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let heard = Heard::default();

        let out = OllamaClient::new()
            .generate_streamed(&generate_request(), &heard, &CancellationToken::new())
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert!(matches!(
            out.result,
            Err(ConductorError::OllamaInvalidRequest { .. })
        ));
        assert_eq!(out.received_text.len(), MAX_REPLY_BYTES);
        assert_eq!(heard.text().len(), MAX_REPLY_BYTES);
    }

    // -- estimate_token_count ------------------------------------------------

    #[test]
    fn estimate_buffer_for_prose_task() {
        // "prose" is in BUFFERED_TASK_TYPES — gets 20% buffer
        let expected = ((400usize / 4) as f64 * 1.20) as u32; // 120
        assert_eq!(estimate_token_count(&"a".repeat(400), "prose"), expected);
    }

    #[test]
    fn estimate_no_buffer_for_unknown_task() {
        let text = "a".repeat(400);
        assert_eq!(estimate_token_count(&text, "unknown"), 100);
    }

    #[test]
    fn estimate_buffer_for_code_task() {
        let text = "a".repeat(400);
        assert_eq!(estimate_token_count(&text, "code"), 120);
    }

    #[test]
    fn estimate_buffer_for_research_task() {
        let text = "a".repeat(400);
        assert_eq!(estimate_token_count(&text, "research"), 120);
    }

    #[test]
    fn estimate_buffer_for_creative_writing_task() {
        let text = "a".repeat(400);
        assert_eq!(estimate_token_count(&text, "creative_writing"), 120);
    }

    #[test]
    fn estimate_zero_length_text() {
        assert_eq!(estimate_token_count("", "code"), 0);
        assert_eq!(estimate_token_count("", "unknown"), 0);
    }

    // -- check_context_window ------------------------------------------------

    #[test]
    fn context_window_zero_returns_exceeded_with_full_fraction() {
        let result = check_context_window("some prompt", "research", 0);
        assert_eq!(result.status, ContextWindowStatusKind::Exceeded);
        assert_eq!(result.usage_fraction, 1.0);
        assert_eq!(result.context_window, 0);
        assert!(result
            .plain_language
            .as_deref()
            .unwrap_or("")
            .contains("couldn't determine"));
        assert!(result.recommended_action.is_some());
    }

    #[test]
    fn context_window_ok_below_threshold() {
        // 100 tokens into 2048 context ≈ 4.9% — well under 75% warning threshold
        let result = check_context_window(&"a".repeat(400), "generic", 2048);
        assert_eq!(result.status, ContextWindowStatusKind::Ok);
        assert!(result.plain_language.is_none());
        assert!(result.recommended_action.is_none());
    }

    #[test]
    fn context_window_warn_between_thresholds() {
        // 1600 tokens / 2048 ≈ 78% — between 75% warning and 95% hard limit
        let result = check_context_window(&"a".repeat(6400), "generic", 2048);
        assert_eq!(result.status, ContextWindowStatusKind::Warn);
        assert!(result.recommended_action.is_some());
    }

    #[test]
    fn context_window_exceeded_above_hard_limit() {
        // 1950 tokens / 2048 ≈ 95.2% — above 95% hard limit
        let result = check_context_window(&"a".repeat(7800), "generic", 2048);
        assert_eq!(result.status, ContextWindowStatusKind::Exceeded);
    }

    #[test]
    fn context_window_warn_long_context_task_has_distinct_message() {
        let result = check_context_window(&"a".repeat(6400), "long_context", 2048);
        assert_eq!(result.status, ContextWindowStatusKind::Warn);
        let msg = result.plain_language.unwrap();
        assert!(msg.contains("Local processing may miss"));
    }

    #[test]
    fn context_window_warn_non_long_context_has_general_message() {
        let result = check_context_window(&"a".repeat(6400), "generic", 2048);
        assert_eq!(result.status, ContextWindowStatusKind::Warn);
        let msg = result.plain_language.unwrap();
        assert!(msg.contains("getting long"));
    }

    // -- external-model guard (items.id=714) ----------------------------------

    #[test]
    fn cloud_tag_classification() {
        // Documented form (:cloud) and the ASSUMED older form (-cloud suffix).
        for yes in [
            "gpt-oss:cloud",
            "gpt-oss:120b-cloud",
            "qwen3-coder:480b-cloud",
            "GPT-OSS:CLOUD",
            "  model:7b-Cloud  ",
            "registry.example.test:8080/library/model:cloud",
        ] {
            assert!(is_cloud_model_tag(yes), "{yes}");
        }
        // Local tags, no tag at all, and "cloud" only inside a name.
        for no in [
            "llama3.2:3b",
            "gpt-oss:20b",
            "gpt-oss",
            "cloud",
            "cloudy-model:7b",
            "model:cloudy",
            "model:7b-cloudy",
            "model:cloud-7b",
            "model:7b",
            "registry.example.test:8080/library/model",
            "",
            ":",
        ] {
            assert!(!is_cloud_model_tag(no), "{no}");
        }
    }

    /// A counting loopback listener standing in for the sidecar's port.
    fn counting_listener() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stream.is_ok() {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        });
        (port, count)
    }

    /// With the sidecar TRUSTED (so the trust gate is not what stops the call),
    /// a cloud tag must still make zero connections from generate, chat and
    /// pull_model; a local tag does reach the port.
    #[tokio::test]
    async fn cloud_tags_make_zero_sidecar_connections_and_local_tags_do() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let (port, count) = counting_listener();
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);

        let client = OllamaClient::new();
        let request = |model: &str| GenerateRequest {
            provider_id: None,
            model_id: model.to_owned(),
            prompt: "hi".to_owned(),
            images: None,
            task_type: "generic".to_owned(),
            stream: Some(false),
            options: None,
        };
        let messages = vec![ChatMessage {
            role: crate::providers::types::ChatRole::User,
            content: "hi".to_owned(),
        }];

        for tag in ["gpt-oss:cloud", "gpt-oss:120b-cloud"] {
            let g = client.generate(&request(tag)).await;
            assert!(
                matches!(g, Err(ConductorError::OllamaInvalidRequest { .. })),
                "generate {tag}"
            );
            let c = client.chat(&messages, tag, "generic", None).await;
            assert!(
                matches!(c, Err(ConductorError::OllamaInvalidRequest { .. })),
                "chat {tag}"
            );
            let p = client.pull_model(tag).await;
            assert!(
                matches!(p, Err(OllamaModelError::CloudModelRefused)),
                "pull {tag}"
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a cloud tag must never reach the sidecar"
        );

        // A local tag is not refused by the guard: it connects (the listener
        // never answers, so the call itself fails or times out; only the
        // connection matters here).
        let local = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            client.generate(&request("llama3.2:3b")),
        )
        .await;
        let _ = local;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            count.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "a local tag still reaches the sidecar"
        );

        crate::ollama_sidecar::force_trust_for_test(false);
    }

    // -- curated-model guard (items.id=856) -----------------------------------

    /// Forces the sidecar trust gate TRUE for a test (so the trust gate is not
    /// what stops a call) and resets it on drop, including on a panic.
    struct TrustGuard;
    impl TrustGuard {
        fn trusted() -> Self {
            crate::ollama_sidecar::force_trust_for_test(true);
            TrustGuard
        }
    }
    impl Drop for TrustGuard {
        fn drop(&mut self) {
            crate::ollama_sidecar::force_trust_for_test(false);
        }
    }

    fn loopback_port(server: &crate::providers::loopback_test_server::LoopbackServer) -> u16 {
        server
            .base()
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .expect("loopback base ends with a port")
    }

    /// NET-9: Ollama ends an answer it cut off at `num_predict` (or the context window)
    /// with `done_reason: "length"`. That answer is Truncated, never Complete, on both
    /// endpoints; a normal stop stays Complete.
    #[tokio::test]
    async fn an_answer_cut_off_at_the_output_limit_is_truncated_not_complete() {
        use crate::providers::loopback_test_server::{Canned, LoopbackServer};
        use crate::providers::types::{ChatMessage, ChatRole, CompletionStatus};

        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _trust = TrustGuard::trusted();
        let gen = |reason: &str| {
            Canned::json(
                200,
                &format!(
                    r#"{{"model":"m","response":"cut off mid-sen","done":true,"done_reason":"{reason}","eval_count":260}}"#
                ),
            )
        };
        let chat = |reason: &str| {
            Canned::json(
                200,
                &format!(
                    r#"{{"model":"m","message":{{"role":"assistant","content":"cut off mid-sen"}},"done":true,"done_reason":"{reason}"}}"#
                ),
            )
        };
        let server = LoopbackServer::start(vec![
            gen("length"),
            gen("stop"),
            chat("length"),
            chat("stop"),
        ]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(loopback_port(&server));
        let client = OllamaClient::new();
        let request = GenerateRequest {
            provider_id: None,
            model_id: "llama3.2:3b".to_owned(),
            prompt: "hi".to_owned(),
            images: None,
            task_type: "generic".to_owned(),
            stream: Some(false),
            options: None,
        };
        let cut = client.generate(&request).await.unwrap();
        assert_eq!(cut.completion_status, CompletionStatus::Truncated);
        assert_eq!(cut.content, "cut off mid-sen", "the text is kept as it is");
        let whole = client.generate(&request).await.unwrap();
        assert_eq!(whole.completion_status, CompletionStatus::Complete);

        let messages = vec![ChatMessage {
            role: ChatRole::User,
            content: "hi".to_owned(),
        }];
        let cut = client
            .chat(&messages, "llama3.2:3b", "generic", None)
            .await
            .unwrap();
        assert_eq!(cut.completion_status, CompletionStatus::Truncated);
        let whole = client
            .chat(&messages, "llama3.2:3b", "generic", None)
            .await
            .unwrap();
        assert_eq!(whole.completion_status, CompletionStatus::Complete);
    }

    /// A tag that is not exactly a curated one never reaches the sidecar: a
    /// host or path prefix, a digest, a different case, whitespace, an
    /// uncurated tag. Cloud tags keep their own error.
    #[tokio::test]
    async fn pull_model_refuses_uncurated_tags_without_connecting() {
        use crate::providers::loopback_test_server::{Canned, LoopbackServer};

        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _trust = TrustGuard::trusted();
        let server = LoopbackServer::start(vec![Canned::json(200, "{\"status\":\"success\"}\n")]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(loopback_port(&server));
        let client = OllamaClient::new();

        for tag in [
            "registry.ollama.ai/library/llama3.2:3b",
            "library/llama3.2:3b",
            "evil.example/llama3.2:3b",
            "evil.example:5000/library/qwen2.5:7b",
            "hf.co/someone/model:latest",
            "http://evil.example/llama3.2:3b",
            "llama3.2:3b@sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "LLAMA3.2:3B",
            " llama3.2:3b",
            "llama3.2:3b ",
            "llama3.2",
            "llama3.3:70b",
            "gpt-oss:20b",
            "",
        ] {
            let p = client.pull_model(tag).await;
            assert!(
                matches!(p, Err(OllamaModelError::ModelNotCurated)),
                "pull {tag:?} must be refused as not curated"
            );
        }
        for tag in ["gpt-oss:cloud", "evil.example/m:7b-cloud"] {
            let p = client.pull_model(tag).await;
            assert!(
                matches!(p, Err(OllamaModelError::CloudModelRefused)),
                "pull {tag:?} stays a cloud refusal"
            );
        }

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            server.connections(),
            0,
            "a refused tag must never reach the sidecar"
        );
        assert!(server.captured().is_empty());
    }

    /// The seeded curated tags still pull: each is accepted and sent
    /// unchanged as `POST /api/pull` with `{"model": tag}`, and the NDJSON
    /// progress stream decodes.
    #[tokio::test]
    async fn pull_model_sends_each_curated_tag_unchanged() {
        use crate::providers::curated_models::CURATED_LOCAL_MODEL_TAGS;
        use crate::providers::loopback_test_server::{Canned, LoopbackServer};

        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _trust = TrustGuard::trusted();
        let server = LoopbackServer::start(vec![Canned::json(
            200,
            "{\"status\":\"pulling manifest\"}\n{\"status\":\"success\"}\n",
        )]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(loopback_port(&server));
        let client = OllamaClient::new();

        for tag in CURATED_LOCAL_MODEL_TAGS {
            let stream = match client.pull_model(tag).await {
                Ok(s) => s,
                Err(e) => panic!("curated tag {tag} must be accepted: {e}"),
            };
            let lines: Vec<_> = Box::pin(stream).collect().await;
            assert_eq!(lines.len(), 2, "{tag}: two progress lines");
            assert!(lines.iter().all(|l| l.is_ok()), "{tag}");
        }

        let captured = server.captured();
        assert_eq!(captured.len(), CURATED_LOCAL_MODEL_TAGS.len());
        for (request, tag) in captured.iter().zip(CURATED_LOCAL_MODEL_TAGS) {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/api/pull");
            assert_eq!(request.json(), serde_json::json!({ "model": tag }), "{tag}");
        }
    }

    /// apply_modelfile is disabled (items.id=856): false and zero
    /// connections for every input, even a curated FROM, with the trust gate
    /// open.
    #[tokio::test]
    async fn apply_modelfile_always_refuses_without_connecting() {
        use crate::providers::loopback_test_server::{Canned, LoopbackServer};

        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _trust = TrustGuard::trusted();
        let server = LoopbackServer::start(vec![Canned::json(200, "{\"status\":\"success\"}\n")]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(loopback_port(&server));
        let client = OllamaClient::new();

        for content in [
            "FROM llama3.2:3b",
            "FROM llama3.2:3b\nSYSTEM \"\"\"You are terse.\"\"\"\nPARAMETER temperature 0.2\n",
            "FROM evil.example/llama3.2:3b",
            "FROM hf.co/someone/model:latest",
            "FROM ./model.gguf",
            "FROM /abs/model.gguf",
            "FROM llama3.2:3b\nADAPTER ./adapter.gguf",
            "",
        ] {
            assert!(
                !client.apply_modelfile("qr-test", content).await,
                "apply_modelfile must refuse {content:?}"
            );
        }

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            server.connections(),
            0,
            "apply_modelfile must never reach the sidecar"
        );
    }

    // -- base_url ignores the process environment (items.id=616) -------------

    /// Sets an environment variable for the life of the guard, restoring the
    /// previous value on drop (including on panic).
    struct EnvVarGuard {
        name: &'static str,
        saved: Option<String>,
    }

    impl EnvVarGuard {
        fn set(name: &'static str, value: &str) -> Self {
            let saved = std::env::var(name).ok();
            std::env::set_var(name, value);
            Self { name, saved }
        }

        fn unset(name: &'static str) -> Self {
            let saved = std::env::var(name).ok();
            std::env::remove_var(name);
            Self { name, saved }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.saved {
                Some(v) => std::env::set_var(self.name, v),
                None => std::env::remove_var(self.name),
            }
        }
    }

    #[tokio::test]
    async fn base_url_ignores_ollama_host_and_port() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_port_for_test(None);
        let expected = format!("http://127.0.0.1:{}", crate::ollama_sidecar::port());
        assert_eq!(base_url(), expected);

        let _host = EnvVarGuard::set("OLLAMA_HOST", "192.168.0.2");
        let _port = EnvVarGuard::set("OLLAMA_PORT", "9999");
        assert_eq!(base_url(), expected);
    }

    /// The common user setting `OLLAMA_HOST=0.0.0.0:11434` used to yield
    /// `http://0.0.0.0:11434:21434`.
    #[tokio::test]
    async fn base_url_stays_well_formed_with_host_and_port_in_ollama_host() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_port_for_test(None);
        let _host = EnvVarGuard::set("OLLAMA_HOST", "0.0.0.0:11434");

        let url = base_url();
        let parsed = reqwest::Url::parse(&url).expect("base_url must parse as a URL");
        assert_eq!(parsed.host_str(), Some("127.0.0.1"));
        assert_eq!(parsed.port(), Some(crate::ollama_sidecar::port()), "{url}");
    }

    /// The port comes from the sidecar module, not a literal in the client.
    #[tokio::test]
    async fn base_url_follows_the_sidecar_modules_port() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(23456);
        assert_eq!(base_url(), "http://127.0.0.1:23456");
    }

    // -- M-4: loopback clients never use a proxy or follow a redirect --------

    /// A loopback listener that answers every request with `response` and
    /// counts the connections it accepted.
    fn answering_listener(
        response: &'static str,
    ) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (port, count)
    }

    const OK_TAGS: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                           Content-Length: 13\r\nConnection: close\r\n\r\n{\"models\":[]}";

    /// Audit M-4: with a system proxy set (here a loopback stand-in, so the test
    /// needs no network), each of OllamaClient's three clients and the
    /// sidecar's probe builder must reach the 127.0.0.1 target directly. Before
    /// the fix every request went to the proxy.
    #[tokio::test]
    async fn loopback_clients_ignore_the_system_proxy() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let (proxy_port, proxy_hits) = answering_listener(OK_TAGS);
        let (target_port, target_hits) = answering_listener(OK_TAGS);
        let proxy = format!("http://127.0.0.1:{proxy_port}");
        let _guards = [
            EnvVarGuard::set("HTTP_PROXY", &proxy),
            EnvVarGuard::set("http_proxy", &proxy),
            EnvVarGuard::set("ALL_PROXY", &proxy),
            EnvVarGuard::set("all_proxy", &proxy),
            EnvVarGuard::unset("NO_PROXY"),
            EnvVarGuard::unset("no_proxy"),
        ];

        let _port = crate::ollama_sidecar::ForcedPortGuard::set(target_port);
        crate::ollama_sidecar::force_trust_for_test(true);
        let ollama = OllamaClient::new();
        let probe = loopback_client_builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let url = format!("http://127.0.0.1:{target_port}/api/tags");
        for (name, client) in [
            ("client", &ollama.client),
            ("health_client", &ollama.health_client),
            ("pull_client", &ollama.pull_client),
            ("sidecar probe", &probe),
        ] {
            let resp = client.get(&url).send().await;
            assert!(
                resp.as_ref().is_ok_and(|r| r.status().is_success()),
                "{name}: request failed: {resp:?}"
            );
        }
        assert_eq!(
            proxy_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a loopback request went to the system proxy"
        );
        crate::ollama_sidecar::force_trust_for_test(false);
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    /// Audit M-4: a 3xx from whatever answers on the sidecar's port must not
    /// send the request on to another address.
    #[tokio::test]
    async fn loopback_clients_do_not_follow_redirects() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let (elsewhere_port, elsewhere_hits) = answering_listener(OK_TAGS);
        let redirect: &'static str = Box::leak(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{elsewhere_port}/api/tags\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_boxed_str(),
        );
        let (redirect_port, _) = answering_listener(redirect);
        let url = format!("http://127.0.0.1:{redirect_port}/api/tags");

        let _port = crate::ollama_sidecar::ForcedPortGuard::set(redirect_port);
        crate::ollama_sidecar::force_trust_for_test(true);
        let ollama = OllamaClient::new();
        let probe = loopback_client_builder().build().unwrap();
        for (name, client) in [
            ("client", &ollama.client),
            ("health_client", &ollama.health_client),
            ("pull_client", &ollama.pull_client),
            ("sidecar probe", &probe),
        ] {
            let resp = client.get(&url).send().await.unwrap();
            assert_eq!(resp.status().as_u16(), 302, "{name} followed the redirect");
        }
        assert_eq!(elsewhere_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        crate::ollama_sidecar::force_trust_for_test(false);
    }

    /// Audit M-4: every reqwest client aimed at the sidecar goes through
    /// loopback_client_builder(), so a new one cannot quietly drop
    /// `.no_proxy()`. Textual, like the repo's other scan tests.
    #[test]
    fn loopback_clients_are_all_built_by_the_helper() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for rel in ["providers/ollama_client.rs", "ollama_sidecar.rs"] {
            let src = std::fs::read_to_string(root.join(rel)).unwrap();
            // Code lines only: not comments and not this test's own literals.
            let builders = src
                .lines()
                .filter(|l| !l.trim_start().starts_with("//") && !l.contains('"'))
                .filter(|l| l.contains("Client::builder()"))
                .count();
            let allowed = if rel == "providers/ollama_client.rs" {
                1
            } else {
                0
            };
            assert_eq!(
                builders, allowed,
                "{rel}: build loopback clients with loopback_client_builder()"
            );
        }
        let src = std::fs::read_to_string(root.join("providers/ollama_client.rs")).unwrap();
        let helper = src
            .split("pub(crate) fn loopback_client_builder()")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .unwrap();
        assert!(
            helper.contains(".no_proxy()"),
            "the helper must disable proxies"
        );
        assert!(
            helper.contains("redirect(reqwest::redirect::Policy::none())"),
            "the helper must refuse redirects"
        );
    }

    /// items.id=1075: every client of [`OllamaClient`] is built with the
    /// connection check. Textual, like the scan above.
    #[test]
    fn sidecar_clients_are_all_built_with_the_connection_check() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let src = std::fs::read_to_string(root.join("providers/ollama_client.rs")).unwrap();
        let code: String = src
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .map(|l| format!("{l}\n"))
            .collect();
        let helper = code
            .split("\nfn sidecar_client_builder()")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("the helper");
        assert!(helper.contains(".connector_layer(ProveSidecarConnection)"));
        assert!(helper.contains(".pool_max_idle_per_host(0)"));
        // The loopback builder is named where it is defined and in the helper,
        // nowhere else; the helper builds the struct's three clients.
        assert_eq!(code.matches("loopback_client_builder()").count(), 2);
        assert_eq!(code.matches(": sidecar_client_builder()").count(), 3);
        // Nothing outside this file makes a client for a trusted sidecar.
        let sidecar = std::fs::read_to_string(root.join("ollama_sidecar.rs")).unwrap();
        assert!(!sidecar
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .unwrap()
            .contains("trusted_base_url"));
    }

    // -- Efficiency 5: unload models when the key leaves ----------------------

    /// A sidecar stand-in that lists two loaded models on /api/ps and records
    /// the body of every other request.
    fn ps_listener() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = if request.starts_with("GET /api/ps") {
                    r#"{"models":[{"name":"chat-model:8b","model":"chat-model:8b"},{"name":"ocr-model:3b","model":"ocr-model:3b"}]}"#.to_owned()
                } else {
                    record.lock().unwrap().push(request);
                    r#"{"done":true}"#.to_owned()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (port, seen)
    }

    #[tokio::test]
    async fn unload_loaded_models_sends_keep_alive_zero_for_each_loaded_model() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let (port, seen) = ps_listener();
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);

        let unloaded = OllamaClient::new().unload_loaded_models().await;

        assert_eq!(unloaded, 2);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen.len(),
            2,
            "one unload request per loaded model: {seen:?}"
        );
        for model in ["chat-model:8b", "ocr-model:3b"] {
            let request = seen
                .iter()
                .find(|r| r.contains(model))
                .unwrap_or_else(|| panic!("no unload request for {model}: {seen:?}"));
            assert!(request.starts_with("POST /api/generate"), "{request}");
            let body: serde_json::Value =
                serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert_eq!(body["keep_alive"], serde_json::json!(0));
            assert_eq!(body["model"], serde_json::json!(model));
            assert!(body.get("prompt").is_none(), "an unload sends no prompt");
        }
    }

    async fn sign_in(registry: &KeyRegistry, user_id: &str) {
        registry
            .replace(crate::auth::registry::UnlockedKey {
                user_id: user_id.to_owned(),
                data_key: [1u8; crate::auth::kdf::MASTER_KEY_LEN],
                key_epoch: 1,
                sharing_private_key: [2u8; 32],
                unlocked_at: crate::providers::utils::now(),
            })
            .await;
    }

    /// Waits until the stand-in has recorded `count` unload requests.
    async fn wait_for_requests(seen: &std::sync::Mutex<Vec<String>>, count: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while seen.lock().unwrap().len() < count {
            assert!(std::time::Instant::now() < deadline, "no unload request");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Runs unload_when_key_left for an account with one run still going and
    /// ends that run after the first unload, with `before_end` in between.
    /// Returns how many unload requests were sent in all (two models each).
    async fn unloads_around_a_running_run(user_id: &str, signs_in_again: bool) -> usize {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let (port, seen) = ps_listener();
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);
        let registry = KeyRegistry::default();
        let run = writer_gate::acquire(user_id, writer_gate::Kind::FocusRun).unwrap();

        let client = OllamaClient::new();
        let unload = client.unload_when_key_left(&registry, user_id, Duration::from_millis(10));
        let then_end_the_run = async {
            wait_for_requests(&seen, 2).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(seen.lock().unwrap().len(), 2, "nothing more while it runs");
            if signs_in_again {
                sign_in(&registry, user_id).await;
            }
            drop(run);
        };
        tokio::join!(unload, then_end_the_run);
        let sent = seen.lock().unwrap().len();
        sent
    }

    #[tokio::test]
    async fn the_models_are_unloaded_again_when_work_that_outlived_the_key_ends() {
        assert_eq!(
            unloads_around_a_running_run("unload-after-run", false).await,
            4
        );
    }

    #[tokio::test]
    async fn no_second_unload_when_the_same_account_is_signed_in_again() {
        assert_eq!(
            unloads_around_a_running_run("unload-signed-in", true).await,
            2
        );
    }

    #[tokio::test]
    async fn unload_loaded_models_does_not_contact_an_untrusted_sidecar() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(false);
        let (port, seen) = ps_listener();
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);
        assert_eq!(OllamaClient::new().unload_loaded_models().await, 0);
        assert!(seen.lock().unwrap().is_empty());
    }

    // -- items.id=1100: thinking is turned off on every inference call -------

    fn user_says(text: &str) -> Vec<ChatMessage> {
        vec![ChatMessage {
            role: crate::providers::types::ChatRole::User,
            content: text.to_owned(),
        }]
    }

    /// generate, generate_streamed and chat each send `"think": false` (a JSON
    /// boolean, not a string) beside the prompt or messages.
    #[tokio::test]
    async fn every_local_inference_call_sends_think_false() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let chat_reply = ndjson(vec![line(serde_json::json!({
            "model": "local-model", "message": {"role": "assistant", "content": "ok"},
            "done": true
        }))]);
        let server = LoopbackServer::start(vec![a_reply(), a_reply(), chat_reply]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let client = OllamaClient::new();
        let plain = client.generate(&generate_request()).await;
        let streamed = client
            .generate_streamed(
                &generate_request(),
                &Heard::default(),
                &CancellationToken::new(),
            )
            .await;
        let chatted = client
            .chat(&user_says("hi"), "local-model", "chat", None)
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert_eq!(plain.expect("generate").content, "ok");
        assert_eq!(streamed.result.expect("generate_streamed").content, "ok");
        assert_eq!(chatted.expect("chat").content, "ok");
        let sent = server.captured();
        let paths: Vec<&str> = sent.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["/api/generate", "/api/generate", "/api/chat"]);
        for call in &sent {
            let body = call.json();
            assert_eq!(
                body["think"],
                serde_json::json!(false),
                "{}: {body}",
                call.path
            );
        }
        assert_eq!(sent[0].json()["prompt"], serde_json::json!("hi"));
        assert_eq!(
            sent[2].json()["messages"][0]["content"],
            serde_json::json!("hi")
        );
    }

    /// The field is sent only on inference: the unload request (an empty
    /// /api/generate with keep_alive 0, which Ollama answers before it looks
    /// at thinking) carries none.
    #[tokio::test]
    async fn the_unload_request_carries_no_think_field() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let (port, seen) = ps_listener();
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);
        assert_eq!(OllamaClient::new().unload_loaded_models().await, 2);
        crate::ollama_sidecar::force_trust_for_test(false);
        for request in seen.lock().unwrap().iter() {
            let body: serde_json::Value =
                serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert!(body.get("think").is_none(), "{body}");
        }
    }

    /// Thinking text that still arrives (a model that cannot turn it off, or an
    /// Ollama that ignores the field) is in Ollama's own `thinking` field. It
    /// reaches neither the reply, nor the streamed sink, nor received_text,
    /// whether it comes before the answer or is all there is: an empty reply
    /// stays empty, so the chat shows its plain message (emptyReplyNotice).
    #[tokio::test]
    async fn thinking_text_never_reaches_the_reply_or_the_sink() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let thought = |v: serde_json::Value| line(v);
        let server = LoopbackServer::start(vec![
            ndjson(vec![
                thought(
                    serde_json::json!({"model": "local-model", "response": "", "thinking": "SECRET-PLAN-1", "done": false}),
                ),
                piece("the answer"),
                line(serde_json::json!({"model": "local-model", "response": "", "done": true})),
            ]),
            ndjson(vec![
                thought(
                    serde_json::json!({"model": "local-model", "response": "", "thinking": "SECRET-PLAN-2", "done": false}),
                ),
                line(
                    serde_json::json!({"model": "local-model", "response": "", "done": true,
                                        "done_reason": "length"}),
                ),
            ]),
            ndjson(vec![
                line(serde_json::json!({"model": "local-model",
                    "message": {"role": "assistant", "content": "", "thinking": "SECRET-PLAN-3"}, "done": false})),
                line(serde_json::json!({"model": "local-model",
                    "message": {"role": "assistant", "content": "chat answer"}, "done": true})),
            ]),
        ]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let client = OllamaClient::new();

        let heard = Heard::default();
        let out = client
            .generate_streamed(&generate_request(), &heard, &CancellationToken::new())
            .await;
        let empty = client.generate(&generate_request()).await;
        let chatted = client
            .chat(&user_says("hi"), "local-model", "chat", None)
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        let reply = out.result.expect("a reply");
        assert_eq!(reply.content, "the answer");
        assert_eq!(out.received_text, "the answer");
        assert_eq!(heard.text(), "the answer");
        let empty = empty.expect("an empty reply is still a reply");
        assert_eq!(
            empty.content, "",
            "only thinking arrived: the reply is empty"
        );
        assert_eq!(chatted.expect("chat").content, "chat answer");
        for text in [
            &reply.content,
            &empty.content,
            &out.received_text,
            &heard.text(),
        ] {
            assert!(!text.contains("SECRET-PLAN"), "{text}");
        }
    }

    // -- items.id=263: an answer in a fixed shape ----------------------------

    /// generate_structured sends the shape as Ollama's `format` field beside the
    /// prompt (thinking still off); plain generate sends no `format`. A reply cut
    /// at the output budget says so, and a cancelled call ends with nothing.
    #[tokio::test]
    async fn generate_structured_sends_the_shape_and_says_when_cut() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        crate::ollama_sidecar::force_trust_for_test(true);
        let cut = ndjson(vec![
            piece("{\"facts\": ["),
            line(
                serde_json::json!({"model": "local-model", "response": "", "done": true,
                                    "done_reason": "length"}),
            ),
        ]);
        let server = LoopbackServer::start(vec![a_reply(), a_reply(), cut]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let client = OllamaClient::new();
        let schema =
            serde_json::json!({"type": "object", "properties": {"facts": {"type": "array"}}});

        let shaped = client
            .generate_structured(&generate_request(), &schema, &CancellationToken::new())
            .await;
        let plain = client.generate(&generate_request()).await;
        let cut = client
            .generate_structured(&generate_request(), &schema, &CancellationToken::new())
            .await;
        let stopped = CancellationToken::new();
        stopped.cancel();
        let cancelled = client
            .generate_structured(&generate_request(), &schema, &stopped)
            .await;
        crate::ollama_sidecar::force_trust_for_test(false);

        assert_eq!(shaped.expect("a shaped reply").content, "ok");
        assert_eq!(plain.expect("a plain reply").content, "ok");
        assert_eq!(
            cut.expect("a cut reply is still a reply").completion_status,
            crate::providers::types::CompletionStatus::Truncated
        );
        assert!(cancelled.is_err(), "a cancelled call has no answer");
        let sent = server.captured();
        assert_eq!(sent.len(), 3, "the cancelled call sent nothing");
        assert_eq!(sent[0].json()["format"], schema);
        assert_eq!(sent[0].json()["think"], serde_json::json!(false));
        assert!(sent[1].json().get("format").is_none(), "{}", sent[1].json());
        assert_eq!(sent[2].json()["format"], schema);
    }

    /// Every inference payload in this file's code turns thinking off: each
    /// `"stream": true` request body (generate and chat) has its `"think": false`.
    #[test]
    fn each_inference_payload_in_the_source_turns_thinking_off() {
        let code = include_str!("ollama_client.rs");
        let code = code.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        let bodies = code.matches("\"stream\": true,").count();
        assert_eq!(bodies, 2, "generate_into and chat");
        assert_eq!(code.matches("\"think\": false,").count(), bodies);
    }
}
