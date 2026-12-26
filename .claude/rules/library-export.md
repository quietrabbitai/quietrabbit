---
paths:
  - "src-tauri/src/commands/document_export*.rs"
  - "src-tauri/src/docx_export*.rs"
  - "frontend/src/library/ExportPanel.tsx"
  - "frontend/src/library/exportFlow*.ts"
---

## Export to Word (items.id=1051, decisions.id=1011 points 3 to 5, 1012 point 6)
The user saves their own document. It is not sharing: no Privacy Filter scan, no placeholders, and never
refused for content, length, sensitivity label or an unavailable filter. Offered for qr_generated
documents of any listed status; imported documents are not exported.
- COMMANDS (commands/document_export.rs): check_document_export answers the KINDS of high-risk detail
  (high_risk::check_document, both classes), never a value. export_document checks again itself; with a
  detail found and no password it answers password_required, and a password goes through
  key_rotation::confirm_account_password (the sign-in limit, decisions.id=975, 996). The bytes are made
  from the text that was checked. Medical, financial or legal text alone asks for nothing.
- SAVE WINDOW: Rust opens it, so no path crosses to the webview. No writer lease is held while it is open;
  afterwards the account, Persona and document are checked again. `.docx` is added when missing, and then
  an existing file of that name is refused (the window never asked about it). Written beside the target
  and renamed over it. A new file is 0600 (the app's umask).
- ORDER: record (disclosure_log, file name only), then file, then exported_at. No record, no file; a
  failed write keeps the record. mark_exported leaves a draft a draft; finalized becomes potentially-stale
  (decisions.id=421).
- THE FILE (docx_export.rs): the text, exactly. Only '#' to '###', bullet and numbered lists, **bold**,
  *italic* and simple pipe tables become formatting and lose their markers; code fences and everything
  else stay as typed; control characters XML cannot hold are dropped. No author, application name, time or
  document property. The vendored docx-rust writer declares parts it does not write, so content_types is
  set by hand.
- NOT BUILT: PDF and other formats, export of imported documents, export from a chat screen.
