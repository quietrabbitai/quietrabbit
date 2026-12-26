// src-tauri/src/persistence/quality_score_store.rs
//
// items.id=593 (items.id=52 Part 2, decisions.id=847 and 848): what the nightly
// quality pass reads from and writes to a Persona's outputs.db. The pass itself
// is conductor::nightly_quality.
//
// READS. The outputs a pass may judge: saved by Quiet Rabbit (source
// 'qr_generated'), not deleted, not archived, with content, from a run that
// completed and was not marked invalid, newer than the lookback start, that name
// the model and task type that made them (items.id=592, outputs.extra_metadata),
// that no nightly score names yet and that have no drop marker. An output from before items.id=592 has no
// producer keys and is never returned; only their count is (for one log line).
//
// WRITES. One model_quality_scores row per judged output, signal_validity
// 'partial' (a model's opinion, not a user's rating). The row carries ids and
// numbers only: never the output, the request or the judge's reasons
// (Jason's ruling D6). The producer's provider (None for a local model) is kept
// in extra_metadata and is part of the key scores are grouped by
// (score_groups), because one hosted model id can exist at two providers
// (task125 F4).
//
// DROPS. A verdict below the confidence floor is not a score: it leaves a row in
// nightly_judge_drops (outputs_021.sql: output id, judge, confidence, time) so
// the output is never selected again.
//
// NOT READ FOR ROUTING. Nothing in the app reads these rows to choose a model,
// and they are never copied into shared.db's model_capabilities (Jason's
// condition (c), 2026-12-20): a model judging outputs on one machine is not a
// measurement under that table's provenance. A source scan in nightly_quality's
// tests holds this.

use sqlx::{Row, SqliteConnection};

use crate::persistence::output_store::{
    open_outputs_db, OutputStoreError, PRODUCING_MODEL_ID_KEY, PRODUCING_PROVIDER_ID_KEY,
    PRODUCING_TASK_TYPE_KEY,
};

/// extra_metadata.source of every row the nightly pass writes.
pub const NIGHTLY_SOURCE: &str = "nightly_judge";

/// An output the pass may judge, with what the judge is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnjudgedOutput {
    pub output_id: String,
    pub focus_run_id: String,
    pub content: String,
    pub producing_model_id: String,
    pub producing_provider_id: Option<String>,
    pub producing_task_type: String,
    /// The run's stored request, when the run kept one.
    pub user_input: Option<String>,
}

const SELECTABLE: &str = "o.source = 'qr_generated'
       AND o.deleted_at IS NULL
       AND o.status <> 'archived'
       AND o.content IS NOT NULL
       AND r.status = 'complete'
       AND (r.signal_validity IS NULL OR r.signal_validity <> 'invalid')
       AND o.created_at > ?";

/// Up to `limit` outputs to judge, oldest first, created after `since`.
/// `passed_over` ids are left out BEFORE the limit, so they never fill it.
pub async fn list_unjudged_attributed_outputs(
    conn: &mut SqliteConnection,
    since: &str,
    limit: u32,
    passed_over: &[String],
) -> Result<Vec<UnjudgedOutput>, OutputStoreError> {
    let passed_over = serde_json::json!(passed_over).to_string();
    let rows = sqlx::query(&format!(
        "SELECT o.id, o.focus_run_id, o.content, r.user_input,
                json_extract(o.extra_metadata, '$.{PRODUCING_MODEL_ID_KEY}') AS model_id,
                json_extract(o.extra_metadata, '$.{PRODUCING_PROVIDER_ID_KEY}') AS provider_id,
                json_extract(o.extra_metadata, '$.{PRODUCING_TASK_TYPE_KEY}') AS task_type
         FROM outputs o JOIN focus_runs r ON r.id = o.focus_run_id
         WHERE {SELECTABLE}
           AND json_extract(o.extra_metadata, '$.{PRODUCING_MODEL_ID_KEY}') IS NOT NULL
           AND json_extract(o.extra_metadata, '$.{PRODUCING_TASK_TYPE_KEY}') IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM model_quality_scores q
                           WHERE json_extract(q.extra_metadata, '$.output_id') = o.id
                             AND json_extract(q.extra_metadata, '$.source') = '{NIGHTLY_SOURCE}')
           AND NOT EXISTS (SELECT 1 FROM nightly_judge_drops d WHERE d.output_id = o.id)
           AND o.id NOT IN (SELECT value FROM json_each(?))
         ORDER BY o.created_at, o.id
         LIMIT ?"
    ))
    .bind(since)
    .bind(passed_over)
    .bind(i64::from(limit))
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(UnjudgedOutput {
            output_id: r.try_get("id")?,
            focus_run_id: r.try_get("focus_run_id")?,
            content: r.try_get("content")?,
            producing_model_id: r.try_get("model_id")?,
            producing_provider_id: r.try_get("provider_id")?,
            producing_task_type: r.try_get("task_type")?,
            user_input: r.try_get("user_input")?,
        });
    }
    Ok(out)
}

/// How many selectable outputs after `since` name no producer (saved before
/// items.id=592): counted for one log line, never read.
pub async fn count_unattributed(
    conn: &mut SqliteConnection,
    since: &str,
) -> Result<u64, OutputStoreError> {
    let n: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM outputs o JOIN focus_runs r ON r.id = o.focus_run_id
         WHERE {SELECTABLE}
           AND (json_extract(o.extra_metadata, '$.{PRODUCING_MODEL_ID_KEY}') IS NULL
                OR json_extract(o.extra_metadata, '$.{PRODUCING_TASK_TYPE_KEY}') IS NULL)"
    ))
    .bind(since)
    .fetch_one(&mut *conn)
    .await?;
    Ok(u64::try_from(n).unwrap_or(0))
}

/// One judged output, as it is stored.
#[derive(Debug, Clone, PartialEq)]
pub struct NightlyScore {
    pub output_id: String,
    pub focus_run_id: String,
    pub model_id: String,
    pub provider_id: Option<String>,
    pub task_type: String,
    /// (judge score - 1) / 4, in 0.0..=1.0.
    pub quality_score: f64,
    pub judge_model: String,
    pub confidence: f64,
    pub low_confidence: bool,
    pub self_assessed: bool,
    pub truncated: bool,
    pub rubric_version: u32,
    pub recorded_at: String,
}

impl NightlyScore {
    /// extra_metadata: ids and numbers only, never content or reasons (D6).
    fn metadata_json(&self) -> String {
        serde_json::json!({
            "source": NIGHTLY_SOURCE,
            "output_id": self.output_id,
            "provider_id": self.provider_id,
            "judge_model": self.judge_model,
            "confidence": self.confidence,
            "low_confidence": self.low_confidence,
            "self_assessed": self.self_assessed,
            "truncated": self.truncated,
            "rubric_version": self.rubric_version,
        })
        .to_string()
    }
}

/// Write one score. A second score for the same output is refused here too,
/// not only by the selection, so two passes can never both write one.
pub async fn insert_nightly_score(
    conn: &mut SqliteConnection,
    score: &NightlyScore,
) -> Result<bool, OutputStoreError> {
    if !(0.0..=1.0).contains(&score.quality_score) {
        return Err(OutputStoreError::Validation(
            "a nightly quality score must be between 0 and 1".to_owned(),
        ));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let inserted = sqlx::query(&format!(
        "INSERT INTO model_quality_scores
             (id, model_id, task_type, quality_score, signal_validity, focus_run_id,
              recorded_at, extra_metadata)
         SELECT ?, ?, ?, ?, 'partial', ?, ?, ?
         WHERE NOT EXISTS (SELECT 1 FROM model_quality_scores q
                           WHERE json_extract(q.extra_metadata, '$.output_id') = ?
                             AND json_extract(q.extra_metadata, '$.source') = '{NIGHTLY_SOURCE}')"
    ))
    .bind(&id)
    .bind(&score.model_id)
    .bind(&score.task_type)
    .bind(score.quality_score)
    .bind(&score.focus_run_id)
    .bind(&score.recorded_at)
    .bind(score.metadata_json())
    .bind(&score.output_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// Mark an output whose verdict was dropped, so it is never judged again. Not a
/// score: ids and numbers only, in its own table.
pub async fn insert_drop(
    conn: &mut SqliteConnection,
    output_id: &str,
    judge_model: &str,
    confidence: f64,
    recorded_at: &str,
) -> Result<(), OutputStoreError> {
    sqlx::query(
        "INSERT OR IGNORE INTO nightly_judge_drops
             (output_id, judge_model, confidence, recorded_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(output_id)
    .bind(judge_model)
    .bind(confidence)
    .bind(recorded_at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The nightly scores of one Persona grouped by who produced them: provider
/// (None for a local model), model and task type, with their count and mean.
/// The grouping key always includes the provider (task125 F4).
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreGroup {
    pub provider_id: Option<String>,
    pub model_id: String,
    pub task_type: String,
    pub count: u64,
    pub mean: f64,
}

pub async fn score_groups(
    conn: &mut SqliteConnection,
) -> Result<Vec<ScoreGroup>, OutputStoreError> {
    let rows = sqlx::query(&format!(
        "SELECT json_extract(extra_metadata, '$.provider_id') AS provider_id, model_id, task_type,
                COUNT(*) AS n, AVG(quality_score) AS mean
         FROM model_quality_scores
         WHERE json_extract(extra_metadata, '$.source') = '{NIGHTLY_SOURCE}'
         GROUP BY 1, 2, 3
         ORDER BY 2, 1, 3"
    ))
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let n: i64 = r.try_get("n")?;
        out.push(ScoreGroup {
            provider_id: r.try_get("provider_id")?,
            model_id: r.try_get("model_id")?,
            task_type: r.try_get("task_type")?,
            count: u64::try_from(n).unwrap_or(0),
            mean: r.try_get("mean")?,
        });
    }
    Ok(out)
}

/// Open one Persona's outputs.db for the pass.
pub async fn open(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<SqliteConnection, OutputStoreError> {
    open_outputs_db(user_id, persona_id, key_hex).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::output_store::{
        save_output, save_output_with_metadata, OutputCreationMetadata,
    };

    const KEY: &str = "0303030303030303030303030303030303030303030303030303030303030303";
    const USER: &str = "quality-user";
    const PERSONA: &str = "quality-persona";

    struct Root {
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved: Option<String>,
        _dir: tempfile::TempDir,
    }

    impl Drop for Root {
        fn drop(&mut self) {
            match &self.saved {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn root() -> Root {
        let lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", dir.path());
        Root {
            _lock: lock,
            saved,
            _dir: dir,
        }
    }

    async fn run(id: &str, status: &str) {
        crate::persistence::output_store::test_seed_focus_run(USER, PERSONA, KEY, id, "f")
            .await
            .unwrap();
        let mut c = open(USER, PERSONA, KEY).await.unwrap();
        sqlx::query("UPDATE focus_runs SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id)
            .execute(&mut c)
            .await
            .unwrap();
    }

    async fn output(id: &str, run_id: &str, producer: Option<(&str, Option<&str>)>) {
        match producer {
            Some((model, provider)) => {
                let meta = OutputCreationMetadata {
                    timing: None,
                    instruction_pieces: Vec::new(),
                    producing_model_id: Some(model.to_owned()),
                    producing_provider_id: provider.map(str::to_owned),
                    producing_task_type: Some("generate".to_owned()),
                };
                save_output_with_metadata(
                    USER,
                    PERSONA,
                    KEY,
                    run_id,
                    "draft",
                    "text of the draft",
                    "general",
                    Some(id),
                    None,
                    &meta,
                )
                .await
                .unwrap();
            }
            None => {
                save_output(
                    USER,
                    PERSONA,
                    KEY,
                    run_id,
                    "draft",
                    "text of the draft",
                    "general",
                    Some(id),
                    None,
                )
                .await
                .unwrap();
            }
        }
    }

    fn score(output_id: &str, run_id: &str, provider: Option<&str>, q: f64) -> NightlyScore {
        NightlyScore {
            output_id: output_id.to_owned(),
            focus_run_id: run_id.to_owned(),
            model_id: "shared-model".to_owned(),
            provider_id: provider.map(str::to_owned),
            task_type: "generate".to_owned(),
            quality_score: q,
            judge_model: "llama3.1:8b".to_owned(),
            confidence: 0.9,
            low_confidence: false,
            self_assessed: false,
            truncated: false,
            rubric_version: 1,
            recorded_at: "2026-12-20T03:00:00Z".to_owned(),
        }
    }

    const SINCE: &str = "2000-01-01T00:00:00Z";

    /// Only attributed outputs of complete, valid runs are selected, oldest
    /// first; an unattributed output is only counted.
    #[tokio::test]
    async fn the_selection_takes_only_attributed_outputs_of_complete_valid_runs() {
        let _r = root().await;
        run("run-ok", "complete").await;
        run("run-live", "running").await;
        run("run-bad", "complete").await;
        output("o-local", "run-ok", Some(("llama3.1:8b", None))).await;
        output(
            "o-hosted",
            "run-ok",
            Some(("shared-model", Some("provider-a"))),
        )
        .await;
        output("o-old", "run-ok", None).await;
        output("o-live", "run-live", Some(("llama3.1:8b", None))).await;
        output("o-invalid", "run-bad", Some(("llama3.1:8b", None))).await;
        output("o-deleted", "run-ok", Some(("llama3.1:8b", None))).await;
        output("o-archived", "run-ok", Some(("llama3.1:8b", None))).await;
        let mut c = open(USER, PERSONA, KEY).await.unwrap();
        sqlx::query("UPDATE focus_runs SET signal_validity = 'invalid' WHERE id = 'run-bad'")
            .execute(&mut c)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE outputs SET deleted_at = '2026-12-20T00:00:00Z' WHERE id = 'o-deleted'",
        )
        .execute(&mut c)
        .await
        .unwrap();
        sqlx::query("UPDATE outputs SET status = 'archived' WHERE id = 'o-archived'")
            .execute(&mut c)
            .await
            .unwrap();

        let got = list_unjudged_attributed_outputs(&mut c, SINCE, 20, &[])
            .await
            .unwrap();
        let ids: Vec<&str> = got.iter().map(|o| o.output_id.as_str()).collect();
        assert_eq!(ids, ["o-local", "o-hosted"]);
        assert_eq!(got[0].producing_provider_id, None);
        assert_eq!(got[1].producing_provider_id.as_deref(), Some("provider-a"));
        assert_eq!(count_unattributed(&mut c, SINCE).await.unwrap(), 1);
        // The cap and the lookback start hold.
        assert_eq!(
            list_unjudged_attributed_outputs(&mut c, SINCE, 1, &[])
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            list_unjudged_attributed_outputs(&mut c, "2999-01-01T00:00:00Z", 20, &[])
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// A judged output is not selected again, and a second score for it is
    /// refused by the write itself.
    #[tokio::test]
    async fn a_judged_output_is_neither_selected_nor_scored_again() {
        let _r = root().await;
        run("run-ok", "complete").await;
        output("o-1", "run-ok", Some(("llama3.1:8b", None))).await;
        let mut c = open(USER, PERSONA, KEY).await.unwrap();
        assert!(
            insert_nightly_score(&mut c, &score("o-1", "run-ok", None, 0.5))
                .await
                .unwrap()
        );
        assert!(list_unjudged_attributed_outputs(&mut c, SINCE, 20, &[])
            .await
            .unwrap()
            .is_empty());
        assert!(
            !insert_nightly_score(&mut c, &score("o-1", "run-ok", None, 0.75))
                .await
                .unwrap()
        );
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_quality_scores")
            .fetch_one(&mut c)
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert!(
            insert_nightly_score(&mut c, &score("o-2", "run-ok", None, 1.5))
                .await
                .is_err()
        );
    }

    /// The row holds ids and numbers, partial validity, and no text.
    #[tokio::test]
    async fn a_score_row_holds_no_content_and_is_partial() {
        let _r = root().await;
        run("run-ok", "complete").await;
        output("o-1", "run-ok", Some(("shared-model", Some("provider-a")))).await;
        let mut c = open(USER, PERSONA, KEY).await.unwrap();
        insert_nightly_score(&mut c, &score("o-1", "run-ok", Some("provider-a"), 0.25))
            .await
            .unwrap();
        let (validity, meta): (String, String) =
            sqlx::query_as("SELECT signal_validity, extra_metadata FROM model_quality_scores")
                .fetch_one(&mut c)
                .await
                .unwrap();
        assert_eq!(validity, "partial");
        assert!(!meta.contains("text of the draft"));
        let meta: serde_json::Value = serde_json::from_str(&meta).unwrap();
        let keys: Vec<&str> = meta
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "confidence",
                "judge_model",
                "low_confidence",
                "output_id",
                "provider_id",
                "rubric_version",
                "self_assessed",
                "source",
                "truncated"
            ]
        );
    }

    /// One model id at two providers, and the same id run locally, are three
    /// groups (task125 F4).
    #[tokio::test]
    async fn scores_are_grouped_by_provider_and_model() {
        let _r = root().await;
        run("run-ok", "complete").await;
        let mut c = open(USER, PERSONA, KEY).await.unwrap();
        for (o, p, q) in [
            ("o-1", Some("provider-a"), 1.0),
            ("o-2", Some("provider-a"), 0.5),
            ("o-3", Some("provider-b"), 0.0),
            ("o-4", None, 0.25),
        ] {
            insert_nightly_score(&mut c, &score(o, "run-ok", p, q))
                .await
                .unwrap();
        }
        let groups = score_groups(&mut c).await.unwrap();
        let summary: Vec<(Option<&str>, u64, f64)> = groups
            .iter()
            .map(|g| (g.provider_id.as_deref(), g.count, g.mean))
            .collect();
        assert_eq!(
            summary,
            [
                (None, 1, 0.25),
                (Some("provider-a"), 2, 0.75),
                (Some("provider-b"), 1, 0.0)
            ]
        );
    }

    /// A dropped verdict's marker takes its output out of the selection, is not
    /// a score, holds no text, and goes with its output.
    #[tokio::test]
    async fn a_dropped_output_is_never_selected_again_and_is_not_a_score() {
        let _r = root().await;
        run("run-ok", "complete").await;
        output("o-1", "run-ok", Some(("llama3.1:8b", None))).await;
        output("o-2", "run-ok", Some(("llama3.1:8b", None))).await;
        let mut c = open(USER, PERSONA, KEY).await.unwrap();
        for _ in 0..2 {
            insert_drop(&mut c, "o-1", "llama3.1:8b", 0.5, "2026-12-21T03:00:00Z")
                .await
                .unwrap();
        }
        let got = list_unjudged_attributed_outputs(&mut c, SINCE, 20, &[])
            .await
            .unwrap();
        let ids: Vec<&str> = got.iter().map(|o| o.output_id.as_str()).collect();
        assert_eq!(ids, ["o-2"]);
        assert!(score_groups(&mut c).await.unwrap().is_empty());
        let scores: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_quality_scores")
            .fetch_one(&mut c)
            .await
            .unwrap();
        assert_eq!(scores, 0);
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('nightly_judge_drops')")
                .fetch_all(&mut c)
                .await
                .unwrap();
        assert_eq!(
            columns,
            ["output_id", "judge_model", "confidence", "recorded_at"]
        );
        sqlx::query("DELETE FROM outputs WHERE id = 'o-1'")
            .execute(&mut c)
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nightly_judge_drops")
            .fetch_one(&mut c)
            .await
            .unwrap();
        assert_eq!(left, 0, "the marker goes with its output");
    }
}
