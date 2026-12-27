// src-tauri/src/conductor/mod.rs

#[cfg(test)]
mod authorize_tests;
pub mod block_dispatch;
pub mod bound_spec;
pub mod british;
pub mod carry_scan;
pub mod check_block;
pub mod checkin;
pub mod clipboard_copy;
pub mod collection_consent_text;
pub mod concurrency;
#[cfg(test)]
mod continue_reply_measure;
pub mod conversation_fit;
pub mod cover_employer;
pub mod crisis;
pub mod declared_inputs;
pub mod device_fields;
pub mod device_seeding;
pub mod document_preview;
pub mod document_raise;
pub mod draft_check;
#[cfg(test)]
mod draft_check_measure;
pub mod entity_writer;
#[cfg(test)]
mod entity_writer_tests;
pub mod executor;
pub mod extract;
pub mod fact_check;
pub mod fact_check_answer;
pub mod fact_check_apply;
pub mod fact_check_chat;
pub mod facts;
pub mod failure;
pub mod focus_dev;
pub mod focus_display;
pub mod go_ahead;
pub mod guard;
pub mod handoff_render;
pub mod handoff_writer;
#[cfg(test)]
mod handoff_writer_tests;
pub mod instruction_pieces;
#[cfg(test)]
mod instruction_pieces_measure;
pub mod launch_config;
pub mod library_sources;
pub mod lifecycle;
pub mod loop_guard;
pub mod memory_broker;
pub mod model_block;
pub mod model_capability;
pub mod model_resolver;
pub mod model_resolver_input;
pub mod model_selection;
pub mod nightly_batch;
pub mod nightly_quality;
pub mod personal_fact_bridge;
pub mod personal_fact_fields;
pub mod plan_approval;
pub mod plan_memory;
pub mod privacy;
pub mod propose_route;
pub mod provider_selection;
pub mod quality;
pub mod reentry;
pub mod resume_pin;
pub mod resume_staleness;
pub(crate) mod routing_tier_yaml;
pub mod run_duration;
pub mod run_park;
pub mod run_plan;
pub mod run_retention;
pub mod run_settings;
pub mod scheduled_sweep;
#[cfg(test)]
mod scheduled_sweep_tests;
pub mod sections;
pub mod seeding;
pub mod signoff;
pub mod step_review;
#[cfg(test)]
mod step_review_provider_tests;
pub mod step_treatment;
pub mod store_op;
#[cfg(test)]
mod store_op_tests;
pub mod store_writer;
pub mod taint;
#[cfg(test)]
mod tech_support_draft;
pub mod tier_manifest;
pub mod tokens;
pub mod types;
pub mod visibility;
pub mod web_search;
#[cfg(test)]
mod writing_assistant_tests;
pub mod writing_profile;
