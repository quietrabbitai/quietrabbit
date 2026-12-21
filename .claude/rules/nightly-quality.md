---
paths:
  - "src-tauri/src/conductor/nightly_quality.rs"
  - "src-tauri/src/conductor/nightly_quality_tests.rs"
  - "src-tauri/src/conductor/nightly_batch.rs"
  - "src-tauri/src/persistence/quality_score_store.rs"
  - "src-tauri/schema/shared_055.sql"
  - "src-tauri/schema/outputs_021.sql"
---

## Nightly quality pass (items.id=593, items.id=52 Part 2, decisions.id=847 and 848)
A local model judges recent outputs and records one score per output in that Persona's
outputs.db (model_quality_scores, source `nightly_judge`). No card, no message. Nothing leaves
the device: the judge is always a local model through OllamaClient.
- WHEN (conductor/nightly_quality.rs may_run): the day's pass is owed (after
  instance_config.nightly_batch_hour; fire late, never skip); a data key is resident; the account's
  writer gate is Open with no reply or Focus run lease live and no key rotation; the user has
  been inactive 3 minutes (auth_sessions.last_active_at); llama3.1:8b or qwen2.5:7b is
  installed and not turned off. Otherwise the tick returns quietly. Never an error to the user.
- DONE FOR THE DAY (items.id=1072): decided per account on every tick, from that account's own
  outputs.db (20 verdicts today or nothing left to judge). NOTHING IS STORED: no key in shared.db
  (decisions.id=862) and none in the keys database. The instance_config.quality_pass_done_at row
  that shared_055.sql created is written and read by nothing.
- RESIDENCY: the tick notes the epoch the account is resident under when it starts and checks it
  again before each write; a sign-out, a lock or a new key during the judge call drops the verdict.
- LIMITS: 20 outputs a day per account, 2 per 300 s tick, outputs from the last 7 days only,
  each output judged once (selection and insert both refuse a second nightly score, and the
  selection skips a dropped one). An output that failed to get a verdict twice is left out
  before the limit of 20, so it cannot hide newer outputs.
- WHAT THE JUDGE SEES: the head and tail of the output, about 6000 characters (a cut is
  recorded as truncated), the task type and the request (1000 characters). Never the model or
  provider that produced it. RUBRIC is pinned by a digest test: a change bumps RUBRIC_VERSION.
- WHAT IS STORED: quality (1 to 5 mapped to 0 to 1), judge model, confidence, low_confidence,
  self_assessed, truncated, rubric version, output id. The judge's reasons are never stored or
  logged.
- DROPS: a verdict below confidence 0.6 is no score. It is persisted in that Persona's
  outputs.db (nightly_judge_drops: output id, judge model, confidence, time; outputs_021.sql,
  deleted with its output) and the output is never retried. The marker is not a
  model_quality_scores row and never counts as a score or a rated run. A dropped verdict does
  count toward the 20 a day, as a scored one does, so the cap bounds verdicts, not only scores.
  An unreadable or failed answer writes nothing and does not count (at most two tries per
  output per app session).
- LEASES: a Sweep lease for each account-store read and each write, never held across a judge
  call. The judge call runs under the scheduler's inference slot at Background priority,
  waited for 2 s at most.
- GROUPING (condition a): scores group by the producer's provider_id AND model_id
  (StepProducer::provider_id; None for a local model). Two providers serving one model id are
  two groups.
- WRITING ASSISTANT (condition b): the recorded producer is the LAST model step of the run
  (items.id=592). For Writing Assistant that is the voice pass (quick_voice, draft_voice,
  revise_voice), so its scores measure the voice model, not the model that drafted.
- NO ROUTING (condition c): nightly scores are never copied into model_capabilities and nothing
  reads them to choose a model. Only nightly_quality.rs and quality_score_store.rs name
  model_quality_scores in production code; a source scan in nightly_quality_tests.rs holds it.
  A new reader needs a decision first.
