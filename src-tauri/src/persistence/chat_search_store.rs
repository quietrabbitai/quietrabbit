//! Search of past chats in messages.db (items.id=1098). One database per
//! account and Persona, so a search cannot reach another Persona's chats.
//! Every query also names the Persona and takes listed (not archived) chats
//! only.

use std::collections::HashMap;

use sqlx::{Connection, Row, SqliteConnection};

use crate::persistence::chat_store::ChatRecord;
use crate::persistence::message_store::{self, MessageStoreError};

/// One message found, with the chat it is in.
#[derive(Debug, Clone)]
pub struct FoundMessage {
    pub chat: ChatRecord,
    pub message_id: String,
    pub sender: String,
    pub content: String,
    pub created_at: String,
}

/// What a word search found. `every_word` is false when no message held every
/// word and these hold some of them.
#[derive(Debug, Clone, Default)]
pub struct WordHits {
    pub hits: Vec<FoundMessage>,
    pub every_word: bool,
}

/// The messages search reads: in a listed chat of the Persona (bound first),
/// with text that is not an app's failure notice or a draft check (items.id=908).
pub(crate) const SEARCHABLE: &str = "c.persona_id = ? AND c.archived_at IS NULL \
     AND m.is_error = 0 AND m.content <> '' AND m.kind = 'text'";

/// The columns of a hit, over `messages m JOIN chats c`.
pub(crate) const HIT_COLUMNS: &str = "m.id AS message_id, m.sender, m.content, \
     m.created_at AS message_created_at, c.id, c.persona_id, c.context_key, c.title, \
     c.archived_at, c.created_at, c.last_message_at, c.focus_id";

pub(crate) fn row_to_found(r: &sqlx::sqlite::SqliteRow) -> Result<FoundMessage, sqlx::Error> {
    Ok(FoundMessage {
        chat: ChatRecord {
            id: r.try_get("id")?,
            persona_id: r.try_get("persona_id")?,
            context_key: r.try_get("context_key")?,
            title: r.try_get("title")?,
            archived_at: r.try_get("archived_at")?,
            created_at: r.try_get("created_at")?,
            last_message_at: r.try_get("last_message_at")?,
            focus_id: r.try_get("focus_id")?,
        },
        message_id: r.try_get("message_id")?,
        sender: r.try_get("sender")?,
        content: r.try_get("content")?,
        created_at: r.try_get("message_created_at")?,
    })
}

async fn run_match(
    conn: &mut SqliteConnection,
    persona_id: &str,
    fts_query: &str,
    limit: u32,
) -> Result<Vec<FoundMessage>, sqlx::Error> {
    let sql = format!(
        "SELECT {HIT_COLUMNS}
         FROM messages_fts
         JOIN messages m ON m.rowid = messages_fts.rowid
         JOIN chats c ON c.context_key = m.context_key
         WHERE messages_fts MATCH ? AND {SEARCHABLE}
         ORDER BY messages_fts.rank, m.created_at DESC
         LIMIT ?"
    );
    sqlx::query(&sql)
        .bind(fts_query)
        .bind(persona_id)
        .bind(limit)
        .fetch_all(conn)
        .await?
        .iter()
        .map(row_to_found)
        .collect()
}

/// Word search: every word, else any word.
pub async fn search_words(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    terms: &[String],
    limit: u32,
) -> Result<WordHits, MessageStoreError> {
    use crate::chat_search::words;
    let Some(all) = words::every_word(terms) else {
        return Ok(WordHits::default());
    };
    let mut conn = message_store::open_messages_db(user_id, persona_id, key_hex).await?;
    let hits = run_match(&mut conn, persona_id, &all, limit).await?;
    if !hits.is_empty() {
        return Ok(WordHits {
            hits,
            every_word: true,
        });
    }
    let hits = match words::any_word(terms) {
        Some(any) => run_match(&mut conn, persona_id, &any, limit).await?,
        None => Vec::new(),
    };
    Ok(WordHits {
        hits,
        every_word: false,
    })
}

/// The newest searchable messages without vectors of `mark`: id and text.
pub async fn pending(
    conn: &mut SqliteConnection,
    persona_id: &str,
    mark: &str,
    limit: u32,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let sql = format!(
        "SELECT m.id, m.content
         FROM messages m JOIN chats c ON c.context_key = m.context_key
         WHERE {SEARCHABLE}
           AND NOT EXISTS (SELECT 1 FROM message_vectors v
                           WHERE v.message_id = m.id AND v.mark = ?)
         ORDER BY m.created_at DESC, m.rowid DESC
         LIMIT ?"
    );
    sqlx::query_as(&sql)
        .bind(persona_id)
        .bind(mark)
        .bind(limit)
        .fetch_all(conn)
        .await
}

/// Stores a message's vectors, all of them or none, and none if the message
/// is gone or its text is no longer what was read.
pub async fn save_vectors(
    conn: &mut SqliteConnection,
    message_id: &str,
    content: &str,
    mark: &str,
    vectors: &[Vec<u8>],
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    sqlx::query("DELETE FROM message_vectors WHERE message_id = ?")
        .bind(message_id)
        .execute(&mut *tx)
        .await?;
    for (piece, vector) in vectors.iter().enumerate() {
        sqlx::query(
            "INSERT INTO message_vectors (message_id, piece, mark, dims, vector)
             SELECT ?, ?, ?, ?, ?
             WHERE EXISTS (SELECT 1 FROM messages WHERE id = ? AND content = ?)",
        )
        .bind(message_id)
        .bind(i64::try_from(piece).unwrap_or(i64::MAX))
        .bind(mark)
        .bind(i64::try_from(vector.len() / 4).unwrap_or(0))
        .bind(vector)
        .bind(message_id)
        .bind(content)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// Removes the vectors another model or piece rule made.
pub async fn drop_other_marks(conn: &mut SqliteConnection, mark: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM message_vectors WHERE mark <> ?")
        .bind(mark)
        .execute(conn)
        .await?;
    Ok(())
}

/// Removes every vector (the model was removed).
pub async fn clear_vectors(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM message_vectors")
        .execute(conn)
        .await?;
    Ok(())
}

/// A message and how alike its closest piece is to the query.
#[derive(Debug, Clone)]
pub struct Alike {
    pub found: FoundMessage,
    /// Which piece was closest.
    pub piece: usize,
}

/// The `limit` messages closest to `query` (a vector at length 1), closest
/// first. There is no cut-off: the measurement found none that separates a
/// right answer from a wrong one.
pub async fn search_meaning(
    conn: &mut SqliteConnection,
    persona_id: &str,
    mark: &str,
    query: &[f32],
    limit: usize,
) -> Result<Vec<Alike>, sqlx::Error> {
    let sql = format!(
        "SELECT v.message_id, v.piece, v.vector
         FROM message_vectors v
         JOIN messages m ON m.id = v.message_id
         JOIN chats c ON c.context_key = m.context_key
         WHERE {SEARCHABLE} AND v.mark = ?"
    );
    let rows: Vec<(String, i64, Vec<u8>)> = sqlx::query_as(&sql)
        .bind(persona_id)
        .bind(mark)
        .fetch_all(&mut *conn)
        .await?;
    let mut best: HashMap<String, (f32, usize)> = HashMap::new();
    for (message_id, piece, vector) in rows {
        let Some(likeness) = crate::chat_search::meaning::likeness(&vector, query) else {
            continue;
        };
        let at = best.entry(message_id).or_insert((f32::MIN, 0));
        if likeness > at.0 {
            *at = (likeness, usize::try_from(piece).unwrap_or(0));
        }
    }
    let mut ranked: Vec<(String, (f32, usize))> = best.into_iter().collect();
    ranked.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(limit);

    let one = format!(
        "SELECT {HIT_COLUMNS}
         FROM messages m JOIN chats c ON c.context_key = m.context_key
         WHERE m.id = ? AND {SEARCHABLE}"
    );
    let mut out = Vec::with_capacity(ranked.len());
    for (message_id, (_, piece)) in ranked {
        let row = sqlx::query(&one)
            .bind(&message_id)
            .bind(persona_id)
            .fetch_optional(&mut *conn)
            .await?;
        if let Some(row) = row {
            out.push(Alike {
                found: row_to_found(&row)?,
                piece,
            });
        }
    }
    Ok(out)
}

/// (messages with vectors of `mark`, messages that should have them).
pub async fn progress(
    conn: &mut SqliteConnection,
    persona_id: &str,
    mark: &str,
) -> Result<(u32, u32), sqlx::Error> {
    let sql = format!(
        "SELECT COUNT(CASE WHEN EXISTS (SELECT 1 FROM message_vectors v
                                       WHERE v.message_id = m.id AND v.mark = ?)
                           THEN 1 END),
                COUNT(*)
         FROM messages m JOIN chats c ON c.context_key = m.context_key
         WHERE {SEARCHABLE}"
    );
    sqlx::query_as(&sql)
        .bind(mark)
        .bind(persona_id)
        .fetch_one(conn)
        .await
}

#[cfg(test)]
mod tests {
    /// messages_fts is keyed on the implicit rowid of messages, which VACUUM
    /// may renumber (messages_009.sql). VACUUM INTO writes a copy and leaves
    /// the source as it is.
    #[test]
    fn nothing_vacuums_a_database_in_place() {
        let re = regex::Regex::new(r#"(?i)"\s*VACUUM\b(\s+INTO\b)?"#).unwrap();
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src];
        let mut read = 0;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    if path.ends_with("persistence/chat_search_store.rs") {
                        continue;
                    }
                    read += 1;
                    let text = std::fs::read_to_string(&path).unwrap();
                    for found in re.captures_iter(&text) {
                        assert!(found.get(1).is_some(), "VACUUM in {path:?}");
                    }
                }
            }
        }
        assert!(read > 100, "the scan read only {read} files");
    }
}
