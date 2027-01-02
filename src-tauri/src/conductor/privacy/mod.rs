// src-tauri/src/conductor/privacy/mod.rs

pub mod abstraction;
pub mod allowed_answers;
pub mod canonical_text;
pub mod coref;
pub mod errors;
pub mod fact_identity;
pub mod gate1;
pub mod gate2;
pub mod gate3;
pub mod held_copy;
pub mod high_risk;
pub mod invisible;
pub mod logger;
#[cfg(test)]
mod outgoing_review_tests;
pub mod output_scan;
pub mod privacy_filter;
pub mod types;

// PrivacyGateway<L: DisclosureLogger> -- mirrors Python's PrivacyGateway class.
// Gates are called as methods. Logger injected at construction.
// Use PrivacyGateway<NoopLogger> in production before persistence is ported.
// Use PrivacyGateway<TestLogger>  in golden-vector tests.
// Use PrivacyGateway<FailLogger>  to exercise disclosure-log failure paths.

use crate::conductor::tokens::ExternalAccess;
use errors::DisclosureLogWriteError;
use logger::DisclosureLogger;
use types::{Gate1Result, Gate2Result, Gate3Result, PersonalTrack};

/// Maximum time allowed for the Privacy Filter FFI call inside spawn_blocking.
/// Shared by gate3.rs and output_scan.rs -- same FFI call, same timeout
/// budget, in both callers. IPC flag: timeout → gate_timeout event written
/// to disclosure_log (D6-362).
pub const PF_TIMEOUT_SECS: u64 = 10;

/// items.id=923: the longest text the Privacy Filter review accepts, in BYTES
/// of the text (as PASTE_MAX_BYTES is). Longer text is refused, fail closed,
/// before any part of it is classified. The filter's time follows characters,
/// so non-ASCII text reaches this cap in fewer characters and runs faster.
/// About 9 chunks of privacy_filter::CHUNK_TARGET_BYTES: roughly 13 s of review.
pub const MAX_REVIEW_BYTES: usize = 128 * 1024;

pub struct PrivacyGateway<L: DisclosureLogger> {
    pub logger: L,
}

impl<L: DisclosureLogger> PrivacyGateway<L> {
    pub fn new(logger: L) -> Self {
        Self { logger }
    }

    #[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
    pub async fn gate1(
        &self,
        action_id: &str,
        focus_run_id: &str,
        personal_track: &PersonalTrack,
        abstraction_tier: u8,
        raw_abstraction: u8,
        execution_tier: u8,
        effective_access: ExternalAccess,
        provider: Option<String>,
        report_scope: Option<&std::collections::HashSet<String>>,
    ) -> Result<Gate1Result, DisclosureLogWriteError> {
        gate1::gate1(
            &self.logger,
            action_id,
            focus_run_id,
            personal_track,
            abstraction_tier,
            raw_abstraction,
            execution_tier,
            effective_access,
            provider,
            report_scope,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
    pub async fn gate2(
        &self,
        action_id: &str,
        focus_run_id: &str,
        response_content: &str,
        personal_track: &PersonalTrack,
        execution_tier: u8,
        effective_access: ExternalAccess,
        provider: Option<String>,
        fields_shared: Option<&[String]>,
    ) -> Result<Gate2Result, DisclosureLogWriteError> {
        gate2::gate2(
            &self.logger,
            action_id,
            focus_run_id,
            response_content,
            personal_track,
            execution_tier,
            effective_access,
            provider,
            fields_shared,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
    pub async fn gate3(
        &self,
        action_id: &str,
        focus_run_id: &str,
        focus_name: &str,
        content_key: &str,
        content_text: &str,
        content_sensitivity_severity: u8,
        target_tier: u8,
        focus_external_access: ExternalAccess,
        execution_tier: u8,
        app_handle: Option<&tauri::AppHandle<tauri::Wry>>,
        destination_risk_rating: Option<u8>,
        severity_authoritative: bool,
        user_id: &str,
        persona_id: &str,
        key_hex: &str,
        kept_private: gate3::KeptPrivate,
        source_spans: &[gate3::SourceSpan],
        provider: Option<&str>,
    ) -> Result<Gate3Result, DisclosureLogWriteError> {
        gate3::gate3(
            &self.logger,
            action_id,
            focus_run_id,
            focus_name,
            content_key,
            content_text,
            content_sensitivity_severity,
            target_tier,
            focus_external_access,
            execution_tier,
            app_handle,
            destination_risk_rating,
            severity_authoritative,
            user_id,
            persona_id,
            key_hex,
            kept_private,
            source_spans,
            provider,
        )
        .await
    }

    /// cb-09 -- Output Privacy Guardian scan. Post-hoc scan of finalized
    /// output before a write/download/export boundary crossing. Distinct
    /// egress point from gate3's mid-execution tier-to-tier promotion --
    /// see output_scan.rs module doc for the full boundary distinction.
    #[allow(clippy::too_many_arguments)] // Explicit architecture boundary; matches gate1-4's own allow.
    pub async fn scan_output(
        &self,
        action_id: &str,
        focus_run_id: &str,
        content_text: &str,
        execution_tier: u8,
        content_sensitivity_severity: u8,
        intensity: output_scan::ScanIntensity,
    ) -> Result<output_scan::OutputScanResult, DisclosureLogWriteError> {
        output_scan::scan_output(
            &self.logger,
            action_id,
            focus_run_id,
            content_text,
            execution_tier,
            content_sensitivity_severity,
            intensity,
        )
        .await
    }
}
