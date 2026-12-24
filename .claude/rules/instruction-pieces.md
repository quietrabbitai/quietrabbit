---
paths:
  - "src-tauri/src/conductor/instruction_pieces*.rs"
  - "src-tauri/block_data/instruction_pieces.json"
  - "app/core_artifacts/focuses/quick-ask.focus"
  - "src-tauri/tests/fixtures/instruction_pieces_cases.json"
  - "scripts/instruction_pieces/**"
---

## Instruction pieces of a local chat (items.id=1078, decisions.id=1008)
A local chat call starts with pieces chosen by CODE, never by a model. The same user
messages give the same pieces.
- HOW A STEP GETS THEM. Its template names {instruction_pieces}. Nothing depends on a
  Focus id (plain chat is quick-ask today). render_prompt (local) alone fills the token;
  render_prompt_with_disclosure never does (decisions.id=1008 point 8: local calls only),
  and tests pin both. The layout that was measured is: the picked texts one per line, the
  items.id=939 line, a blank line, the conversation.
- NO SPECIFIC EXAMPLES IN A PIECE (Jason, 2026-12-23): a piece says what to do in general
  words; an example that does not apply to the message leaks into replies. This holds for
  every later change of a piece.
- THE PICK (conductor/instruction_pieces.rs, pure). core always. lookup when the LATEST
  user message holds an asking or changing-fact word AND no user message in the window is
  pasted material: over 1,000 characters (web search's MAX_TURN_CHARS) or holding
  http://, https:// or www. write when the latest holds a writing word; in a message over
  1,000 characters only where the word starts in the first or ends in the last 300.
  Nothing marks pasted search results, so the paste rule stands in for "an approved search
  result is in the chat" (Jason's ruling). Limits: a short paste with no address still
  gets lookup; one shared link turns lookup off until it leaves the window.
- THE DATA (block_data/instruction_pieces.json): piece texts with name and version, and
  the word lists. They are the tested ones. Change a text or a list only when the
  measurement shows the new one is better, and raise the version. The lists have known
  false triggers ("Which SD card for my camera?" gets write), pinned in the tests.
- THE RECORD. StepProducer.instruction_pieces -> outputs.extra_metadata
  "instruction_pieces": names and versions, never text. A failed or stopped reply records
  nothing. Checkpoints do not write the producer, so a resumed run has the same gap.
- THE BRIEF LINT (tests/focus_files.rs) counts the core piece's text for a template that
  names the token; the other pieces are conditional and carry no constraint.
- LETTERS are judged by whether they are complete, not by their length.
- ACCEPTED (2026-12-23): llama3.2:3b often answers a web-address chat, or a lookup plus
  writing request, with a bare refusal. Plain chat never selects it.
- TRIED AND REVERTED (2026-12-23): a write version 2 ("write what is missing in square
  brackets") with a lookup_write piece replacing lookup beside write. It got letters written
  for lookup-plus-writing requests, but llama3.1:8b then asked for an email address instead
  of writing the rail refund email (3 of 6). Do not ship it again without a measurement.
  The failure came with write version 2: the rail request is writing only, so lookup_write
  was not sent with it.
- TRIED AND REVERTED (2026-12-23): write version 3 (version 1 without its examples) beside
  the lookup_write piece (core, write, lookup_write, no lookup piece). Every mark passed on
  llama3.1:8b, the rail email included; llama3.2:3b wrote a text for 1 of 12 replies to the
  two earlier lookup-plus-writing cases (mark: 2). Commit 8ad841e holds it. A lookup_write
  wording without "never a value" stated invented opening hours as fact: do not drop it.
- THE HIDDEN-DETAILS PIECE is not shipped (parked until something makes numbered markers).
- MEASUREMENT: conductor/instruction_pieces_measure.rs (ignored; its header has the
  command) on the bundled sidecar, on ports 21460-21463, over
  tests/fixtures/instruction_pieces_cases.json; scored by
  scripts/instruction_pieces/score.py. llama3.2:3b is reached by a test-only task type
  override: plain chat never selects it in the app (select_model gives its task type
  llama3.1:8b).
