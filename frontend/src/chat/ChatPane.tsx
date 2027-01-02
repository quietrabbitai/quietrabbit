// Real chat/transcript component -- the thing behind MiddleZone's chatPane
// prop, replacing the placeholder <p> stubs previously in NavShell.tsx's
// personaHub branch and CloudChatAccessPane.tsx's conversation pane. One
// component for both (items.id=501 slice 3 removed the gate3Track flag, the
// only behavioral difference, along with the per-reply review it fed).

import { isDamagedFileText, thrownText } from '../lib/commandError'
import { useCallback, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore, type ReactNode } from 'react'
import { SearchCard } from '../webSearch/SearchCard'
import { enterSends, inputRows, keepsEnd } from '../webSearch/webSearchRules'
import { useTranslation } from 'react-i18next'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import {
  commands,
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
import { CONTINUE_MESSAGE, continuableReplyId } from './continueReply'
import { PLAIN_CHAT_FOCUS_ID } from './plainChat'
import { openAtMessage, requestToServe } from './openAtMessage'
import { awayNotice, composer, refused, savedAnyway, splitRefusal, takeForSend, shownAs, typed } from './heldSends'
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
import { DraftCheck } from './DraftCheck'
import { DraftNote } from './DraftNote'
import { WritingModelOffer } from './WritingModelOffer'
import { awaitsTypedAnswer, checkRecord, versionNote } from './draftCheckRules'
import { useCopyReview } from '../copyReview/useCopyReview'
import { useCopyGestures } from '../copyReview/useCopyGestures'
import { CopyReviewModal } from '../copyReview/CopyReviewModal'
import { CopyReviewNotice } from '../copyReview/CopyReviewNotice'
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
  /** items.id=902: the Focus's own name on the collapsed strip. Omitted: the plain
   *  chat's. */
  focusName?: string | null
  /** items.id=902: the set-up question of this chat's Focus, shown after its
   *  messages. */
  setUp?: ReactNode
  /** items.id=902: that question is not answered yet, so nothing may be sent. */
  sendBlocked?: boolean
  /** items.id=902: the context key of this chat while it is read, empty and has no
   *  message on its way; else null. */
  onFresh?: (contextKey: string | null) => void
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

export function ChatPane({
  contextKey,
  userId,
  personaId,
  focusId,
  collapsed = false,
  onExpand,
  onCopyModalOpenChange,
  firstUseName = null,
  focusName = null,
  setUp = null,
  sendBlocked = false,
  onFresh,
}: ChatPaneProps) {
  const { t } = useTranslation()
  const [messages, setMessages] = useState<MessageInfo[]>([])
  const [loadError, setLoadError] = useState<string | null>(null)
  // items.id=1088: the box, and any refused message waiting to go back into it.
  // Set during render, so another Persona's box never shows a refused text.
  const [box, setBox] = useState(() => composer(personaId))
  if (box.persona !== personaId) setBox(shownAs(box, personaId))
  const draft = box.draft
  const [searchRound, setSearchRound] = useState(0)
  const [sendError, setSendError] = useState<string | null>(null)
  /** items.id=1105: the crisis resources a refused send came back with. */
  const [refusedCrisis, setRefusedCrisis] = useState<string | null>(null)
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
  // items.id=416, 498: the copy review this screen shares with the Library.
  const copyReview = useCopyReview(personaId, 'fail')
  const runCopyReview = copyReview.run
  const copyState = copyReview.state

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

  const [readKey, setReadKey] = useState<string | null>(null)
  const fresh = readKey === contextKey && messages.length === 0 && !sending && planRequest === null
  useEffect(() => {
    onFresh?.(fresh ? contextKey : null)
  }, [fresh, contextKey, onFresh])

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

  // items.id=939: leaving a chat ends its web search card and any detection.
  useEffect(
    () => () => {
      if (focusId === PLAIN_CHAT_FOCUS_ID) void commands.dismissWebSearch(personaId, contextKey)
    },
    [personaId, contextKey, focusId],
  )

  // Re-fetch on mount / contextKey change -- MiddleZone won't remount this
  // component for a contextKey change on its own (see this component's own
  // header comment), so re-fetching on identity change is this component's
  // job, not MiddleZone's.
  useEffect(() => {
    setSendError(null)
    setRefusedCrisis(null)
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
          setReadKey(contextKey)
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
      // sites (both plain chat, a single-step Focus, so there's only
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
    if (sendBlocked) return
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
    setRefusedCrisis(null)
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
        // items.id=904: only the turn being sent leaves the box, so text typed
        // meanwhile is kept, and a turn re-sent after an approval is not left in it.
        setBox((b) => takeForSend(b, text))
        const keep = (away: boolean) => setBox((b) => refused(b, personaId, text, away))
        setProvenanceOmitted(false)
        setSearchRound((round) => round + 1)
        // items.id=904 step 8: the dev simulation answers the first send of a chat with
        // plan_required, so the chooser can be seen with no model-block Focus.
        if (import.meta.env.DEV && simulatedSendNeedsPlan(contextKey)) {
          setPlanRequest({ kind: 'send', text })
          keep(false)
          return
        }
        // items.id=908: while a draft check is the last thing said, a typed
        // answer to it changes the draft and starts no run.
        if (awaitsTypedAnswer(messages)) {
          const answered = await commands
            .answerTypedDraftCheck(personaId, contextKey, text)
            .catch(() => ({ status: 'error' as const, error: 'internal error' }))
          if (chat.stale) {
            // Not taken as an answer, and nothing else will be sent from here:
            // it goes back too (items.id=1088).
            if (answered.status === 'error' || !answered.data) keep(true)
            return
          }
          if (answered.status === 'error') {
            setSendError(answered.error)
            keep(false)
            return
          }
          if (answered.data) {
            setMessages(answered.data.messages)
            return
          }
        }
        const result = await commands
          .sendMessage({
            persona_id: personaId,
            context_key: contextKey,
            content: text,
            focus_id: focusId,
            confirmed_cross_persona_fact_ids: confirmedFactIds,
          })
          .catch(() => ({ status: 'error' as const, error: 'internal error' }))
        if (result.status !== 'ok') {
          // decisions.id=607: shown even when this chat has been left.
          const { code, crisis } = splitRefusal(result.error)
          setRefusedCrisis(crisis)
          result.error = code
        }
        if (chat.stale) {
          if (result.status !== 'ok' && !savedAnyway(result.error)) keep(true)
          return
        }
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
          // items.id=823 IPC-7 (task 200 F3): the turn was saved; it is shown from
          // the chat and does not go back to the box.
          if (savedAnyway(result.error)) {
            const shown = await commands.listMessages(personaId, contextKey).catch(() => null)
            if (!chat.stale && shown?.status === 'ok') setMessages(shown.data)
            return
          }
          // IPC-3: the box was cleared for the send; a refused send puts it
          // back, above anything typed since.
          keep(false)
        }
      })
      .finally(() => {
        sendGuard.end()
        setSending(false)
      })
  }, [
    draft,
    messages,
    personaId,
    contextKey,
    focusId,
    resolveCrossPersonaConfirmation,
    sendGuard,
    sendBlocked,
    chatReads,
  ])

  // items.id=1079: the button under a reply that reached its length limit or was
  // stopped. It leaves with the press, so focus goes to the message box: the next
  // thing to type, and Stop is the next stop after it.
  const inputRef = useRef<HTMLTextAreaElement>(null)
  const continuableId = continuableReplyId(messages, isGenerating || sending)
  const handleContinue = () => {
    inputRef.current?.focus()
    handleSend(CONTINUE_MESSAGE)
  }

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
  const lastAssistantMessage = [...messages]
    .reverse()
    .find((m) => m.sender === 'assistant' && m.kind !== 'fact_check')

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

  const copyModalOpen = copyState.phase === 'awaiting-consent'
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

  // items.id=416 (decisions.id=766): every copy of chat content is reviewed,
  // by selection here (useCopyGestures: native copy, drag-out and PRIMARY) or
  // by the Copy last response button. A selection across messages is ONE new
  // composition: a single review of the concatenated text.
  const messageListRef = useRef<HTMLUListElement>(null)
  const blockTranscriptDrag = useCopyGestures(
    () => messageListRef.current,
    // The selection may reach past the list (Ctrl+A, the device panel), so there is
    // no way around the review from here.
    (text) => runCopyReview(text, 'native'),
  )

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

  // items.id=1098: a search result opened this chat at one message. Declared
  // after the two follow effects above, so it has the last word on where the
  // transcript stands once the message is there.
  const messageRequest = useSyncExternalStore(openAtMessage.subscribe, openAtMessage.current)
  const [foundMessageId, setFoundMessageId] = useState<string | null>(null)
  useEffect(() => {
    if (collapsed) return
    const serve = requestToServe(messageRequest, contextKey, messages)
    if (!serve) return
    const row = Array.from(
      messageListRef.current?.querySelectorAll<HTMLLIElement>('li[data-message-id]') ?? [],
    ).find((li) => li.dataset.messageId === serve.messageId)
    if (!row) return
    followEndRef.current = false
    row.scrollIntoView({ block: 'center' })
    setFoundMessageId(serve.messageId)
    openAtMessage.done(serve)
  }, [collapsed, contextKey, messages, messageRequest])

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

  // Disabled while a reply is generating, while a copy is in flight (scan,
  // modal), and when there is no copyable newest reply.
  const copyInFlight =
    copyState.phase === 'scanning' || copyState.phase === 'awaiting-consent'
  const copyLastDisabled = isGenerating || copyInFlight || lastCopyableReply === null
  const copyLastLabel = copyInFlight
    ? t('navShell.chat.copyLastChecking')
    : copyState.phase === 'passed'
      ? t('navShell.chat.copyLastCopied')
      : copyState.phase === 'failed' ||
          copyState.phase === 'blocked' ||
          copyState.phase === 'nothing-left'
        ? t('navShell.chat.copyLastFailed')
        : t('navShell.chat.copyLastButton')
  // The button's label says copied or failed; a reason or a removal needs
  // words too (audit M-7), and the floor has no transcript to hold them.
  const copyButtonNotice =
    copyState.phase !== 'idle' &&
    copyState.phase !== 'scanning' &&
    copyState.source === 'button' &&
    (copyState.phase === 'blocked' ||
      copyState.phase === 'nothing-left' ||
      (copyState.phase === 'passed' && copyState.removed))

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
        .catch((e: unknown) => undo(thrownText(e)))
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
      .catch((e: unknown) => undo(thrownText(e)))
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
        setRetryCancelError({ runId, message: thrownText(e) })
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
            {focusName ?? t('navShell.cloudChatAccessPane.qrBannerName')}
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
          {/* items.id=1083: the banner above names a damaged file. */}
          {isDamagedFileText(loadError) && <p>{t('screenErrors.hiddenWhileDamaged')}</p>}
          {loadError && !isDamagedFileText(loadError) && (
            <p role="alert">
              {t('navShell.chat.loadError', { message: sharedErrorText(t, loadError) })}
            </p>
          )}
          {messages.length === 0 && !loadError && !sendBlocked && (
            <p>{t('navShell.chat.emptyTranscript')}</p>
          )}
          {messages.length === 0 && !loadError && !sendBlocked && firstUseName !== null && (
            <p>{t('navShell.chat.firstUseLine', { name: firstUseName })}</p>
          )}
          <ul className="chat-pane__message-list" ref={messageListRef} onDragStart={blockTranscriptDrag}>
            {messages.map((m) => {
              const codeRow = codeRowOf(m, runStop?.runId ?? null)
              const codeText = codeRow === 'didNotFinish' ? t('navShell.chat.replyDidNotFinish') : ''
              const check = checkRecord(m)
              const version = versionNote(m)
              return (
                <li
                  key={m.id}
                  className={`chat-pane__message chat-pane__message--${m.sender}`}
                  data-message-id={m.id}
                  data-found={m.id === foundMessageId ? '' : undefined}
                >
                  {version && (
                    <span className="chat-pane__incomplete-note">
                      {t('navShell.chat.draftCheck.version', {
                        version: version.version,
                        list: version.changed.join(', '),
                        interpolation: { escapeValue: false },
                      })}
                    </span>
                  )}
                  {check ? (
                    <DraftCheck
                      row={m}
                      record={check}
                      personaId={personaId}
                      contextKey={contextKey}
                      busy={isGenerating || sending || sendBlocked}
                      onMessages={setMessages}
                      onWriteAgain={() =>
                        handleSend(t('navShell.chat.draftCheck.writeAgainMessage'))
                      }
                    />
                  ) : noticeFor(m, { get: finalFailureOf }) && resumingNow?.runId !== m.focus_run_id ? (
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
                  {m.is_draft && !m.is_error && m.content !== '' && m.id !== liveMessageId && (
                    <DraftNote />
                  )}
                  {isIncompleteReply(m) && m.id !== liveMessageId && (
                    <span className="chat-pane__incomplete-note">
                      {m.reply_status === 'cancelled'
                        ? t('navShell.chat.replyStoppedPartway')
                        : m.reply_status === 'truncated'
                          ? t('navShell.chat.replyLengthLimit')
                          : t('navShell.chat.replyIncomplete')}
                    </span>
                  )}
                </li>
              )
            })}
          </ul>
          {/* items.id=1079: after the list, so a copied selection never holds its label. */}
          {continuableId !== null && !sendBlocked && (
            <button type="button" className="chat-pane__continue" onClick={handleContinue}>
              {t('navShell.chat.continueButton')}
            </button>
          )}
          {copyState.phase !== 'idle' && copyState.source === 'native' && (
            <CopyReviewNotice review={copyReview} />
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
          {awayNotice(box) && (
            <p role="alert" className="chat-pane__send-error">
              {t('navShell.chat.refusedBack')}
            </p>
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
          {setUp}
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
      {/* items.id=1105 (decisions.id=607): outside the transcript, which an open
          plan chooser can shrink to nothing. */}
      {!collapsed && refusedCrisis && (
        <p role="alert" className="chat-pane__send-error chat-pane__crisis-block">
          {refusedCrisis}
        </p>
      )}
      <CopyReviewModal review={copyReview} />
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
      {focusId === PLAIN_CHAT_FOCUS_ID && !collapsed && (
        <SearchCard
          key={`${personaId}:${contextKey}:${searchRound}`}
          personaId={personaId}
          contextKey={contextKey}
        />
      )}
      {!collapsed && !sendBlocked && focusId === 'writing-assistant' && <WritingModelOffer focusId={focusId} refused={sendError === 'writing_model_needed'} />}
      <form
        className="chat-pane__input-row"
        hidden={sendBlocked}
        onSubmit={(e) => {
          e.preventDefault()
          handleSend()
        }}
      >
        <label className="chat-pane__input-label" htmlFor={`chat-pane-input-${contextKey}`}>
          {t('navShell.chat.inputLabel')}
        </label>
        <textarea
          ref={inputRef}
          id={`chat-pane-input-${contextKey}`}
          className="chat-pane__input"
          rows={inputRows(draft)}
          value={draft}
          placeholder={t('navShell.chat.inputPlaceholder')}
          onChange={(e) => setBox((b) => typed(b, e.target.value))}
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
      {copyButtonNotice && <CopyReviewNotice review={copyReview} />}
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
