---
paths:
  - "src-tauri/src/chat_search/**"
  - "src-tauri/src/commands/chat_search.rs"
  - "src-tauri/src/persistence/chat_search_store.rs"
  - "src-tauri/schema/messages_009.sql"
  - "src-tauri/schema/messages_010.sql"
  - "frontend/src/navShell/ChatSearch*.tsx"
  - "frontend/src/chat/openAtMessage.ts"
---

## Search of past chats (items.id=1098, decisions.id=1014 point 2)

In Library > Chat History, for the chosen Persona only. Two groups, never merged: messages with the
words typed (every word, else any word), then messages that may mean the same, without repeats.

### Rules that must hold
- One Persona, one account. Each search command runs require_session, require_persona_of and a writer
  lease; every query also names the Persona and takes listed (not archived) chats, rows with text
  that are not failure notices (chat_search_store::SEARCHABLE).
- No query, message, excerpt or vector in any log or error. A failed search answers
  `chat_search_failed`.
- Index and vectors live only in the encrypted messages.db. Triggers remove a message's index row and
  vectors when it is deleted or its text changes.
- Excerpts cannot be selected. Copying happens in the opened chat, where every copy is reviewed.
  Selectable result text would need the four copyReview pieces (copy-review.md).
- Nothing found by search is put into a chat.
- messages_fts is keyed on the implicit rowid of messages: nothing may VACUUM a database in place
  (a scan test).

### The search model
- curated_models::SEARCH_MODEL_TAG (embeddinggemma:latest, 768 numbers, Gemma Terms of Use), pinned.
  Not curated, no providers row, so never offered as a chat model. Optional: downloaded only from the
  panel that shows name, maker, size and terms (commands/model_install.rs).
- The panel's two licence addresses open in the default browser through open_chat_search_terms: the
  screen names a page, Rust holds the address.
- Removing it removes the signed-in account's vectors; the indexer removes another account's when that
  account is next unlocked. "Not now" is kept per account in instance_config.
- Prompts and pieces are chat_search/meaning.rs, as measured. A change to either or to the model
  changes the mark, and vectors of another mark are rebuilt.

### Indexer (chat_search/indexer.rs, main.rs task "chat_search_index")
- Always last: starts after 10 quiet seconds; not while a reply, run, ingest, web search detection,
  nightly pass or held inference slot. It never takes the inference slot. A new kind of background
  model call goes in `other_background_work` (items.id=1099's is not there yet).
- Drops its request within 100 ms when any of those starts, on lock, sign-out and key rotation. One
  batch holds one Sweep lease and reads the key fresh.
- With no model installed, each Persona's database is opened and cleared once per unlocked account,
  then left alone; one that could not be cleared is tried again. The task then looks once a minute.
  A model that has arrived waits out a full quiet period before anything is sent.
- A piece the model refuses gets an empty vector and is not asked for again. At most 64 pieces of a
  message are indexed.

### Search by meaning
- No score cut-off: the measurement found none that separates right from wrong, so the second group
  shows something whenever there are vectors. "Nothing found." only when both groups are empty.
- Every vector of the Persona is read and compared per search (about 3 KB a piece).

### The screen
- Each group lists a chat once (by id, chatGroups.ts), in the order of its best hit; 5 chats, then
  "Show more"; 3 messages of one chat, then "Show more".
- An excerpt is shown through plainExcerpt.ts: Markdown marks off, still plain text. Lines reach the
  screen already joined, so a list mark between two plain words stays.
- "Remove the search download" and "Set up search by meaning" stand below the chat list; the one
  ChatSearchDownload draws them there through `footer`.
- A failed search says so (chatSearchAlert.ts), except while the chats file is damaged: then it adds
  no alert, and HistoryScreen's "nothing can be shown here" line stays under the box. It is told by
  the kind of the chat list's error (isDamagedFileText), not by the search's own code (items.id=1090).

### Quality check
tests/fixtures/chat_search_set.json (made up, 194 messages, 56 searches) through the app's indexer and
command: `chat_search::quality`, ignored, needs a real model (command in the file). Measured
2026-12-25: first 45/56, top five 55/56, long 9/10. Run it after a change to pieces, prompts, model
or ranking.
