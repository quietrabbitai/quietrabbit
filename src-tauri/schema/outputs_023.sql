-- items.id=1090: images imported before the image reader could be installed
-- have no searchable text and no mark. They are marked as waiting, once, so the
-- reader (image_text.rs) reads them when it is installed. The extensions are
-- the ones commands/ingest.rs reads. items.id=633 absorbs this file.

UPDATE outputs
SET extra_metadata = json_set(extra_metadata, '$.text_state', 'image_pending')
WHERE source = 'external_ingested'
  AND output_type = 'ingested_document'
  AND content IS NULL
  AND deleted_at IS NULL
  AND json_valid(extra_metadata)
  AND (lower(original_filename) LIKE '%.png'
       OR lower(original_filename) LIKE '%.jpg'
       OR lower(original_filename) LIKE '%.jpeg'
       OR lower(original_filename) LIKE '%.webp'
       OR lower(original_filename) LIKE '%.bmp');

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (23, datetime('now'), 'items.id=1090: imported images without text marked for the image reader');
