// src-tauri/src/commands/ingest.rs
//
// items.id=383 (decisions.id=486): storage model for user-uploaded/ingested
// documents. Ingested documents live in the same outputs table as
// QR-generated content (source='external_ingested'), backed by a real
// encrypted file on disk (persistence/ingest_blob.rs) rather than the
// outputs.content TEXT column, attached to a lightweight ingest-only
// focus_run (output_store::create_ingest_focus_run) to satisfy
// outputs.focus_run_id's NOT NULL FK.
//
// NOT `ingest_document`: decisions.id=491 (D6-449) and
// HANDOFF_IPC_SURFACE.md's ingestion design section already reserve that
// name for a future command with an `intent` (extract | import_draft)
// parameter -- both intents need machinery this item explicitly excludes
// (extract needs decisions.id=488's LLM extraction/ingest_staging pipeline;
// import_draft needs Focus-run-continuation semantics). Building a partial
// `ingest_document` now would let other code (or a future session) assume
// the full documented contract works before it does -- the exact
// naming-collision failure mode items.id=383's own text calls out for
// decisions.id=486 vs decisions.id=623's unrelated `source` column. This
// module's commands are named for exactly what they do instead, leaving
// `ingest_document` free for a later item to implement to its full contract
// (possibly by composing store_ingested_document underneath it).
//
// TEXT MIRRORING vs EXTRACTION: content is mirrored into the outputs.
// content column (for FTS5 search) two ways. A small allowlist of trivially
// UTF-8-decodable formats (.txt/.md/.markdown/.html/.htm) is mirrored
// verbatim -- see is_text_mirror_extension(). PDF and .docx (items.id=386)
// go through real parsing instead -- see extract_mirror() -- via
// pdf-extract and docx-rust (both pure Rust, Cargo.toml). Either path can
// fail (corrupt file, encrypted/password-protected, a scanned/image-only
// PDF with no text layer, or a panic, abort or runaway allocation inside the
// parsing crate on malformed input -- both crates parse untrusted input and
// pdf-extract's own tracker documents open panic reports on exactly that, see
// doc_parse.rs) and always degrades to content: None for that file, never a
// failed upload. On Linux the parsing runs in a child process under a memory
// cap and a wall-clock kill (items.id=837, decisions.id=927), so a hostile file
// can only cost the child; a failure tells the user (Lost::ExtractedText).
// Every other format (images, anything not in either path)
// is still stored losslessly via ingest_blob regardless of whether its
// content could be mirrored/extracted -- decisions.id=486's own rationale
// for retaining the document at all ("the document is the audit trail...
// users may also need to retrieve the original") applies independently of
// whether QR can read its text.
//
// user_id/persona_id via IPC: same Release-1-no-auth-layer-yet convention
// commands/library.rs's own module header documents. key_hex/master_key are
// derived server-side from KeyRegistry, never passed per-call from the
// frontend.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde::Serialize;
use specta::Type;
use tauri::{Manager, State};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::conductor::failure::ConductorError;
use crate::doc_parse::{self, DocumentKind};
use crate::persistence::ingest_blob;
use crate::persistence::ingested_document_store::{
    persist_ingested_document, INGESTED_DOCUMENT_OUTPUT_TYPE,
};
use crate::persistence::output_store;
use crate::providers::ollama_client::{trusted_base_url, OllamaClient, PinCheck};
use crate::providers::types::{GenerateOptions, GenerateRequest};

/// Largest document, in bytes, that ingest accepts (items.id=664): applies to a
/// picked file and to pasted content alike. 100 MiB; Chat-PM's choice, change
/// it here only (the user-facing strings below say "100 MB"). Peak memory at
/// the cap is about 3x this for a text file (the shared bytes, plus the
/// ciphertext and assembled file bytes of ingest_blob's seal step). What the
/// PDF/DOCX parsers expand it to is not counted here: on Linux, Windows and
/// macOS that happens in a child process under a memory cap (doc_parse.rs,
/// items.id=837 and 838).
const MAX_INGEST_BYTES: u64 = 100 * 1024 * 1024;

/// How long the command waits for PDF/DOCX text extraction before it stores the
/// document without a text mirror (items.id=664). Under writer_gate's
/// COMMAND_DRAIN_CEILING (30 s) because the ingest lease is held across the
/// wait. On Linux, Windows and macOS this is the child's wall clock
/// (items.id=837, 838): at the limit the child (its process group, or its job
/// on Windows) is killed and reaped, so a hung parser holds neither a thread nor
/// memory afterwards. Any other target only stops the WAIT and leaves the
/// blocking thread running.
const EXTRACTION_TIMEOUT: Duration = Duration::from_secs(20);
const _: () = assert!(
    EXTRACTION_TIMEOUT.as_secs() < crate::auth::writer_gate::COMMAND_DRAIN_CEILING.as_secs(),
    "the ingest lease is held across the extraction wait"
);

// User-facing text: LibraryPane renders the command's error string verbatim, so
// none of these carries a path, an id or an OS error (those go to the log).
const ERR_NOT_REGULAR_FILE: &str = "This isn't a regular file, so it can't be imported.";
const ERR_FILE_TOO_LARGE: &str = "This file is larger than the 100 MB import limit.";
const ERR_PASTE_TOO_LARGE: &str = "The pasted text is larger than the 100 MB import limit.";
const ERR_FILE_UNREADABLE: &str = "That file could not be read.";

fn read_failed(e: std::io::Error) -> String {
    log::warn!("store_ingested_document: reading the file failed: {e}");
    ERR_FILE_UNREADABLE.to_owned()
}

/// Rejects anything that is not a regular file or is over `cap`. Run on the
/// path's metadata first (cheap, and a stat never blocks on a FIFO) and again
/// on the opened handle's, so a path swapped for a FIFO or a larger file in
/// between is still caught.
fn check_regular_and_size(meta: &std::fs::Metadata, cap: u64) -> Result<(), String> {
    if !meta.is_file() {
        return Err(ERR_NOT_REGULAR_FILE.to_owned());
    }
    if meta.len() > cap {
        return Err(ERR_FILE_TOO_LARGE.to_owned());
    }
    Ok(())
}

/// The cap for pasted content, by its UTF-8 byte length. (The IPC layer has
/// already deserialized the whole string by now; this bounds the copies, the
/// blob and the mirror that follow.)
fn check_paste_size(len: usize, cap: u64) -> Result<(), String> {
    if len as u64 > cap {
        return Err(ERR_PASTE_TOO_LARGE.to_owned());
    }
    Ok(())
}

/// Reads at most `cap` bytes from `reader`. `take(cap + 1)` bounds the read
/// even when the source grows past the size it reported; one byte over `cap`
/// is the rejection.
async fn read_capped<R: AsyncRead + Unpin>(
    reader: R,
    size_hint: u64,
    cap: u64,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(size_hint.min(cap).saturating_add(1) as usize);
    reader
        .take(cap + 1)
        .read_to_end(&mut buf)
        .await
        .map_err(read_failed)?;
    if buf.len() as u64 > cap {
        return Err(ERR_FILE_TOO_LARGE.to_owned());
    }
    Ok(buf)
}

/// Reads a picked file for ingest: regular files only, at most `cap` bytes.
/// `tokio::fs::metadata` follows symlinks, so a symlink to a FIFO or device is
/// rejected like the FIFO itself. On unix the open is O_NONBLOCK, so a path
/// that became a FIFO after the stat does not block the open; the opened
/// handle is then checked again.
async fn read_ingest_file(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    let meta = tokio::fs::metadata(path).await.map_err(read_failed)?;
    check_regular_and_size(&meta, cap)?;
    let (file, len) = open_regular_file(path, cap).await?;
    read_capped(file, len, cap).await
}

/// Opens `path` and checks the OPENED handle (see read_ingest_file). Returns
/// the file and its size.
async fn open_regular_file(path: &Path, cap: u64) -> Result<(tokio::fs::File, u64), String> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options.open(path).await.map_err(read_failed)?;
    let meta = file.metadata().await.map_err(read_failed)?;
    check_regular_and_size(&meta, cap)?;
    Ok((file, meta.len()))
}

/// Waits for a blocking task for at most `limit`. None on timeout or when the
/// task failed. A timeout drops the handle, which detaches the task: it keeps
/// running (see EXTRACTION_TIMEOUT). Only the in-process fallback of targets
/// without child limits uses it; on Linux, Windows and macOS extraction is a
/// child process that is killed instead (items.id=837, 838). Compiled for tests
/// everywhere, so its tests still run.
#[cfg(any(test, not(any(target_os = "linux", target_os = "macos", windows))))]
async fn await_bounded<T>(handle: tokio::task::JoinHandle<T>, limit: Duration) -> Option<T> {
    match tokio::time::timeout(limit, handle).await {
        Ok(joined) => joined.ok(),
        Err(_) => {
            log::warn!("store_ingested_document: text extraction timed out after {limit:?}");
            None
        }
    }
}

/// Where an ingested document's searchable text mirror comes from. The UTF-8
/// case borrows the shared bytes instead of copying them.
enum Mirror {
    Absent,
    Utf8,
    Extracted(String),
}

impl Mirror {
    fn view<'a>(&'a self, bytes: &'a [u8]) -> Option<&'a str> {
        match self {
            Mirror::Absent => None,
            Mirror::Utf8 => std::str::from_utf8(bytes).ok(),
            Mirror::Extracted(text) => Some(text),
        }
    }
}

/// items.id=1090: a PDF that was parsed and holds no readable text. One that
/// could not be parsed has no mirror, and is not this.
pub(crate) fn is_pdf_without_text(filename: &str, mirror: Option<&str>) -> bool {
    document_kind(Path::new(filename)) == Some(DocumentKind::Pdf)
        && mirror.is_some_and(doc_parse::has_no_readable_text)
}

/// items.id=1090: the mirror of a text file. UTF-8, or UTF-16 that says so
/// with its byte order mark; None for anything else. Nothing is guessed: every
/// byte string is "valid" in an 8-bit encoding such as Windows-1252, so one
/// read that way could show wrong characters as if they were right. A NUL in
/// the result means it is not this text either (UTF-16 without its mark,
/// UTF-32, a binary file under a text name).
fn text_mirror(bytes: &[u8]) -> Option<Mirror> {
    let big_endian = match bytes {
        [0xFF, 0xFE, ..] => Some(false),
        [0xFE, 0xFF, ..] => Some(true),
        _ => None,
    };
    let Some(big_endian) = big_endian else {
        let text = std::str::from_utf8(bytes).ok()?;
        return (!text.contains('\0')).then_some(Mirror::Utf8);
    };
    let body = &bytes[2..];
    if !body.len().is_multiple_of(2) {
        return None;
    }
    let units = body.chunks_exact(2).map(|pair| {
        let pair = [pair[0], pair[1]];
        if big_endian {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        }
    });
    let text = char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()?;
    (!text.contains('\0')).then_some(Mirror::Extracted(text))
}

/// Extensions this build will mirror into outputs.content as plain text for
/// FTS5 search. Anything else is still stored via ingest_blob -- just not
/// text-searchable yet. See module header.
const TEXT_MIRROR_EXTENSIONS: &[&str] = &["txt", "md", "markdown", "html", "htm"];

fn is_text_mirror_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .is_some_and(|ext| TEXT_MIRROR_EXTENSIONS.contains(&ext.as_str()))
}

/// Image extensions eligible for OCR-at-ingestion (items.id=150 Part 2).
/// Deliberately separate from TEXT_MIRROR_EXTENSIONS/extract_document_text:
/// OCR is an async network call to Ollama, run by the background reader
/// (image_text.rs) after store_ingested_document has returned -- it does not fit
/// extract_document_text's sync/spawn_blocking/awaited-inline contract,
/// which exists for CPU-bound in-process parsing (see that fn's own doc
/// comment). See the module header comment above this dispatch's plan for
/// the full reasoning.
/// `tiff`/`tif` deliberately excluded (items.id=150 Part 5): confirmed live
/// against Ollama that both formats hard-fail with a 400
/// ("Failed to load image or audio file") regardless of which vision model
/// is targeted -- this is an Ollama-level image-decoding gap, not something
/// either OCR candidate model can work around. png/jpg/jpeg/webp/bmp all
/// decode correctly.
const OCR_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp"];

fn is_ocr_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .is_some_and(|ext| OCR_EXTENSIONS.contains(&ext.as_str()))
}

/// Vision-OCR model tag -- single point of change. items.id=150 Part 3's
/// go/no-go eval is decided: PaddleOCR-VL wins, Qwen2.5-VL is rejected
/// (reproducibly emits an immediate stop token / empty output on real
/// document images -- root-caused, not a mystery). See
/// providers::ocr_eval.rs for the eval harness that produced this call.
// items.id=1035: the tag lives beside its digest pin in curated_models.rs.
const OCR_MODEL: &str = crate::providers::curated_models::OCR_MODEL_TAG;

/// PaddleOCR-VL is not instruction-following -- it selects its output mode
/// from a literal short task-prefix ("OCR:", "Table Recognition:",
/// "Spotting:", etc.), per the model's official usage docs. "OCR:" is its
/// plain-document-parsing mode, the correct one here. This must change in
/// lockstep with OCR_MODEL -- a prose instruction like Qwen's old prompt is
/// the wrong convention for this model and silently degrades output.
const OCR_PROMPT: &str = "OCR:";

/// Shared GenerateOptions for OCR generation -- single source of truth for
/// production (`ocr_image_text`, below) and the eval harness
/// (`providers::ocr_eval`, items.id=150 Part 3). OCR_MODEL/OCR_PROMPT are
/// still duplicated as literal copies in ocr_eval.rs (not `pub` here, not
/// worth exporting solely for that eval -- see its own doc comments), but
/// these four fields were never meant to have two independently-editable
/// copies at all, so mirroring that same duplication for them had no design
/// purpose -- it just let num_ctx drift silently out of sync (items.id=150
/// Part 4):
/// eval was raised to 8192 in Part 3, production stayed at the old,
/// too-small 4096 until this fix. num_ctx=8192: Ollama's num_ctx budgets
/// prompt + generation, not prompt-only, and real full-page 300 DPI
/// documents push Qwen2.5-VL:7b's image tokens to its architectural ceiling
/// of exactly 4096 (confirmed via `ollama show` + live load_hparams/
/// task.n_tokens, see ocr_eval.rs's `ocr_options()`/commit f2fd3d9) --
/// 8192 covers that worst-case prompt (~4156) + num_predict (2048) with
/// real headroom. `pub(crate)` only, to let ocr_eval.rs reuse it.
pub(crate) fn ocr_generate_options() -> GenerateOptions {
    GenerateOptions {
        temperature: 0.1,
        top_p: 0.90,
        num_ctx: 8192,
        num_predict: 2048,
    }
}

/// One image through the image reader; only image_text.rs calls it
/// (items.id=1090). `Ok(None)` is an image with no text. Mirrors
/// conductor/extract.rs's extract_candidates: a plain async fn against a named
/// model constant, calling OllamaClient::generate() directly, outside the
/// Focus-run/StepExecutor pipeline.
pub(crate) async fn ocr_image_text(
    client: &OllamaClient,
    bytes: &[u8],
) -> Result<Option<String>, ConductorError> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let request = GenerateRequest {
        provider_id: None,
        model_id: OCR_MODEL.to_owned(),
        prompt: OCR_PROMPT.to_owned(),
        images: Some(vec![encoded]),
        task_type: "ocr".to_owned(),
        stream: Some(false),
        options: Some(ocr_generate_options()),
    };
    let response = client.generate(&request).await?;
    Ok((!response.content.trim().is_empty()).then_some(response.content))
}

/// Push event payload for "ingested-document-content-ready" (items.id=150
/// Part 2). Fires when an imported image has been read (image_text.rs) --
/// same bare "stop waiting, safe to re-fetch" signal as messages.rs's
/// MessageContentReadyPayload/"message-content-ready".
#[derive(Debug, Clone, Serialize, Type)]
pub struct IngestedDocumentContentReadyPayload {
    pub output_id: String,
}

/// Which parser an ingested file's extension selects, if any. Every other
/// extension is stored without extraction and without a notice.
fn document_kind(path: &Path) -> Option<DocumentKind> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .as_deref()
    {
        Some("pdf") => Some(DocumentKind::Pdf),
        Some("docx") => Some(DocumentKind::Docx),
        _ => None,
    }
}

/// A PDF/.docx's text mirror and, when it could not be read, why (for the log:
/// never shown to the user, and content-free either way).
struct Extraction {
    mirror: Mirror,
    failure: Option<String>,
}

/// items.id=1090: a text file's mirror, decoded off the async threads (up to
/// 100 MiB). None when it is in no encoding that is read.
async fn text_file_mirror(bytes: &Arc<Vec<u8>>) -> Option<Mirror> {
    let bytes = Arc::clone(bytes);
    tokio::task::spawn_blocking(move || text_mirror(&bytes))
        .await
        .ok()
        .flatten()
}

/// items.id=1090: says that an imported image is waiting for the image reader,
/// when it is not installed. Detached: the import does not wait for the local
/// AI. A reader that only does not answer is not reported as missing.
fn say_if_image_reader_is_missing<R: tauri::Runtime>(app_handle: tauri::AppHandle<R>) {
    tokio::spawn(async move {
        let (Some(client), Some(base)) =
            (app_handle.try_state::<OllamaClient>(), trusted_base_url())
        else {
            return;
        };
        let found = client.check_pinned_digest(&base, OCR_MODEL).await;
        if matches!(found, PinCheck::NotInstalled | PinCheck::Mismatch(_)) {
            crate::write_failure::notice(&app_handle, crate::write_failure::Lost::ImageWaiting);
        }
    });
}

/// Best-effort text extraction for PDF/.docx (items.id=386, items.id=837). It
/// never fails the upload: any failure (a corrupt or encrypted file, a crash,
/// the memory cap, the timeout, text over the size cap) gives `Mirror::Absent`
/// plus the reason, and the caller tells the user once the document is stored.
/// A scanned PDF that parses to empty text is a success, not a failure
/// ([`is_pdf_without_text`]).
async fn extract_mirror(path: &Path, bytes: &Arc<Vec<u8>>) -> Extraction {
    let Some(kind) = document_kind(path) else {
        return Extraction {
            mirror: Mirror::Absent,
            failure: None,
        };
    };
    match extract_text(kind, bytes).await {
        Ok(text) => Extraction {
            mirror: Mirror::Extracted(text),
            failure: None,
        },
        Err(reason) => Extraction {
            mirror: Mirror::Absent,
            failure: Some(reason),
        },
    }
}

#[cfg(test)]
static PARSE_IN_PROCESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Linux, Windows and macOS: the parser runs in a child process of this binary
/// under a memory cap, a CPU limit and a wall-clock kill (doc_parse.rs,
/// items.id=837 and 838).
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn extract_text(kind: DocumentKind, bytes: &Arc<Vec<u8>>) -> Result<String, String> {
    // A test binary has no parse mode to start.
    #[cfg(test)]
    if PARSE_IN_PROCESS.load(std::sync::atomic::Ordering::SeqCst) {
        return doc_parse::parse_document_text(kind, bytes).map_err(|e| e.to_string());
    }
    doc_parse::extract_in_child(
        &doc_parse::ParseCommand::this_executable(kind),
        bytes,
        doc_parse::ParseLimits::production(EXTRACTION_TIMEOUT),
    )
    .await
    .map_err(|e| e.to_string())
}

/// Any other target keeps the in-process parser (none is built for Release 1).
/// Not isolated: a hostile file can still exhaust this process.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
async fn extract_text(kind: DocumentKind, bytes: &Arc<Vec<u8>>) -> Result<String, String> {
    let bytes = Arc::clone(bytes);
    let extraction =
        tokio::task::spawn_blocking(move || doc_parse::parse_document_text(kind, &bytes));
    match await_bounded(extraction, EXTRACTION_TIMEOUT).await {
        Some(Ok(text)) => Ok(text),
        Some(Err(e)) => Err(e.to_string()),
        None => Err("the parser timed out or its task failed".to_owned()),
    }
}

/// items.id=596: what store_ingested_document did. Exactly one field is set:
/// `output_id` when the document was stored, `duplicate_of` when an earlier
/// import of this Persona has the same content and the caller did not ask to
/// import it anyway (nothing was stored).
#[derive(Debug, Serialize, Type)]
pub struct StoreIngestedDocumentResponse {
    pub output_id: Option<String>,
    pub duplicate_of: Option<DuplicateDocument>,
}

/// items.id=596: the earlier import with the same content, for the Library's
/// notice (open it, or import anyway).
#[derive(Debug, Serialize, Type)]
pub struct DuplicateDocument {
    pub output_id: String,
    pub original_filename: Option<String>,
}

/// Store an uploaded/ingested document: writes its bytes to an encrypted
/// blob on disk (ingest_blob), creates a lightweight ingest-only focus_run,
/// and writes the outputs.db row (source='external_ingested').
///
/// Exactly one of `content` (direct paste) or `file_path` (from an OS file
/// picker -- the frontend resolves the path, this command just reads it) is
/// required, mirroring decisions.id=491's own validation rule for the
/// future `ingest_document`.
///
/// `focus_slug`: the real Focus the user filed this document under (may be
/// any string the frontend supplies -- focus_id/focus_slug carry no FK in
/// this codebase, see output_store::INGEST_PSEUDO_FOCUS_ID's own doc
/// comment). `sensitivity`: required, no default -- see
/// output_store::save_ingested_output's VALID_SENSITIVITY check; this build
/// does no automatic content classification (that is decisions.id=488's
/// extraction pass, out of scope here), so silently defaulting to "general"
/// for a potentially sensitive upload would be the wrong failure direction.
#[tauri::command]
#[specta::specta]
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub async fn store_ingested_document<R: tauri::Runtime>(
    app_handle: tauri::AppHandle<R>,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    focus_slug: String,
    project_entity_id: Option<String>,
    sensitivity: String,
    content: Option<String>,
    file_path: Option<String>,
    import_duplicate: Option<bool>,
) -> Result<StoreIngestedDocumentResponse, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    if content.is_some() == file_path.is_some() {
        return Err("exactly one of content or file_path is required".to_owned());
    }

    // items.id=778: an import is three writes (blob, run row, output row); the
    // lease keeps a key rotation from landing between them.
    let _lease = crate::auth::writer_gate::lease_for_session(
        &key_registry,
        crate::auth::writer_gate::Kind::Ingest,
    )
    .await?;
    let (master_key, key_hex_str) = key_registry
        .with_key(|k| (zeroize::Zeroizing::new(k.data_key), key_hex(&k.data_key)))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    // items.id=664: one copy of the document's bytes, shared by the text
    // mirror, the extraction and the background OCR task (Arc, not clones).
    let (bytes, extraction, original_filename, ocr_eligible, encoding_unread): (
        Arc<Vec<u8>>,
        Extraction,
        String,
        bool,
        bool,
    ) = match (content, file_path) {
        (Some(text), None) => {
            check_paste_size(text.len(), MAX_INGEST_BYTES)?;
            (
                Arc::new(text.into_bytes()),
                Extraction {
                    mirror: Mirror::Utf8,
                    failure: None,
                },
                "pasted-content.txt".to_owned(),
                false,
                false,
            )
        }
        (None, Some(path_str)) => {
            let path = Path::new(&path_str);
            let bytes = Arc::new(read_ingest_file(path, MAX_INGEST_BYTES).await?);
            let original_filename = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path_str.clone());
            let ocr_eligible = is_ocr_extension(path);
            let mut encoding_unread = false;
            let extraction = if is_text_mirror_extension(path) {
                // A file in an encoding that is not read is still stored; it
                // only has no searchable text, and the user is told.
                let mirror = text_file_mirror(&bytes).await;
                encoding_unread = mirror.is_none();
                Extraction {
                    mirror: mirror.unwrap_or(Mirror::Absent),
                    failure: None,
                }
            } else {
                // A failure degrades to no text mirror: the document is
                // still stored, and the user is told after it is.
                extract_mirror(path, &bytes).await
            };
            (
                bytes,
                extraction,
                original_filename,
                ocr_eligible,
                encoding_unread,
            )
        }
        _ => unreachable!("validated exactly one of content/file_path above"),
    };

    // items.id=596: an exact duplicate (same plaintext SHA-256) of a document this
    // Persona already imported is not stored unless the caller asks for it: the
    // user is shown a notice and chooses to open the earlier one or import anyway.
    // A failed lookup does not block the import (the check is a convenience).
    if !import_duplicate.unwrap_or(false) {
        if let Some(earlier) =
            find_duplicate_import(&user_id, &persona_id, &key_hex_str, &bytes).await
        {
            return Ok(StoreIngestedDocumentResponse {
                output_id: None,
                duplicate_of: Some(earlier),
            });
        }
    }

    let pdf_no_text = is_pdf_without_text(&original_filename, extraction.mirror.view(&bytes));
    let text_state = if ocr_eligible {
        Some(output_store::TEXT_STATE_IMAGE_PENDING)
    } else if encoding_unread {
        Some(output_store::TEXT_STATE_ENCODING)
    } else {
        pdf_no_text.then_some(output_store::TEXT_STATE_PDF_NO_TEXT)
    };

    let output_id = uuid::Uuid::new_v4().to_string();
    persist_ingested_document(
        &user_id,
        &persona_id,
        &master_key,
        &key_hex_str,
        &output_id,
        INGESTED_DOCUMENT_OUTPUT_TYPE,
        &focus_slug,
        project_entity_id.as_deref(),
        &sensitivity,
        &original_filename,
        &bytes,
        extraction.mirror.view(&bytes),
        text_state,
    )
    .await?;

    // items.id=837: the document is stored, but its text could not be read, so
    // it will not turn up in searches: tell the user (like OCR text below)
    // instead of a log line only. After the save, so a failed save never also
    // says "a document was saved".
    if let Some(reason) = &extraction.failure {
        crate::write_failure::report(
            Some(&app_handle),
            crate::write_failure::Lost::ExtractedText,
            &format!("store_ingested_document: text extraction for {output_id} failed, {reason}"),
        );
    }

    if encoding_unread {
        crate::write_failure::notice(&app_handle, crate::write_failure::Lost::TextEncoding);
    }

    if pdf_no_text {
        crate::write_failure::notice(&app_handle, crate::write_failure::Lost::PdfNoText);
    }

    // items.id=1090: the row is marked as waiting, and image_text.rs alone
    // reads it, so the import never waits for the image reader and an image
    // is never read by two callers.
    if ocr_eligible {
        crate::image_text::work_arrived();
        say_if_image_reader_is_missing(app_handle);
    }

    Ok(StoreIngestedDocumentResponse {
        output_id: Some(output_id),
        duplicate_of: None,
    })
}

/// items.id=596: the newest earlier import of this Persona with exactly these
/// bytes, or None. A lookup that fails is logged and counts as no duplicate,
/// so it never stops an import.
async fn find_duplicate_import(
    user_id: &str,
    persona_id: &str,
    key_hex_str: &str,
    bytes: &[u8],
) -> Option<DuplicateDocument> {
    let hash = crate::persistence::ingested_document_store::content_sha256_hex(bytes);
    match output_store::find_ingested_duplicate(user_id, persona_id, key_hex_str, &hash).await {
        Ok(found) => found.map(|d| DuplicateDocument {
            output_id: d.output_id,
            original_filename: d.original_filename,
        }),
        Err(e) => {
            log::warn!("store_ingested_document: the duplicate check could not run: {e}");
            None
        }
    }
}

/// Retrieve an ingested document's current-version bytes, decrypted.
/// Applies the same Focus-profile visibility check as
/// commands::library::get_output (see visibility_focus_id there) -- a
/// Protected-Focus ingested document must be exactly as unreachable as a
/// Protected-Focus QR-generated output.
///
/// No chunking/streaming -- returns the whole file as a JSON byte array (no
/// base64 crate is in Cargo.toml today). Acceptable for typical document
/// sizes; a known, accepted efficiency tradeoff for larger files, not fixed
/// here.
#[tauri::command]
#[specta::specta]
pub async fn get_ingested_document_bytes(
    output_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<u8>, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (master_key, key_hex_str) = key_registry
        .with_key(|k| (zeroize::Zeroizing::new(k.data_key), key_hex(&k.data_key)))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let record = output_store::get_output(&user_id, &persona_id, &key_hex_str, &output_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "not_found".to_string())?;

    if super::library::is_protected(
        &pool,
        &persona_id,
        super::library::visibility_focus_id(&record),
    )
    .await?
    {
        return Err("not_found".to_string());
    }

    let storage_path = record
        .storage_path
        .ok_or_else(|| "this document has no stored original file".to_string())?;

    ingest_blob::read_encrypted_blob(
        Path::new(&storage_path),
        &master_key,
        &user_id,
        &persona_id,
        &output_id,
        record.storage_version,
    )
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parse step of extract_mirror without the child process: the same
    /// extension selection and the same parsers, in this process (the child
    /// path is exercised against the real binary in tests/doc_parse_child.rs).
    fn extract_document_text(path: &Path, bytes: &[u8]) -> Option<String> {
        doc_parse::parse_document_text(document_kind(path)?, bytes).ok()
    }

    /// Builds a minimal but structurally valid single-page PDF containing
    /// `text` as its only content-stream text, with byte-exact xref offsets
    /// computed from the actual bytes written (not hardcoded) so the
    /// fixture stays correct regardless of `text`'s length.
    fn minimal_pdf_bytes(text: &str) -> Vec<u8> {
        let content = format!("BT /F1 24 Tf 10 100 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> \
             /MediaBox [0 0 200 200] /Contents 5 0 R >>"
                .to_owned(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];

        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");

        let mut offsets = Vec::with_capacity(objects.len());
        for (i, obj) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
        }

        let xref_offset = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        out.extend_from_slice(b"0000000000 65535 f\r\n");
        for off in &offsets {
            out.extend_from_slice(format!("{off:010} 00000 n\r\n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn minimal_docx_bytes(text: &str) -> Vec<u8> {
        let mut docx = docx_rust::Docx::default();
        docx.document
            .push(docx_rust::document::Paragraph::default().push_text(text));
        let cursor = docx
            .write(std::io::Cursor::new(Vec::new()))
            .expect("writing a freshly-built in-memory Docx must not fail");
        cursor.into_inner()
    }

    #[test]
    fn extracts_text_from_a_valid_pdf() {
        let bytes = minimal_pdf_bytes("Hello World");
        let text = extract_document_text(Path::new("upload.pdf"), &bytes);
        assert!(
            text.as_deref().is_some_and(|t| t.contains("Hello")),
            "expected extracted text to contain 'Hello', got {text:?}"
        );
    }

    #[test]
    fn extracts_text_from_a_valid_docx() {
        let bytes = minimal_docx_bytes("Hello World");
        let text = extract_document_text(Path::new("upload.docx"), &bytes);
        assert_eq!(text.as_deref(), Some("Hello World"));
    }

    // Built outside docx-rust (Python zipfile, Word-style part layout), so
    // this exercises the parse path on a file docx-rust's own writer did not
    // produce -- the round-trip test above cannot catch a reader/writer pair
    // that agree with each other but not with real files.
    #[test]
    fn extracts_text_from_a_word_style_docx_fixture() {
        let bytes = include_bytes!("../../tests/fixtures/word_style.docx");
        let text = extract_document_text(Path::new("upload.docx"), bytes);
        assert_eq!(
            text.as_deref(),
            Some("Quiet Rabbit\r\nSplit across two runs.")
        );
    }

    #[test]
    fn garbage_pdf_bytes_degrade_to_none_without_panicking() {
        let garbage = b"this is not a pdf, just some bytes".to_vec();
        assert_eq!(
            extract_document_text(Path::new("upload.pdf"), &garbage),
            None
        );
    }

    #[test]
    fn garbage_docx_bytes_degrade_to_none_without_panicking() {
        let garbage = b"this is not a docx, just some bytes".to_vec();
        assert_eq!(
            extract_document_text(Path::new("upload.docx"), &garbage),
            None
        );
    }

    #[test]
    fn unrelated_extensions_are_not_extracted() {
        let bytes = b"whatever bytes an image would have".to_vec();
        assert_eq!(extract_document_text(Path::new("upload.png"), &bytes), None);
    }

    #[test]
    fn only_pdf_and_docx_select_a_parser_whatever_their_case() {
        assert_eq!(document_kind(Path::new("a.pdf")), Some(DocumentKind::Pdf));
        assert_eq!(document_kind(Path::new("A.PDF")), Some(DocumentKind::Pdf));
        assert_eq!(document_kind(Path::new("a.DocX")), Some(DocumentKind::Docx));
        for other in ["a.png", "a.doc", "a.txt", "a", "a.pdf.png", ".pdf"] {
            assert_eq!(document_kind(Path::new(other)), None, "{other}");
        }
    }

    #[tokio::test]
    async fn a_file_with_no_parser_is_absent_without_a_failure_notice() {
        let bytes = Arc::new(b"whatever bytes an image would have".to_vec());
        let got = extract_mirror(Path::new("upload.png"), &bytes).await;
        assert!(matches!(got.mirror, Mirror::Absent));
        assert_eq!(got.failure, None);
    }

    #[test]
    fn recognizes_ocr_eligible_extensions() {
        assert!(is_ocr_extension(Path::new("scan.png")));
        assert!(is_ocr_extension(Path::new("photo.JPG")));
        assert!(!is_ocr_extension(Path::new("doc.pdf")));
        assert!(!is_ocr_extension(Path::new("notes.txt")));
    }

    /// Regression guard (items.id=150 Part 5): tiff/tif were removed from
    /// OCR_EXTENSIONS after confirming live that Ollama hard-fails decoding
    /// both formats regardless of model. Must not silently come back.
    #[test]
    fn rejects_tiff_extensions() {
        assert!(!is_ocr_extension(Path::new("scan.tiff")));
        assert!(!is_ocr_extension(Path::new("scan.tif")));
    }

    // -- bounded reads (items.id=664) ----------------------------------------

    #[test]
    fn the_cap_is_100_mib_and_the_strings_say_so() {
        assert_eq!(MAX_INGEST_BYTES, 100 * 1024 * 1024);
        assert!(ERR_FILE_TOO_LARGE.contains("100 MB"));
        assert!(ERR_PASTE_TOO_LARGE.contains("100 MB"));
    }

    #[tokio::test]
    async fn a_file_at_the_cap_is_read_and_one_byte_over_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let at_cap = dir.path().join("at_cap.bin");
        let over = dir.path().join("over.bin");
        std::fs::write(&at_cap, vec![7u8; 64]).unwrap();
        std::fs::write(&over, vec![7u8; 65]).unwrap();

        assert_eq!(read_ingest_file(&at_cap, 64).await.unwrap(), vec![7u8; 64]);
        assert_eq!(
            read_ingest_file(&over, 64).await.unwrap_err(),
            ERR_FILE_TOO_LARGE
        );
    }

    #[tokio::test]
    async fn an_empty_file_is_read_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.txt");
        std::fs::write(&empty, b"").unwrap();
        assert!(read_ingest_file(&empty, 64).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_file_over_the_real_cap_is_rejected_without_being_read() {
        // Sparse: no disk or memory is used, and the metadata check rejects it
        // before any byte is read.
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.bin");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_INGEST_BYTES + 1)
            .unwrap();
        assert_eq!(
            read_ingest_file(&big, MAX_INGEST_BYTES).await.unwrap_err(),
            ERR_FILE_TOO_LARGE
        );
    }

    #[tokio::test]
    async fn a_source_that_outgrows_its_reported_size_is_still_bounded() {
        // An endless reader stands in for a file that grows during the read.
        let err = read_capped(tokio::io::repeat(0u8), 0, 1024)
            .await
            .unwrap_err();
        assert_eq!(err, ERR_FILE_TOO_LARGE);

        let exact = read_capped(&b"abcd"[..], 4, 4).await.unwrap();
        assert_eq!(exact, b"abcd");
    }

    #[tokio::test]
    async fn a_directory_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_ingest_file(dir.path(), 64).await.unwrap_err(),
            ERR_NOT_REGULAR_FILE
        );
    }

    #[tokio::test]
    async fn a_missing_file_gives_the_generic_message_without_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("secret-name.pdf");
        let err = read_ingest_file(&missing, 64).await.unwrap_err();
        assert_eq!(err, ERR_FILE_UNREADABLE);
        assert!(!err.contains("secret-name"));
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path that outlives the call.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_is_rejected_and_does_not_hang() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        make_fifo(&fifo);

        let result = tokio::time::timeout(Duration::from_secs(5), read_ingest_file(&fifo, 64))
            .await
            .expect("a FIFO must be rejected, not waited on");
        assert_eq!(result.unwrap_err(), ERR_NOT_REGULAR_FILE);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_to_a_fifo_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let link = dir.path().join("link");
        make_fifo(&fifo);
        std::os::unix::fs::symlink(&fifo, &link).unwrap();

        let result = tokio::time::timeout(Duration::from_secs(5), read_ingest_file(&link, 64))
            .await
            .expect("a symlink to a FIFO must be rejected, not waited on");
        assert_eq!(result.unwrap_err(), ERR_NOT_REGULAR_FILE);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opening_a_fifo_directly_is_non_blocking_and_checked_on_the_handle() {
        // The stat in read_ingest_file normally rejects a FIFO first. This is
        // the path swapped for a FIFO between that stat and the open: the open
        // must not block (O_NONBLOCK) and the handle check must reject it.
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        make_fifo(&fifo);

        let result = tokio::time::timeout(Duration::from_secs(5), open_regular_file(&fifo, 64))
            .await
            .expect("opening a FIFO must not block");
        assert_eq!(result.err().unwrap(), ERR_NOT_REGULAR_FILE);
    }

    #[test]
    fn pasted_content_is_capped_by_utf8_length() {
        assert!(check_paste_size(64, 64).is_ok());
        assert_eq!(check_paste_size(65, 64).unwrap_err(), ERR_PASTE_TOO_LARGE);
        // 'é' is two bytes: 33 characters are 66 bytes.
        let multibyte = "é".repeat(33);
        assert_eq!(multibyte.chars().count(), 33);
        assert_eq!(
            check_paste_size(multibyte.len(), 64).unwrap_err(),
            ERR_PASTE_TOO_LARGE
        );
    }

    // -- bounded wait on extraction (items.id=664) ---------------------------

    mod bounded_tests {
        use super::*;

        #[tokio::test]
        async fn a_hung_blocking_task_stops_being_waited_on() {
            let started = std::time::Instant::now();
            let handle = tokio::task::spawn_blocking(|| {
                std::thread::sleep(Duration::from_secs(2));
                Some("late".to_owned())
            });
            let got = await_bounded(handle, Duration::from_millis(50)).await;
            assert_eq!(got, None);
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "the wait must end at the limit, not when the task does"
            );
        }

        #[tokio::test]
        async fn a_task_that_finishes_in_time_returns_its_value() {
            let handle = tokio::task::spawn_blocking(|| 41 + 1);
            assert_eq!(
                await_bounded(handle, Duration::from_secs(5)).await,
                Some(42)
            );
        }

        #[tokio::test]
        async fn a_panicking_blocking_task_is_none_not_a_panic() {
            let handle = tokio::task::spawn_blocking(|| -> u8 { panic!("parser blew up") });
            assert_eq!(await_bounded(handle, Duration::from_secs(5)).await, None);
        }
    }

    #[test]
    fn the_mirror_borrows_utf8_bytes_and_drops_invalid_ones() {
        let valid = "héllo".as_bytes();
        assert_eq!(Mirror::Utf8.view(valid), Some("héllo"));
        assert_eq!(Mirror::Utf8.view(&[0xff, 0xfe]), None);
        assert_eq!(Mirror::Absent.view(valid), None);
        assert_eq!(
            Mirror::Extracted("text".to_owned()).view(&[0xff]),
            Some("text")
        );
    }

    // -- no blob survives a failed save (items.id=664) -----------------------

    const TEST_USER: &str = "ingest-664-user";
    const TEST_PERSONA: &str = "ingest-664-persona";
    const TEST_DATA_KEY: [u8; crate::auth::kdf::MASTER_KEY_LEN] =
        [0x5au8; crate::auth::kdf::MASTER_KEY_LEN];

    /// Points QR_DATA_ROOT at a fresh tempdir for one test and restores it.
    struct DataRoot {
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved: Option<String>,
        _dir: tempfile::TempDir,
    }

    impl DataRoot {
        async fn new() -> Self {
            let lock = crate::test_support::ENV_MUTEX.lock().await;
            let saved = std::env::var("QR_DATA_ROOT").ok();
            let dir = tempfile::tempdir().expect("failed to create tempdir");
            std::env::set_var("QR_DATA_ROOT", dir.path());
            DataRoot {
                _lock: lock,
                saved,
                _dir: dir,
            }
        }
    }

    impl Drop for DataRoot {
        fn drop(&mut self) {
            match self.saved.take() {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    fn blob_dir(output_id: &str) -> std::path::PathBuf {
        ingest_blob::ingest_blob_path(TEST_USER, TEST_PERSONA, output_id, 1)
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }

    async fn persist(output_id: &str, key_hex_str: &str, sensitivity: &str) -> Result<(), String> {
        persist_ingested_document(
            TEST_USER,
            TEST_PERSONA,
            &TEST_DATA_KEY,
            key_hex_str,
            output_id,
            INGESTED_DOCUMENT_OUTPUT_TYPE,
            "writing-assistant",
            None,
            sensitivity,
            "doc.txt",
            &Arc::new(b"the document".to_vec()),
            Some("the document"),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn a_successful_save_keeps_the_blob_and_the_row() {
        let _root = DataRoot::new().await;
        let key = key_hex(&TEST_DATA_KEY);

        persist("out-ok", &key, "general").await.expect("must save");

        let path = ingest_blob::ingest_blob_path(TEST_USER, TEST_PERSONA, "out-ok", 1).unwrap();
        let plain = ingest_blob::read_encrypted_blob(
            &path,
            &TEST_DATA_KEY,
            TEST_USER,
            TEST_PERSONA,
            "out-ok",
            1,
        )
        .await
        .expect("the blob must be readable");
        assert_eq!(plain, b"the document");
        let record = output_store::get_output(TEST_USER, TEST_PERSONA, &key, "out-ok")
            .await
            .unwrap();
        assert!(record.is_some(), "the outputs row must exist");
    }

    // -- import-time exact-duplicate detection (items.id=596) ------------------

    async fn persist_bytes(
        persona: &str,
        output_id: &str,
        key_hex_str: &str,
        name: &str,
        bytes: &[u8],
    ) {
        persist_ingested_document(
            TEST_USER,
            persona,
            &TEST_DATA_KEY,
            key_hex_str,
            output_id,
            INGESTED_DOCUMENT_OUTPUT_TYPE,
            "writing-assistant",
            None,
            "general",
            name,
            &Arc::new(bytes.to_vec()),
            None,
            None,
        )
        .await
        .expect("must save");
    }

    /// Every import keeps the SHA-256 of its plaintext in extra_metadata.
    #[tokio::test]
    async fn an_import_keeps_the_sha256_of_its_plaintext() {
        let _root = DataRoot::new().await;
        let key = key_hex(&TEST_DATA_KEY);
        persist_bytes(TEST_PERSONA, "out-h", &key, "a.txt", b"abc").await;
        let mut conn = output_store::open_outputs_db(TEST_USER, TEST_PERSONA, &key)
            .await
            .unwrap();
        let meta: String =
            sqlx::query_scalar("SELECT extra_metadata FROM outputs WHERE id = 'out-h'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        let meta: serde_json::Value = serde_json::from_str(&meta).unwrap();
        // The published SHA-256 of "abc".
        assert_eq!(
            meta["content_sha256"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn the_same_bytes_in_the_same_persona_are_a_duplicate() {
        let _root = DataRoot::new().await;
        let key = key_hex(&TEST_DATA_KEY);
        persist_bytes(TEST_PERSONA, "out-first", &key, "first.txt", b"same text").await;
        let found = find_duplicate_import(TEST_USER, TEST_PERSONA, &key, b"same text")
            .await
            .expect("an exact duplicate");
        assert_eq!(found.output_id, "out-first");
        assert_eq!(found.original_filename.as_deref(), Some("first.txt"));
        assert!(
            find_duplicate_import(TEST_USER, TEST_PERSONA, &key, b"same text ")
                .await
                .is_none(),
            "one byte more is not an exact duplicate"
        );
    }

    /// Contextual separation: another Persona's import is never compared.
    #[tokio::test]
    async fn another_personas_import_is_never_a_duplicate() {
        let _root = DataRoot::new().await;
        let key = key_hex(&TEST_DATA_KEY);
        persist_bytes("ingest-596-other", "out-other", &key, "x.txt", b"shared").await;
        assert!(
            find_duplicate_import(TEST_USER, TEST_PERSONA, &key, b"shared")
                .await
                .is_none()
        );
    }

    /// A deleted or archived document, an import made before hashes were stored,
    /// and a document that got a new version are not matched.
    #[tokio::test]
    async fn only_a_document_the_library_shows_with_its_first_content_matches() {
        let _root = DataRoot::new().await;
        let key = key_hex(&TEST_DATA_KEY);
        for id in ["out-del", "out-arch", "out-old", "out-bumped"] {
            persist_bytes(TEST_PERSONA, id, &key, "d.txt", id.as_bytes()).await;
        }
        output_store::delete_output(TEST_USER, TEST_PERSONA, &key, "out-del", None)
            .await
            .unwrap();
        output_store::bump_ingested_document_version(
            TEST_USER,
            TEST_PERSONA,
            &key,
            "out-bumped",
            "/fake/v2.enc",
        )
        .await
        .unwrap();
        {
            let mut conn = output_store::open_outputs_db(TEST_USER, TEST_PERSONA, &key)
                .await
                .unwrap();
            sqlx::query("UPDATE outputs SET status = 'archived' WHERE id = 'out-arch'")
                .execute(&mut conn)
                .await
                .unwrap();
            sqlx::query("UPDATE outputs SET extra_metadata = '{}' WHERE id = 'out-old'")
                .execute(&mut conn)
                .await
                .unwrap();
        }
        for id in ["out-del", "out-arch", "out-old", "out-bumped"] {
            assert!(
                find_duplicate_import(TEST_USER, TEST_PERSONA, &key, id.as_bytes())
                    .await
                    .is_none(),
                "{id}"
            );
        }
    }

    /// The check is a convenience: a lookup that cannot run (the account's key is
    /// being changed) does not stop the import, it just finds nothing.
    #[tokio::test]
    async fn a_duplicate_check_that_cannot_run_does_not_block() {
        let _root = DataRoot::new().await;
        let key = key_hex(&TEST_DATA_KEY);
        persist_bytes(TEST_PERSONA, "out-r", &key, "r.txt", b"rotating").await;
        let flag = crate::auth::epoch_guard::begin_rotation(TEST_USER).unwrap();
        assert!(
            find_duplicate_import(TEST_USER, TEST_PERSONA, &key, b"rotating")
                .await
                .is_none()
        );
        drop(flag);
    }

    #[tokio::test]
    async fn a_failed_output_insert_leaves_no_blob() {
        let _root = DataRoot::new().await;
        let key = key_hex(&TEST_DATA_KEY);

        // The sensitivity check fails save_ingested_output after the blob and
        // the focus_run row have been written.
        let err = persist("out-bad-sensitivity", &key, "not-a-sensitivity")
            .await
            .unwrap_err();

        assert!(err.contains("Invalid sensitivity"), "original error: {err}");
        assert!(
            !blob_dir("out-bad-sensitivity").exists(),
            "the blob directory must be removed"
        );
    }

    #[tokio::test]
    async fn a_failed_run_row_insert_leaves_no_blob() {
        let _root = DataRoot::new().await;
        let key = key_hex(&TEST_DATA_KEY);
        // outputs.db now exists under `key`; opening it under another key
        // fails create_ingest_focus_run after the blob was written.
        persist("out-first", &key, "general").await.unwrap();
        let wrong_key = key_hex(&[0x6bu8; crate::auth::kdf::MASTER_KEY_LEN]);

        let result = persist("out-wrong-key", &wrong_key, "general").await;

        assert!(result.is_err(), "a wrong database key must fail the save");
        assert!(
            !blob_dir("out-wrong-key").exists(),
            "the blob directory must be removed"
        );
        assert!(
            blob_dir("out-first").exists(),
            "an earlier, saved document's blob must be untouched"
        );
    }
}

#[cfg(test)]
#[path = "ingest_text_tests.rs"]
mod text_tests;
