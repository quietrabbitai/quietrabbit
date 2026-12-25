//! Search of past chats in messages.db (items.id=1098). One database per
//! account and Persona, so a search cannot reach another Persona's chats.
//! Every query also names the Persona and takes listed (not archived) chats
//! only.

use sqlx::{Row, SqliteConnection};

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
/// with text that is not an app's failure notice.
pub(crate) const SEARCHABLE: &str = "c.persona_id = ? AND c.archived_at IS NULL \
     AND m.is_error = 0 AND m.content <> ''";

/// The columns of a hit, over `messages m JOIN chats c`.
pub(crate) const HIT_COLUMNS: &str = "m.id AS message_id, m.sender, m.content, \
     m.created_at AS message_created_at, c.id, c.persona_id, c.context_key, c.title, \
     c.archived_at, c.created_at, c.last_message_at";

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
