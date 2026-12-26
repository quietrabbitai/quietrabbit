//! The one place an imported image's text is read (items.id=1090).
//!
//! An import only marks the row `text_state = image_pending` and calls
//! [`work_arrived`]. This background task reads the marked rows once the image
//! reader is installed and nothing else runs, one image at a time, so an image
//! is never read by two callers. A finished read (with or without text) clears
//! the mark, and the image is not read again.
//!
//! It works like the search indexer (chat_search/indexer.rs): each image holds
//! one Sweep lease and reads the key fresh, and a reply, a run, a lock, a
//! sign-out or a key change drops the request. A dropped or unanswered read
//! leaves the mark. Each account's databases are asked once after it unlocks,
//! and again only when [`work_arrived`] says so.
//!
//! Nothing here logs file names or text.

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tauri::Emitter;
use zeroize::Zeroizing;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::auth::writer_gate::{self, Kind, Phase, WriterLease};
use crate::commands::ingest::{ocr_image_text, IngestedDocumentContentReadyPayload};
use crate::conductor::concurrency::ConductorScheduler;
use crate::conductor::failure::ConductorError;
use crate::persistence::{ingest_blob, output_store, persona_store};
use crate::providers::curated_models::OCR_MODEL_TAG;
use crate::providers::ollama_client::{trusted_base_url, OllamaClient, PinCheck};
use crate::write_failure::{self, Lost};

/// How long nothing else must have run before an image is read.
pub const QUIET: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_secs(2);
/// How long the task rests when the image reader is not there.
const REST: Duration = Duration::from_secs(60);
/// How often a running read checks that it may go on.
const WATCH: Duration = Duration::from_millis(100);
/// Reads that may fail for one image, over several sign-ins, before it is
/// given up.
const MAX_TRIES: i64 = 3;

/// Bumped when there may be something new to read.
static WORK: AtomicU64 = AtomicU64::new(0);
static READING: AtomicBool = AtomicBool::new(false);

/// An image was imported, or the image reader was installed.
pub fn work_arrived() {
    WORK.fetch_add(1, Ordering::SeqCst);
}

/// Whether an image is being read now (the search indexer waits for it).
pub fn is_reading() -> bool {
    READING.load(Ordering::SeqCst)
}

struct Reading;

impl Reading {
    fn start() -> Self {
        READING.store(true, Ordering::SeqCst);
        Reading
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        READING.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    NoAccount,
    NotQuiet,
    /// The image reader is not installed, or the local AI did not answer.
    NoModel,
    /// One image was read and saved, or given up.
    Read,
    UpToDate,
    /// The read was dropped, or did not succeed; the image stays marked.
    Interrupted,
    Failed,
}

/// What the reader can see of the rest of the app.
pub struct World<'a> {
    pub pool: &'a sqlx::SqlitePool,
    pub keys: &'a KeyRegistry,
    pub scheduler: &'a ConductorScheduler,
    /// [`other_background_work`] in the app.
    pub other_work: fn() -> bool,
}

/// The background work that goes first and takes no lease for its whole run.
pub fn other_background_work() -> bool {
    crate::conductor::web_search::approval::store().detection_running()
        || crate::conductor::nightly_quality::is_running()
}

fn busy(world: &World<'_>, user_id: &str) -> bool {
    let counts = writer_gate::counts(user_id);
    writer_gate::phase(user_id) != Phase::Open
        || counts.visible() > 0
        || counts.ingests > 0
        || crate::auth::epoch_guard::is_rotating_for(user_id)
        || world.scheduler.inference_slot_holder().is_some()
        || (world.other_work)()
}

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

/// The unlocked account and its keys, read fresh.
struct Account {
    user_id: String,
    data_key: Zeroizing<[u8; crate::auth::kdf::MASTER_KEY_LEN]>,
    key_hex: Zeroizing<String>,
}

/// One image to read.
struct Job<'a> {
    account: &'a Account,
    persona_id: &'a str,
    image: output_store::PendingImage,
}

pub struct Reader {
    client: OllamaClient,
    quiet: Duration,
    account: Option<String>,
    last_busy: Option<Instant>,
    rest_until: Option<Instant>,
    /// The value of [`WORK`] this state belongs to.
    seen: u64,
    up_to_date: bool,
    /// Images that did not succeed, and Personas whose database could not be
    /// read (a damaged file gets a full check on every open): left alone until
    /// the next unlock.
    skip: HashSet<String>,
    /// Outputs databases this reader has asked.
    #[cfg(test)]
    pub(crate) asked: usize,
}

impl Reader {
    pub fn new(client: OllamaClient, quiet: Duration) -> Self {
        Self {
            client,
            quiet,
            account: None,
            last_busy: None,
            rest_until: None,
            seen: 0,
            up_to_date: false,
            skip: HashSet::new(),
            #[cfg(test)]
            asked: 0,
        }
    }

    /// One look, and one image if it may be read.
    pub async fn step<R: tauri::Runtime>(
        &mut self,
        world: &World<'_>,
        app: &impl Emitter<R>,
    ) -> Tick {
        let user = world.keys.user_id().await;
        if user != self.account {
            self.account = user.clone();
            self.up_to_date = false;
            self.rest_until = None;
            self.skip.clear();
        }
        let Some(user_id) = user else {
            return Tick::NoAccount;
        };
        let work = WORK.load(Ordering::SeqCst);
        if work != self.seen {
            self.seen = work;
            self.up_to_date = false;
            self.rest_until = None;
        }
        if self.up_to_date {
            return Tick::UpToDate;
        }
        if busy(world, &user_id) {
            self.last_busy = Some(Instant::now());
            return Tick::NotQuiet;
        }
        if self.last_busy.is_some_and(|at| at.elapsed() < self.quiet) {
            return Tick::NotQuiet;
        }
        if self.rest_until.is_some_and(|until| Instant::now() < until) {
            return Tick::NoModel;
        }
        let tick = self.look(world, app, &user_id).await;
        match tick {
            Tick::NoModel | Tick::Failed => self.rest_until = Some(Instant::now() + REST),
            Tick::UpToDate => self.up_to_date = true,
            _ => {}
        }
        tick
    }

    async fn look<R: tauri::Runtime>(
        &mut self,
        world: &World<'_>,
        app: &impl Emitter<R>,
        user_id: &str,
    ) -> Tick {
        let Ok(lease) = writer_gate::acquire(user_id, Kind::Sweep) else {
            return Tick::NotQuiet;
        };
        if !self.installed().await {
            return Tick::NoModel;
        }
        let Some(account) = world
            .keys
            .with_key(|k| Account {
                user_id: k.user_id.clone(),
                data_key: Zeroizing::new(k.data_key),
                key_hex: key_hex(&k.data_key),
            })
            .await
            .filter(|a| a.user_id == user_id)
        else {
            return Tick::NoAccount;
        };
        let Ok(personas) = persona_store::list_persona_ids_for_user(world.pool, user_id).await
        else {
            return Tick::Failed;
        };

        for persona_id in personas {
            if !may_go_on(world, user_id, &lease).await {
                return Tick::Interrupted;
            }
            // Never creates a database: a Persona without one has no imports.
            if self.skip.contains(&persona_id) || !has_outputs_db(user_id, &persona_id) {
                continue;
            }
            #[cfg(test)]
            {
                self.asked += 1;
            }
            let pending =
                output_store::pending_images(user_id, &persona_id, &account.key_hex).await;
            let Ok(pending) = pending else {
                log::warn!("image_text: an outputs database could not be read");
                self.skip.insert(persona_id);
                continue;
            };
            if let Some(image) = pending.into_iter().find(|p| !self.skip.contains(&p.id)) {
                let job = Job {
                    account: &account,
                    persona_id: &persona_id,
                    image,
                };
                return self.read(world, app, &lease, job).await;
            }
        }
        Tick::UpToDate
    }

    async fn installed(&self) -> bool {
        match trusted_base_url() {
            Some(base) => {
                self.client.check_pinned_digest(&base, OCR_MODEL_TAG).await == PinCheck::Matches
            }
            None => false,
        }
    }

    async fn read<R: tauri::Runtime>(
        &mut self,
        world: &World<'_>,
        app: &impl Emitter<R>,
        lease: &WriterLease,
        job: Job<'_>,
    ) -> Tick {
        let user_id = job.account.user_id.as_str();
        let bytes = ingest_blob::read_encrypted_blob(
            Path::new(&job.image.storage_path),
            &job.account.data_key,
            user_id,
            job.persona_id,
            &job.image.id,
            job.image.storage_version,
        )
        .await;
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(ingest_blob::IngestBlobError::KeyEpoch(_)) => return Tick::Interrupted,
            Err(e) => {
                log::warn!("image_text: an image file could not be read: {e}");
                return self.failed_read(app, &job, false).await;
            }
        };
        let answer = {
            let _reading = Reading::start();
            watched(world, user_id, lease, ocr_image_text(&self.client, &bytes)).await
        };
        let text = match answer {
            None => return Tick::Interrupted,
            Some(Ok(text)) => text,
            // The reader was stopped or removed: not the image's fault.
            Some(Err(
                ConductorError::OllamaUnavailable { .. }
                | ConductorError::OllamaModelMissing { .. },
            )) => return Tick::NoModel,
            Some(Err(e)) => {
                log::warn!("image_text: the image reader failed on an image: {e}");
                // A refusal (400: a file it cannot decode) will not change.
                let refused = matches!(e, ConductorError::OllamaInvalidRequest { .. });
                // Unless the model itself is what changed meanwhile.
                if !self.installed().await {
                    return Tick::NoModel;
                }
                return self.failed_read(app, &job, refused).await;
            }
        };
        if !may_go_on(world, user_id, lease).await {
            return Tick::Interrupted;
        }
        let saved = write_failure::retry_transient(|| {
            output_store::backfill_ingested_content(
                user_id,
                job.persona_id,
                &job.account.key_hex,
                &job.image.id,
                text.as_deref(),
            )
        })
        .await;
        if let Err(e) = saved {
            write_failure::report(
                Some(app),
                Lost::OcrText,
                &format!(
                    "image_text: the text of {} was not saved: {e}",
                    job.image.id
                ),
            );
            self.skip.insert(job.image.id);
            return Tick::Interrupted;
        }
        let payload = IngestedDocumentContentReadyPayload {
            output_id: job.image.id,
        };
        if let Err(e) = app.emit("ingested-document-content-ready", &payload) {
            log::warn!("image_text: emit ingested-document-content-ready failed: {e}");
        }
        Tick::Read
    }

    /// Counts a failed read, and gives the image up at once (`final_`) or
    /// after [`MAX_TRIES`].
    async fn failed_read<R: tauri::Runtime>(
        &mut self,
        app: &impl Emitter<R>,
        job: &Job<'_>,
        final_: bool,
    ) -> Tick {
        self.skip.insert(job.image.id.clone());
        let give_up = final_ || job.image.tries + 1 >= MAX_TRIES;
        let marked = output_store::note_failed_image_read(
            &job.account.user_id,
            job.persona_id,
            &job.account.key_hex,
            &job.image.id,
            give_up,
        )
        .await;
        if marked.is_err() {
            return Tick::Failed;
        }
        if !give_up {
            return Tick::Interrupted;
        }
        write_failure::notice(app, Lost::ImageText);
        Tick::Read
    }
}

/// Whether the Persona has an outputs database yet.
pub fn has_outputs_db(user_id: &str, persona_id: &str) -> bool {
    crate::persistence::path_segment::persona_dir(user_id, persona_id)
        .is_ok_and(|dir| dir.join("outputs.db").is_file())
}

/// The task main.rs supervises.
pub async fn run(app: tauri::AppHandle) {
    use tauri::Manager;
    let mut reader = Reader::new(OllamaClient::new(), QUIET);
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
        let tick = reader.step(&world, &app).await;
        tokio::time::sleep(if tick == Tick::Read { WATCH } else { TICK }).await;
    }
}

#[cfg(test)]
#[path = "image_text_tests.rs"]
mod tests;
