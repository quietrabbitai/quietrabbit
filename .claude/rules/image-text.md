---
paths:
  - "src-tauri/src/image_text.rs"
  - "src-tauri/src/image_text_tests.rs"
  - "src-tauri/src/commands/ingest.rs"
  - "src-tauri/src/commands/ingest_text_tests.rs"
  - "src-tauri/src/commands/model_install.rs"
  - "src-tauri/src/persistence/ingested_document_store.rs"
---

## Text of imported files (items.id=1090)

### The image reader
- curated_models::OCR_MODEL_TAG, pinned. Not curated, no providers row: never offered or routed to
  as a chat model. Installed only by download_image_reader_model (image_reader_model_status says
  where it stands, cancel_local_model_install stops it). No screen calls them yet: the offer belongs
  to items.id=580 and needs name, maker, size and terms. Nothing removes it.

### Reading an image
- image_text.rs is the only caller of ocr_image_text. An import only writes
  `extra_metadata.text_state = image_pending` (outputs.db, in the insert) and calls work_arrived():
  never read an image from another place, or it can be read twice.
- A read, with or without text, removes the mark in the same UPDATE as the text.
- outputs_023 marked the images imported before the mark existed.
- The task asks each Persona's outputs.db once after an unlock and again only after work_arrived()
  (an import, a finished install). With no reader it opens nothing and looks once a minute.
- One Sweep lease per image, key read fresh. It starts after 5 quiet seconds and drops the request
  within 100 ms for a reply, run, ingest, held inference slot, lock, sign-out or key change; the
  mark stays and the image starts again later. The search indexer waits while it reads.
- Local AI stopped, reader removed or another digest: nothing counted. A 400 (a file it cannot
  decode) gives up at once (image_failed); any other failure is tried once per unlock, three times.

### Text files
- UTF-8, or UTF-16 with its byte order mark. Anything else, or a result holding a NUL, is stored
  with `text_state = encoding`. Windows-1252 and other 8-bit encodings are never decoded: every
  byte string is valid in them, so a wrong one would show as if right.

### PDFs with no text
- ingest.rs `is_pdf_without_text`: a `.pdf` that was parsed and whose text is nothing but spaces,
  control characters, marks and page numbers (doc_parse.rs `has_no_readable_text`; the parser runs
  numbers of successive pages together, so "123" is pages 1 to 3). Any letter or other figure is
  text. One that cannot be parsed has no mirror and keeps Lost::ExtractedText.
- The import writes `text_state = pdf_no_text`; get_output asks the stored text instead, so earlier
  imports say it too.
- Nothing reads a scanned PDF, and no copy promises it.

### What is said
- Notices go out as data-write-failed kinds (image_waiting, image_unreadable, text_encoding, pdf_no_text); the
  screen shows each kind once however many files raised it.
- get_output (not the list commands) returns OutputInfo.text_state; the Library's View shows one
  line for it.
- Not covered: tiff is not read.

### Blobs
- write_encrypted_blob and read_encrypted_blob seal and open on spawn_blocking (up to 100 MiB). The
  import's SHA-256 (content_sha256_hex, twice per import) still runs on the async thread.
