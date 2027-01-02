// src-tauri/src/providers/local_models.rs
//
// items.id=753, first part: the local models the app uses are named in one
// shipped data file, by role (block_data/local_models.json). Nothing else in
// production code names a model, apart from the trust boundary beside it
// (providers/curated_models.rs: which tags may be pulled, and their digest
// pins). The writing model keeps its profile (block_data/writing_profiles.json:
// the model, the computer it needs and its tested wording belong together); the
// file names that profile under the role "writing".
//
// ROLES. internal: the app's own short jobs (quick_response, summarization).
// chat: plain chat and every other ordinary step. code: code steps. writing:
// the writing profile of Writing Assistant. The file also holds each model's
// context window (num_ctx) and the short lists that were tied to a model name:
// the quality judges, the models evaluated at startup, and the models the web
// search detection was calibrated on.
//
// The file holds TODAY'S names, so no answer changes. Changing a model means
// changing this file (and the pins, for a new tag), reviewed like code.

use std::sync::OnceLock;

use serde::Deserialize;

const BUNDLED: &str = include_str!("../../block_data/local_models.json");

/// What a model row of the file says.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalModel {
    pub tag: String,
    /// The context window the model is run with.
    pub num_ctx: u32,
}

/// The model of each role.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Roles {
    /// The app's own short jobs.
    pub internal: String,
    /// Plain chat and every other ordinary step.
    pub chat: String,
    /// Code steps.
    pub code: String,
    /// The id of a writing profile (block_data/writing_profiles.json).
    pub writing: String,
}

/// The whole file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalModels {
    pub models: Vec<LocalModel>,
    pub roles: Roles,
    /// The quality judges, the default first (conductor::nightly_quality).
    pub judges: Vec<String>,
    /// The models evaluated at startup (providers::evaluation).
    pub startup_evaluation: Vec<String>,
    /// The models the web search detection was calibrated on
    /// (conductor::web_search::intent).
    pub web_search_calibrated: Vec<String>,
}

impl LocalModels {
    /// Reads and checks a copy of the file: every tag a role or a list names is
    /// one of the file's models, no model is listed twice, a context window is
    /// never zero, and the writing role names a shipped writing profile.
    pub fn parse(text: &str) -> Result<Self, String> {
        let models: LocalModels =
            serde_json::from_str(text).map_err(|e| format!("block_data/local_models.json: {e}"))?;
        models.check()?;
        Ok(models)
    }

    fn check(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for m in &self.models {
            if !seen.insert(m.tag.as_str()) {
                return Err(format!("model '{}' is listed twice", m.tag));
            }
            if m.num_ctx == 0 {
                return Err(format!("model '{}' has no context window", m.tag));
            }
        }
        if self.judges.is_empty() || self.judges.len() > 2 {
            return Err("judges names the default judge and at most one more".to_owned());
        }
        let named = [
            ("internal", &self.roles.internal),
            ("chat", &self.roles.chat),
            ("code", &self.roles.code),
        ]
        .into_iter()
        .map(|(what, tag)| (what, tag.as_str()))
        .chain(self.judges.iter().map(|t| ("judges", t.as_str())))
        .chain(
            self.startup_evaluation
                .iter()
                .map(|t| ("startup_evaluation", t.as_str())),
        )
        .chain(
            self.web_search_calibrated
                .iter()
                .map(|t| ("web_search_calibrated", t.as_str())),
        );
        for (what, tag) in named {
            if !seen.contains(tag) {
                return Err(format!(
                    "{what} names '{tag}', which is not one of the models"
                ));
            }
        }
        if !crate::conductor::writing_profile::profiles()
            .iter()
            .any(|p| p.id == self.roles.writing)
        {
            return Err(format!(
                "the writing role names profile '{}', which is not shipped",
                self.roles.writing
            ));
        }
        Ok(())
    }

    /// The model of an ordinary local step of `task_type` (the role it falls
    /// under: code, internal or chat).
    pub fn for_task(&self, task_type: &str) -> &str {
        match task_type {
            "code" => &self.roles.code,
            "quick_response" | "summarization" => &self.roles.internal,
            _ => &self.roles.chat,
        }
    }

    /// The context window of `tag`, from the file or from its writing profile.
    pub fn num_ctx(&self, tag: &str) -> Option<u32> {
        self.models
            .iter()
            .find(|m| m.tag == tag)
            .map(|m| m.num_ctx)
            .or_else(|| crate::conductor::writing_profile::context_for(tag))
    }
}

/// The shipped file. An unreadable file is a build defect (a test reads the
/// same file): it is logged and reads as no models at all, so a step asks for
/// no model rather than for a guessed one.
pub fn bundled() -> Option<&'static LocalModels> {
    static ALL: OnceLock<Option<LocalModels>> = OnceLock::new();
    ALL.get_or_init(|| {
        LocalModels::parse(BUNDLED)
            .map_err(|e| log::error!("local models: {e}"))
            .ok()
    })
    .as_ref()
}

/// The shipped file's text, for the tests that change a copy of it.
#[cfg(test)]
pub(crate) const BUNDLED_TEXT: &str = BUNDLED;

#[cfg(test)]
#[path = "local_models_tests.rs"]
mod tests;
