// src-tauri/src/conductor/privacy/output_scan.rs
//
// items.id=1086: NO PRODUCTION CALLER since that item. The full scan of every
// finished output (lifecycle.rs output(), fact_check_apply.rs save_version) was
// removed because nothing read its result; the copy review scans what leaves.
// The module stays, tested, for an export boundary that needs it (decision D3 of
// handoff 26 task 189, built on recommendation); PrivacyGateway::scan_output is
// its one entry point. Delete it with that method if none appears.
//
// cb-09 -- Output Privacy Guardian scan.
// Foundation block, items.id=128 / decisions.id=621 (catalog_status
// 'confirmed'). BUILD STATUS 2026-07-25 (Chat-DEV full-catalog survey,
// handoff id=103): confirmed a true gap -- every existing "Privacy
// Guardian" reference was either Gate3's mid-execution cross-tier
// promotion consent, or store/IPC infrastructure built FOR a future
// Privacy Guardian to consume, but no post-hoc scan of finalized output
// before write/download/export existed anywhere. This module is that scan.
// Consistent with decisions.id=546's own framing of this as a known,
// expected, not-yet-built component.
//
// RELATIONSHIP TO GATE3: this is a distinct trigger point, not a
// duplicate. Gate3 (gate3.rs) fires MID-execution, when content is about
// to cross a tier boundary during a run. This scan fires POST-generation,
// on finalized output immediately before a write/download/export
// boundary crossing -- it may run even when no tier promotion is
// involved at all (e.g. writing a local-only qr_local result to disk).
// Per project_guide: privacy_guardian_scope, "Privacy Guardian is an
// egress gate, not a retention/curation manager -- fires when content is
// about to cross a tier boundary, never on data-at-rest" -- write/
// download/export IS an egress boundary (app -> filesystem/clipboard/
// external destination), so this scan is in-scope under that same
// framing, just a different boundary than Gate3's tier-to-tier one.
//
// REUSE, NOT DUPLICATION (P4): detection is delegated entirely to the
// existing privacy_filter FFI module (privacy_filter::run_classify_blocking),
// the same engine gate3.rs already calls for its Privacy Filter path. This
// module does not reimplement entity detection -- it only decides what to
// do with the spans returned (light vs full intensity) and writes the
// disclosure log entry via the existing DisclosureLogger trait, exactly as
// every other gate does.
//
// TWO INTENSITY SETTINGS (cb-09 description -- confirmed NOT two separate
// blocks, a single parameter on one function):
//   Light -- pre-validation checkpoint. Runs during composition/drafting,
//            before the user has committed to finalizing. Detected spans
//            are surfaced as warnings; nothing is blocked.
//   Full  -- final write/export boundary. Detected spans above the
//            severity threshold block the write outright, matching the
//            block description ("before write, download, or export").
//
// FFI AVAILABILITY: mirrors gate3.rs's own fallback discipline exactly --
// when privacy_filter::is_available() is false (PF not compiled in, e.g.
// dev/test), this module falls back to a conservative keyword/pattern-free
// pass-through: Full intensity still enforces the pre-existing severity-based
// legacy block (content_sensitivity_severity >= 3 blocks Full-intensity
// export), Light intensity never blocks. This is the same two-path
// discipline gate3.rs already established (PF path / legacy sensitivity
// fallback) -- not a new invented behavior.
//
// RELEASE BUILDS (items.id=618): when the filter is unavailable in a release
// build the legacy fallback is not used. Full blocks (event type
// output_scan_pf_unavailable, pf_error: true); Light never blocks. Debug and
// test builds keep the legacy fallback above.
//
// PF FAILURE (items.id=613): when PF IS available but the call fails (timeout,
// classifier error, panic), the content was not scanned. Full blocks
// (event types output_scan_timeout / output_scan_pf_error); Light never blocks.
//
// LONG OUTPUT (task 18, code review COND2-1/COND2-2): the text is classified
// with privacy_filter::classify_chunked, the same chunked review Gate 3 uses:
// chunks of CHUNK_TARGET_BYTES, one after another, each under PF_TIMEOUT_SECS,
// spans mapped back to whole-text offsets. The first chunk that times out or
// fails ends the scan through the same arm one call took; nothing partial is
// used. Output over MAX_REVIEW_BYTES is not classified at all: Full blocks
// (event type output_scan_too_long, pf_error: true so a later scan is re-run
// rather than cached as a permanent block); Light never blocks.

use std::time::Duration;

use indexmap::IndexMap;

use super::{
    errors::DisclosureLogWriteError,
    logger::{DisclosureLogEntry, DisclosureLogger},
    privacy_filter::{self, classify_outcome, ChunkedOutcome, PfEntityDecoded, PfOutcome},
    MAX_REVIEW_BYTES, PF_TIMEOUT_SECS,
};

/// Legacy fallback threshold when PF is not available. Mirrors gate3.rs's
/// content_sensitivity_severity >= 3 sensitivity-block constant exactly --
/// see gate3.rs's "Check 2b: Legacy sensitivity block fallback" comment.
const LEGACY_BLOCK_SEVERITY: u8 = 3;

// ---------------------------------------------------------------------------
// ScanIntensity
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanIntensity {
    /// Pre-validation checkpoint -- surfaces warnings, never blocks.
    Light,
    /// Final write/export boundary -- blocks on detected sensitive spans.
    Full,
}

// ---------------------------------------------------------------------------
// OutputScanResult
// ---------------------------------------------------------------------------

/// One detected span, surfaced to the caller / UI. Deliberately narrower
/// than PfEntityDecoded -- byte offsets and label only, no raw span_text,
/// so a Light-intensity warning can be shown without echoing the sensitive
/// substring itself back through logs or IPC payloads unnecessarily.
#[derive(Debug, Clone)]
pub struct OutputScanFinding {
    pub start_byte: usize,
    pub end_byte: usize,
    pub label: String,
    pub score: f32,
}

#[derive(Debug, Clone)]
pub struct OutputScanResult {
    /// Full intensity only: true when the write/export must not proceed.
    /// Always false for Light intensity -- Light never blocks.
    pub blocked: bool,
    /// A chunk's PF call exceeded PF_TIMEOUT_SECS. Full intensity treats a timeout
    /// as fail-closed (blocked=true) -- mirrors gate3.rs's own timeout
    /// handling, which also fails closed (blocked=true) on PF timeout.
    pub timed_out: bool,
    /// PF classifier error or panic (not a timeout). Full intensity treats
    /// it as fail-closed (blocked=true), like a timeout (items.id=613). Also
    /// true when a release build has no usable filter (items.id=618), and
    /// when the output is over MAX_REVIEW_BYTES and was not classified (task 18).
    /// Persisted (items.id=809, outputs.pg_scan_pf_error) so a failed scan is
    /// re-run rather than cached as a permanent block.
    pub pf_error: bool,
    pub findings: Vec<OutputScanFinding>,
    pub plain_language: Option<String>,
}

// ---------------------------------------------------------------------------
// scan_output
// ---------------------------------------------------------------------------

/// Scan finalized output content immediately before a write, download, or
/// export boundary crossing. Always writes a disclosure log entry via the
/// injected logger, exactly as every other privacy gate does -- an
/// unlogged egress-boundary scan would be a silent audit gap.
///
/// action_id / focus_run_id / execution_tier are passed straight through to
/// DisclosureLogEntry, matching every other gate function's signature shape.
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; matches gate1-4's own allow.
pub async fn scan_output<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    content_text: &str,
    execution_tier: u8,
    content_sensitivity_severity: u8,
    intensity: ScanIntensity,
) -> Result<OutputScanResult, DisclosureLogWriteError> {
    use privacy_filter::UnavailableAction;
    // COND2-3: the first is_available() call loads the model (about 1.6 GB),
    // so it runs on the blocking pool. A panicked load counts as unavailable,
    // which blocks a Full scan in a release build.
    let available = privacy_filter::is_available_off_executor().await;
    match privacy_filter::unavailable_action(
        available,
        privacy_filter::fail_closed_when_unavailable(),
    ) {
        UnavailableAction::UsePf => {
            return scan_with_pf(
                logger,
                action_id,
                focus_run_id,
                content_text,
                execution_tier,
                intensity,
            )
            .await;
        }
        UnavailableAction::Block => {
            return pf_unavailable_result(
                logger,
                action_id,
                focus_run_id,
                execution_tier,
                intensity,
            )
            .await;
        }
        UnavailableAction::Legacy => {}
    }

    scan_legacy_fallback(
        logger,
        action_id,
        focus_run_id,
        execution_tier,
        content_sensitivity_severity,
        intensity,
    )
    .await
}

// -- Privacy Filter path -----------------------------------------------------

async fn scan_with_pf<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    content_text: &str,
    execution_tier: u8,
    intensity: ScanIntensity,
) -> Result<OutputScanResult, DisclosureLogWriteError> {
    // run_classify_blocking spawn_blocking's internally (items.id=479) —
    // FFI call is a synchronous C library and must not block the async executor.
    scan_with_classifier(
        logger,
        action_id,
        focus_run_id,
        content_text,
        execution_tier,
        intensity,
        Duration::from_secs(PF_TIMEOUT_SECS),
        |chunk| privacy_filter::run_classify_blocking(chunk, 0.0),
    )
    .await
}

/// The Privacy Filter path with the classifier passed in, so tests can drive
/// every outcome of the chunked review. `classify` is run_classify_blocking in
/// production; `timeout` applies to each chunk.
#[allow(clippy::too_many_arguments)] // The gate arguments plus the classifier seam.
async fn scan_with_classifier<L, F, Fut>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    content_text: &str,
    execution_tier: u8,
    intensity: ScanIntensity,
    timeout: Duration,
    classify: F,
) -> Result<OutputScanResult, DisclosureLogWriteError>
where
    L: DisclosureLogger,
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<
        Output = Result<Result<Vec<PfEntityDecoded>, String>, tokio::task::JoinError>,
    >,
{
    let pf_outcome = privacy_filter::classify_chunked(content_text, timeout, classify).await;

    let entities: Vec<PfEntityDecoded> = match pf_outcome {
        ChunkedOutcome::TimedOut => {
            log::warn!(
                "output_scan: Privacy Filter timed out after {}s",
                timeout.as_secs()
            );
            logger
                .write(DisclosureLogEntry {
                    action_id: action_id.to_string(),
                    focus_run_id: focus_run_id.to_string(),
                    execution_tier,
                    abstraction_tier: None,
                    provider: None,
                    fields_shared: vec![],
                    fields_abstracted: IndexMap::new(),
                    fields_withheld: vec![],
                    override_declined: intensity == ScanIntensity::Full,
                    event_type: "output_scan_timeout".to_string(),
                    category: None,
                    fact_key: None,
                })
                .await?;

            let blocked = intensity == ScanIntensity::Full;
            return Ok(OutputScanResult {
                blocked,
                timed_out: true,
                pf_error: false,
                findings: vec![],
                plain_language: if blocked {
                    Some(
                        "The privacy check took too long to complete, so this \
                         export was blocked as a precaution. Please try again."
                            .to_string(),
                    )
                } else {
                    None
                },
            });
        }
        // Classifier error and panic are one case (items.id=613): the content
        // was not scanned, so a Full scan must not pass it. A panicked or
        // cancelled chunk goes through classify_outcome as one call did, so
        // the reason is the same fixed text.
        ChunkedOutcome::Joined(join_err) => {
            let PfOutcome::Failed { reason } = classify_outcome(Err(join_err)) else {
                unreachable!("a JoinError always maps to Failed")
            };
            return pf_error_result(
                logger,
                action_id,
                focus_run_id,
                execution_tier,
                intensity,
                &reason,
            )
            .await;
        }
        ChunkedOutcome::Failed { reason } => {
            return pf_error_result(
                logger,
                action_id,
                focus_run_id,
                execution_tier,
                intensity,
                &reason,
            )
            .await;
        }
        ChunkedOutcome::TooLong => {
            return too_long_result(logger, action_id, focus_run_id, execution_tier, intensity)
                .await;
        }
        ChunkedOutcome::Entities(entities) => entities,
    };

    let findings: Vec<OutputScanFinding> = entities
        .iter()
        .map(|e| OutputScanFinding {
            start_byte: e.start_byte,
            end_byte: e.end_byte,
            label: e.label.clone(),
            score: e.score,
        })
        .collect();

    let has_findings = !findings.is_empty();
    let blocked = intensity == ScanIntensity::Full && has_findings;

    logger
        .write(DisclosureLogEntry {
            action_id: action_id.to_string(),
            focus_run_id: focus_run_id.to_string(),
            execution_tier,
            abstraction_tier: None,
            provider: None,
            fields_shared: vec![],
            fields_abstracted: IndexMap::new(),
            fields_withheld: findings.iter().map(|f| f.label.clone()).collect(),
            override_declined: blocked,
            event_type: match intensity {
                ScanIntensity::Light => "output_scan_light".to_string(),
                ScanIntensity::Full => "output_scan_full".to_string(),
            },
            category: None,
            fact_key: None,
        })
        .await?;

    let plain_language = if blocked {
        Some(
            "This output appears to contain personal information and \
             can't be exported as-is. You can review and edit it."
                .to_string(),
        )
    } else if has_findings {
        Some(
            "This draft may contain personal information -- worth a look \
             before you finish."
                .to_string(),
        )
    } else {
        None
    };

    Ok(OutputScanResult {
        blocked,
        timed_out: false,
        pf_error: false,
        findings,
        plain_language,
    })
}

/// The classifier failed (error or panic), so the content was not scanned.
/// Full blocks; Light never blocks. Logs a distinct event type, as the
/// timeout arm does. `reason` is offsets / return codes / library error text
/// only, never the scanned text.
async fn pf_error_result<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    intensity: ScanIntensity,
    reason: &str,
) -> Result<OutputScanResult, DisclosureLogWriteError> {
    log::warn!("output_scan: Privacy Filter failed, content not scanned: {reason}");
    not_scanned_result(
        logger,
        action_id,
        focus_run_id,
        execution_tier,
        intensity,
        "output_scan_pf_error",
    )
    .await
}

/// Longer than MAX_REVIEW_BYTES: nothing was classified. Full blocks; Light
/// never blocks. pf_error is set (as for any unscanned content) so a cached
/// result is scanned again rather than kept as a permanent block.
async fn too_long_result<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    intensity: ScanIntensity,
) -> Result<OutputScanResult, DisclosureLogWriteError> {
    log::warn!("output_scan: output over {MAX_REVIEW_BYTES} bytes, not scanned (fail closed)");
    let mut result = not_scanned_result(
        logger,
        action_id,
        focus_run_id,
        execution_tier,
        intensity,
        "output_scan_too_long",
    )
    .await?;
    if result.blocked {
        result.plain_language = Some(
            "This output is too long for the privacy check, so it can't be \
             exported as it is. You can shorten it and try again."
                .to_string(),
        );
    }
    Ok(result)
}

/// Release build with no usable Privacy Filter (items.id=618): the content
/// cannot be scanned. Same outcome as a classifier error under its own event
/// type. Full blocks; Light never blocks.
async fn pf_unavailable_result<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    intensity: ScanIntensity,
) -> Result<OutputScanResult, DisclosureLogWriteError> {
    log::error!("output_scan: Privacy Filter unavailable in a release build, content not scanned");
    not_scanned_result(
        logger,
        action_id,
        focus_run_id,
        execution_tier,
        intensity,
        "output_scan_pf_unavailable",
    )
    .await
}

/// CHAT-BRAND REVIEW: the plain_language text is a placeholder shared by the
/// error and unavailable cases.
async fn not_scanned_result<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    intensity: ScanIntensity,
    event_type: &str,
) -> Result<OutputScanResult, DisclosureLogWriteError> {
    let blocked = intensity == ScanIntensity::Full;
    logger
        .write(DisclosureLogEntry {
            action_id: action_id.to_string(),
            focus_run_id: focus_run_id.to_string(),
            execution_tier,
            abstraction_tier: None,
            provider: None,
            fields_shared: vec![],
            fields_abstracted: IndexMap::new(),
            fields_withheld: vec![],
            override_declined: blocked,
            event_type: event_type.to_string(),
            category: None,
            fact_key: None,
        })
        .await?;

    Ok(OutputScanResult {
        blocked,
        timed_out: false,
        pf_error: true,
        findings: vec![],
        plain_language: if blocked {
            Some(
                "The privacy check could not complete, so this export was \
                 blocked as a precaution. Please try again."
                    .to_string(),
            )
        } else {
            None
        },
    })
}

// -- Legacy fallback path (PF not compiled in) -------------------------------

async fn scan_legacy_fallback<L: DisclosureLogger>(
    logger: &L,
    action_id: &str,
    focus_run_id: &str,
    execution_tier: u8,
    content_sensitivity_severity: u8,
    intensity: ScanIntensity,
) -> Result<OutputScanResult, DisclosureLogWriteError> {
    let blocked =
        intensity == ScanIntensity::Full && content_sensitivity_severity >= LEGACY_BLOCK_SEVERITY;

    logger
        .write(DisclosureLogEntry {
            action_id: action_id.to_string(),
            focus_run_id: focus_run_id.to_string(),
            execution_tier,
            abstraction_tier: None,
            provider: None,
            fields_shared: vec![],
            fields_abstracted: IndexMap::new(),
            fields_withheld: vec![],
            override_declined: blocked,
            event_type: match intensity {
                ScanIntensity::Light => "output_scan_light_legacy".to_string(),
                ScanIntensity::Full => "output_scan_full_legacy".to_string(),
            },
            category: None,
            fact_key: None,
        })
        .await?;

    let plain_language = if blocked {
        Some(
            "This content contains medical or financial information and \
             can't be exported. You can use the local AI only."
                .to_string(),
        )
    } else {
        None
    };

    Ok(OutputScanResult {
        blocked,
        timed_out: false,
        pf_error: false,
        findings: vec![],
        plain_language,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
//
// Whether privacy_filter::is_available() is true or false depends on
// process-wide state (PF_INSTANCE, a OnceLock) that latches to whatever the
// first caller in the test binary observes -- it is not reliably false just
// because this module's own tests don't set up PF. Tests that specifically
// exercise the legacy fallback therefore call scan_legacy_fallback()
// directly instead of scan_output(), so they don't depend on PF_INSTANCE's
// state. No live-PF tests are added here, matching gate3.rs's split (its
// PF-path tests are gated behind the same compiled-in condition).

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conductor::privacy::logger::TestLogger;

    // The four `legacy_*` tests below call `scan_legacy_fallback` directly
    // rather than going through the public `scan_output` dispatcher. They
    // exist to pin down scan_legacy_fallback's own behavior, and that
    // behavior must hold regardless of whether Privacy Filter happens to be
    // available in this process. `scan_output`'s dispatch reads a
    // process-wide OnceLock (PF_INSTANCE) that latches permanently to
    // whatever the first caller in the test binary observes -- so routing
    // through scan_output here would make these tests pass or fail based on
    // test execution order / whatever else in this binary touched PF_INSTANCE
    // first, rather than on scan_legacy_fallback's actual logic. Calling the
    // legacy path directly sidesteps that global entirely.

    #[tokio::test]
    async fn legacy_light_never_blocks_even_at_max_severity() {
        let logger = TestLogger::new();
        let result = scan_legacy_fallback(
            &logger,
            "step-1",
            "run-1",
            1,
            4, // financial -- highest severity
            ScanIntensity::Light,
        )
        .await
        .unwrap();
        assert!(!result.blocked);
        assert!(!result.timed_out);
        assert_eq!(logger.entry_count(), 1);
        assert_eq!(logger.entries()[0].event_type, "output_scan_light_legacy");
    }

    #[tokio::test]
    async fn legacy_full_blocks_at_or_above_threshold() {
        let logger = TestLogger::new();
        let result = scan_legacy_fallback(&logger, "step-1", "run-1", 1, 3, ScanIntensity::Full)
            .await
            .unwrap();
        assert!(result.blocked);
        assert!(result.plain_language.is_some());
        assert_eq!(logger.entries()[0].event_type, "output_scan_full_legacy");
        assert!(logger.entries()[0].override_declined);
    }

    #[tokio::test]
    async fn legacy_full_below_threshold_does_not_block() {
        let logger = TestLogger::new();
        let result = scan_legacy_fallback(&logger, "step-1", "run-1", 1, 2, ScanIntensity::Full)
            .await
            .unwrap();
        assert!(!result.blocked);
        assert!(result.plain_language.is_none());
    }

    /// items.id=922: the block decision does not read the execution tier, only the
    /// severity (and, off this path, the Privacy Filter result). The tier is the log row's
    /// execution_tier, so changing which tier the output-creation scan is given changes
    /// what is logged and nothing a user sees. The tier given is what is logged.
    #[tokio::test]
    async fn legacy_block_decision_does_not_depend_on_the_tier_but_the_log_row_records_it() {
        for severity in [1u8, 2, 3, 4] {
            let mut blocked = Vec::new();
            for tier in [1u8, 2, 3] {
                let logger = TestLogger::new();
                let r = scan_legacy_fallback(
                    &logger,
                    "output-creation",
                    "run-1",
                    tier,
                    severity,
                    ScanIntensity::Full,
                )
                .await
                .unwrap();
                assert_eq!(logger.entries()[0].execution_tier, tier);
                blocked.push(r.blocked);
            }
            assert!(
                blocked.iter().all(|b| *b == blocked[0]),
                "severity {severity}"
            );
            assert_eq!(blocked[0], severity >= 3);
        }
    }

    #[tokio::test]
    async fn legacy_fallback_never_produces_pf_findings() {
        // The legacy path has no detection engine, only the severity
        // threshold -- findings must always be empty.
        let logger = TestLogger::new();
        let result = scan_legacy_fallback(&logger, "step-1", "run-1", 1, 4, ScanIntensity::Full)
            .await
            .unwrap();
        assert!(result.findings.is_empty());
    }

    // -- PF classifier error fails closed (items.id=613) ---------------------
    //
    // scan_with_pf is called directly. In a build without Privacy Filter
    // compiled in, run_classify_blocking returns the stub's classifier Err,
    // so this drives the real classifier-error arm end to end. With PF
    // compiled in the classifier would succeed, hence the cfg gate.

    #[cfg(not(privacy_filter_available))]
    #[tokio::test]
    async fn pf_classifier_error_blocks_full_scan() {
        let logger = TestLogger::new();
        let result = scan_with_pf(
            &logger,
            "step-1",
            "run-1",
            "some text",
            1,
            ScanIntensity::Full,
        )
        .await
        .unwrap();
        assert!(
            result.blocked,
            "a Full scan must not pass unscanned content"
        );
        assert!(result.pf_error);
        assert!(!result.timed_out);
        assert!(result.findings.is_empty());
        assert!(result.plain_language.is_some());
        assert_eq!(logger.entry_count(), 1);
        let entry = &logger.entries()[0];
        assert_eq!(entry.event_type, "output_scan_pf_error");
        assert!(entry.override_declined);
    }

    #[cfg(not(privacy_filter_available))]
    #[tokio::test]
    async fn pf_classifier_error_never_blocks_light_scan() {
        let logger = TestLogger::new();
        let result = scan_with_pf(
            &logger,
            "step-1",
            "run-1",
            "some text",
            1,
            ScanIntensity::Light,
        )
        .await
        .unwrap();
        assert!(!result.blocked);
        assert!(result.pf_error);
        assert!(result.plain_language.is_none());
        assert_eq!(logger.entry_count(), 1);
        let entry = &logger.entries()[0];
        assert_eq!(entry.event_type, "output_scan_pf_error");
        assert!(!entry.override_declined);
    }

    #[tokio::test]
    async fn pf_error_result_full_blocks_and_light_does_not() {
        let logger = TestLogger::new();
        let full = pf_error_result(&logger, "s", "r", 1, ScanIntensity::Full, "rc=-1")
            .await
            .unwrap();
        assert!(full.blocked && full.pf_error && !full.timed_out);
        let light = pf_error_result(&logger, "s", "r", 1, ScanIntensity::Light, "rc=-1")
            .await
            .unwrap();
        assert!(!light.blocked && light.pf_error);
        assert_eq!(logger.entry_count(), 2);
    }

    #[tokio::test]
    async fn pf_unavailable_result_full_blocks_and_light_does_not() {
        let logger = TestLogger::new();
        let full = pf_unavailable_result(&logger, "s", "r", 1, ScanIntensity::Full)
            .await
            .unwrap();
        assert!(full.blocked && full.pf_error && !full.timed_out);
        assert!(full.plain_language.is_some() && full.findings.is_empty());
        let light = pf_unavailable_result(&logger, "s", "r", 1, ScanIntensity::Light)
            .await
            .unwrap();
        assert!(!light.blocked && light.pf_error && light.plain_language.is_none());
        let entries = logger.entries();
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .all(|e| e.event_type == "output_scan_pf_unavailable"));
        assert!(entries[0].override_declined && !entries[1].override_declined);
    }

    #[tokio::test]
    async fn pf_unavailable_result_propagates_log_write_failure() {
        use crate::conductor::privacy::logger::FailLogger;
        let result = pf_unavailable_result(&FailLogger, "s", "r", 1, ScanIntensity::Full).await;
        assert!(result.is_err());
    }

    // -- Release wiring (items.id=618) ---------------------------------------
    // Run with: QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1 cargo test --release --lib
    // They prove scan_output() itself reaches the block, not just the helper.

    #[cfg(all(not(debug_assertions), not(privacy_filter_available)))]
    #[tokio::test]
    async fn release_without_pf_scan_output_full_blocks() {
        let logger = TestLogger::new();
        let result = scan_output(&logger, "s", "r", "text", 1, 0, ScanIntensity::Full)
            .await
            .unwrap();
        assert!(result.blocked && result.pf_error && !result.timed_out);
        let entries = logger.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event_type, "output_scan_pf_unavailable");
    }

    #[cfg(all(not(debug_assertions), not(privacy_filter_available)))]
    #[tokio::test]
    async fn release_without_pf_scan_output_light_does_not_block() {
        let logger = TestLogger::new();
        let result = scan_output(&logger, "s", "r", "text", 1, 4, ScanIntensity::Light)
            .await
            .unwrap();
        assert!(!result.blocked && result.pf_error);
        let entries = logger.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event_type, "output_scan_pf_unavailable");
    }

    #[tokio::test]
    async fn pf_error_result_propagates_log_write_failure() {
        use crate::conductor::privacy::logger::FailLogger;
        let result = pf_error_result(&FailLogger, "s", "r", 1, ScanIntensity::Full, "rc=-1").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn only_pf_error_results_set_pf_error() {
        let logger = TestLogger::new();
        let legacy = scan_legacy_fallback(&logger, "s", "r", 1, 4, ScanIntensity::Full)
            .await
            .unwrap();
        assert!(!legacy.pf_error);
    }

    #[tokio::test]
    async fn always_writes_disclosure_log_even_when_not_blocked() {
        let logger = TestLogger::new();
        let _ = scan_output(
            &logger,
            "step-1",
            "run-1",
            "content",
            1,
            1,
            ScanIntensity::Light,
        )
        .await
        .unwrap();
        assert_eq!(
            logger.entry_count(),
            1,
            "an unlogged egress-boundary scan would be a silent audit gap"
        );
    }

    #[tokio::test]
    async fn disclosure_log_write_failure_propagates() {
        use crate::conductor::privacy::logger::FailLogger;
        let logger = FailLogger;
        let result = scan_output(
            &logger,
            "step-1",
            "run-1",
            "content",
            1,
            1,
            ScanIntensity::Light,
        )
        .await;
        assert!(result.is_err());
    }

    // -- The chunked review with a fake classifier (task 18) ------------------

    type ClassifyResult = Result<Result<Vec<PfEntityDecoded>, String>, tokio::task::JoinError>;

    /// One span per "@example.com" in `chunk`, covering the whole address
    /// back to the space before it, in chunk offsets.
    fn email_spans(chunk: &str) -> Vec<PfEntityDecoded> {
        chunk
            .match_indices("@example.com")
            .filter_map(|(at, m)| {
                let start = chunk[..at].rfind(' ').map(|i| i + 1).unwrap_or(0);
                let end = at + m.len();
                // A cut inside the address leaves a part the next chunk sees whole.
                (start < at).then(|| PfEntityDecoded {
                    start_byte: start,
                    end_byte: end,
                    score: 0.9,
                    label: "private_email".to_string(),
                    span_text: chunk[start..end].to_string(),
                })
            })
            .collect()
    }

    /// ASCII and non-ASCII prose of at least `bytes` bytes, one email per line.
    fn prose_with_emails(bytes: usize) -> String {
        let mut out = String::new();
        let mut i = 0;
        while out.len() < bytes {
            out.push_str(&format!(
                "Line {i}: Zoë wrote from café {i}, reply to person{i}@example.com when you can. \n"
            ));
            i += 1;
        }
        out
    }

    async fn scan_fake<F, Fut>(
        logger: &TestLogger,
        text: &str,
        intensity: ScanIntensity,
        classify: F,
    ) -> OutputScanResult
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = ClassifyResult>,
    {
        scan_with_classifier(
            logger,
            "s",
            "r",
            text,
            1,
            intensity,
            Duration::from_millis(200),
            classify,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn long_output_is_classified_in_chunks_with_whole_text_offsets() {
        use crate::conductor::privacy::privacy_filter::CHUNK_TARGET_BYTES;
        let text = prose_with_emails(5 * CHUNK_TARGET_BYTES);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        let logger = TestLogger::new();
        let result = scan_fake(&logger, &text, ScanIntensity::Full, move |chunk| {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let spans = email_spans(&chunk);
            async move { Ok(Ok(spans)) }
        })
        .await;
        let n = calls.load(std::sync::atomic::Ordering::SeqCst);
        assert!(n >= 5, "expected several classify calls, got {n}");
        assert!(result.blocked && !result.timed_out && !result.pf_error);
        let emails: Vec<usize> = text.match_indices("@example.com").map(|(i, _)| i).collect();
        assert_eq!(result.findings.len(), emails.len(), "each email once");
        for (f, at) in result.findings.iter().zip(&emails) {
            let span = &text[f.start_byte..f.end_byte];
            assert!(f.start_byte <= *at && *at < f.end_byte);
            assert!(
                span.starts_with("person") && span.ends_with("@example.com"),
                "{span:?}"
            );
        }
        let entries = logger.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event_type, "output_scan_full");
        assert_eq!(entries[0].fields_withheld.len(), emails.len());
    }

    #[tokio::test]
    async fn short_output_is_one_call_over_the_whole_text() {
        let text = "Write to ana@example.com today.";
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let c = calls.clone();
        let logger = TestLogger::new();
        let result = scan_fake(&logger, text, ScanIntensity::Light, move |chunk| {
            c.lock().unwrap().push(chunk.clone());
            let spans = email_spans(&chunk);
            async move { Ok(Ok(spans)) }
        })
        .await;
        assert_eq!(*calls.lock().unwrap(), vec![text.to_string()]);
        assert!(!result.blocked, "Light never blocks");
        assert_eq!(result.findings.len(), 1);
        assert_eq!(
            &text[result.findings[0].start_byte..result.findings[0].end_byte],
            "ana@example.com"
        );
        assert!(result.plain_language.is_some(), "Light warns");
    }

    #[tokio::test]
    async fn a_chunk_that_times_out_blocks_and_stops_the_scan() {
        use crate::conductor::privacy::privacy_filter::CHUNK_TARGET_BYTES;
        let text = prose_with_emails(4 * CHUNK_TARGET_BYTES);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        let logger = TestLogger::new();
        let result = scan_fake(&logger, &text, ScanIntensity::Full, move |chunk| {
            let n = c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let spans = email_spans(&chunk);
            async move {
                if n == 1 {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                Ok(Ok(spans))
            }
        })
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(result.blocked && result.timed_out && !result.pf_error);
        assert!(result.findings.is_empty(), "nothing partial is used");
        assert_eq!(logger.entries()[0].event_type, "output_scan_timeout");

        let logger = TestLogger::new();
        let light = scan_fake(&logger, &text, ScanIntensity::Light, |_| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(Ok(vec![]))
        })
        .await;
        assert!(!light.blocked && light.timed_out && light.plain_language.is_none());
    }

    #[tokio::test]
    async fn a_chunk_that_fails_blocks_with_no_partial_findings() {
        use crate::conductor::privacy::privacy_filter::CHUNK_TARGET_BYTES;
        let text = prose_with_emails(3 * CHUNK_TARGET_BYTES);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        let logger = TestLogger::new();
        let result = scan_fake(&logger, &text, ScanIntensity::Full, move |chunk| {
            let n = c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let spans = email_spans(&chunk);
            async move {
                if n == 1 {
                    Ok(Err("pf_classify failed (rc=-1): test".to_string()))
                } else {
                    Ok(Ok(spans))
                }
            }
        })
        .await;
        assert!(result.blocked && result.pf_error && !result.timed_out);
        assert!(result.findings.is_empty());
        assert_eq!(logger.entries()[0].event_type, "output_scan_pf_error");
    }

    #[tokio::test]
    async fn a_chunk_whose_task_panics_blocks_as_a_classifier_error() {
        let logger = TestLogger::new();
        let result = scan_fake(&logger, "some text", ScanIntensity::Full, |_| async {
            let join_err = tokio::spawn(async { panic!("classifier panicked") })
                .await
                .unwrap_err();
            Err(join_err)
        })
        .await;
        assert!(result.blocked && result.pf_error && !result.timed_out);
        assert_eq!(logger.entries()[0].event_type, "output_scan_pf_error");
    }

    #[tokio::test]
    async fn a_span_outside_its_chunk_fails_closed() {
        let logger = TestLogger::new();
        let result = scan_fake(&logger, "short", ScanIntensity::Full, |_| async {
            Ok(Ok(vec![PfEntityDecoded {
                start_byte: 2,
                end_byte: 99,
                score: 0.9,
                label: "private_person".to_string(),
                span_text: String::new(),
            }]))
        })
        .await;
        assert!(result.blocked && result.pf_error && result.findings.is_empty());
    }

    #[tokio::test]
    async fn over_the_cap_nothing_is_classified_and_at_the_cap_it_is() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let over = "a".repeat(MAX_REVIEW_BYTES + 1);
        let logger = TestLogger::new();
        let c = calls.clone();
        let full = scan_fake(&logger, &over, ScanIntensity::Full, move |_| {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(Ok(vec![])) }
        })
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(full.blocked && full.pf_error && !full.timed_out);
        assert_eq!(
            full.plain_language.as_deref(),
            Some(
                "This output is too long for the privacy check, so it can't be exported \
                 as it is. You can shorten it and try again."
            )
        );
        let c = calls.clone();
        let light = scan_fake(&logger, &over, ScanIntensity::Light, move |_| {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(Ok(vec![])) }
        })
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!light.blocked && light.pf_error && light.plain_language.is_none());
        let entries = logger.entries();
        assert!(entries
            .iter()
            .all(|e| e.event_type == "output_scan_too_long"));
        assert!(entries[0].override_declined && !entries[1].override_declined);

        let at_cap = "a ".repeat(MAX_REVIEW_BYTES / 2);
        assert_eq!(at_cap.len(), MAX_REVIEW_BYTES);
        let logger = TestLogger::new();
        let c = calls.clone();
        let ok = scan_fake(&logger, &at_cap, ScanIntensity::Full, move |_| {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(Ok(vec![])) }
        })
        .await;
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) > 1);
        assert!(!ok.blocked && !ok.pf_error && !ok.timed_out);
        assert_eq!(logger.entries()[0].event_type, "output_scan_full");
    }

    // -- Long output (task 18: COND2-1, COND2-2, COND2-3) --------------------

    /// The text of one function in this file, from `fn name` to the next
    /// top-level item, with comment lines dropped.
    fn source_of_fn(name: &str) -> String {
        let src = include_str!("output_scan.rs");
        let start = src
            .find(&format!("fn {name}"))
            .unwrap_or_else(|| panic!("fn {name} not found"));
        let rest = &src[start..];
        let end = rest.find("\n}\n").map(|i| i + 3).unwrap_or(rest.len());
        rest[..end]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    // COND2-3: is_available() can load the 1.6 GB model on first call. Called
    // straight from async code it blocks a tokio worker for the whole load.
    #[test]
    fn scan_output_loads_the_model_off_the_async_workers() {
        let body = source_of_fn("scan_output<");
        assert!(
            !body.contains("is_available()"),
            "scan_output calls is_available() on the async executor"
        );
        assert!(
            body.contains("privacy_filter::is_available_off_executor().await"),
            "scan_output must ask for the filter on the blocking pool"
        );
    }

    // COND2-1: one classify call for the whole output. Long output reuses
    // the chunked review that Gate 3 uses.
    #[test]
    fn the_privacy_filter_path_reuses_the_chunked_review() {
        let entry = source_of_fn("scan_with_pf");
        assert!(
            entry.contains("scan_with_classifier(") && entry.contains("run_classify_blocking("),
            "scan_with_pf must hand the real classifier to the chunked scan"
        );
        assert!(
            !entry.contains("tokio::time::timeout("),
            "one timeout around one call over the whole text is the old shape"
        );
        let body = source_of_fn("scan_with_classifier");
        assert!(
            body.contains("classify_chunked("),
            "the scan must classify in chunks"
        );
    }

    // Above the length cap nothing is classified and a Full scan blocks.
    // Without the library compiled in the old path reached the classifier
    // stub and reported a classifier error instead.
    #[cfg(not(privacy_filter_available))]
    #[tokio::test]
    async fn output_over_the_review_cap_is_blocked_as_too_long() {
        use crate::conductor::privacy::MAX_REVIEW_BYTES;
        let text = "a".repeat(MAX_REVIEW_BYTES + 1);
        let logger = TestLogger::new();
        let full = scan_with_pf(&logger, "s", "r", &text, 1, ScanIntensity::Full)
            .await
            .unwrap();
        assert!(full.blocked, "a Full scan must not pass unscanned content");
        assert!(full.pf_error && !full.timed_out && full.findings.is_empty());
        let light = scan_with_pf(&logger, "s", "r", &text, 1, ScanIntensity::Light)
            .await
            .unwrap();
        assert!(!light.blocked, "Light never blocks");
        let entries = logger.entries();
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .all(|e| e.event_type == "output_scan_too_long"),
            "got {:?}",
            entries.iter().map(|e| &e.event_type).collect::<Vec<_>>()
        );
        assert!(entries[0].override_declined && !entries[1].override_declined);
    }

    /// Prose of exactly `bytes` ASCII bytes with a name, an email and a phone
    /// number in every paragraph (the same shape as privacy_filter's timing
    /// prose).
    #[cfg(privacy_filter_available)]
    fn long_prose(bytes: usize) -> String {
        let names = ["Alice Moreau", "Ravi Shankar", "Jonas Berg", "Mei Tanaka"];
        let mut out = String::with_capacity(bytes + 512);
        let mut i = 0usize;
        while out.len() < bytes {
            let n = names[i % names.len()];
            out.push_str(&format!(
                "Paragraph {i}. Yesterday {n} wrote to the office about the delayed shipment \
                 and asked for a reply at case{i}@example.com or by phone on 555-01{:02}. \
                 The order was placed in March and the invoice still shows the old address, \
                 so the team agreed to check the records again before the end of the week. \n",
                i % 100
            ));
            i += 1;
        }
        out.truncate(bytes);
        out
    }

    // The real library and model. Run by hand (ignored, PF-enabled only):
    //   cd src-tauri && PRIVACY_FILTER_LIB_DIR=<privacy-filter build root> \
    //     QR_PRIVACY_FILTER_MODEL=<path to privacy-filter-q8.gguf> \
    //     cargo test --lib output_scan::tests::pf_enabled -- --ignored --nocapture --test-threads=1
    #[cfg(privacy_filter_available)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn pf_enabled_long_output_is_scanned_whole() {
        assert!(
            privacy_filter::is_available_off_executor().await,
            "the Privacy Filter model did not load"
        );
        // Warm up (the first call pays one-time setup).
        let _ = privacy_filter::run_classify_blocking(long_prose(2048), 0.0).await;
        for kib in [8usize, 64, 96] {
            let text = long_prose(kib * 1024);
            let logger = TestLogger::new();
            let t = std::time::Instant::now();
            let result = scan_with_pf(&logger, "s", "r", &text, 1, ScanIntensity::Full)
                .await
                .unwrap();
            let secs = t.elapsed().as_secs_f64();
            let emails: Vec<usize> = text.match_indices("@example.com").map(|(i, _)| i).collect();
            let hit = emails
                .iter()
                .filter(|at| {
                    result
                        .findings
                        .iter()
                        .any(|f| f.start_byte <= **at && **at < f.end_byte)
                })
                .count();
            eprintln!(
                "output_scan_timing: {kib} KiB Full scan {secs:.2}s timed_out={} pf_error={} \
                 findings {} emails covered {hit}/{}",
                result.timed_out,
                result.pf_error,
                result.findings.len(),
                emails.len()
            );
            assert!(!result.timed_out, "{kib} KiB: the scan timed out");
            assert!(!result.pf_error, "{kib} KiB: the scan failed");
            assert!(result.blocked, "{kib} KiB: findings must block a Full scan");
            for f in &result.findings {
                assert!(text.is_char_boundary(f.start_byte) && text.is_char_boundary(f.end_byte));
                assert!(f.start_byte < f.end_byte && f.end_byte <= text.len());
            }
        }
        // Over the cap: refused at once, nothing classified.
        let text = long_prose(crate::conductor::privacy::MAX_REVIEW_BYTES + 1);
        let logger = TestLogger::new();
        let t = std::time::Instant::now();
        let result = scan_with_pf(&logger, "s", "r", &text, 1, ScanIntensity::Full)
            .await
            .unwrap();
        let secs = t.elapsed().as_secs_f64();
        eprintln!("output_scan_timing: over the cap refused in {secs:.3}s");
        assert!(result.blocked && result.pf_error && !result.timed_out);
        assert_eq!(logger.entries()[0].event_type, "output_scan_too_long");
    }
}
