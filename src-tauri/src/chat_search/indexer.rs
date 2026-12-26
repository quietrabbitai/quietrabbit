//! The one background task that gives past messages their vectors
//! (items.id=1098). It is always last: it starts only after the app has been
//! quiet, and drops its request the moment anything else starts. It does not
//! take the inference slot, so nothing ever waits for it.
//!
//! A batch holds one Sweep lease and reads the key fresh, so a key rotation
//! waits for at most one batch. Lock and sign-out stop it within [`WATCH`].
//! Nothing here logs message text.

use std::collections::HashSet;
use std::future::Future;
use std::time::{Duration, Instant};

use sqlx::Connection;
use zeroize::Zeroizing;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::auth::writer_gate::{self, Kind, Phase, WriterLease};
use crate::chat_search::meaning;
use crate::conductor::concurrency::ConductorScheduler;
use crate::persistence::{chat_search_store as store, message_store, persona_store};
use crate::providers::curated_models::SEARCH_MODEL_TAG;
use crate::providers::ollama_client::{trusted_base_url, EmbedError, OllamaClient, PinCheck};

/// How long nothing else must have run before a batch starts.
pub const QUIET: Duration = Duration::from_secs(10);
/// How often the task looks, and how long it rests after finding nothing.
const TICK: Duration = Duration::from_secs(2);
const REST: Duration = Duration::from_secs(60);
/// How often a running request checks that it may go on.
const WATCH: Duration = Duration::from_millis(100);
/// Pieces sent in one request.
const PIECES_PER_CALL: usize = 8;
/// Messages looked up for one batch.
const MESSAGES_PER_BATCH: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// No account is unlocked.
    NoAccount,
    /// Something else is running, or ran less than [`QUIET`] ago.
    NotQuiet,
    /// The search model is not installed, or the local AI did not answer.
    NoModel,
    /// Messages given vectors.
    Indexed(usize),
    /// Every message of the account has vectors.
    UpToDate,
    /// Something started while a request ran, and it was dropped.
    Interrupted,
    /// A database could not be used.
    Failed,
}

/// What the indexer can see of the rest of the app.
pub struct World<'a> {
    pub pool: &'a sqlx::SqlitePool,
    pub keys: &'a KeyRegistry,
    pub scheduler: &'a ConductorScheduler,
    /// [`other_background_work`] in the app. A parameter because what it
    /// reads is process-wide.
    pub other_work: fn() -> bool,
}

/// The background work that goes first and takes no lease for its whole run.
pub fn other_background_work() -> bool {
    crate::conductor::web_search::approval::store().detection_running()
        // items.id=1099's call comes before this task too: add it here.
        || crate::conductor::nightly_quality::is_running()
        || crate::image_text::is_reading()
}

/// Whether anything that goes first is running for `user_id`.
fn busy(world: &World<'_>, user_id: &str) -> bool {
    let counts = writer_gate::counts(user_id);
    writer_gate::phase(user_id) != Phase::Open
        || counts.visible() > 0
        || counts.ingests > 0
        || crate::auth::epoch_guard::is_rotating_for(user_id)
        || world.scheduler.inference_slot_holder().is_some()
        || (world.other_work)()
}

/// The unlocked account and its key, read fresh.
async fn resident(keys: &KeyRegistry) -> Option<(String, Zeroizing<String>)> {
    keys.with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
}

/// Whether the batch of `user_id` may go on.
async fn may_go_on(world: &World<'_>, user_id: &str, lease: &WriterLease) -> bool {
    !busy(world, user_id)
        && !lease.stop_token().is_cancelled()
        && world.keys.user_id().await.as_deref() == Some(user_id)
}

/// `work`, dropped (and its request closed) as soon as it may not go on.
async fn watched<T>(
    world: &World<'_>,
    user_id: &str,
    lease: &WriterLease,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::pin!(work);
    let mut watch = tokio::time::interval(WATCH);
    loop {
        tokio::select! {
            biased;
            _ = watch.tick() => {
                if !may_go_on(world, user_id, lease).await {
                    return None;
                }
            }
            done = &mut work => return Some(done),
        }
    }
}

pub struct Indexer {
    client: OllamaClient,
    quiet: Duration,
    last_busy: Option<Instant>,
    /// Set when there was nothing to do: no look before this.
    rest_until: Option<Instant>,
    /// The last look found no model.
    absent: bool,
    /// While the model is not installed: the Personas whose files have been
    /// cleared since this account was unlocked. They are not opened again.
    cleared: HashSet<String>,
    /// Messages databases this indexer has tried to open.
    #[cfg(test)]
    opens: usize,
}

impl Indexer {
    pub fn new(client: OllamaClient, quiet: Duration) -> Self {
        Self {
            client,
            quiet,
            last_busy: None,
            rest_until: None,
            absent: false,
            cleared: HashSet::new(),
            #[cfg(test)]
            opens: 0,
        }
    }

    /// One look, and one batch if it may run.
    pub async fn step(&mut self, world: &World<'_>) -> Tick {
        let Some(user_id) = world.keys.user_id().await else {
            self.rest_until = None;
            self.cleared.clear();
            return Tick::NoAccount;
        };
        if busy(world, &user_id) {
            // New messages come with this work, so look again after it.
            self.last_busy = Some(Instant::now());
            self.rest_until = None;
            return Tick::NotQuiet;
        }
        if self.last_busy.is_some_and(|at| at.elapsed() < self.quiet) {
            return Tick::NotQuiet;
        }
        if self.rest_until.is_some_and(|until| Instant::now() < until) {
            return Tick::UpToDate;
        }
        let tick = self.batch(world, &user_id).await;
        if matches!(tick, Tick::UpToDate | Tick::NoModel | Tick::Failed) {
            self.rest_until = Some(Instant::now() + REST);
        }
        tick
    }

    async fn batch(&mut self, world: &World<'_>, user_id: &str) -> Tick {
        let Ok(lease) = writer_gate::acquire(user_id, Kind::Sweep) else {
            return Tick::NotQuiet;
        };
        let Some((resident_user, key)) = resident(world.keys).await else {
            return Tick::NoAccount;
        };
        if resident_user != user_id {
            return Tick::NoAccount;
        }
        let Some(base) = trusted_base_url() else {
            self.absent = true;
            return Tick::NoModel;
        };
        let installed = self
            .client
            .check_pinned_digest(&base, SEARCH_MODEL_TAG)
            .await;
        let remove_all = installed == PinCheck::NotInstalled;
        if installed != PinCheck::Matches && !remove_all {
            self.absent = true;
            return Tick::NoModel;
        }
        if remove_all {
            self.absent = true;
        } else {
            // Vectors can be made again, so a removal clears again.
            self.cleared.clear();
            if std::mem::take(&mut self.absent) {
                // The task slept and did not watch for other work: the quiet
                // period starts now.
                self.last_busy = Some(Instant::now());
                return Tick::NotQuiet;
            }
        }
        let Ok(personas) = persona_store::list_persona_ids_for_user(world.pool, user_id).await
        else {
            return Tick::Failed;
        };

        let mark = meaning::mark();
        for persona_id in personas {
            if !may_go_on(world, user_id, &lease).await {
                return Tick::Interrupted;
            }
            if remove_all && self.cleared.contains(&persona_id) {
                continue;
            }
            // Never creates a database: a Persona without one has no chats.
            if !has_messages_db(user_id, &persona_id) {
                continue;
            }
            #[cfg(test)]
            {
                self.opens += 1;
            }
            let Ok(mut conn) = message_store::open_messages_db(user_id, &persona_id, &key).await
            else {
                log::warn!("chat_search: a messages database could not be opened");
                continue;
            };
            if remove_all {
                // The model was removed: so are the vectors it made. One
                // that fails stays off the list and is tried again.
                let done = store::clear_vectors(&mut conn).await;
                let _ = conn.close().await;
                if done.is_ok() {
                    self.cleared.insert(persona_id);
                }
                continue;
            }
            let found = match store::drop_other_marks(&mut conn, &mark).await {
                Ok(()) => store::pending(&mut conn, &persona_id, &mark, MESSAGES_PER_BATCH).await,
                Err(e) => Err(e),
            };
            let _ = conn.close().await;
            let Ok(found) = found else {
                return Tick::Failed;
            };
            if found.is_empty() {
                continue;
            }
            return self
                .index(world, user_id, &persona_id, &key, &lease, &mark, found)
                .await;
        }
        if remove_all {
            Tick::NoModel
        } else {
            Tick::UpToDate
        }
    }

    /// Embeds messages until one request's worth of pieces is done, saving
    /// each message as it is finished.
    #[allow(clippy::too_many_arguments)]
    async fn index(
        &mut self,
        world: &World<'_>,
        user_id: &str,
        persona_id: &str,
        key: &str,
        lease: &WriterLease,
        mark: &str,
        found: Vec<(String, String)>,
    ) -> Tick {
        let mut sent = 0;
        let mut indexed = 0;
        for (message_id, content) in found {
            if sent >= PIECES_PER_CALL {
                break;
            }
            let prompts: Vec<String> = meaning::pieces(&content)
                .iter()
                .map(|p| meaning::document_prompt(p))
                .collect();
            sent += prompts.len();
            let mut vectors = Vec::with_capacity(prompts.len());
            for call in prompts.chunks(PIECES_PER_CALL) {
                match watched(world, user_id, lease, self.embed_each(call)).await {
                    None => return Tick::Interrupted,
                    Some(Ok(made)) => vectors.extend(made),
                    Some(Err(EmbedError::NotInstalled | EmbedError::Unavailable)) => {
                        return Tick::NoModel;
                    }
                    Some(Err(EmbedError::Refused)) => return Tick::Failed,
                }
            }
            if !may_go_on(world, user_id, lease).await {
                return Tick::Interrupted;
            }
            let Ok(mut conn) = message_store::open_messages_db(user_id, persona_id, key).await
            else {
                return Tick::Failed;
            };
            let saved = store::save_vectors(&mut conn, &message_id, &content, mark, &vectors).await;
            let _ = conn.close().await;
            if saved.is_err() {
                return Tick::Failed;
            }
            indexed += 1;
        }
        Tick::Indexed(indexed)
    }

    /// The pieces in one request. If the model refuses it, one at a time, so
    /// the piece it will not take is marked (an empty vector) and not asked
    /// for again.
    async fn embed_each(&self, prompts: &[String]) -> Result<Vec<Vec<u8>>, EmbedError> {
        match self.client.embed(SEARCH_MODEL_TAG, prompts).await {
            Ok(made) => Ok(made.iter().map(|v| meaning::to_blob(v)).collect()),
            Err(EmbedError::Refused) => {
                let mut out = Vec::with_capacity(prompts.len());
                for one in prompts.chunks(1) {
                    match self.client.embed(SEARCH_MODEL_TAG, one).await {
                        Ok(made) => out.extend(made.iter().map(|v| meaning::to_blob(v))),
                        Err(EmbedError::Refused) => out.push(Vec::new()),
                        Err(e) => return Err(e),
                    }
                }
                Ok(out)
            }
            Err(e) => Err(e),
        }
    }
}

/// Whether the Persona has a messages database yet.
pub fn has_messages_db(user_id: &str, persona_id: &str) -> bool {
    crate::persistence::path_segment::persona_dir(user_id, persona_id)
        .is_ok_and(|dir| dir.join("messages.db").is_file())
}

/// Removes the vectors of every Persona of the account.
pub async fn remove_all_vectors(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key: &str,
) -> Result<(), ()> {
    let personas = persona_store::list_persona_ids_for_user(pool, user_id)
        .await
        .map_err(|_| ())?;
    let mut result = Ok(());
    for persona_id in personas {
        if !has_messages_db(user_id, &persona_id) {
            continue;
        }
        match message_store::open_messages_db(user_id, &persona_id, key).await {
            Ok(mut conn) => {
                if store::clear_vectors(&mut conn).await.is_err() {
                    result = Err(());
                }
                let _ = conn.close().await;
            }
            Err(_) => result = Err(()),
        }
    }
    result
}

/// How long the task sleeps after a look.
fn pause_after(tick: Tick) -> Duration {
    match tick {
        // Straight on while there is work: a batch is small.
        Tick::Indexed(_) => WATCH,
        // Most computers: no model. One look a minute notices a download.
        Tick::NoModel => REST,
        _ => TICK,
    }
}

/// The task main.rs supervises.
pub async fn run(app: tauri::AppHandle) {
    use tauri::Manager;
    let mut indexer = Indexer::new(OllamaClient::new(), QUIET);
    loop {
        let pool = app.state::<sqlx::SqlitePool>();
        let keys = app.state::<KeyRegistry>();
        let scheduler = app.state::<std::sync::Arc<ConductorScheduler>>();
        let world = World {
            pool: &pool,
            keys: &keys,
            scheduler: &scheduler,
            other_work: other_background_work,
        };
        // Straight on while there is work: a batch is small.
        let tick = indexer.step(&world).await;
        tokio::time::sleep(pause_after(tick)).await;
    }
}

#[cfg(test)]
#[path = "indexer_tests.rs"]
mod tests;
