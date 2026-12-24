---
paths:
  - "src-tauri/src/chat_stream/**"
  - "src-tauri/src/commands/chat_stream.rs"
  - "frontend/src/chat/replyStream*.ts"
  - "frontend/src/chat/useReplyStream.ts"
  - "frontend/src/chat/ChatPane.tsx"
---
## Local replies shown as they are written (items.id=1080)
- WHICH RUNS. send_message registers a stream (`register_local_reply`, a child of the reply lease's stop
  token) and lifecycle::step_context keeps it only when `local_reply_may_stream`: a one-step Focus, a
  plain `generate` step (no block, requirement, store op or hand-off), not a bound run, LocalOnly, and
  not crisis-flagged (shown whole with its resources, Jason's ruling). Decided by shape, never by Focus
  id. `step_streams` gives a local reply's stream to a local step only and API Chat's to a hosted one.
- ANY LATER STEP THAT REWRITES, HOLDS BACK OR ADDS TO the reply must make the run ineligible: words
  that were shown are never retracted (decisions.id=883).
- EVENTS (`message-delta`, main window only): `start` before the model call, `delta`, then `end`
  {complete, failed, cancelled}. Every start gets an end. A second start clears the text. Deltas are
  batched by hosted_stream's Coalescer (50 ms or 2 KiB).
- MEMORY ONLY. The registry holds the text so far until the run drops its handle; `get_reply_stream`
  (session, owner only) gives it to a pane that opens part way. A key leave mutes the account's streams.
  Reply text goes in no log, error, Debug output or browser storage.
- THE ROW. The executor writes the whole text to the chat row before `end`; a stopped reply is kept
  'cancelled', a broken one 'cut'. finalize_chat_reply never writes failure text over a non-empty,
  non-error row. A crash or quit keeps no partial text (Jason's ruling): the row is empty, the run is
  'paused', and the pane says it didn't finish.
- STOP (`cancel_chat_stream`) trips the stream token: it ends the wait for the inference slot, closes
  the connection (which stops the model) and ends the run as a user stop, with no failure message,
  retry or saved output. The model reads the partial reply on the next turn.
- TIMES in outputs.extra_metadata, for a streamed reply that completed: first_words_ms (from
  send_message's entry), model_first_words_ms, load_ms, output_tokens, generation_ms. A stopped or cut
  reply leaves an info log line with numbers and the model tag only.
- FRONTEND. useReplyStream is the pane's one listener (buffers by run id; snapshot, then pieces from
  next_seq; a run that ends while not shown is dropped, the saved row covers it); start and end draw at once, words once per frame. The transcript follows only while its end
  is read (END_SLACK). The words are not a live region; one hidden output announces start and end.
