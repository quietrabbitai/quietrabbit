// Real chat/transcript component -- the thing behind MiddleZone's chatPane
// prop, replacing the placeholder <p> stubs previously in NavShell.tsx's
// personaHub branch and CloudChatAccessPane.tsx's conversation pane. One
// component for both (items.id=501 slice 3 removed the gate3Track flag, the
// only behavioral difference, along with the per-reply review it fed).

import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import { SearchCard } from '../webSearch/SearchCard'
import { enterSends, inputRows, keepsEnd } from '../webSearch/webSearchRules'
import { useTranslation } from 'react-i18next'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import {
  commands,
  type AutoResolvedSpan,
  type MessageInfo,
  type PendingCrossPersonaFact,
} from '../bindings'
import { FocusToolsSlot } from '../focusTools/FocusToolsSlot'
import { CrossPersonaConfirmModal, type CrossPersonaFactDecision } from './CrossPersonaConfirmModal'
import {
  classifyRunStatus,
  emptyReplyNotice,
  isIncompleteReply,
  findInFlightAssistantMessage,
} from './lateReplyRecovery'
import { atEnd, canStop, replyNews, type ReplyNews } from './replyStream'
import { useReplyStream } from './useReplyStream'
import { cancelRetryWait } from './retryWait'
import { useRetryWait } from './useRetryWait'
import {
  finalFailureStore,
  noticeFor,
  type ResumeBaseline,
} from './finalFailure'
import { useFinalFailures } from './useFinalFailure'
import { FinalFailureNotice } from './FinalFailureNotice'
import { findLastCopyableReply } from './copyLastResponse'
import { selectionTouches, watchTranscriptSelection } from './transcriptSelection'
import { applyAllCopyDecisions, COPY_REVIEW_RUN_ID_PREFIX } from './copyDecisions'
import { devSimulatedCopyFlag } from './devSimulatedCopyFlag'
import {
  PrivacyGuardianModal,
  type ConsentRequestPayload,
  type ElementDecision,
} from '../cloudChatAccess/PrivacyGuardianModal'
import { latestReads, sendGuard as newSendGuard, type ReadToken } from '../lib/reads'
import './ChatPane.css'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'
import { StrategyChooser } from '../runPlan/StrategyChooser'
import { PlanApprovedChip } from '../runPlan/PlanApprovedChip'
import { RunStopNotice } from '../runPlan/RunStopNotice'
import { parkEndsWriting, mayOfferLocal, stopActions, type StopAction } from '../runPlan/planStops'
import {
  codeRowRunIds,
  codeRowText,
  findParkedRun,
  followPlan,
  isActiveStatus,
  isNewReply,
  localCanHelp,
  parkCandidates,
  replyRow,
  RunMoves,
  startedAgain,
} from '../runPlan/parkedRun'
import { onReviewDeclined } from '../stepReview/declined'
import * as chatApi from '../runPlan/parkedRunApi'
import type { CardKind } from '../runPlan/planCards'
import { getRunPlan, simulatedSendNeedsPlan } from '../runPlan/runPlanApi'

export interface ChatPaneProps {
  /** Matches MiddleZone's own contextKey prop verbatim -- the caller-owned
   *  transcript identity MiddleZone's doc comment says it does not own. */
  contextKey: string
  userId: string
  personaId: string
  focusId: string
  /** Lets the caller compute MiddleZone's isGenerating prop for real,
   *  replacing today's hardcoded false at both call sites. */
  onGenerating?: (isGenerating: boolean) => void
  /** items.id=359 (decisions.id=731): when true, renders only a minimal
   *  floor -- QR's mark, the latest assistant response as a snippet, and
   *  the existing entry bar below (kept mounted and focusable either
   *  way) -- instead of the full transcript. Driven by the caller
   *  (CloudChatAccessPane), never by this component's own state: this
   *  component owns message data, not the layout decision of whether
   *  Cloud Chat currently has focus. Omitted/false renders exactly
   *  as before this prop existed. */
  collapsed?: boolean
  /** Fires when the collapsed strip is clicked, or its entry input
   *  receives focus while collapsed -- the caller re-expands and returns
   *  whichever provider was active back to loaded (decisions.id=731's
   *  symmetric transition). Ignored when collapsed is false/omitted. */
  onExpand?: () => void
  /** items.id=501 slice 2: true while a flagged copy's Privacy Guardian
   *  modal is open. The caller hides any native provider pane while it is,
   *  because a native pane draws above the webview and would cover the modal. */
  onCopyModalOpenChange?: (open: boolean) => void
  /** items.id=685: the Persona's name while the account has only this one, else
   *  null. Named in a second line under the empty transcript's notice. */
  firstUseName?: string | null
}

/** Hand-declared, not generated: RunStatusPayload (conductor/lifecycle.rs)
 *  is emitted via AppHandle::emit(), not returned/accepted by any
 *  #[tauri::command] -- tauri-specta's collect_commands! only walks types
 *  reachable from the registered command surface, so specta::Type on the
 *  Rust struct alone doesn't get it into bindings.ts. This codebase has no
 *  typed-event registration (no collect_events!/mount_events anywhere) to
 *  fix that with; adopting tauri-specta's separate Event system for one
 *  payload was judged out of proportion for this item. Keep this in sync
 *  by hand with RunStatusPayload's field list if that struct changes. */
interface RunStatusPayload {
  focus_run_id: string
  status: string
  current_step: number
  total_steps: number
  step_display_name: string | null
  step_content: string | null
  /** R1 crisis-handling floor (items.id=297): mirrors RunResult's field of
   *  the same name (conductor/lifecycle.rs). Some(...) only on the same
   *  "failed"/"awaiting_user" emit that accompanies a crisis-flagged run's
   *  cloud_frontier pause or step failure -- mutually exclusive with step_content in
   *  practice. */
  crisis_resource_block: string | null
  /** Cross-Persona entity_facts omitted from this run's context
   *  (decisions.id=815, items.id=27) -- declined, or caught by the
   *  documented pre-send-query/INITIALIZE-read race decisions.id=639
   *  accepts. Empty when nothing was omitted. No field_value, matching
   *  PendingCrossPersonaFact's own no-raw-values convention -- this only
   *  ever drives a generic notice, never names the actual value withheld. */
  provenance_omissions: OmittedCrossPersonaFact[]
  /** items.id=735 (decisions.id=883): Gate 2 found a withheld personal value
   *  in the just-completed step's reply. Non-blocking: the reply is intact
   *  and the run continues. Set (true) only on the step-completion emit of a
   *  flagged step; null/absent otherwise (commands/consent.rs's raw emit
   *  never sends it). Nothing renders it yet. */
  personal_flagged?: boolean | null
  /** items.id=735: the flagged reply's disclosure-log entry could not be
   *  written. true only alongside personal_flagged. */
  audit_unavailable?: boolean | null
  /** items.id=904: the registered park code (spend/codes.rs) of the step that
   *  just parked this run. Set only on the "awaiting_user" emit that follows a
   *  park; null/absent on every other emit (commands/consent.rs's raw emit
   *  never sends it). A code, never text: the stop notice maps it to its own
   *  copy and never shows it. */
  park_code?: string | null
  /** items.id=902: guarded rows this pass passed over. Diagnostics only: no screen
   *  shows a step total. Absent on commands/consent.rs's raw emit. */
  skipped_steps?: number
}

/** Hand-declared, same convention as RunStatusPayload above -- mirrors
 *  conductor/types.rs::OmittedCrossPersonaFact, which is likewise only
 *  reachable via the run-status-update event, not any #[tauri::command]. */
interface OmittedCrossPersonaFact {
  field_name: string
  sensitivity: string
  origin_persona_id: string | null
}

/** Hand-declared, same convention/rationale as RunStatusPayload above --
 *  matches MessageContentReadyPayload (commands/messages.rs). items.id=320:
 *  the only reliable "safe to re-fetch now" signal. Every run-status-update
 *  status (including "awaiting_feedback") is emitted from inside
 *  execute_full_inner()/cleanup(), which completes and returns well before
 *  send_message's background backfill task even starts -- so no status on
 *  that event can be trusted to mean "list_messages will now show real
 *  content." This event is emitted unconditionally, once, only after that
 *  backfill attempt (success, crisis block, cloud_frontier/gate3 draft, or genuinely
 *  nothing to backfill) has finished. */
interface MessageContentReadyPayload {
  focus_run_id: string
  message_id: string
}

/** items.id=320 fallback safety net: covers a missed/lost
 *  "message-content-ready" event (app restart mid-run, IPC hiccup, the
 *  backend's own bounded DB-write timeout) that the event listener alone
 *  wouldn't recover from. Poll interval and overall cap are starting points
 *  -- comfortably clear of the ~2s extraction-pass gap observed in repro,
 *  with margin for slow-system contention. */
const CONTENT_POLL_INTERVAL_MS = 2000
// items.id=587: no longer a hard give-up point -- see the pollTimeoutId
// handler below. This is purely "how long before the informational banner
// first appears," so the original margin still applies unchanged.
const CONTENT_POLL_TIMEOUT_MS = 25000

// items.id=416 (decisions.id=766): speed-conditional copy-review UX
// constants. EMPIRICALLY MEASURED 2026-09-04 against this app's real
// installed webkit2gtk-4.1 2.52.6 (confirmed via `pacman -Q webkit2gtk-4.1`
// -- the Rust `webkit2gtk` crate version 2.0.2 in Cargo.lock is an unrelated
// binding-crate version, not the engine): a throwaway diagnostic screen
// swapped into main.tsx (reverted immediately after) ran
// navigator.clipboard.writeText() at increasing delays after a real click
// gesture, in the actual running dev window. Result: PASS through 4900ms,
// FAIL (NotAllowedError) at 5000ms -- i.e. this webkit2gtk build's real
// transient-activation window is essentially the commonly-cited ~5s
// Chromium/Firefox figure, NOT the ~1s-class WebKit-family failure this
// item's own research had flagged as a real risk (that risk does not
// materialize on this engine/version). REVEAL_THRESHOLD_MS +
// COPY_REVIEW_MIN_HOLD_MS (825ms total) has wide headroom under the ~4.9s
// real deadline as a result -- the tight coupling decisions.id=766 worried
// about does not bind here.
/** Below this, no "Scanning..." indicator shows at all -- Nielsen's
 *  ~0.1s "feels instantaneous" threshold, converged on ~140-200ms by
 *  several independent 2024-2026 UX sources as the point below which a
 *  loading indicator is pure noise. */
const COPY_REVIEW_REVEAL_THRESHOLD_MS = 175
/** Once "Scanning..." is shown, it stays up at least this long before
 *  flipping to the outcome -- prevents a several-frames-only flash reading
 *  as a glitch rather than information. */
const COPY_REVIEW_MIN_HOLD_MS = 650
/** How long a resolved outcome (passed/blocked/needs-review/failed) stays
 *  visible before auto-clearing back to idle. */
const COPY_REVIEW_DISPLAY_HOLD_MS = 2500
/** Gap 2 (transient activation expiry): rather than waiting out the full
 *  PF_TIMEOUT_SECS=10 backend budget only to fail anyway, give up and
 *  surface "Copy failed" once this elapses -- gives the scanning UI a
 *  clean, honest place to terminate. Set with a ~20% safety margin below
 *  the empirically measured ~4900ms real pass/fail boundary (see comment
 *  above) -- not the full measured ceiling, since gate3's own remaining
 *  network/processing time still has to fit inside this budget too. */
const COPY_REVIEW_TRANSIENT_ACTIVATION_CAP_MS = 4000

/** Where a copy review started: the native copy event (Ctrl+C / right-click)
 *  or the "Copy last response" button. Native copies report in the
 *  transcript; button copies report on the button itself (no separate
 *  notice slot, and the compact floor has no transcript at all). */
type CopySource = 'native' | 'button'

type CopyReviewState =
  | { phase: 'idle' }
  | { phase: 'scanning'; source: CopySource }
  | { phase: 'passed'; source: CopySource }
  | { phase: 'blocked'; source: CopySource; message: string | null }
  | { phase: 'failed'; source: CopySource }
  /** items.id=501 slice 2 (decisions.id=846 addendum Q2): the copy review
   *  flagged something. The Privacy Guardian modal is open; `text` is the
   *  stored copy (completion uses it, NOT a re-run -- a re-run mints a new
   *  review key, so the decisions would not be found). `payload` is null for
   *  the instant between the command returning and the consent_request event
   *  arriving (the modal shows its scanning state). Cancelling returns to
   *  idle without touching the clipboard. */
  | {
      phase: 'awaiting-consent'
      source: CopySource
      text: string
      payload: ConsentRequestPayload | null
      /** Spans gate3 resolved silently from a prior/standing decision --
       *  not in `payload`, but their decisions apply to the copied text too. */
      autoResolved: AutoResolvedSpan[]
    }

export function ChatPane({
  contextKey,
  userId,
  personaId,
  focusId,
  onGenerating,
  collapsed = false,
  onExpand,
  onCopyModalOpenChange,
  firstUseName = null,
}: ChatPaneProps) {
  const { t } = useTranslation()
  const [messages, setMessages] = useState<MessageInfo[]>([])
  const [loadError, setLoadError] = useState<string | null>(null)
  const [draft, setDraft] = useState('')
  const [searchRound, setSearchRound] = useState(0)
  const [sendError, setSendError] = useState<string | null>(null)
  /** items.id=904 (PLAN_904 D3 A): the run plan chooser, open for a send that answered
   *  plan_required (the turn is re-sent once approved) or for a parked run's stop notice
   *  (the run is resumed once approved). */
  const [planRequest, setPlanRequest] = useState<
    | { kind: 'send'; text: string }
    | { kind: 'resume'; runId: string; autoLocal: boolean }
    | null
  >(null)
  /** items.id=904: the approval made in this chat view, shown as a chip. */
  const [planApproved, setPlanApproved] = useState<{
    kind: CardKind
    ceiling: bigint | null
    oneTimeChat: boolean
  } | null>(null)
  /** items.id=904 (design S6): the run of this chat that parked, with its code. */
  const [runStop, setRunStop] = useState<{ runId: string; code: string } | null>(null)
  const [runStopBusy, setRunStopBusy] = useState(false)
  /** items.id=1068: finished runs (never asked about again) and what the run events
   *  said while a parked-run read was under way. */
  const [settledRuns] = useState(() => new Set<string>())
  const [runMoves] = useState(() => new RunMoves())
  /** items.id=1068: the run statuses this chat knows (events, one read per parked-code
   *  row), the parks seen, and a run that started again and is still to be followed. */
  const [runStatuses, setRunStatuses] = useState<Record<string, string>>({})
  const [seenParkedRuns] = useState(() => new Set<string>())
  const [followRunId, setFollowRunId] = useState<string | null>(null)
  /** items.id=416: state machine for the native-copy Gate3 review UX --
   *  see the CopyReviewState/COPY_REVIEW_* constants above this component. */
  const [copyReview, setCopyReview] = useState<CopyReviewState>({ phase: 'idle' })
  const copyReviewClearRef = useRef<number | null>(null)
  /** A copy-review consent_request payload that arrived before the copy
   *  command returned (the event is emitted from inside gate3, before the
   *  command's own response) -- consumed when the copy moves to
   *  awaiting-consent. */
  const copyPayloadRef = useRef<ConsentRequestPayload | null>(null)

  const [activeRunId, setActiveRunId] = useState<string | null>(null)
  const [liveStepDisplayName, setLiveStepDisplayName] = useState<
    string | null
  >(null)
  const [liveContent, setLiveContent] = useState('')
  /** items.id=817: the "waiting to retry" row of the active run, if a hosted
   *  retry is waiting. Replaces the live step label while it shows. */
  const { row: retryRow, providerName: retryProviderName } = useRetryWait(activeRunId)
  /** items.id=831: which failed replies are a final failure (the backend says
   *  so with a `final-failure` event). The notice offers Try again on them. */
  const finalFailureOf = useFinalFailures()
  /** items.id=831: set by Try again, from the click until the resumed run ends.
   *  The failure sentence still in the reply row is hidden meanwhile, and the
   *  content polls below must not take it for the new reply. A ref as well as
   *  state: the effect below that polls reads it without re-subscribing. */
  const [resuming, setResuming] = useState<ResumeBaseline | null>(null)
  const resumingRef = useRef<ResumeBaseline | null>(null)
  const [tryAgainError, setTryAgainError] = useState<{ runId: string; message: string } | null>(
    null,
  )
  /** The run whose Cancel was clicked (the button then reads "Cancelling…"). */
  const [cancellingRunId, setCancellingRunId] = useState<string | null>(null)
  const [retryCancelError, setRetryCancelError] = useState<{
    runId: string
    message: string
  } | null>(null)
  const [elapsedSeconds, setElapsedSeconds] = useState(0)
  /** items.id=320: set once the CONTENT_POLL_TIMEOUT_MS fallback elapses
   *  with the placeholder row still empty -- surfaces a visible notice
   *  instead of silently leaving a blank bubble forever. items.id=587: no
   *  longer terminal -- polling keeps going past this point (see the
   *  pollTimeoutId/pollIntervalId effect below), so this is purely
   *  informational and gets cleared the moment real content arrives. */
  const [contentTimedOut, setContentTimedOut] = useState(false)
  /** items.id=587: focus_run_ids confirmed dead (classifyRunStatus ===
   *  'dead' -- failed or cancelled) whose placeholder is still empty.
   *  Rendered as a plain "didn't finish" fallback in place of the empty
   *  content for that row (see the message-list render below) -- scoped to
   *  this mount, same lifetime as every other live-tracking state here;
   *  re-derived fresh (via the mount effect's own status check) if the
   *  user leaves and comes back. */
  const [deadRunIds, setDeadRunIds] = useState<Set<string>>(new Set())
  const elapsedIntervalRef = useRef<number | null>(null)

  /** Cross-Persona export confirmation (decisions.id=546/639/815,
   *  items.id=27): per-Persona, per-session (never persisted) bookkeeping of
   *  which entity_facts.id values this user has already answered -- keyed
   *  by personaId, not reset on a Persona switch (this component isn't
   *  remounted for one -- see CloudChatAccessPane.tsx's `{personaId ? <ChatPane
   *  .../> : ...}` branch), only ever cleared by this component unmounting
   *  (logout), matching KeyRegistry's own clear-on-logout lifetime. Declines
   *  are remembered too, so declining a fact once doesn't re-prompt on every
   *  following send -- if that's not the wanted behavior, drop the
   *  declinedFactIdsRef half and always re-offer declined facts instead. */
  const confirmedFactIdsRef = useRef<Map<string, Set<string>>>(new Map())
  const declinedFactIdsRef = useRef<Map<string, Set<string>>>(new Map())
  /** null = no confirmation prompt showing. Non-null = the facts newly
   *  pending as of the most recent pre-send query, awaiting a decision. */
  const [pendingCrossPersonaFacts, setPendingCrossPersonaFacts] = useState<
    PendingCrossPersonaFact[] | null
  >(null)
  /** Resolves the in-flight resolveCrossPersonaConfirmation() promise once
   *  the modal above is answered -- null (cancelled) aborts the send. */
  const crossPersonaResolverRef = useRef<((decisions: CrossPersonaFactDecision[] | null) => void) | null>(
    null,
  )
  /** Set when the most recent run's run-status-update carried a non-empty
   *  provenance_omissions -- the race/decline case decisions.id=815's
   *  live-signal requirement covers (see this item's plan). */
  const [provenanceOmitted, setProvenanceOmitted] = useState(false)
  /** Set when getPendingCrossPersonaConfirmations itself fails (network/IPC
   *  error, not a user decision) -- previously only a console.warn, invisible
   *  to the user. Fail-open behavior is unchanged: the send still proceeds
   *  with whatever was already confirmed this session; this only makes that
   *  fallback visible instead of silent. Cleared on the next send attempt,
   *  same convention as sendError. */
  const [crossPersonaCheckError, setCrossPersonaCheckError] = useState<string | null>(null)
  /** Handoff 4 task 16. One token per chat (contextKey, Persona, user): it
   *  goes stale when the chat changes, so a late answer for the old chat --
   *  its transcript (FE-2) or a send's reply (FE-4) -- is dropped instead of
   *  painted onto the new one. */
  const [chatReads] = useState(latestReads)
  const chatTokenRef = useRef<ReadToken | null>(null)
  /** At most one send at a time (FE-3): a second Enter while the first is
   *  still checking or sending does nothing. */
  const [sendGuard] = useState(newSendGuard)
  const [sending, setSending] = useState(false)

  const isGenerating = activeRunId !== null
  // items.id=1080: the reply being written, when this run shows its words as
  // they arrive. null for a run that answers whole.
  const streamed = useReplyStream(activeRunId)
  const streamedText = streamed?.text ?? ''
  const shownContent = liveContent || streamedText
  const news = replyNews(streamed)
  const [replyTold, setReplyTold] = useState<ReplyNews | null>(null)
  // Kept after the run ends, so the last thing told is not taken back.
  if (news !== null && news !== replyTold) setReplyTold(news)
  /** The run whose Stop was clicked, and why a Stop did not work. */
  const [stoppingRunId, setStoppingRunId] = useState<string | null>(null)
  const [stopError, setStopError] = useState<{ runId: string; message: string } | null>(null)
  /** Whether the transcript is being read at its end, so it follows new words. */
  const followEndRef = useRef(true)
  // items.id=831: Try again's bookkeeping counts only while its run is the
  // active one; once the run has ended (a reply, or a new failure, is in the
  // reply row) nothing is being replaced any more.
  const resumingNow = resuming !== null && resuming.runId === activeRunId ? resuming : null

  useEffect(() => {
    onGenerating?.(isGenerating)
  }, [isGenerating, onGenerating])

  // items.id=939: leaving a chat ends its web search card and any detection.
  useEffect(
    () => () => {
      if (focusId === 'quick-ask') void commands.dismissWebSearch(personaId, contextKey)
    },
    [personaId, contextKey, focusId],
  )

  // Re-fetch on mount / contextKey change -- MiddleZone won't remount this
  // component for a contextKey change on its own (see this component's own
  // header comment), so re-fetching on identity change is this component's
  // job, not MiddleZone's.
  useEffect(() => {
    setSendError(null)
    setPlanRequest(null)
    setPlanApproved(null)
    setRunStop(null)
    setRunStatuses({})
    setFollowRunId(null)
    setCrossPersonaCheckError(null)
    setActiveRunId(null)
    setLiveContent('')
    setLiveStepDisplayName(null)
    setContentTimedOut(false)
    setDeadRunIds(new Set())
    setProvenanceOmitted(false)
    setReplyTold(null)
    setStopError(null)
    followEndRef.current = true
    // G5-6: a cross-Persona prompt raised for the chat being left is
    // answered as cancelled, which stops that send and keeps its draft.
    crossPersonaResolverRef.current?.(null)
    setPendingCrossPersonaFacts(null)

    const read = chatReads.begin()
    chatTokenRef.current = read
    const mountRecheckTimeoutIds: number[] = []

    setLoadError(null)
    chatApi.listMessages(personaId, contextKey).then(
      (result) => {
        if (read.stale) return
        if (result.status === 'ok') {
          setMessages(result.data)
          // items.id=587 (late-reply recovery): a fresh mount has no way to
          // know a run is still in flight for this context_key except by
          // noticing the signature a not-yet-backfilled placeholder leaves
          // behind (findInFlightAssistantMessage). But that signature alone
          // isn't enough -- it also matches a run that crashed, was killed,
          // or is paused at a consent/Gate3 step (whose placeholder is
          // intentionally still empty; that has its own UI elsewhere). A
          // real run_status check (classifyRunStatus) is required before
          // resuming: only 'active' plugs into the existing polling/
          // listener effect below (the same way handleSend's own post-send
          // setActiveRunId does, so reopening a chat via History while its
          // reply is genuinely still generating shows "Generating..." and
          // picks up the real content the moment it arrives); 'dead' marks
          // the row to render a plain "didn't finish" fallback instead;
          // 'inactive' (paused/awaiting_*/complete/unknown) does nothing --
          // left exactly as today's pre-existing rendering already handles
          // it.
          const inFlight = findInFlightAssistantMessage(result.data)
          if (inFlight?.focus_run_id) {
            const runId = inFlight.focus_run_id
            const inFlightId = inFlight.id
            chatApi.getRunStatus(runId,personaId).then((statusResult) => {
              if (read.stale) return
              const status = statusResult.status === 'ok' ? statusResult.data : null
              const runClass = classifyRunStatus(status)
              if (runClass === 'active') {
                setActiveRunId(runId)
                return
              }
              // Grace-retry guard (live-confirmed 2026-10-03): confirmed
              // against the actual backend ordering (conductor/lifecycle.rs)
              // that cleanup() always writes focus_runs.status to its
              // terminal value and that write is awaited BEFORE
              // execute_full()/resume_execution() returns -- which is
              // BEFORE send_message's background task even calls
              // finalize_chat_reply (messages.rs), the thing that actually
              // writes this run's content. So this status read can land
              // terminal while the content write is still moments away, on
              // a success just as much as a failure -- not a rare race, a
              // guaranteed ordering. A single immediate re-check isn't
              // enough margin (confirmed live: a real 2500+-char reply was
              // still missing a beat later against an earlier,
              // single-recheck version of this guard). Retry a few times,
              // spaced out, before concluding anything -- only 'dead'
              // (failed/cancelled) ever marks the row as not finished;
              // 'inactive' (overwhelmingly "complete" read a beat early)
              // just stops trying and leaves today's pre-existing
              // empty-bubble rendering alone, same as it always has.
              const MOUNT_RECHECK_ATTEMPTS = 3
              let attempt = 0
              const tryContent = () => {
                if (read.stale) return
                chatApi.listMessages(personaId, contextKey).then((recheck) => {
                  if (read.stale) return
                  if (recheck.status === 'ok') {
                    const freshRow = recheck.data.find((m) => m.id === inFlightId)
                    if (freshRow?.content) {
                      setMessages(recheck.data)
                      return
                    }
                  }
                  attempt += 1
                  if (attempt < MOUNT_RECHECK_ATTEMPTS) {
                    mountRecheckTimeoutIds.push(
                      window.setTimeout(tryContent, CONTENT_POLL_INTERVAL_MS),
                    )
                  } else if (runClass === 'dead' || status === 'paused') {
                    // items.id=1080: 'paused' with an empty reply is a run that
                    // a crash or a quit interrupted.
                    setDeadRunIds((prev) => new Set(prev).add(runId))
                  }
                })
              }
              tryContent()
            })
          }
        } else {
          setLoadError(result.error)
        }
      },
    )

    return () => {
      chatReads.cancel()
      mountRecheckTimeoutIds.forEach((id) => window.clearTimeout(id))
    }
  }, [contextKey, userId, personaId, chatReads])

  // First listen() call in this frontend (see this file's header comment on
  // RunStatusPayload) -- effect-returns-cleanup-closure shape, matching
  // MiddleZone's debounce-timer cleanup and CloudChatAccessPane's ResizeObserver
  // cleanup, per CLAUDE.md's "Tauri event listeners must be explicitly
  // detached on SPA view unmount."
  //
  // items.id=320: run-status-update and message-content-ready are two
  // separate concerns here. run-status-update drives only the live/staged
  // preview (liveContent/liveStepDisplayName) -- none of its statuses,
  // including "awaiting_feedback", are trustworthy signals that
  // list_messages will show real content yet (see this item's plan: every
  // status is emitted from inside execute_full_inner()/cleanup(), which
  // completes before send_message's background backfill even starts).
  // message-content-ready (plus the poll/timeout fallback below, for a
  // missed event) is the sole trigger for re-fetching and finalizing.
  useEffect(() => {
    if (activeRunId === null) return

    let statusUnlisten: UnlistenFn | undefined
    let contentUnlisten: UnlistenFn | undefined
    let cancelled = false
    let settled = false
    // items.id=587: set once CONTENT_POLL_TIMEOUT_MS has already elapsed --
    // gates the run_status check below so a normal, fast reply never pays
    // for an extra IPC round trip on every single poll tick; only once
    // things are already unusual is the extra check worth its cost.
    let timedOut = false
    // items.id=587: consecutive checkStatusAndMaybeStop calls that found
    // the run 'dead' (failed/cancelled) with no content yet -- see that
    // function's own comment for why a single reading isn't enough.
    let deadStreak = 0
    let pollIntervalId: number | null = null
    let pollTimeoutId: number | null = null

    const clearPoll = () => {
      if (pollIntervalId !== null) {
        window.clearInterval(pollIntervalId)
        pollIntervalId = null
      }
      if (pollTimeoutId !== null) {
        window.clearTimeout(pollTimeoutId)
        pollTimeoutId = null
      }
    }

    // Reconciliation point (see this item's plan): re-fetch rather than
    // trusting liveContent as final -- avoids ChatPane's own live-rendered
    // text silently diverging from what's actually persisted. Idempotent
    // via `settled`: the message-content-ready listener and the poll/timeout
    // fallback both call this, and only the first to arrive should act.
    const finalize = (result: Awaited<ReturnType<typeof commands.listMessages>>) => {
      if (cancelled || settled) return
      settled = true
      clearPoll()
      // items.id=587: a late arrival (the fallback poll below now keeps
      // running past the timeout instead of giving up) must clear a banner
      // it already showed -- otherwise real content would render sitting
      // right under a stale "taking longer than expected" notice forever.
      setContentTimedOut(false)
      if (result.status === 'ok') {
        setMessages(result.data)
      }
      setActiveRunId(null)
      setLiveContent('')
      setLiveStepDisplayName(null)
    }

    // items.id=587: the run_status-informed counterpart to finalize() above
    // -- used only once a run is confirmed 'dead' (failed/cancelled) AND
    // DEAD_STREAK_LIMIT consecutive content re-checks still found nothing
    // (see checkStatusAndMaybeStop's own comment on why both are required).
    // Marks the placeholder so the render below shows a plain "didn't
    // finish" instead of an empty bubble -- a genuine dead end, nothing
    // more will ever arrive. There is deliberately no "finalize as merely
    // inactive" counterpart: an 'inactive' run_status reading (paused/
    // awaiting_user/etc., but in practice overwhelmingly "complete" read a
    // beat before finalize_chat_reply's own content write lands) is not a
    // stop signal for a run this component is actively tracking -- content
    // for it will still arrive via the normal listener/poll above.
    const finalizeAsDead = () => {
      if (cancelled || settled) return
      settled = true
      clearPoll()
      setContentTimedOut(false)
      setDeadRunIds((prev) => new Set(prev).add(activeRunId))
      setActiveRunId(null)
      setLiveContent('')
      setLiveStepDisplayName(null)
    }

    listen<RunStatusPayload>('run-status-update', (event) => {
      const payload = event.payload
      if (payload.focus_run_id !== activeRunId) return

      // Replace, not concatenate: lifecycle.rs's output() phase persists
      // task_track.last_output() -- the most recent step's content only,
      // for both single- and multi-step Focuses -- never a join of every
      // step. Concatenating here (verified in this item's throwaway
      // reconciliation harness) would show the user a multi-paragraph
      // live view that then visibly collapses down to just the final
      // step's content the moment the run completes and this re-fetches.
      // Currently a latent-only concern for this item's own two call
      // sites (both "quick-ask", a single-step Focus, so there's only
      // ever one step_content event to begin with) but a real mismatch
      // for any future multi-step Focus wired through ChatPane.
      // R1 crisis-handling floor (items.id=297): crisis_resource_block is
      // mutually exclusive with step_content in practice (Rust never sets
      // both on the same emit -- see lifecycle.rs's emit_status_with_content
      // call sites), so this is a plain either/or, not a merge.
      if (payload.crisis_resource_block) {
        setLiveContent(payload.crisis_resource_block)
      } else if (payload.step_content) {
        setLiveContent(payload.step_content)
      }
      setLiveStepDisplayName(payload.step_display_name)
      if (payload.provenance_omissions && payload.provenance_omissions.length > 0) {
        setProvenanceOmitted(true)
      }
    }).then((fn) => {
      if (cancelled) {
        fn()
      } else {
        statusUnlisten = fn
      }
    })

    listen<MessageContentReadyPayload>('message-content-ready', (event) => {
      if (event.payload.focus_run_id !== activeRunId) return
      chatApi.listMessages(personaId, contextKey).then(finalize)
    }).then((fn) => {
      if (cancelled) {
        fn()
      } else {
        contentUnlisten = fn
      }
    })

    // items.id=587 (redesigned after a live regression, 2026-10-03): checks
    // real run_status for a run with no content yet. Confirmed against the
    // actual backend ordering (conductor/lifecycle.rs's execute_full/
    // resume_execution): cleanup() always writes focus_runs.status to its
    // terminal value (e.g. "complete", or "failed" via handle_step_failure)
    // and that write is awaited BEFORE execute_full()/resume_execution()
    // returns -- which is BEFORE send_message's background task even calls
    // finalize_chat_reply (messages.rs), the thing that actually writes the
    // reply content. So for a run this component is actively tracking in
    // this same session, run_status reads terminal *every single time*,
    // on a success just as much as a failure -- this is not a rare timing
    // race to patch around with one extra check, it is the guaranteed
    // order of operations. Confirmed live: a perfectly good 2500+-char
    // reply was silently dropped twice by an earlier, single-recheck
    // version of this guard, because finalize_chat_reply's own write
    // consistently lands more than one IPC round trip after cleanup()'s
    // status write.
    //
    // Conclusion: 'inactive' (overwhelmingly "complete" read a beat early)
    // is NOT a stop signal here -- content for this run WILL arrive, via
    // the message-content-ready listener or the interval poll above, exactly
    // as it always did before this item. Only 'dead' (failed/cancelled)
    // means nothing more is coming on the success path, but
    // finalize_chat_reply still owes this run an error-text write even
    // then, under the same ordering -- so 'dead' requires DEAD_STREAK_LIMIT
    // consecutive dead-and-still-no-content readings (spaced
    // CONTENT_POLL_INTERVAL_MS apart, reusing the interval's own cadence
    // instead of inventing a separate retry timer) before finalizeAsDead()
    // actually gives up. `onActive` is the only caller that needs to react
    // to 'active' (the pollTimeoutId handler, to raise the informational
    // banner); 'inactive' and a not-yet-confirmed 'dead' both simply return
    // and let the existing poll/listener keep going untouched.
    const DEAD_STREAK_LIMIT = 2
    const checkStatusAndMaybeStop = (onActive?: () => void) => {
      chatApi.getRunStatus(activeRunId,personaId).then((statusResult) => {
        if (cancelled || settled) return
        const status = statusResult.status === 'ok' ? statusResult.data : null
        const runClass = classifyRunStatus(status)
        if (runClass === 'active') {
          deadStreak = 0
          onActive?.()
          return
        }
        if (runClass === 'inactive' && status !== 'paused') return
        // runClass === 'dead', or an interrupted run, from here down.
        chatApi.listMessages(personaId, contextKey).then((result) => {
          if (cancelled || settled) return
          const liveRow =
            result.status === 'ok'
              ? [...result.data]
                  .reverse()
                  .find((m) => m.sender === 'assistant' && m.focus_run_id === activeRunId)
              : undefined
          if (liveRow && isNewReply(liveRow, activeRunId, resumingRef.current)) {
            finalize(result)
            return
          }
          deadStreak += 1
          if (deadStreak >= DEAD_STREAK_LIMIT) finalizeAsDead()
        })
      })
    }

    // items.id=1068: a resumed run's reply may have been saved before these listeners
    // were attached, so the row is read once now.
    if (resumingRef.current?.runId === activeRunId) {
      chatApi.listMessages(personaId, contextKey).then((result) => {
        if (cancelled || settled || result.status !== 'ok') return
        const row = replyRow(result.data, activeRunId, contextKey)
        if (row && isNewReply(row, activeRunId, resumingRef.current)) finalize(result)
      })
    }

    // Fallback safety net (items.id=320): protects against the event above
    // being lost outright (app restart mid-run, IPC hiccup, the backend's
    // own bounded DB-write timeout), not just late.
    pollIntervalId = window.setInterval(() => {
      chatApi.listMessages(personaId, contextKey).then((result) => {
        if (cancelled || settled) return
        const liveRow =
          result.status === 'ok'
            ? [...result.data]
                .reverse()
                .find((m) => m.sender === 'assistant' && m.focus_run_id === activeRunId)
            : undefined
        if (liveRow && isNewReply(liveRow, activeRunId, resumingRef.current)) {
          finalize(result)
          return
        }
        if (timedOut) checkStatusAndMaybeStop()
      })
    }, CONTENT_POLL_INTERVAL_MS)

    pollTimeoutId = window.setTimeout(() => {
      chatApi.listMessages(personaId, contextKey).then((result) => {
        if (cancelled || settled) return
        const liveRow =
          result.status === 'ok'
            ? [...result.data]
                .reverse()
                .find((m) => m.sender === 'assistant' && m.focus_run_id === activeRunId)
            : undefined
        if (liveRow && isNewReply(liveRow, activeRunId, resumingRef.current)) {
          // Content arrived in the same tick the timeout fired -- resolve
          // normally, same as the interval poll below would have.
          finalize(result)
          return
        }
        // items.id=587: still nothing after CONTENT_POLL_TIMEOUT_MS -- check
        // real run_status right away (rather than waiting for the next
        // interval tick) so an already-dead/inactive run resolves
        // immediately instead of sitting under the banner for one more
        // CONTENT_POLL_INTERVAL_MS. The informational banner only makes
        // sense for a confirmed-active run -- onActive is the ONLY place
        // that raises it. `timedOut` is set regardless of the outcome, so
        // later interval ticks check status too (a no-op once this has
        // already settled things).
        timedOut = true
        checkStatusAndMaybeStop(() => setContentTimedOut(true))
      })
    }, CONTENT_POLL_TIMEOUT_MS)

    return () => {
      cancelled = true
      clearPoll()
      statusUnlisten?.()
      contentUnlisten?.()
    }
  }, [activeRunId, userId, personaId, contextKey])

  // Elapsed-time-aware "generating..." messaging for the gaps between step
  // reveals -- pure frontend presentation, no backend involvement.
  useEffect(() => {
    if (!isGenerating) {
      setElapsedSeconds(0)
      return
    }
    const startedAt = Date.now()
    elapsedIntervalRef.current = window.setInterval(() => {
      setElapsedSeconds(Math.floor((Date.now() - startedAt) / 1000))
    }, 1000)
    return () => {
      if (elapsedIntervalRef.current !== null) {
        window.clearInterval(elapsedIntervalRef.current)
        elapsedIntervalRef.current = null
      }
    }
  }, [isGenerating])

  // Cross-Persona export confirmation (decisions.id=546/639/815, items.id=27):
  // the pre-Focus-start IPC query decisions.id=639 specifies, run before
  // every send -- not once per mount/Persona -- since a fact can flip to
  // cross_persona_export=true at any point in the session. Cheap on the
  // common path: an empty/already-answered result returns immediately with
  // no modal. Returns null if the user cancels the prompt (abort the send,
  // draft is preserved by the caller); otherwise the full accumulated
  // confirmed-id set for this Persona, ready to pass to sendMessage.
  const resolveCrossPersonaConfirmation = useCallback(async (): Promise<string[] | null> => {
    let confirmedSet = confirmedFactIdsRef.current.get(personaId)
    if (!confirmedSet) {
      confirmedSet = new Set()
      confirmedFactIdsRef.current.set(personaId, confirmedSet)
    }
    let declinedSet = declinedFactIdsRef.current.get(personaId)
    if (!declinedSet) {
      declinedSet = new Set()
      declinedFactIdsRef.current.set(personaId, declinedSet)
    }

    const result = await commands.getPendingCrossPersonaConfirmations({
      persona_id: personaId,
    })
    if (result.status !== 'ok') {
      // Fail open on the query only -- apply_entity_fact_provenance_check
      // (lifecycle.rs) still omits anything unconfirmed regardless of why
      // this query didn't run; that omission then surfaces via this file's
      // own provenance_omissions notice instead of a pre-send prompt, this
      // one time. Never block sending over a failed pre-flight read -- but
      // the fallback must be visible, not just a console.warn (code-review
      // finding: crossPersonaConfirmCheckError was added to en.json but
      // never wired to anything).
      console.warn('getPendingCrossPersonaConfirmations failed:', result.error)
      setCrossPersonaCheckError(result.error)
      return Array.from(confirmedSet)
    }

    const newPending = result.data.filter(
      (f) => !confirmedSet!.has(f.fact_id) && !declinedSet!.has(f.fact_id),
    )
    if (newPending.length === 0) {
      return Array.from(confirmedSet)
    }

    setPendingCrossPersonaFacts(newPending)
    const decisions = await new Promise<CrossPersonaFactDecision[] | null>((resolve) => {
      crossPersonaResolverRef.current = resolve
    })
    setPendingCrossPersonaFacts(null)
    crossPersonaResolverRef.current = null

    if (decisions === null) {
      return null
    }
    for (const d of decisions) {
      if (d.include) {
        confirmedSet.add(d.fact_id)
        declinedSet.delete(d.fact_id)
      } else {
        declinedSet.add(d.fact_id)
      }
    }
    return Array.from(confirmedSet)
  }, [personaId])

  const handleCrossPersonaResolve = useCallback((decisions: CrossPersonaFactDecision[]) => {
    crossPersonaResolverRef.current?.(decisions)
  }, [])

  const handleCrossPersonaCancel = useCallback(() => {
    crossPersonaResolverRef.current?.(null)
  }, [])

  /** Sends one turn: the draft, or (items.id=904) the turn that answered plan_required,
   *  re-sent after its plan is approved. plan_required is answered before the turn is
   *  saved, so the re-send is that turn's first save. */
  const handleSend = useCallback((resend?: string) => {
    const text = resend ?? draft.trim()
    if (!text) return
    // FE-3: the cross-Persona check below is awaited before the draft is
    // cleared, so without this a second Enter sent the same turn again.
    if (!sendGuard.tryBegin()) return
    setSending(true)
    // FE-4: the chat this send belongs to; its answer is dropped if the
    // person has moved to another chat or Persona meanwhile.
    const chat = chatTokenRef.current ?? chatReads.begin()

    setSendError(null)
    setCrossPersonaCheckError(null)
    followEndRef.current = true
    resolveCrossPersonaConfirmation()
      .then(async (confirmedFactIds) => {
        if (confirmedFactIds === null || chat.stale) {
          // User cancelled the confirmation prompt, or left this chat while
          // it was up -- abort the send. Draft text is untouched (never
          // cleared before this point), matching the rest of this file's
          // "don't lose what the user typed" convention.
          return
        }
        // items.id=904: a re-send after an approval clears the draft only if it still
        // holds this turn, so text typed meanwhile is kept.
        setDraft((current) => (current.trim() === text ? '' : current))
        setProvenanceOmitted(false)
        setSearchRound((round) => round + 1)
        // items.id=904 step 8: the dev simulation answers the first send of a chat with
        // plan_required, so the chooser can be seen with no model-block Focus.
        if (import.meta.env.DEV && simulatedSendNeedsPlan(contextKey)) {
          setPlanRequest({ kind: 'send', text })
          setDraft((current) => (current === '' ? text : current))
          return
        }
        const result = await commands.sendMessage({
          persona_id: personaId,
          context_key: contextKey,
          content: text,
          focus_id: focusId,
          confirmed_cross_persona_fact_ids: confirmedFactIds,
        })
        if (chat.stale) return
        if (result.status === 'ok') {
          setMessages(result.data)
          const lastAssistant = [...result.data]
            .reverse()
            .find((m) => m.sender === 'assistant')
          setActiveRunId(lastAssistant?.focus_run_id ?? null)
        } else {
          // items.id=904 (PLAN_904 D3 A): a model-block Focus with no approval in this
          // chat. Nothing was saved or started; the chooser opens and, once a card is
          // approved, the same turn is sent again.
          if (result.error === 'plan_required') {
            setPlanRequest({ kind: 'send', text })
          } else {
            setSendError(result.error)
          }
          // IPC-3: the draft was cleared for the send; a refused send puts
          // it back unless the person has started typing something new.
          setDraft((current) => (current === '' ? text : current))
        }
      })
      .finally(() => {
        sendGuard.end()
        setSending(false)
      })
  }, [draft, personaId, contextKey, focusId, resolveCrossPersonaConfirmation, sendGuard, chatReads])

  // items.id=1080: stop the reply being written. What was read is kept.
  const handleStop = useCallback((runId: string) => {
    setStoppingRunId(runId)
    setStopError(null)
    void commands.cancelChatStream(runId).then((result) => {
      // 'stream_not_found': the reply finished first, so there is nothing to say.
      if (result.status === 'error' && result.error !== 'stream_not_found') {
        setStopError({ runId, message: result.error })
        setStoppingRunId(null)
      }
    })
  }, [])

  // The transcript row that should render liveContent instead of its own
  // (still-empty, not-yet-backfilled) content -- the placeholder assistant
  // message whose focus_run_id matches the currently-active run.
  const liveMessageId =
    activeRunId === null
      ? null
      : [...messages]
          .reverse()
          .find((m) => m.sender === 'assistant' && m.focus_run_id === activeRunId)
          ?.id ?? null

  // items.id=359 piece 3: the collapsed floor's snippet -- the real last
  // response, not a placeholder (Jason's explicit build-time preference,
  // recorded in decisions.id=731). Same live-content substitution
  // liveMessageId already drives for the full transcript, so a
  // still-streaming response shows up here too, not just a finished one.
  const lastAssistantMessage = [...messages].reverse().find((m) => m.sender === 'assistant')

  // items.id=1068: a park code is never printed. The collapsed strip shows no notice,
  // so there such a row always reads "didn't finish".
  const codeRowOf = (m: (typeof messages)[number], noticedRunId: string | null) =>
    codeRowText(
      m,
      noticedRunId,
      runStatuses[m.focus_run_id ?? ''],
      m.focus_run_id !== null && (m.focus_run_id === activeRunId || m.focus_run_id === followRunId),
    )
  const snippetCodeRow = lastAssistantMessage ? codeRowOf(lastAssistantMessage, null) : null
  const lastAssistantSnippet = lastAssistantMessage
    ? lastAssistantMessage.id === liveMessageId && shownContent
      ? shownContent
      : snippetCodeRow === null
        ? lastAssistantMessage.content
        : snippetCodeRow === 'didNotFinish'
          ? t('navShell.chat.replyDidNotFinish')
          : null
    : null

  // items.id=416 (decisions.id=766): shows a copy-review outcome, then
  // auto-clears it back to idle after COPY_REVIEW_DISPLAY_HOLD_MS --
  // same "own timeout, not on every render" shape as the other timers here.
  const showCopyReviewOutcome = useCallback((state: CopyReviewState) => {
    if (copyReviewClearRef.current !== null) {
      window.clearTimeout(copyReviewClearRef.current)
    }
    setCopyReview(state)
    copyReviewClearRef.current = window.setTimeout(() => {
      setCopyReview({ phase: 'idle' })
      copyReviewClearRef.current = null
    }, COPY_REVIEW_DISPLAY_HOLD_MS)
  }, [])

  // items.id=416 (decisions.id=766, core mechanism): extends Gate3 review to
  // EVERY copy of chat content (native copy and the Copy last response
  // button alike). Cross-message selection
  // (items.id=416 Gap 1): treated as ONE new composition -- a single
  // combined gate3 call against the concatenated text, not fragmented
  // per-message sub-reviews.
  const runCopyReview = useCallback(
    (text: string, source: CopySource) => {
      let revealed = false
      let settled = false

      const revealTimer = window.setTimeout(() => {
        revealed = true
        setCopyReview({ phase: 'scanning', source })
      }, COPY_REVIEW_REVEAL_THRESHOLD_MS)

      const finish = (state: CopyReviewState) => {
        if (revealed) {
          window.setTimeout(() => showCopyReviewOutcome(state), COPY_REVIEW_MIN_HOLD_MS)
        } else {
          showCopyReviewOutcome(state)
        }
      }

      // items.id=501 slice 2: a flagged copy hands over to the Privacy
      // Guardian modal. No timer applies from here on -- the 4s cap below
      // guards only the backend request (cleared when it returns), and
      // writing the clipboard happens later, in the continuation of the
      // modal's own confirm click (a fresh user gesture), not the copy click.
      const awaitConsent = (
        payload: ConsentRequestPayload | null,
        autoResolved: AutoResolvedSpan[],
      ) => {
        if (copyReviewClearRef.current !== null) {
          window.clearTimeout(copyReviewClearRef.current)
          copyReviewClearRef.current = null
        }
        setCopyReview({
          phase: 'awaiting-consent',
          source,
          text,
          payload,
          autoResolved,
        })
      }

      const capTimer = window.setTimeout(() => {
        if (settled) return
        settled = true
        window.clearTimeout(revealTimer)
        // Gap 2 floor: never fail silently, even on a proactive give-up
        // rather than a real writeText() rejection.
        finish({ phase: 'failed', source })
      }, COPY_REVIEW_TRANSIENT_ACTIVATION_CAP_MS)

      copyPayloadRef.current = null
      commands
        .requestChatCopyGate3Review({
          persona_id: personaId,
          content_text: text,
        })
        .then((result) => {
          if (settled) return
          settled = true
          window.clearTimeout(revealTimer)
          window.clearTimeout(capTimer)

          if (result.status !== 'ok') {
            finish({ phase: 'failed', source })
            return
          }
          const data = result.data
          if (data.pending_consent) {
            const payload = copyPayloadRef.current
            copyPayloadRef.current = null
            awaitConsent(payload, data.auto_resolved)
            return
          }
          if (data.approved) {
            // Dev-only: stands in for flags/silent resolutions the Privacy
            // Filter would have produced (none exists in the dev build).
            // `import.meta.env.DEV` is a literal Vite replaces with `false`
            // in a production build, so this call (and the whole module)
            // is eliminated there.
            const sim = import.meta.env.DEV
              ? devSimulatedCopyFlag(
                  text,
                  `${COPY_REVIEW_RUN_ID_PREFIX}${personaId}-sim-${Date.now()}`,
                )
              : null
            const autoResolved = [...data.auto_resolved, ...(sim?.auto ?? [])]
            if (sim?.payload) {
              awaitConsent(sim.payload, autoResolved)
              return
            }
            // Spans gate3 resolved silently (all of them, since nothing was
            // left for the modal) still apply to the copied text -- a
            // keep_private span must never reach the clipboard unredacted.
            // Null (bad offsets) fails the copy; there is no fallback to
            // the original.
            const approvedText =
              autoResolved.length > 0 ? applyAllCopyDecisions(text, [], [], autoResolved) : text
            if (approvedText === null) {
              finish({ phase: 'failed', source })
              return
            }
            void navigator.clipboard
              .writeText(approvedText)
              .then(() => {
                // Silent on a fast, unflagged native pass -- "no visible
                // interruption at all" per this item's own UX spec. The
                // button always confirms ("Copied").
                if (revealed || source === 'button') {
                  finish({ phase: 'passed', source })
                }
              })
              .catch(() => {
                // Gap 2 floor: writeText() rejected (transient activation
                // expired) -- explicit failure, never a silent no-op.
                finish({ phase: 'failed', source })
              })
            return
          }
          finish({ phase: 'blocked', source, message: data.plain_language })
        })
        .catch(() => {
          if (settled) return
          settled = true
          window.clearTimeout(revealTimer)
          window.clearTimeout(capTimer)
          finish({ phase: 'failed', source })
        })
    },
    [personaId, showCopyReviewOutcome],
  )

  // items.id=501 slice 2 (decisions.id=846 addendum Q2 option A): the user
  // confirmed the flagged copy's modal. One action, one outcome: record the
  // decisions (keyed to the copy review's synthetic key -- no message row),
  // then write the DECIDED text to the clipboard. Both happen here, in the
  // continuation of the modal's confirm click, so the clipboard write has a
  // fresh user gesture even when the modal was open long past the original
  // click's transient-activation window. Fails closed: if the decisions
  // cannot be recorded or applied, nothing is copied.
  const handleCopyConsentResolve = useCallback(
    (decisions: ElementDecision[]) => {
      const pending = copyReview
      if (pending.phase !== 'awaiting-consent' || !pending.payload) return
      const { source, text, payload, autoResolved } = pending
      const finalText = applyAllCopyDecisions(text, payload.spans, decisions, autoResolved)
      if (finalText === null) {
        showCopyReviewOutcome({ phase: 'failed', source })
        return
      }
      setCopyReview({ phase: 'scanning', source })
      commands
        .submitChatCopyConsentDecision({
          run_id: payload.focus_run_id,
          persona_id: personaId,
          decisions_json: JSON.stringify(decisions),
        })
        .then((result) => {
          if (result.status !== 'ok') {
            showCopyReviewOutcome({ phase: 'failed', source })
            return
          }
          return navigator.clipboard
            .writeText(finalText)
            .then(() => showCopyReviewOutcome({ phase: 'passed', source }))
        })
        .catch(() => showCopyReviewOutcome({ phase: 'failed', source }))
    },
    [copyReview, personaId, showCopyReviewOutcome],
  )

  // Cancel leaves the clipboard untouched: nothing was written before the
  // modal (the native path already preventDefault()ed, the button never
  // writes first), and nothing is recorded.
  const handleCopyConsentCancel = useCallback(() => {
    copyPayloadRef.current = null
    setCopyReview({ phase: 'idle' })
  }, [])

  // The consent_request event carries a copy review's payload (focus_run_id
  // = the review's synthetic key). Buffer it for the command's own response
  // (the event fires first), or hand it to the already-open modal. Detached
  // on unmount per CLAUDE.md.
  useEffect(() => {
    let unlisten: UnlistenFn | undefined
    let cancelled = false
    listen<ConsentRequestPayload>('consent_request', (event) => {
      if (!event.payload.focus_run_id.startsWith(COPY_REVIEW_RUN_ID_PREFIX)) return
      copyPayloadRef.current = event.payload
      setCopyReview((current) =>
        current.phase === 'awaiting-consent' && current.payload === null
          ? { ...current, payload: event.payload }
          : current,
      )
    }).then((fn) => {
      if (cancelled) {
        fn()
      } else {
        unlisten = fn
      }
    })
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [])

  const copyModalOpen = copyReview.phase === 'awaiting-consent'
  useEffect(() => {
    onCopyModalOpenChange?.(copyModalOpen)
  }, [copyModalOpen, onCopyModalOpenChange])

  // items.id=501 slice 2: "Copy last response". The newest assistant reply
  // only (see findLastCopyableReply); runs the SAME review as a native copy.
  const lastCopyableReply = findLastCopyableReply(messages)
  const handleCopyLast = useCallback(() => {
    const reply = findLastCopyableReply(messages)
    if (!reply) return
    runCopyReview(reply.content, 'button')
  }, [messages, runCopyReview])

  // items.id=416 (decisions.id=766, core mechanism): the native `copy`
  // event (Ctrl+C / right-click-copy) on this transcript -- click-initiated
  // only (this event IS the user's copy gesture), covering every copy path
  // alongside the Copy last response button. Hard scope boundary
  // (must be preserved): never fires on or inspects clipboard contents from
  // outside this element, never a background poll, never
  // navigator.clipboard.readText() -- strictly reactive to a copy gesture
  // on QR's own rendered content, per the locked
  // no-passive-clipboard-monitoring rule.
  //
  // items.id=547 fix: a native `copy` event's target/bubble path is the
  // FOCUSED element (or body/document if nothing is focused), never the
  // selection's own container (Clipboard API spec + confirmed live) --
  // message content here (<li>/<span>) has no tabIndex, so a mouse-drag
  // selection over transcript text never moves focus into a JSX
  // `onCopy`-bound <ul>, and that handler silently never fired. Attaching
  // at `document` instead sidesteps focus entirely -- `copy` always
  // bubbles to `document` regardless of what's focused -- and relevance is
  // determined the same way the per-li filter below already did: whether
  // the actual selection Range intersects this transcript's own list
  // element, a purely geometric check independent of focus. Deliberately
  // does NOT preventDefault until that check passes, so a copy elsewhere
  // in the app (including out of an <input>/<textarea>, whose own internal
  // selection window.getSelection() can't see at all) is left completely
  // untouched -- same passthrough-by-default safety the old bubble-scoped
  // handler had implicitly, just made explicit now that this listens
  // app-wide.
  const messageListRef = useRef<HTMLUListElement>(null)
  // M-15 (handoff 4 task 10): dragging selected transcript text into another
  // window fires no `copy` event, so it would leave without the review above.
  // A drag out of the transcript is refused; copying goes through Ctrl+C or
  // the Copy last response button, which are reviewed.
  const blockTranscriptDrag = (e: React.DragEvent) => {
    e.preventDefault()
  }
  // M-15 (items.id=1035): a transcript selection also leaves through the
  // Linux PRIMARY selection (middle-click paste); see transcriptSelection.ts.
  useEffect(
    () =>
      watchTranscriptSelection(
        document,
        () => messageListRef.current,
        () => void commands.releasePrimarySelection(),
        window,
      ),
    [],
  )
  useEffect(() => {
    const handleDocumentCopy = (e: ClipboardEvent) => {
      const listEl = messageListRef.current
      if (!listEl) return

      const selection = window.getSelection()
      // Copy unrelated to this transcript (or nothing selected): left alone.
      if (!selection || !selectionTouches(listEl, selection)) return

      const text = selection.toString()
      const range = selection.getRangeAt(0)

      e.preventDefault() // synchronous, before any async work

      const selectedMessages = Array.from(
        listEl.querySelectorAll<HTMLLIElement>('li[data-message-id]'),
      ).filter((li) => range.intersectsNode(li))

      if (selectedMessages.length === 0) {
        // Selection touched no message content (pure chrome/whitespace) --
        // nothing Gate3-relevant to review.
        void navigator.clipboard.writeText(text)
        return
      }

      runCopyReview(text, 'native')
    }

    document.addEventListener('copy', handleDocumentCopy)
    return () => document.removeEventListener('copy', handleDocumentCopy)
  }, [runCopyReview])

  // items.id=391 (Jason, 2026-09-02): the transcript never auto-scrolled
  // to the newest message at all -- confirmed as the actual blocker
  // behind "click 2nd opinion, forget to copy the QR chat message, quickly
  // click QR chat to copy it and go back to the Cloud Chat screen": the
  // newest reply is always the LATEST message when it exists, but reclaiming
  // Chat re-expands the transcript wherever it happened to be scrolled --
  // top, on a fresh mount -- not to that message, so it could be scrolled
  // well out of view in anything but a short conversation. Scrolls to the
  // bottom whenever new messages arrive AND whenever re-expanding from
  // collapsed, so the thing the user almost certainly came back to look
  // at (the newest message) is immediately visible, no manual scrolling
  // needed before they can even find the copy button.
  const transcriptRef = useRef<HTMLDivElement>(null)
  // items.id=1080: it follows only a reader who is at the end, so scrolling up
  // to read while a reply is written stays put. Sending and re-expanding go back.
  useEffect(() => {
    followEndRef.current = true
    const el = transcriptRef.current
    if (collapsed || !el) return
    const noteScroll = () => {
      followEndRef.current = atEnd(el)
    }
    el.addEventListener('scroll', noteScroll)
    return () => el.removeEventListener('scroll', noteScroll)
  }, [collapsed])
  useLayoutEffect(() => {
    if (collapsed) return
    const el = transcriptRef.current
    if (!el) return
    if (followEndRef.current) el.scrollTop = el.scrollHeight
  }, [collapsed, messages, shownContent])

  // items.id=939: the web search card under the transcript shortens it, which
  // would hide the end of the reply. A transcript that was at its end stays there.
  useEffect(() => {
    if (collapsed) return
    const el = transcriptRef.current
    if (!el) return
    let height = el.clientHeight
    const observer = new ResizeObserver(() => {
      if (keepsEnd(el, height)) el.scrollTop = el.scrollHeight
      height = el.clientHeight
    })
    observer.observe(el)
    return () => observer.disconnect()
  }, [collapsed])

  useEffect(() => {
    return () => {
      if (copyReviewClearRef.current !== null) {
        window.clearTimeout(copyReviewClearRef.current)
      }
    }
  }, [])

  // Disabled while a reply is generating, while a copy is in flight (scan,
  // modal), and when there is no copyable newest reply.
  const copyInFlight =
    copyReview.phase === 'scanning' ||
    copyReview.phase === 'awaiting-consent'
  const copyLastDisabled = isGenerating || copyInFlight || lastCopyableReply === null
  const copyLastLabel =
    copyReview.phase === 'scanning' || copyReview.phase === 'awaiting-consent'
      ? t('navShell.chat.copyLastChecking')
      : copyReview.phase === 'passed'
        ? t('navShell.chat.copyLastCopied')
        : copyReview.phase === 'failed' || copyReview.phase === 'blocked'
          ? t('navShell.chat.copyLastFailed')
          : t('navShell.chat.copyLastButton')

  // items.id=817: the words of the "waiting to retry" row. The provider name is
  // the provider row's display name (data); until it is known the row says
  // 'The provider'. Keys are written out in full so the i18n consistency test
  // can see every one.
  const retryProvider = retryProviderName ?? t('navShell.chat.retryWait.providerFallback')
  const retryWhy = !retryRow
    ? ''
    : retryRow.reason === 'busy'
      ? t('navShell.chat.retryWait.reasonBusy', { provider: retryProvider })
      : retryRow.reason === 'slow'
        ? t('navShell.chat.retryWait.reasonSlow', { provider: retryProvider })
        : t('navShell.chat.retryWait.reasonUnavailable', { provider: retryProvider })
  const retryWhere = !retryRow
    ? ''
    : retryRow.focusName
      ? t('navShell.chat.retryWait.where', {
          focus: retryRow.focusName,
          step: retryRow.stepDisplayName,
          provider: retryProvider,
          model: retryRow.modelId,
        })
      : t('navShell.chat.retryWait.whereNoFocus', {
          step: retryRow.stepDisplayName,
          provider: retryProvider,
          model: retryRow.modelId,
        })
  const retryWhen = !retryRow
    ? ''
    : retryRow.mode === 'countdown'
      ? // Written out as two keys rather than i18next plurals, which the
        // key-consistency test cannot follow.
        retryRow.secondsLeft === 1
        ? t('navShell.chat.retryWait.countdownOne', {
            count: retryRow.secondsLeft,
            attempt: retryRow.attempt,
            max: retryRow.maxAttempts,
          })
        : t('navShell.chat.retryWait.countdownOther', {
            count: retryRow.secondsLeft,
            attempt: retryRow.attempt,
            max: retryRow.maxAttempts,
          })
      : t('navShell.chat.retryWait.again', {
          attempt: retryRow.attempt,
          max: retryRow.maxAttempts,
        })
  // No seconds in it: it must not change with every tick.
  const retryAnnouncement = retryRow
    ? t('navShell.chat.retryWait.announce', {
        why: retryWhy,
        attempt: retryRow.attempt,
        max: retryRow.maxAttempts,
      })
    : ''

  const replyAnnouncement =
    replyTold === 'writing'
      ? t('navShell.chat.replyWriting')
      : replyTold === 'ready'
        ? t('navShell.chat.replyReady')
        : replyTold === 'stopped'
          ? t('navShell.chat.replyStoppedNews')
          : replyTold === 'didNotFinish'
            ? t('navShell.chat.replyFailedNews')
            : ''

  // The newest final failure's sentence, for the one polite announcement.
  const announced = [...messages].reverse().find((m) => noticeFor(m, { get: finalFailureOf }) !== undefined)
  const announcedCodeRow = announced ? codeRowOf(announced, null) : null
  const finalFailureAnnouncement = !announced
    ? ''
    : announcedCodeRow === null
      ? announced.content
      : announcedCodeRow === 'didNotFinish'
        ? t('navShell.chat.replyDidNotFinish')
        : ''

  // Try again on a final failure: resume the parked run. The run was
  // checkpointed at the step that failed, so it runs that step again from a
  // fresh retry loop (a full set of retries), and its result is written into
  // this same reply row. The pane goes back to "generating" at once, before the
  // command answers, so the run's message-content-ready cannot be missed.
  // items.id=904 (design S6): the stop notice. The awaiting_user emit that follows a
  // park carries the park's registered code (RunStatusPayload.park_code). Only a run of
  // this chat counts: one of its replies, or the run being shown.
  const chatRunIdsRef = useRef<Set<string>>(new Set())
  const shownRunIdRef = useRef<string | null>(null)
  const messagesRef = useRef<typeof messages>([])
  useEffect(() => {
    messagesRef.current = messages
    const ids = new Set<string>()
    for (const m of messages) if (m.focus_run_id) ids.add(m.focus_run_id)
    if (activeRunId) ids.add(activeRunId)
    chatRunIdsRef.current = ids
    shownRunIdRef.current = activeRunId
  }, [messages, activeRunId])
  useEffect(() => {
    let cancelled = false
    let unlisten: UnlistenFn | undefined
    listen<RunStatusPayload>('run-status-update', (event) => {
      const { focus_run_id: runId, status, park_code: code, crisis_resource_block: crisis } = event.payload
      if (status !== 'awaiting_user') runMoves.noteMoved(runId)
      if (!chatRunIdsRef.current.has(runId)) return
      setRunStatuses((known) => (known[runId] === status ? known : { ...known, [runId]: status }))
      if (startedAgain(status, runId, messagesRef.current, contextKey, seenParkedRuns.has(runId))) {
        setFollowRunId(runId)
      }
      if (status === 'awaiting_user' && typeof code === 'string' && code !== '') {
        seenParkedRuns.add(runId)
        runMoves.notePark()
        setRunStop({ runId, code })
        // The parked run writes nothing more until it is resumed, so the pane stops
        // showing it as writing; otherwise the notice's buttons stay disabled behind
        // the active run. Resuming sets it again (resumeParkedRun).
        if (shownRunIdRef.current === runId && parkEndsWriting(code) && !crisis) {
          setActiveRunId(null)
          setLiveContent('')
          setLiveStepDisplayName(null)
          setContentTimedOut(false)
        }
      } else if (status !== 'awaiting_user') {
        // The run moved on (resumed, finished, cancelled): its notice no longer holds.
        setRunStop((current) => (current?.runId === runId ? null : current))
      }
    }).then((fn) => {
      if (cancelled) fn()
      else unlisten = fn
    })
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [contextKey, personaId, runMoves, seenParkedRuns])

  // items.id=1068: the dialog refused the review and the run is cancelled.
  useEffect(
    () =>
      onReviewDeclined((runId) => {
        if (!chatRunIdsRef.current.has(runId)) return
        runMoves.noteMoved(runId)
        setRunStatuses((known) => ({ ...known, [runId]: 'cancelled' }))
        setRunStop((current) => (current?.runId === runId ? null : current))
        setActiveRunId((current) => (current === runId ? null : current))
        setFollowRunId((current) => (current === runId ? null : current))
      }),
    [runMoves],
  )

  // items.id=1068: the status of each parked-code row, read once. One that is already
  // working again (resumed while this chat was not shown) is followed.
  const unknownCodeRuns = codeRowRunIds(messages, contextKey)
    .filter((id) => !(id in runStatuses))
    .join(' ')
  useEffect(() => {
    if (unknownCodeRuns === '') return
    let cancelled = false
    for (const runId of unknownCodeRuns.split(' ')) {
      chatApi.getRunStatus(runId, personaId).then((result) => {
        if (cancelled || result.status !== 'ok') return
        // No status: a run the backend no longer knows. It is not working.
        const status = result.data ?? ''
        // An event that arrived meanwhile is newer than this read.
        setRunStatuses((known) => (runId in known ? known : { ...known, [runId]: status }))
        if (isActiveStatus(status)) {
          seenParkedRuns.add(runId)
          setFollowRunId(runId)
        }
      })
    }
    return () => {
      cancelled = true
    }
  }, [unknownCodeRuns, personaId, seenParkedRuns])

  // items.id=1068: a run that parked with no event for this pane (closed, another chat,
  // before a restart, or before the run's id was known) is read while the pane is idle:
  // the newest run of this chat that is awaiting_user.
  const parkRunIds = parkCandidates(messages, contextKey).join(' ')
  const idle = activeRunId === null
  useEffect(() => {
    if (!idle || parkRunIds === '') return
    const reads = latestReads()
    const read = reads.begin()
    findParkedRun(chatApi.parkReads(personaId), parkRunIds.split(' '), settledRuns, runMoves, read).then((found) => {
      if (read.stale || !found) return
      seenParkedRuns.add(found.runId)
      setRunStop((current) => (current?.runId === found.runId ? current : found))
    })
    return () => reads.cancel()
  }, [personaId, contextKey, parkRunIds, idle, settledRuns, seenParkedRuns, runMoves])

  // items.id=1068: "Write it on this computer" is offered only where it can help. The
  // answer is held for the very notice it was asked for.
  const [localHelpsFor, setLocalHelpsFor] = useState<object | null>(null)
  useEffect(() => {
    if (!runStop || !mayOfferLocal(runStop.code)) return
    const reads = latestReads()
    const read = reads.begin()
    const api = {
      getRunPark: chatApi.parkReads(personaId).getRunPark,
      getRunPlan: () => getRunPlan(personaId, contextKey, focusId),
    }
    localCanHelp(api, runStop.runId).then((helps) => {
      if (!read.stale && helps) setLocalHelpsFor(runStop)
    })
    return () => reads.cancel()
  }, [runStop, personaId, contextKey, focusId])

  /** Shows a parked run as writing again, whoever resumed it. The content polls must not
   *  take what the parked row holds for the new reply (the same baseline Try again on a
   *  failure sets). */
  const followRun = useCallback((runId: string, staleContent: string) => {
    const baseline: ResumeBaseline = { runId, staleContent }
    resumingRef.current = baseline
    setResuming(baseline)
    setActiveRunId(runId)
  }, [])

  // items.id=1068: a run resumed outside this pane (the review dialog) is followed once
  // the pane is idle; while it still tracks the run's park, this waits.
  useEffect(() => {
    if (followRunId === null || !idle) return
    const reads = latestReads()
    const read = reads.begin()
    Promise.all([
      chatApi.listMessages(personaId, contextKey),
      chatApi.getRunStatus(followRunId, personaId),
    ]).then(([listed, status]) => {
      if (read.stale || listed.status !== 'ok') return
      setMessages(listed.data)
      setFollowRunId(null)
      const plan = followPlan(
        replyRow(listed.data, followRunId, contextKey),
        status.status === 'ok' ? status.data : null,
      )
      if (plan) followRun(followRunId, plan.staleContent)
    })
    return () => reads.cancel()
  }, [followRunId, idle, personaId, contextKey, followRun])

  /** resume_run for a parked run (the stop notice's Try again, and after an approval
   *  made from the notice). The run then reports through the normal events. */
  const resumeParkedRun = useCallback(
    (runId: string) => {
      setRunStopBusy(true)
      setTryAgainError(null)
      runMoves.noteMoved(runId)
      const row = [...messages].reverse().find((m) => m.sender === 'assistant' && m.focus_run_id === runId)
      followRun(runId, row?.content ?? '')
      const undo = (message: string) => {
        resumingRef.current = null
        setResuming(null)
        setActiveRunId(null)
        setTryAgainError({ runId, message })
      }
      chatApi
        .resumeRun(runId, personaId)
        .then((result) => {
          if (result.status === 'ok') {
            setRunStop((current) => (current?.runId === runId ? null : current))
          } else {
            undo(result.error)
          }
        })
        .catch((e: unknown) => undo(e instanceof Error ? e.message : String(e)))
        .finally(() => setRunStopBusy(false))
    },
    [personaId, messages, runMoves, followRun],
  )

  const handleStopAction = (action: StopAction) => {
    if (!runStop || activeRunId !== null) return
    if (action === 'retry') resumeParkedRun(runStop.runId)
    else setPlanRequest({ kind: 'resume', runId: runStop.runId, autoLocal: action === 'local' })
  }

  const handlePlanApproved = (
    approval: { one_time_chat: boolean },
    kind: CardKind,
    ceiling: bigint | null,
  ) => {
    const request = planRequest
    setPlanRequest(null)
    setPlanApproved({ kind, ceiling, oneTimeChat: approval.one_time_chat })
    if (request?.kind === 'send') handleSend(request.text)
    else if (request?.kind === 'resume') resumeParkedRun(request.runId)
  }

  const handleTryAgain = (m: MessageInfo) => {
    const runId = m.focus_run_id
    if (!runId || activeRunId !== null) return
    const baseline: ResumeBaseline = { runId, staleContent: m.content }
    // The failure is taken up by this attempt: only a NEW final failure of the
    // run (another event) brings the button back, so a different kind of
    // failure the resumed run ends with is shown as plain text. Put back if the
    // run cannot be resumed at all.
    const taken = finalFailureOf(runId)
    finalFailureStore.clear(runId)
    resumingRef.current = baseline
    setResuming(baseline)
    setTryAgainError(null)
    setActiveRunId(runId)
    const undo = (message: string) => {
      resumingRef.current = null
      setResuming(null)
      setActiveRunId(null)
      if (taken) finalFailureStore.apply(taken)
      setTryAgainError({ runId, message })
    }
    commands
      .resumeRun({ run_id: runId, persona_id: personaId })
      .then((result) => {
        if (result.status !== 'ok') undo(result.error)
      })
      .catch((e: unknown) => undo(e instanceof Error ? e.message : String(e)))
  }

  // Cancel of the row: cancel_run really stops the run (items.id=816). The run
  // then ends cancelled through the normal path (message-content-ready ->
  // finalize), which clears activeRunId and with it the row.
  const handleCancelRetryWait = (runId: string) => {
    setCancellingRunId(runId)
    cancelRetryWait(commands.cancelRun, runId, userId, personaId)
      .then((error) => {
        if (error !== null) {
          setCancellingRunId(null)
          setRetryCancelError({ runId, message: error })
        }
      })
      .catch((e: unknown) => {
        setCancellingRunId(null)
        setRetryCancelError({ runId, message: String(e) })
      })
  }

  return (
    <div className="chat-pane" data-collapsed={collapsed ? '' : undefined}>
      {collapsed ? (
        <button
          type="button"
          className="chat-pane__collapsed-strip"
          onClick={() => onExpand?.()}
        >
          <span className="chat-pane__collapsed-mark" aria-hidden="true" />
          {/* items.id=391 (eleventh pass): confirmed live (Jason) -- "on
              the second opinion screen, there is no qr chat bar." Board's
              and Cloud Chat's own collapsed bars both lead with a name
              (cloud-chat-collapsed-strip__name -- "Active Board", "Second
              opinion ready"/a provider name); this row led with the
              snippet instead, with nothing identifying it as QR's own bar
              at all. Same name QR's own expanded header uses
              (cloudChatAccessPane.qrBannerName) -- one string, reused, not a
              shorter alternate that could drift from it. */}
          <span className="chat-pane__collapsed-name">
            {t('navShell.cloudChatAccessPane.qrBannerName')}
          </span>
          <span className="chat-pane__collapsed-snippet">
            {lastAssistantSnippet ?? t('navShell.chat.collapsedEmptySnippet')}
          </span>
          <span className="chat-pane__collapsed-expand" aria-hidden="true">
            {t('navShell.chat.collapsedExpandLabel')}
          </span>
        </button>
      ) : (
        <div
          className="chat-pane__transcript"
          ref={transcriptRef}
        >
          {loadError && (
            <p role="alert">
              {t('navShell.chat.loadError', { message: sharedErrorText(t, loadError) })}
            </p>
          )}
          {messages.length === 0 && !loadError && (
            <p>{t('navShell.chat.emptyTranscript')}</p>
          )}
          {messages.length === 0 && !loadError && firstUseName !== null && (
            <p>{t('navShell.chat.firstUseLine', { name: firstUseName })}</p>
          )}
          <ul className="chat-pane__message-list" ref={messageListRef} onDragStart={blockTranscriptDrag}>
            {messages.map((m) => {
              const codeRow = codeRowOf(m, runStop?.runId ?? null)
              const codeText = codeRow === 'didNotFinish' ? t('navShell.chat.replyDidNotFinish') : ''
              return (
                <li
                  key={m.id}
                  className={`chat-pane__message chat-pane__message--${m.sender}`}
                  data-message-id={m.id}
                >
                  {noticeFor(m, { get: finalFailureOf }) && resumingNow?.runId !== m.focus_run_id ? (
                    <FinalFailureNotice
                      sentence={codeRow === null ? m.content : codeText}
                      busy={isGenerating}
                      onTryAgain={() => handleTryAgain(m)}
                    />
                  ) : (
                    <span className="chat-pane__message-content">
                      {resumingNow?.runId === m.focus_run_id && m.is_error
                        ? ''
                        : m.id === liveMessageId && shownContent
                          ? shownContent
                          : codeRow !== null
                            ? codeText
                            : emptyReplyNotice(m, deadRunIds) === 'stopped'
                              ? t('navShell.chat.replyStopped')
                              : emptyReplyNotice(m, deadRunIds) === 'didNotFinish'
                                ? t('navShell.chat.replyDidNotFinish')
                                : m.content}
                    </span>
                  )}
                  {isIncompleteReply(m) && m.id !== liveMessageId && (
                    <span className="chat-pane__incomplete-note">
                      {m.reply_status === 'cancelled'
                        ? t('navShell.chat.replyStoppedPartway')
                        : t('navShell.chat.replyIncomplete')}
                    </span>
                  )}
                </li>
              )
            })}
          </ul>
          {copyReview.phase === 'scanning' && copyReview.source === 'native' && (
            <p className="chat-pane__copy-review-notice" aria-live="polite">
              {t('navShell.chat.copyScanning')}
            </p>
          )}
          {copyReview.phase === 'passed' && copyReview.source === 'native' && (
            <p className="chat-pane__copy-review-notice" aria-live="polite">
              {t('navShell.chat.copyScanPassed')}
            </p>
          )}
          {copyReview.phase === 'blocked' && copyReview.source === 'native' && (
            <p
              role="alert"
              className="chat-pane__copy-review-notice chat-pane__copy-review-notice--blocked"
            >
              {copyReview.message ?? t('navShell.chat.copyBlocked')}
            </p>
          )}
          {copyReview.phase === 'failed' && copyReview.source === 'native' && (
            <p
              role="alert"
              className="chat-pane__copy-review-notice chat-pane__copy-review-notice--failed"
            >
              {t('navShell.chat.copyFailed')}
            </p>
          )}
          {/* items.id=817: one polite announcement per wait. The text changes only
              when a new wait starts (never per tick), and the region stays mounted
              so a screen reader treats the change as an update. */}
          <output className="chat-pane__sr-only">{retryRow ? retryAnnouncement : ''}</output>
          {/* items.id=831: one polite announcement when a reply becomes a final
              failure. Stays mounted, so the change is read as an update. */}
          <output className="chat-pane__sr-only">{finalFailureAnnouncement}</output>
          {/* items.id=1080: one polite announcement as a reply starts and ends;
              the words themselves are not read out as they arrive. */}
          <output className="chat-pane__sr-only">{replyAnnouncement}</output>
          {isGenerating && retryRow ? (
            <div className="chat-pane__retry-wait">
              <p className="chat-pane__retry-wait-why">{retryWhy}</p>
              <p className="chat-pane__retry-wait-where">{retryWhere}</p>
              <p className="chat-pane__retry-wait-when" aria-hidden="true">
                {retryWhen}
              </p>
              <button
                type="button"
                className="chat-pane__retry-wait-cancel"
                disabled={cancellingRunId === retryRow.runId}
                onClick={() => handleCancelRetryWait(retryRow.runId)}
              >
                {cancellingRunId === retryRow.runId
                  ? t('navShell.chat.retryWait.cancelling')
                  : t('navShell.chat.retryWait.cancel')}
              </button>
            </div>
          ) : (
            isGenerating &&
            !streamedText && (
              <p
                className="chat-pane__generating"
                aria-live="polite"
                aria-hidden={canStop(streamed) || undefined}
              >
                {liveStepDisplayName
                  ? t('navShell.chat.generatingWithStep', {
                      step: liveStepDisplayName,
                      elapsed: elapsedSeconds,
                    })
                  : t('navShell.chat.generating', { elapsed: elapsedSeconds })}
              </p>
            )
          )}
          {stopError && stopError.runId === activeRunId && (
            <p role="alert" className="chat-pane__send-error">
              {t('navShell.chat.stopError', { message: sharedErrorText(t, stopError.message) })}
            </p>
          )}
          {tryAgainError && (
            <p role="alert" className="chat-pane__send-error">
              {t('navShell.chat.finalFailure.tryAgainError', { message: sharedErrorText(t, tryAgainError.message) })}
            </p>
          )}
          {retryCancelError && retryCancelError.runId === activeRunId && (
            <p role="alert" className="chat-pane__send-error">
              {t('navShell.chat.retryWait.cancelError', { message: sharedErrorText(t, retryCancelError.message) })}
            </p>
          )}
          {planApproved && (
            <PlanApprovedChip
              kind={planApproved.kind}
              ceiling={planApproved.ceiling}
              oneTimeChat={planApproved.oneTimeChat}
            />
          )}
          {runStop && (
            <RunStopNotice
              code={runStop.code}
              // "Choose again" and "Write it on this computer" open the plan; Try again
              // resumes. A code this build does not know offers Try again only.
              actions={stopActions(runStop.code, localHelpsFor === runStop)}
              busy={runStopBusy || activeRunId !== null || planRequest !== null}
              onAction={handleStopAction}
            />
          )}
          {sendError && (
            <p role="alert" className="chat-pane__send-error">
              {t('navShell.chat.sendError', { message: sharedErrorText(t, sendError) })}
            </p>
          )}
          {crossPersonaCheckError && (
            <p role="alert" className="chat-pane__send-error">
              {t('navShell.chat.crossPersonaConfirmCheckError', {
                message: sharedErrorText(t, crossPersonaCheckError),
              })}
            </p>
          )}
          {contentTimedOut && !streamedText && (
            <p role="alert" className="chat-pane__content-timeout">
              {t('navShell.chat.contentTimeout')}
            </p>
          )}
          {provenanceOmitted && (
            <p role="alert" className="chat-pane__send-error">
              {t('navShell.chat.provenanceOmissionNotice')}
            </p>
          )}
        </div>
      )}
      <PrivacyGuardianModal
        open={copyReview.phase === 'awaiting-consent'}
        payload={copyReview.phase === 'awaiting-consent' ? copyReview.payload : null}
        onResolve={handleCopyConsentResolve}
        onCancel={handleCopyConsentCancel}
        onDecline={handleCopyConsentCancel}
      />
      <CrossPersonaConfirmModal
        open={pendingCrossPersonaFacts !== null}
        facts={pendingCrossPersonaFacts ?? []}
        onResolve={handleCrossPersonaResolve}
        onCancel={handleCrossPersonaCancel}
      />
      {/* items.id=902: the Focus tools slot. Which panels a Focus hosts is
          shipped data (focus_tool_panels); today only Tech Support has one,
          the one-time collection consent (items.id=920). Renders nothing for
          a Focus with none. */}
      {!collapsed && (
        <FocusToolsSlot
          key={`${personaId}:${focusId}`}
          personaId={personaId}
          focusId={focusId}
        />
      )}
      {planRequest && (
        <StrategyChooser
          key={`${personaId}:${contextKey}:${focusId}:${planRequest.kind === 'resume' ? planRequest.runId : 'send'}`}
          personaId={personaId}
          contextKey={contextKey}
          focusId={focusId}
          autoLocal={planRequest.kind === 'resume' && planRequest.autoLocal}
          onApproved={handlePlanApproved}
          onClose={() => setPlanRequest(null)}
        />
      )}
      {/* items.id=939: web search, the QR chat only. Its key drops the card
          when the chat changes or a message is sent. */}
      {focusId === 'quick-ask' && !collapsed && (
        <SearchCard
          key={`${personaId}:${contextKey}:${searchRound}`}
          personaId={personaId}
          contextKey={contextKey}
        />
      )}
      <form
        className="chat-pane__input-row"
        onSubmit={(e) => {
          e.preventDefault()
          handleSend()
        }}
      >
        <label className="chat-pane__input-label" htmlFor={`chat-pane-input-${contextKey}`}>
          {t('navShell.chat.inputLabel')}
        </label>
        <textarea
          id={`chat-pane-input-${contextKey}`}
          className="chat-pane__input"
          rows={inputRows(draft)}
          value={draft}
          placeholder={t('navShell.chat.inputPlaceholder')}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            // items.id=939: Enter sends, Shift+Enter is a new line.
            const sends = enterSends({
              key: e.key,
              shiftKey: e.shiftKey,
              isComposing: e.nativeEvent.isComposing,
            })
            if (sends) {
              e.preventDefault()
              handleSend()
            }
          }}
          onFocus={() => {
            if (collapsed) onExpand?.()
          }}
        />
        <button type="submit" disabled={draft.trim().length === 0 || sending}>
          {t('navShell.chat.sendButton')}
        </button>
        {/* items.id=1080: here so it is in reach in the compact floor too. */}
        {activeRunId !== null && canStop(streamed) && (
          <button
            type="button"
            aria-label={t('navShell.chat.stopLabel')}
            disabled={stoppingRunId === activeRunId}
            onClick={() => handleStop(activeRunId)}
          >
            {t('navShell.chat.stop')}
          </button>
        )}
      </form>
      {/* items.id=501 slice 2: the generic copy affordance, in the expanded
          chat and the compact floor alike. Its label is the feedback, except
          for a block, whose reason is shown here (audit M-7): the floor has
          no transcript, where the native copy's notice sits. */}
      {copyReview.phase === 'blocked' && copyReview.source === 'button' && (
        <p
          role="alert"
          className="chat-pane__copy-review-notice chat-pane__copy-review-notice--blocked"
        >
          {copyReview.message ?? t('navShell.chat.copyBlocked')}
        </p>
      )}
      <div className="chat-pane__copy-last-row">
        <button
          type="button"
          className="chat-pane__copy-last-button"
          disabled={copyLastDisabled}
          onClick={handleCopyLast}
        >
          {copyLastLabel}
        </button>
      </div>
    </div>
  )
}
