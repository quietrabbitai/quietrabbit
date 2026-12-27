// src-tauri/src/providers/mod.rs

pub mod curated_models;
pub mod errors;
pub mod evaluation;
pub mod hosted_call;
pub mod hosted_client;
pub mod hosted_stream;
pub mod library_model_name;
pub mod local_model_reconcile;
#[cfg(test)]
pub(crate) mod loopback_test_server;
#[cfg(test)]
mod ocr_eval;
pub mod ollama_client;
pub mod ollama_install;
pub mod pin_set;
pub mod plan_inclusion;
pub(crate) mod seeded_address;
pub mod sse;
pub mod types;
pub mod utils;
