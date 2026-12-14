// src-tauri/src/providers/seeded_address.rs
//
// items.id=1035 (audit M-5): the service address this build seeds for each
// provider, which hosted_call::CallContext::build requires the live row to
// equal. The live address comes from the plaintext shared.db, where one hand
// edit would send the user's API key and every reviewed prompt elsewhere.
//
// No provider or address is written here (decisions.id=872 point 7: rows are
// data). The expected values are read from the shared migrations compiled into
// this binary, run into a private in-memory database, never from the user's
// shared.db. `base_url_template` is a release-only column (a signed catalog
// cannot change it, provider_catalog/format.rs), so a live row that differs was
// changed by hand. The result is kept for the life of the process.

use std::collections::HashMap;
use std::sync::OnceLock;

use sqlx::{Connection, SqliteConnection};

/// provider id -> seeded base_url_template.
static SEEDED: OnceLock<HashMap<String, String>> = OnceLock::new();

/// The address this build seeds for `provider_id`, exactly as seeded (the
/// placeholders stay), or None when the build seeds none. Err when the
/// embedded migrations could not be read: the caller refuses the call. A
/// failure is not cached, so a later call tries again.
pub(crate) fn seeded_service_address(provider_id: &str) -> Result<Option<&'static str>, String> {
    let map = match SEEDED.get() {
        Some(map) => map,
        None => {
            let loaded = load()?;
            SEEDED.get_or_init(|| loaded)
        }
    };
    Ok(map.get(provider_id).map(String::as_str))
}

/// Run the embedded shared migrations into memory and read the addresses.
/// On a thread with a runtime of its own, because the caller
/// (CallContext::build) is synchronous and may already be inside a runtime.
/// Runs once per process.
fn load() -> Result<HashMap<String, String>, String> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("runtime: {e}"))?
                    .block_on(read_from_migrations())
            })
            .join()
            .map_err(|_| "the reading thread panicked".to_owned())?
    })
}

async fn read_from_migrations() -> Result<HashMap<String, String>, String> {
    let mut conn = SqliteConnection::connect("sqlite::memory:")
        .await
        .map_err(|e| format!("open: {e}"))?;
    crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
        .await
        .map_err(|e| format!("migrate: {e}"))?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, base_url_template FROM providers WHERE base_url_template IS NOT NULL",
    )
    .fetch_all(&mut conn)
    .await
    .map_err(|e| format!("read: {e}"))?;
    if rows.is_empty() {
        return Err("the migrations seed no service address".to_owned());
    }
    Ok(rows.into_iter().collect())
}
