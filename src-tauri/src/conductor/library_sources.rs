// src-tauri/src/conductor/library_sources.rs
//
// items.id=906 (decisions.id=942 point 3): the Library documents a document chat
// takes as SOURCES. A chat stores their output ids only, plus the highest
// sensitivity of any source EVER chosen there (pass_artifact_store::RecordKind::
// LibrarySources); the text is read from the Library each time it is needed.
//
// WHAT MAY BE A SOURCE, checked at selection and again at every pass
// (resolve_source): an undeleted output of this Persona, not owned by a protected
// Focus (the rule of commands::library::get_output; a protected document and a
// missing one answer the same), with readable text. An ingested document's text is
// outputs.content; its encrypted blob holds the original bytes and is never read here.
//
// IN A PASS (seeding::seed_pass) the chosen documents are read again, so one deleted
// or protected since the choice is left out and said so. Their text reaches a prompt
// only through the derived name library_sources_text (LOCAL steps only, never a
// hand-off starter: declared_inputs.rs). THE SIZE RULE (PassSources::fitting): the
// bytes/4 estimate undercounts digits by nearly half, so for this text one BYTE counts
// as one TOKEN, which no tokenizer can exceed, and the sources are cut until the
// prompt and the reply budget fit the chosen model's window.
//
// Nothing here logs a title or a text.

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use crate::conductor::model_block::document_type::{fill, registry, SourcePhrases};
use crate::conductor::seeding::clean;
use crate::persistence::output_store;
use crate::persistence::pass_artifact_store::{self, PassArtifactError, RecordKind};

/// Most documents one chat takes as sources (Jason's ruling D1).
pub const MAX_SOURCES: usize = 5;

/// What a chat stores about its sources.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRecord {
    pub output_ids: Vec<String>,
    /// The highest severity of any source ever chosen in this chat. Never lowered.
    pub severity: u8,
}

/// Severity 1 to 4 of an outputs.sensitivity word. A word this code does not know
/// is treated as the highest.
pub fn severity_of(sensitivity: &str) -> u8 {
    match sensitivity {
        "general" => 1,
        "personal" => 2,
        "medical" => 3,
        _ => 4,
    }
}

fn decode(text: &str) -> Result<SourceRecord, String> {
    serde_json::from_str(text).map_err(|_| "the source record is unreadable".to_owned())
}

/// The chat's record, or None when nothing was ever chosen. An unreadable record is
/// an error: the level it holds must not be read as none.
pub async fn load(
    conn: &mut SqliteConnection,
    context_key: &str,
    focus_id: &str,
) -> Result<Option<SourceRecord>, PassArtifactError> {
    pass_artifact_store::get_record(conn, context_key, focus_id, RecordKind::LibrarySources)
        .await?
        .map(|t| decode(&t).map_err(PassArtifactError::Validation))
        .transpose()
}

/// Replace the chosen ids. `severity` is the highest among them; the stored level
/// only ever rises.
pub async fn store(
    conn: &mut SqliteConnection,
    context_key: &str,
    focus_id: &str,
    output_ids: Vec<String>,
    severity: u8,
) -> Result<(), PassArtifactError> {
    pass_artifact_store::update_record(
        conn,
        context_key,
        focus_id,
        RecordKind::LibrarySources,
        "user_select",
        move |current| {
            let before = current.map(decode).transpose()?.map_or(0, |r| r.severity);
            serde_json::to_string(&SourceRecord {
                output_ids,
                severity: severity.max(before),
            })
            .map_err(|e| e.to_string())
        },
    )
    .await
    .map(|_| ())
}

/// One usable source. No Debug: it holds document text.
pub struct SourceDoc {
    pub title: String,
    pub text: String,
    pub severity: u8,
}

/// Why a document is not a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Missing, deleted, another Persona's, or a protected Focus's.
    NotFound,
    /// No readable text (a failed or pending extraction, an empty document).
    NoText,
}

/// Read one document as a source, on fresh reads. The outer error is a store that
/// could not be read; it carries no content.
pub async fn resolve_source(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<Result<SourceDoc, Refusal>, String> {
    let record = output_store::get_output(user_id, persona_id, key_hex, output_id)
        .await
        .map_err(|e| e.to_string())?;
    let Some(record) = record else {
        return Ok(Err(Refusal::NotFound));
    };
    let focus = crate::commands::library::visibility_focus_id(&record).to_owned();
    if crate::commands::library::is_protected(pool, persona_id, &focus).await? {
        return Ok(Err(Refusal::NotFound));
    }
    let severity = severity_of(&record.sensitivity);
    let title = record.original_filename.unwrap_or_else(|| {
        let day: String = record.created_at.chars().take(10).collect();
        format!("{} {day}", record.output_type)
    });
    match record.content {
        Some(text) if !text.trim().is_empty() => Ok(Ok(SourceDoc {
            title,
            text,
            severity,
        })),
        _ => Ok(Err(Refusal::NoText)),
    }
}

/// Longest title shown above a source, in characters.
const TITLE_MAX_CHARS: usize = 120;

/// Tokens kept free for the chat template around the prompt.
pub(crate) const TEMPLATE_MARGIN_TOKENS: usize = 128;

/// The sources of one pass, as read at its start. Debug shows counts only.
#[derive(Clone, Default)]
pub struct PassSources {
    /// (title, text), both cleaned of braces.
    docs: Vec<(String, String)>,
    unavailable: usize,
    /// The chat's stored level: the highest of any source ever chosen (0: none).
    severity: u8,
}

impl std::fmt::Debug for PassSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "PassSources({} documents, {} unavailable)",
            self.docs.len(),
            self.unavailable
        )
    }
}

/// `text` cut to at most `max` bytes at a character boundary.
fn head(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl PassSources {
    #[cfg(test)]
    pub(crate) fn of(docs: &[(&str, &str)], unavailable: usize) -> Self {
        PassSources {
            docs: docs.iter().map(|(t, x)| (clean(t), clean(x))).collect(),
            unavailable,
            severity: 0,
        }
    }

    /// Each source's title and text (items.id=908: what a draft may take facts from).
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.docs
            .iter()
            .flat_map(|(title, text)| [title.as_str(), text.as_str()])
    }

    /// The level every output of this pass is at least saved at.
    pub fn severity(&self) -> u8 {
        self.severity
    }

    fn render_with(&self, p: &SourcePhrases, share: usize) -> String {
        let mut blocks: Vec<String> = Vec::new();
        if !self.docs.is_empty() {
            blocks.push(p.heading.clone());
        }
        for (i, (title, text)) in self.docs.iter().enumerate() {
            let n = (i + 1).to_string();
            let mut block = fill(&p.item, &[("n", &n), ("title", title)]);
            block.push('\n');
            let kept = head(text, share);
            block.push_str(kept.trim_end());
            if kept.len() < text.len() {
                block.push('\n');
                block.push_str(&p.cut);
            }
            blocks.push(block);
        }
        blocks.extend(std::iter::repeat_n(p.unavailable.clone(), self.unavailable));
        blocks.join("\n\n")
    }

    /// The whole block in at most `budget` bytes: the room for text is split evenly
    /// between the documents. When not even the headings fit, one line says the
    /// sources were left out, and nothing when that does not fit either. Empty when
    /// nothing was chosen.
    pub fn render(&self, budget: usize) -> String {
        let Ok(reg) = registry() else {
            return String::new();
        };
        let p = &reg.phrases.sources;
        if self.docs.is_empty() && self.unavailable == 0 {
            return String::new();
        }
        let whole = self.render_with(p, usize::MAX);
        if whole.len() <= budget {
            return whole;
        }
        // Everything that is not document text, with a cut note on every document.
        let count = self.docs.len().max(1);
        let fixed = self.render_with(p, 0).len();
        if fixed < budget {
            let share = (budget - fixed) / count;
            let cut = self.render_with(p, share);
            if cut.len() <= budget {
                return cut;
            }
        }
        if p.left_out.len() <= budget {
            p.left_out.clone()
        } else {
            String::new()
        }
    }

    /// `prompt` with its source block cut so that the prompt and `reply_tokens` fit
    /// `window`, counting one byte as one token. Unchanged when it already fits or
    /// carries no source block. `seeded` is the block the pass was seeded with.
    pub fn fitting(&self, prompt: String, seeded: &str, window: u32, reply_tokens: u64) -> String {
        if seeded.is_empty() || !prompt.contains(seeded) {
            return prompt;
        }
        let reply = usize::try_from(reply_tokens).unwrap_or(usize::MAX);
        let limit = (window as usize)
            .saturating_sub(reply)
            .saturating_sub(TEMPLATE_MARGIN_TOKENS);
        if prompt.len() <= limit {
            return prompt;
        }
        let room = limit.saturating_sub(prompt.len() - seeded.len());
        prompt.replacen(seeded, &self.render(room), 1)
    }
}

/// Read the chat's sources for one pass. The record's ids are resolved afresh
/// (resolve_source); one that is no longer usable is counted, not read. A store that
/// cannot be read is an error, which fails the pass.
pub async fn read_for_pass(
    conn: &mut SqliteConnection,
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    context_key: &str,
    focus_id: &str,
) -> Result<PassSources, String> {
    let record = load(conn, context_key, focus_id)
        .await
        .map_err(|e| e.to_string())?;
    let mut out = PassSources {
        severity: record.as_ref().map_or(0, |r| r.severity),
        ..PassSources::default()
    };
    for id in record.map(|r| r.output_ids).unwrap_or_default() {
        match resolve_source(pool, user_id, persona_id, key_hex, &id).await? {
            Ok(doc) => {
                let title: String = doc.title.chars().take(TITLE_MAX_CHARS).collect();
                out.docs.push((clean(&title), clean(&doc.text)));
            }
            Err(_) => out.unavailable += 1,
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts() -> [String; 3] {
        [
            "Invoice 2024-0831; qty 3 @ 19.99 = 59.97; ref A7-33/B.\n".repeat(200),
            "Η επιτροπή των κατοίκων συνεδρίασε για τις επισκευές. ".repeat(100),
            "住民委員会は建物内で残っている修理を確認しました。".repeat(150),
        ]
    }

    #[test]
    fn the_block_keeps_its_byte_budget_and_cuts_every_document_evenly() {
        let [a, b, c] = texts();
        let s = PassSources::of(&[("a.txt", &a), ("b.txt", &b), ("c.txt", &c)], 1);
        let p = &registry().unwrap().phrases.sources;
        for budget in [6000, 3000, 900] {
            let out = s.render(budget);
            assert!(out.len() <= budget, "{budget}: {}", out.len());
            assert_eq!(out.matches(p.cut.as_str()).count(), 3, "{budget}");
            for title in ["Source 1: a.txt", "Source 2: b.txt", "Source 3: c.txt"] {
                assert!(out.contains(title), "{budget}: {title}");
            }
            assert!(out.ends_with(&p.unavailable));
        }
        assert_eq!(s.render(80), p.left_out);
        assert_eq!(s.render(10), "");
        assert_eq!(PassSources::default().render(6000), "");
        let short = PassSources::of(&[("n {x}", "one {two}")], 0).render(6000);
        assert_eq!(
            short,
            "Source documents the user chose:\n\nSource 1: n (x)\none (two)"
        );
    }

    /// Items.id=906: one byte counts as one token, so digits, Greek and Japanese
    /// cannot undercount: prompt bytes, the reply and the margin fit the window.
    #[test]
    fn a_prompt_with_sources_never_passes_the_window() {
        for text in texts() {
            let s = PassSources::of(&[("t", &text)], 0);
            let seeded = s.render(6000);
            assert!(seeded.len() > 5000);
            let prompt = format!(
                "{}\n{seeded}\nThe conversation:\nUser: go",
                "x".repeat(1200)
            );
            for (window, reply) in [(4096u32, 900u64), (4096, 640), (8192, 900), (8192, 1000)] {
                let out = s.fitting(prompt.clone(), &seeded, window, reply);
                assert!(
                    out.len() + reply as usize + TEMPLATE_MARGIN_TOKENS <= window as usize,
                    "{window}/{reply}: {}",
                    out.len()
                );
                assert!(out.ends_with("User: go"), "the request is never cut");
            }
            // Room enough: unchanged.
            assert_eq!(s.fitting(prompt.clone(), &seeded, 32_000, 900), prompt);
        }
    }
}
