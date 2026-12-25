// Cloud Chat -- rail + content-pane hosting (items.id=359,
// replacing the former two-box selector + fixed-split-column model,
// items.id=3/202/223's original harness-derived layout). items.id=384
// slice 4 (decisions.id=735) generalized the collapse mechanic into a
// true bidirectional dominance pair -- see this file's own inline notes
// below and useDominancePair.ts's header comment for what changed and
// why.
//
// TIER3_ACCESS_MODEL.md Session 3 (decisions.id=731-733): the rail lists
// every candidate provider (no cap); at most one pane is ever composited
// at a time (activeProviderId, mirrored to Rust's own PaneManager.active_pane
// via commands.setActivePane -- see pane_host.rs); QR's own conversation
// collapses to a minimal floor whenever a provider is active, freeing
// near-full height for that provider's own page. QR is collapsed, not
// unmounted, while a provider is active -- ChatPane's own `collapsed`
// prop keeps its message state (and live entry bar) mounted throughout,
// per Jason's explicit build-time preference for showing the real last
// response in the collapsed floor, not a placeholder.
//
// decisions.id=735/738 (items.id=384 slice 4): the pair is now
// symmetric. When Cloud Chat is the expanded region (dominant === 'cloudChat' and
// Board isn't expanded either), the layout is the rail+content-pane, QR
// collapsed to its own row above it. Whenever Cloud Chat is NOT the expanded
// region -- Chat dominant, or Board expanded (floor) -- the rail+
// content-pane is replaced by CloudChatCollapsedStrip, an always-present
// click-to-expand bar (items.id=391 tenth pass: never hidden outright any
// more, just one of the three peer rows -- see WorkspaceShell.tsx's own
// header comment on the "three bars, one expanded" model). No live entry
// field on CloudChatCollapsedStrip regardless (that's the resolved answer to
// decisions.id=738's flagged question: only QR's own collapsed floor gets
// a live entry field, since only QR has a QR-owned conversation to keep
// live).
//
// items.id=501 slice 3 (decisions.id=846): the per-reply Gate3 review that used
// to render its modal and blocked/withheld alerts here is retired. The Cloud
// Chat bar is always clickable and enters Cloud Chat directly; the only
// Privacy Guardian review in chat is the copy-time one, owned by ChatPane.

import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from 'react'
import { useTranslation } from 'react-i18next'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { commands, type PopupOpenedPayload, type ChatInfo, type PaneRectFraction, type PersonaInfo } from '../bindings'
import { ChatPane } from '../chat/ChatPane'
import { ChatHistoryList } from '../chat/ChatHistoryList'
import { PersonaBox } from './persona/PersonaBox'
import { autoSelectStep, firstUseName } from './firstPersona'
import { isBlockingOverlayActive, subscribeBlockingOverlay } from '../auth/blockingOverlay'
import { requireCurrentUserId, type DominancePairState } from './navShellConfig'
import { CloudChatCollapsedStrip } from './CloudChatCollapsedStrip'
import { useDominancePair } from './useDominancePair'
import { keepActiveChatForPersona } from './keepActiveChatForPersona'
import { createUnsentChat, returnStep, type ReturnStepState } from './unsentChat'
import {
  computeActivePaneRect,
  pixelRectToFraction,
  type PanePixelRect,
} from '../cloudChatAccess/paneLayout'
import { watchDevicePixelRatio } from '../cloudChatAccess/paneScaleWatch'
import { PaneHitLayer } from '../cloudChatAccess/PaneHitLayer'
import { PopupHitLayer } from '../cloudChatAccess/PopupHitLayer'
import { CloudChatSelector } from '../cloudChatAccess/CloudChatSelector'
import {
  fetchActiveProviders,
  type Provider,
} from '../cloudChatAccess/cloudChatAccessConfig'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'
import { mergeListedPopups } from '../cloudChatAccess/popupSync'

// items.id=234 -- host-owned popup subsystem. PopupClosedPayload is
// hand-declared, not generated: an event payload, not a command type, same
// convention as PrivacyGuardianModal.tsx's own ConsentRequestPayload -- see
// commands/cloud_chat_pane.rs for the Rust side. PopupOpenedPayload is also
// what list_pane_popups returns, so it comes from bindings.ts.
interface PopupClosedPayload {
  provider_id: string
}

// items.id=1093 -- hand-declared like PopupClosedPayload.
interface PaneNotLoadedPayload {
  provider_id: string
}

export interface CloudChatAccessPaneProps {
  /** The currently-active Persona (navShellConfig.ts's NavState.activePersonaId,
   *  a standing field independent of which top-level screen is showing --
   *  items.id=384 slice 1 removed the earlier capture-on-transition
   *  workaround this comment used to describe). Routinely null now --
   *  items.id=384 slice 3 removed the old gate requiring a Persona be
   *  selected before this screen is even reachable (WorkspaceShell.tsx
   *  mounts this component regardless), so null here means "no Persona
   *  chosen yet," a real, expected state, not just a brief render-order
   *  gap -- see the cloudChatUnavailable branch below. */
  personaId: string | null
  /** items.id=384 slice 7: the new-chat persona dot-picker's "quiet"
   *  switch -- see navShellConfig.ts's setActivePersonaId for why this is
   *  a distinct action from selecting a Persona via the top-strip/Persona
   *  hub. */
  onPersonaChange: (personaId: string) => void
  /** Already fetched once at NavShell's own top level -- threaded down
   *  through WorkspaceShell rather than re-fetched here. */
  personas: PersonaInfo[]
  /** NavState.workspace.pair -- see useDominancePair.ts. */
  pair: DominancePairState
  onUpdatePair: (updater: (prev: DominancePairState) => DominancePairState) => void
  /** items.id=391 (tenth pass), generalized by items.id=404: true whenever
   *  neither Chat nor Cloud Chat is the outer 4-rail dock's dominant rail
   *  (WorkspaceShell's `dominantRail !== 'chat' && dominantRail !== 'cloudChat'`
   *  -- Board or Library[='history'] being dominant both set this now, not
   *  just Board as pre-404). Collapses QR to a one-row floor (ChatPane's
   *  own collapsed strip: mark + last-message snippet + a real, focusable
   *  entry bar, matching the mockup's chat-floor) instead of unmounting
   *  it. No CEF-lifecycle reason to unmount: the concern was always about
   *  Cloud Chat's own open panes, and Board/Library[='history'] becoming dominant
   *  already forces dominantRail away from 'cloudChat' first (each of their
   *  own dock-bar click handlers sets dominantRail directly, never
   *  through pair.dominant), so there's never an open pane actively
   *  compositing while floor is true. The dominant rail's own bar and the
   *  second-opinion bar (below) both still render while floor is true --
   *  see this file's header comment on the tenth-pass "three bars, one
   *  expanded" model, now five; floor only collapses QR's own row, not
   *  the others. */
  floor?: boolean
  /** items.id=391: fires when the floor (above) is clicked or its entry
   *  bar focused -- WorkspaceShell's own onDominantRailChange('chat'),
   *  making Chat the expanded region (a one-step swap as of the tenth
   *  pass, not a multi-stage growth -- see WorkspaceShell.tsx's own
   *  header comment). Distinct from reclaimChat (which this component
   *  uses for its OTHER collapse case, dominant === 'cloudChat'): dominant is
   *  already 'chat' whenever floor is true, so reclaiming it again would
   *  be a no-op. */
  onFloorExpand?: () => void
  /** items.id=404: fires whenever an action INSIDE this component means
   *  "make Chat or Cloud Chat the outer 4-rail dock's dominant rail" --
   *  CloudChatCollapsedStrip's own expand, the Cloud Chat content-head's "back to
   *  chat" click, and ChatPane's own non-floor collapsed-strip click (the
   *  dominant === 'cloudChat' case). See WorkspaceShell.tsx's own header
   *  comment for why this is a set of direct calls at those specific
   *  sites rather than a generic effect mirroring pair.dominant. */
  onDominantRailChange: (rail: 'chat' | 'cloudChat') => void
  /** items.id=404: ChatHistoryList's toggle no longer opens its own
   *  dropdown -- it calls this instead, which WorkspaceShell wires to
   *  make the History rail dominant with this Persona pre-selected. */
  onOpenHistory: (target: { personaId: string }) => void
  /** items.id=404: History's "resume this chat" row-action -- set by
   *  WorkspaceShell when a specific past chat is picked from History's
   *  action-pane. Consumed once (same shape as onFloorExpand): this
   *  effect switches to it, then calls onPendingChatSelectionConsumed so
   *  WorkspaceShell clears it and the effect doesn't refire. */
  pendingChatSelection?: ChatInfo | null
  onPendingChatSelectionConsumed?: () => void
}

export function CloudChatAccessPane({
  personaId,
  onPersonaChange,
  personas,
  pair,
  onUpdatePair,
  floor = false,
  onFloorExpand,
  onDominantRailChange,
  onOpenHistory,
  pendingChatSelection = null,
  onPendingChatSelectionConsumed,
}: CloudChatAccessPaneProps) {
  const { t } = useTranslation()
  const [providers, setProviders] = useState<Provider[]>([])
  const [providerError, setProviderError] = useState<string | null>(null)
  // items.id=384 slice 7 (decisions.id=739): null means "the pre-existing
  // flat tier3-access-{personaId} conversation" -- the default view, not
  // a loading state. Set to a real ChatInfo by either starting a new chat
  // (PersonaBox's onChange, wired to handleStartNewChat -- items.id=543
  // retired the standalone NewChatPersonaPicker this used to say) or
  // picking a past one (ChatHistoryList).
  // Deliberately NOT persisted to NavState -- unlike `pair`, losing this
  // selection on a Board-toggle remount just means the default view
  // reappears, not any data loss (nothing here is hidden/torn down the
  // way a live CEF pane would be).
  const [activeChat, setActiveChat] = useState<ChatInfo | null>(null)

  // items.id=543: PersonaBox's selector popover -- controlled here (not
  // internal to PersonaBox) because two triggers need to open the SAME
  // popover: the box itself, and clicking Chat's empty rail body while no
  // Persona is active yet (PERSONA_SELECTOR_DESIGN_ITEM543_20260921.md
  // Section 2.1).
  const [personaBoxOpen, setPersonaBoxOpen] = useState(false)

  // A chat belongs to exactly one Persona (decisions.id=741) -- if
  // personaId changes out from under this component (the Persona hub's
  // own Persona buttons still work independently of this pane, per
  // navShellConfig.ts's setActivePersonaId doc comment), whatever chat
  // was showing belongs to the OLD Persona and must not keep showing
  // under the new one. Falls back to the new Persona's own default view,
  // same as a fresh mount would.
  //
  // items.id=584: only a chat owned by a DIFFERENT Persona is stale.
  // handleStartNewChat sets a fresh chat for the NEW Persona and calls
  // onPersonaChange in the same tick, so this effect used to fire right
  // after it and discard that chat, dropping the user into the persistent
  // flat tier3-access-{personaId} thread instead of the fresh one
  // decisions.id=823 requires. See keepActiveChatForPersona.ts.
  useEffect(() => {
    setActiveChat((prev) => keepActiveChatForPersona(prev, personaId))
  }, [personaId])

  const {
    dominant,
    openProviderIds,
    activeProviderId,
    openError,
    setOpenError,
    activate,
    close,
    reload,
    reclaimChat,
    markCloudChatReady,
  } = useDominancePair(pair, onUpdatePair)

  // items.id=1093: panes whose page was not loaded (left-over site data could
  // not be cleared first). Such a pane is not drawn, so the message in its
  // place is visible.
  const [notLoaded, setNotLoaded] = useState<Record<string, true>>({})
  const activeNotLoaded = activeProviderId !== null && activeProviderId in notLoaded

  // items.id=501 slice 2: true while ChatPane's flagged-copy Privacy
  // Guardian modal is open. A native provider pane draws above the webview,
  // so syncPaneLayout pushes an empty layout while this is set.
  const [copyModalOpen, setCopyModalOpen] = useState(false)
  // items.id=769: same hide, for DOM layers that are not this pane's own
  // children (the key-rotation overlay, the Account security panel). They
  // register in auth/blockingOverlay; any holder hides the panes.
  const blockingOverlayActive = useSyncExternalStore(
    subscribeBlockingOverlay,
    isBlockingOverlayActive,
  )
  const panesHidden = copyModalOpen || blockingOverlayActive

  // items.id=404: the three internal actions that mean "make Cloud Chat/Chat
  // the outer dock's dominant rail" -- see this component's own
  // onDominantRailChange doc comment and WorkspaceShell.tsx's header
  // comment for why these are direct wraps, not a generic effect.
  const activateAndPromote = useCallback(
    (providerId: string) => {
      onDominantRailChange('cloudChat')
      activate(providerId)
    },
    [activate, onDominantRailChange],
  )
  // items.id=501 slice 1 (decisions.id=846): the Cloud Chat bar's one action.
  // Entering Cloud Chat needs no message, persona or review -- it is not
  // driven by any Gate 3 outcome any more (the old auto-promote after an
  // approved review is gone).
  const enterCloudChat = useCallback(() => {
    onDominantRailChange('cloudChat')
    markCloudChatReady()
  }, [markCloudChatReady, onDominantRailChange])
  const reclaimChatAndPromote = useCallback(() => {
    onDominantRailChange('chat')
    reclaimChat()
  }, [reclaimChat, onDominantRailChange])

  /** The content pane's own placeholder body -- its bounding rect IS the
   *  active pane's on-screen rect (computeActivePaneRect). Deliberately
   *  NOT the same element as the content-pane header (see this file's
   *  module doc / the session handoff): Rust composites CEF's texture
   *  directly into exactly this rect, so any DOM chrome meant to stay
   *  visibly on top (the header/close button) must live in a sibling
   *  element outside it, never inside. */
  const contentBodyRef = useRef<HTMLDivElement>(null)
  const [paneRects, setPaneRects] = useState<Record<string, PanePixelRect>>({})
  // items.id=234: backend-authoritative popup rects, keyed by parent
  // provider id -- see PopupHitLayer's own doc for why this is not
  // frontend-measured the way paneRects is. Stays local to this
  // component (not lifted into useDominancePair) -- popup bookkeeping is
  // CEF-pane-specific plumbing, not part of "which side is dominant."
  const [popupRects, setPopupRects] = useState<Record<string, PaneRectFraction>>({})

  const syncPaneLayout = useCallback(() => {
    const body = contentBodyRef.current
    if (!body || panesHidden || activeNotLoaded) {
      // items.id=501 slice 2: copyModalOpen also lands here -- see its
      // declaration. items.id=391: reachable via the ResizeObserver effect's own
      // requestAnimationFrame callback (below) if .content-body unmounts
      // in the gap between scheduling and the frame actually firing --
      // same stale-rect risk as the effect's own early return just above
      // it, so the same fix applies here too.
      setPaneRects({})
      void commands.setPaneLayout([], window.devicePixelRatio)
      return
    }
    const rects = computeActivePaneRect(body.getBoundingClientRect(), activeProviderId)
    setPaneRects(rects)
    const entries = Object.entries(rects).map(([providerId, rect]) => ({
      provider_id: providerId,
      rect: pixelRectToFraction(rect, window.innerWidth, window.innerHeight),
    }))
    commands.setPaneLayout(entries, window.devicePixelRatio).then((result) => {
      if (result.status !== 'ok') {
        setOpenError(result.error)
      }
    })
  }, [activeProviderId, setOpenError, panesHidden, activeNotLoaded])

  useEffect(() => {
    const body = contentBodyRef.current
    if (!body) {
      // BUG FOUND + FIXED (2026-09-02, live-verification pass): reclaiming
      // Chat (or otherwise leaving Cloud Chat dominant) unmounts .content-body
      // -- syncPaneLayout itself never runs in that case (this early
      // return used to skip even calling it), so nothing ever told Rust
      // the active pane's rect was gone. Confirmed live (Jason): the
      // Cloud Chat pane visually stayed on screen after reclaiming ("not
      // closing"), even though reclaimChat's own setActivePane(null) call
      // already fires was_hidden(true) CEF-side -- that alone was never
      // enough. This mirrors exactly what the mount/unmount effect
      // further below already had to learn the hard way (its own comment
      // there): was_hidden only pauses CEF's internal repaint; render()
      // decides WHERE to draw purely from PaneLayoutState, and a pane
      // with a stale-but-still-registered rect keeps getting composited
      // there regardless of hidden state. Push one final empty layout --
      // same call that effect's own cleanup already uses for the
      // full-component-unmount case, just reached from this internal,
      // still-mounted transition too.
      setPaneRects({})
      void commands.setPaneLayout([], window.devicePixelRatio)
      return
    }
    let frame: number | null = null
    const scheduleSync = () => {
      if (frame !== null) return
      frame = requestAnimationFrame(() => {
        frame = null
        syncPaneLayout()
      })
    }
    scheduleSync()
    const observer = new ResizeObserver(scheduleSync)
    observer.observe(body)
    // items.id=257 (2026-08-28): ResizeObserver only fires when the
    // observed element's own border-box SIZE changes -- a window move (or
    // QR's own expand/collapse, which shifts the content pane's position
    // without necessarily changing its size) needs this too.
    window.addEventListener('resize', scheduleSync)
    // items.id=1006: the same report carries devicePixelRatio, which can
    // change (monitor move, display scale) with no size change at all.
    const unwatchScale = watchDevicePixelRatio(window, scheduleSync)
    return () => {
      unwatchScale()
      observer.disconnect()
      window.removeEventListener('resize', scheduleSync)
      if (frame !== null) cancelAnimationFrame(frame)
    }
  }, [syncPaneLayout])

  useEffect(() => {
    fetchActiveProviders()
      .then(setProviders)
      .catch((e: unknown) =>
        setProviderError(e instanceof Error ? e.message : String(e)),
      )
  }, [])

  // items.id=384 slice 4: this component can now unmount for a reason
  // that ISN'T "the user left Cloud Chat entirely" -- WorkspaceShell.tsx
  // unmounts it whenever Board is 'full' (a real unmount, not
  // CSS-hiding, per that file's own doc on why). Pre-slice-4, unmounting
  // always meant "gone for good in practice" (no other way back short of
  // re-selecting the Persona and reopening Cloud Chat), so closing every open
  // pane on unmount was correct. Now, with the pair's own state persisted
  // in NavState.workspace.pair, an unmount here can be purely cosmetic --
  // the user may toggle straight back to 'compact'/'minimized' a moment
  // later, and the whole point of the persistence decision (2026-09-01
  // scoping session) is that the pane should still be there when they do.
  //
  // Fix: HIDE the active pane on unmount instead of closing it, reusing
  // commands.setActivePane's own existing was_hidden side effect
  // (commands/cloud_chat_pane.rs -- the same mechanism reclaimChat already
  // relies on for "Chat reclaims dominance without closing anything").
  // Re-activate it on (re)mount if NavState still says one should be
  // active. NavState.workspace.pair.activeProviderId is deliberately NOT
  // touched by either half of this effect -- hiding/showing is a Rust-side
  // compositing concern only; the persisted "which provider is active"
  // fact doesn't change just because this component happened to remount.
  //
  // BUG FOUND + FIXED (2026-09-01 live verification pass, cargo tauri dev):
  // setActivePane(null) alone was NOT enough -- confirmed live, the pane
  // kept rendering on top of the Board screen after unmount, and Rust's
  // own logs showed its GL render/queue_draw loop firing continuously the
  // whole time. Root cause, confirmed by reading pane_host.rs/render.rs,
  // is NOT a sequencing race (awaiting setActivePane's promise, or
  // delaying the unmount by a tick, would not have fixed this): was_hidden
  // (which set_active_pane triggers) only pauses CEF's own internal paint
  // cadence -- it has nothing to do with WHERE Rust draws the pane's
  // (possibly-cached) texture. That's governed entirely by
  // PaneLayoutState, the fraction-rect map set_pane_layout writes and
  // render() reads every frame -- render.rs's own doc comment: "a pane
  // with no reported layout yet is skipped, not drawn." The ResizeObserver
  // effect below (syncPaneLayout) is what normally keeps that map current,
  // but its cleanup only disconnects the observer -- it never pushed one
  // final empty layout on unmount, so the pane's LAST real on-screen rect
  // (from just before Board flipped to 'full') stayed registered in Rust
  // forever, and render() kept compositing the pane there. Fix: this
  // effect's cleanup now also clears the layout explicitly
  // (commands.setPaneLayout([])), the same call computeActivePaneRect's
  // own empty-object return (paneLayout.ts, activeProviderId === null
  // case) would have produced if syncPaneLayout ever got one more chance
  // to run post-unmount -- it doesn't, so this pushes that final state by
  // hand instead. Fire-and-forget is fine here (unlike a hypothetical fix
  // that tried to await this before allowing the unmount): there's no DOM
  // left for this call to race against, it's a pure "stop drawing this"
  // message to Rust.
  // activeProviderIdRef (not activeProviderId itself) is what the effect
  // below reads, on BOTH the mount and unmount side -- same idiom as
  // openProviderIdsRef further down (and the pre-slice-4 openPaneIdsRef
  // this replaces): a ref, not the reactive value, is what lets `[]`
  // deps correctly express "run once on mount, once on unmount," rather
  // than "run every time activeProviderId changes" (which would call
  // setActivePane on every activate/close/reclaimChat too, redundant with
  // those functions' own calls).
  const activeProviderIdRef = useRef(activeProviderId)
  useEffect(() => {
    activeProviderIdRef.current = activeProviderId
  }, [activeProviderId])

  useEffect(() => {
    if (activeProviderIdRef.current !== null) {
      commands.setActivePane(activeProviderIdRef.current)
    }
    return () => {
      if (activeProviderIdRef.current !== null) {
        void commands.setActivePane(null)
        // See this effect's own header comment: was_hidden alone doesn't
        // stop Rust from drawing the pane at its last-known rect. Clearing
        // the layout map is what actually does.
        void commands.setPaneLayout([], window.devicePixelRatio)
      }
    }
  }, [])

  // items.id=330 (pre-slice-4) / items.id=384 slice 4: `PaneManager`
  // (Rust) has no way to know this component lost track of a pane. The
  // only real "gone for good" case left after slice 4 is a genuine app
  // exit/reload (beforeunload) -- an ordinary component unmount within a
  // running session no longer means that (see the effect above). This
  // effect's own cleanup used to ALSO call closeAllOpenPanes()
  // unconditionally on every unmount; that call is removed here --
  // closing every pane just because Board toggled to 'full' would have
  // silently destroyed exactly the state the persistence decision this
  // slice implements is meant to keep.
  const openProviderIdsRef = useRef<string[]>([])
  useEffect(() => {
    openProviderIdsRef.current = openProviderIds
  }, [openProviderIds])

  useEffect(() => {
    const closeAllOpenPanes = () => {
      for (const id of openProviderIdsRef.current) {
        void commands.closeCloudChatPane(id)
      }
    }
    window.addEventListener('beforeunload', closeAllOpenPanes)
    return () => {
      window.removeEventListener('beforeunload', closeAllOpenPanes)
    }
  }, [])

  // items.id=1026: providers whose popup state is newer than a list being
  // fetched (popupSync.ts).
  const popupChanged = useRef(new Set<string>())
  const notLoadedChanged = useRef(new Set<string>())

  /** The pane is gone: nothing about it is left to show. */
  const forgetPane = useCallback((providerId: string) => {
    notLoadedChanged.current.add(providerId)
    setNotLoaded((panes) => {
      if (!(providerId in panes)) return panes
      const next = { ...panes }
      delete next[providerId]
      return next
    })
  }, [])

  const handleClose = useCallback(
    (providerId: string) => {
      close(providerId, () => {
        forgetPane(providerId)
        // items.id=234: close_pane's own popup teardown is synchronous on
        // the Rust side, not queued through the same per-tick drain that
        // fires cloud-chat-popup-closed for the other close paths (self-close,
        // navigate-away) -- see PopupClosedPayload's own doc. Clear
        // proactively here rather than waiting for an event that never
        // comes for this specific path.
        popupChanged.current.add(providerId)
        setPopupRects((rects) => {
          if (!(providerId in rects)) return rects
          const next = { ...rects }
          delete next[providerId]
          return next
        })
      })
    },
    [close, forgetPane],
  )

  const handleRetry = useCallback(
    (providerId: string) => {
      reload(providerId, () => forgetPane(providerId))
    },
    [reload, forgetPane],
  )

  // items.id=1093: told when a pane's page is not loaded, and asked on mount
  // for the panes it happened to while this view was not mounted.
  useEffect(() => {
    let unlisten: UnlistenFn | undefined
    let cancelled = false
    const changed = notLoadedChanged.current
    changed.clear()

    listen<PaneNotLoadedPayload>('cloud-chat-pane-not-loaded', (event) => {
      const { provider_id } = event.payload
      changed.add(provider_id)
      setNotLoaded((panes) => ({ ...panes, [provider_id]: true }))
    }).then(async (fn) => {
      if (cancelled) {
        fn()
        return
      }
      unlisten = fn
      const result = await commands.listUnloadedPanes()
      // A refusal (signed out) leaves nothing to show.
      if (cancelled || result.status !== 'ok') return
      const listed = result.data.map((provider_id) => ({ provider_id, rect: true as const }))
      setNotLoaded((panes) => mergeListedPopups(panes, listed, changed))
    })

    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [])

  // items.id=234: cancelled/unlisten idiom per CLAUDE.md (Tauri listeners
  // detached on unmount). cloud-chat-popup-opened/-closed are the two popup-close
  // paths the frontend has no other way to learn about (self-close,
  // parent navigate-away) -- see PopupClosedPayload's own doc for why the
  // parent-pane-close path (handleClose above) does not rely on this.
  useEffect(() => {
    let unlistenOpened: UnlistenFn | undefined
    let unlistenClosed: UnlistenFn | undefined
    let cancelled = false

    const changed = popupChanged.current
    changed.clear()

    const opened = listen<PopupOpenedPayload>('cloud-chat-popup-opened', (event) => {
      const { provider_id, rect } = event.payload
      changed.add(provider_id)
      setPopupRects((rects) => ({ ...rects, [provider_id]: rect }))
    }).then((fn) => {
      if (cancelled) {
        fn()
      } else {
        unlistenOpened = fn
      }
    })

    const closed = listen<PopupClosedPayload>('cloud-chat-popup-closed', (event) => {
      const { provider_id } = event.payload
      changed.add(provider_id)
      setPopupRects((rects) => {
        if (!(provider_id in rects)) return rects
        const next = { ...rects }
        delete next[provider_id]
        return next
      })
    }).then((fn) => {
      if (cancelled) {
        fn()
      } else {
        unlistenClosed = fn
      }
    })

    // items.id=1026 (PANE-10): popups opened while this view was not mounted.
    Promise.all([opened, closed]).then(async () => {
      const result = await commands.listPanePopups()
      // A refusal (signed out) leaves nothing to show.
      if (cancelled || result.status !== 'ok') return
      setPopupRects((rects) => mergeListedPopups(rects, result.data, changed))
    })

    return () => {
      cancelled = true
      unlistenOpened?.()
      unlistenClosed?.()
    }
  }, [])

  /** decisions.id=740, superseded by decisions.id=823 (items.id=543):
   *  create a fresh chat for `persona` and make it the one showing,
   *  switching activePersonaId too. Originally NewChatPersonaPicker's one
   *  action (a standalone dot-picker, now retired); this is now
   *  PersonaBox's onChange, both the expanded and floor-mode instances
   *  below. Still the ONLY way to start a new chat in this build (no
   *  separate "New chat" button) -- but only for an ACTUAL persona
   *  switch. Confirmed live (Jason, click-through): reselecting the
   *  already-active persona in PersonaBox's popover used to still call
   *  commands.createChat, silently replacing whatever conversation was
   *  open even though nothing changed -- corrected below to a no-op in
   *  that case (the popover still closes regardless; that's PersonaBox's
   *  own onClick, not gated here).
   *
   *  items.id=546: no longer calls an IPC command at all. A `chats` row
   *  used to be created here, eagerly, the moment a persona was picked --
   *  before any message existed -- which let empty, message-less chats
   *  accumulate and be indistinguishable from real ones in History. Chat
   *  creation is now lazy: this just mints a fresh "chat-{uuid}"
   *  context_key client-side (same format chat_store::
   *  ensure_chat_and_bump_activity expects) and holds it as a local,
   *  not-yet-persisted placeholder -- the real `chats` row is created
   *  server-side on the first actual send under that context_key. Safe
   *  because nothing in this component ever reads activeChat.id/.title/
   *  .created_at/.last_message_at -- only activeChat.context_key, via
   *  chatContextKey below -- so the placeholder's other fields never need
   *  to be reconciled with the server's real row. */
  const handleStartNewChat = useCallback(
    (persona: PersonaInfo) => {
      if (persona.id === personaId) return
      setActiveChat(createUnsentChat(persona.id))
      onPersonaChange(persona.id)
    },
    [personaId, onPersonaChange],
  )

  // items.id=685: the only Persona of an account is selected once per load, with
  // a new chat, exactly as picking it would (never the flat tier3-access
  // thread). A choice already made is never overridden.
  const autoSelectSettledRef = useRef(false)
  useEffect(() => {
    const step = autoSelectStep(
      autoSelectSettledRef.current,
      personas,
      personaId,
      pendingChatSelection !== null,
    )
    autoSelectSettledRef.current = step.settled
    if (step.select) handleStartNewChat(step.select)
  }, [personas, personaId, pendingChatSelection, handleStartNewChat])

  /** ChatHistoryList's own action -- switch to viewing a past chat.
   *  Persona-scoped already (list_chats is called with the current
   *  personaId), so unlike handleStartNewChat this never touches
   *  activePersonaId. */
  const handleSelectChat = useCallback((chat: ChatInfo) => {
    setActiveChat(chat)
  }, [])

  // items.id=584 follow-up 3: fed by ChatPane's onGenerating below -- the
  // one existing signal for "a reply is in flight," reused rather than
  // inventing a new one.
  const [isGenerating, setIsGenerating] = useState(false)

  // items.id=584: leaving Chat (Board/Library becomes the dominant rail, i.e.
  // floor) and coming back starts a fresh unsent chat for the current Persona,
  // instead of resuming whatever was open -- e.g. a past chat opened from
  // History. Only the floor -> not-floor transition: Cloud Chat also collapses
  // QR but its second-opinion review is OF the current chat, so that path
  // must keep it. Declared BEFORE the pendingChatSelection effect below so
  // History's "resume this chat" (which flips floor in the same commit as
  // setting pendingChatSelection) still ends up on the chosen chat.
  //
  // items.id=584 follow-up 3 (decisions.id=843): "a chat in progress should
  // not be filed to history since the user may never see the response" --
  // so the fresh-reset above must not fire while a reply is still
  // generating, or one finished while away and hasn't been seen yet.
  // returnStep (unsentChat.ts) is the single pure function holding that
  // decision AND the hasUnseenReply bookkeeping together, in the right
  // order (decide, then update) -- this effect just carries its state in a
  // ref and calls it.
  const returnStateRef = useRef<ReturnStepState>({
    floor,
    isGenerating: false,
    personaId,
    hasUnseenReply: false,
  })
  useEffect(() => {
    const { startFresh, next } = returnStep(returnStateRef.current, { floor, isGenerating, personaId })
    returnStateRef.current = next
    if (startFresh && personaId) {
      setActiveChat(createUnsentChat(personaId))
    }
  }, [floor, isGenerating, personaId])

  // items.id=404: History's "resume this chat" row-action lands here --
  // WorkspaceShell sets pendingChatSelection and dominantRail='chat' in
  // the same handler tick (and onActivePersonaIdChange first, if needed),
  // so by the time this effect runs, `personaId` above already matches
  // the chat's own owning Persona. Reuses handleSelectChat's own logic
  // rather than duplicating it.
  useEffect(() => {
    if (!pendingChatSelection) return
    handleSelectChat(pendingChatSelection)
    onPendingChatSelectionConsumed?.()
  }, [pendingChatSelection, handleSelectChat, onPendingChatSelectionConsumed])

  const activeProvider = providers.find((p) => p.id === activeProviderId) ?? null

  // items.id=368: switching the active pane (setActivePane, Rust) hides the
  // OUTGOING pane's own popup CEF-side (was_hidden(true)) but does not close
  // it -- it stays alive/tracked (PaneManager::popups, "one active popup per
  // pane", not cleared until a real cloud-chat-popup-closed event) so it can be
  // reactivated without reloading. This app never emits that close event
  // just because a pane got deactivated, so popupRects (state, keyed by
  // parent pane id) still carried that now-hidden popup's rect -- and its
  // PopupHitLayer div, still pointer-events:auto at its last-known screen
  // position, kept absorbing clicks/keys meant for whichever pane is
  // actually active now, making that pane look frozen (confirmed live,
  // Jason, 2026-08-30: a popup left open on one pane while switching to a
  // different one silently ate input meant for the new pane). Scoping to
  // only the active pane's own popup entry is the fix -- no Rust change
  // needed, this was never a backend focus/activation problem.
  const activePopupRects =
    activeProviderId !== null && activeProviderId in popupRects
      ? { [activeProviderId]: popupRects[activeProviderId] }
      : {}

  // items.id=384 slice 7: ChatPane's own `contextKey` prop already covers
  // this -- no chatId prop was added to ChatPane itself (its own doc
  // comment already calls contextKey "the caller-owned transcript
  // identity," which is exactly what this is). activeChat === null is
  // the pre-existing flat conversation's context_key, unchanged from
  // before this slice. items.id=546: a real chat's own context_key
  // ("chat-{uuid}") is now minted client-side by handleStartNewChat above,
  // not assigned server-side by a create-chat call -- the `chats` row
  // itself is only created lazily, server-side, on the first message
  // actually sent under that context_key.
  // items.id=534 (Option B): this literal is a persisted context_key
  // format (messages_001.sql/messages_002.sql), intentionally kept
  // unchanged by the tier-vocabulary rename -- do not "fix" it to
  // cloud-chat-access-{personaId}, that would orphan every existing
  // user's default-view chat history.
  const chatContextKey = activeChat ? activeChat.context_key : `tier3-access-${personaId}`

  // items.id=501 slice 1: see the empty-persona body below.
  const handleEmptyPersonaBodyActivate = () => {
    if (dominant === 'cloudChat') {
      reclaimChatAndPromote()
    } else {
      setPersonaBoxOpen(true)
    }
  }

  return (
    <div
      className="cloud-chat-access-pane"
      data-dominant={dominant}
      data-floor={floor ? '' : undefined}
    >
      <PaneHitLayer rects={paneRects} />
      {/* items.id=234: mounted AFTER PaneHitLayer -- DOM source order alone
          resolves popup-vs-parent-pane hit-test precedence in any
          overlapping region (see PopupHitLayer's own doc). */}
      <PopupHitLayer popups={activePopupRects} />

      <div
        className="cloud-chat-access-pane__qr"
        data-collapsed={floor || dominant === 'cloudChat' ? '' : undefined}
        data-floor={floor ? '' : undefined}
      >
        {/* items.id=391 (tenth pass -- "three bars, one expanded"
            redesign): the mockup's chat-toolbar (History, persona list)
            no longer lives in its own bordered side column -- confirmed
            live (Jason): a separate boxed toolbar beside the chat panel
            read as "three slightly different screens" bolted together,
            not one consistent design. Folded into THIS bar instead --
            same row that used to carry only the "Quiet Rabbit -- this
            conversation" title, restyled (NavShell.css) to match Board's
            and Cloud Chat's own bars (WorkspaceShell.tsx / CloudChatCollapsedStrip)
            so all three read as the same kind of row. Un-gated from
            personaId, same as the toolbar it replaces -- the persona
            picker inside it is how a user with no Persona yet picks
            their first one, so the bar itself (with a fallback label)
            must render even then, not just once personaId is set.
            ChatHistoryList is the one piece that still needs a real
            personaId (list_chats is Persona-scoped) -- guarded inline.
            Only while QR is fully expanded (dominant === 'chat') AND not
            floored: QR's collapsed floor (dominant === 'cloudChat', or floor
            === true) has its own compact mark via ChatPane's collapsed
            strip already, which has no room for this bar beside it.
            Lives as a SIBLING of .qr-panel (below), never an ancestor of
            ChatPane -- ChatPane's own direct parent must stay constant
            across the dominant toggle so React never remounts it (see
            this pane's own header comment on why: ChatPane's collapsed
            prop is what's supposed to preserve message state, not a
            fresh mount). */}
        {!floor && dominant === 'chat' && (
          <div className="cloud-chat-access-pane__section-header">
            <span className="cloud-chat-access-pane__section-header-name">
              {personaId
                ? t('navShell.cloudChatAccessPane.qrBannerName')
                : t('navShell.content.cloudChatUnavailable')}
            </span>
            <div className="cloud-chat-access-pane__section-header-controls">
              {personaId && (
                <ChatHistoryList
                  onOpenHistory={() => onOpenHistory({ personaId })}
                />
              )}
              <PersonaBox
                personas={personas}
                activePersonaId={personaId}
                onChange={handleStartNewChat}
                open={personaBoxOpen}
                onOpenChange={setPersonaBoxOpen}
              />
            </div>
          </div>
        )}
        {floor && (
          // items.id=391 (Jason, 2026-09-02): "compressed" doesn't mean
          // "just a snippet" -- confirmed live, the floor needs the same
          // persona picker the compact/minimized toolbar has, the
          // compact pills treatment (no room for anything wider in a
          // one-row floor) so switching/starting a chat as a different
          // Persona doesn't require expanding Chat first. Sits beside
          // .qr-panel -- .qr switches to row direction specifically
          // while floor is true (NavShell.css's own [data-floor] rule),
          // unlike the banner case above, which needs .qr in its default
          // column direction (bar on top, .qr-panel's real content
          // below).
          <div className="cloud-chat-access-pane__floor-picker">
            <PersonaBox
              personas={personas}
              activePersonaId={personaId}
              onChange={handleStartNewChat}
              open={personaBoxOpen}
              onOpenChange={setPersonaBoxOpen}
            />
          </div>
        )}
        <div className="cloud-chat-access-pane__qr-panel">
          {personaId ? (
            // decisions.id=743: QR's own identity header now lives above
            // this element (.section-header, this file's own comment on
            // that class) rather than nested inside this branch -- it needs to
            // render even when personaId is null (the persona-picker's
            // "pick your first Persona" case), which this branch by
            // definition never is.
            <ChatPane
              contextKey={chatContextKey}
              userId={requireCurrentUserId()}
              personaId={personaId}
              focusId="quick-ask"
              onGenerating={setIsGenerating}
              collapsed={floor || dominant === 'cloudChat'}
              onExpand={floor ? onFloorExpand : reclaimChatAndPromote}
              onCopyModalOpenChange={setCopyModalOpen}
              firstUseName={firstUseName(personas, personaId)}
            />
          ) : floor ? (
            // items.id=391 (Jason, 2026-09-02, second pass): "compressed"
            // doesn't mean "just a snippet with nothing else" -- reuses
            // ChatPane's own collapsed-strip AND input-row classes
            // (ChatPane.css) together, matching what a real collapsed
            // ChatPane renders below its own strip, so this reads as the
            // same kind of floor, just with nothing to click through to
            // yet. The persona picker lives beside this in the row-level
            // .floor-picker sibling above, not duplicated here.
            //
            // items.id=391 (Jason, 2026-09-02, ninth pass): the input/send
            // used to be plain `disabled` -- confirmed live, that read as
            // genuinely inert instead of as another way to reach the same
            // "pick a Persona" action the collapsed strip and floor-picker
            // already offer. readOnly instead of disabled: still not
            // actually typeable (nothing here is wired to a draft, so
            // picking a Persona -- which drops this component into the
            // real ChatPane branch above -- has nothing that needs to
            // carry over), but focusable/clickable, so clicking or
            // tabbing into the input (or clicking Send) triggers
            // onFloorExpand exactly like clicking the strip does --
            // matching ChatPane's own real collapsed-input onFocus
            // behavior, not a separate mechanism.
            <div className="chat-pane" data-collapsed="">
              <button
                type="button"
                className="chat-pane__collapsed-strip"
                onClick={onFloorExpand}
              >
                <span className="chat-pane__collapsed-mark" aria-hidden="true" />
                {/* items.id=391 (eleventh pass): matches ChatPane.tsx's own
                    real collapsed-strip -- see its comment on why this
                    name is needed at all ("no qr chat bar"). */}
                <span className="chat-pane__collapsed-name">
                  {t('navShell.cloudChatAccessPane.qrBannerName')}
                </span>
                <span className="chat-pane__collapsed-snippet">
                  {t('navShell.content.cloudChatUnavailable')}
                </span>
                <span className="chat-pane__collapsed-expand" aria-hidden="true">
                  {t('navShell.cloudChatCollapsedStrip.expandLabel')}
                </span>
              </button>
              <div className="chat-pane__input-row">
                <label
                  className="chat-pane__input-label"
                  htmlFor="cloud-chat-access-pane-floor-empty-input"
                >
                  {t('navShell.chat.inputLabel')}
                </label>
                <input
                  id="cloud-chat-access-pane-floor-empty-input"
                  type="text"
                  className="chat-pane__input"
                  placeholder={t('navShell.chat.inputPlaceholder')}
                  readOnly
                  onFocus={() => onFloorExpand?.()}
                  onClick={() => onFloorExpand?.()}
                />
                <button type="button" onClick={() => onFloorExpand?.()}>
                  {t('navShell.chat.sendButton')}
                </button>
              </div>
            </div>
          ) : (
            // items.id=391 (Jason, 2026-09-02 live-verification pass): a
            // bare banner here still read as an error, not an invitation
            // to act -- reusing ChatPane's own message-bubble/input-row
            // classes (ChatPane.css, plain global classnames, no CSS
            // Modules -- safe to reuse directly) makes this render as a
            // real chat response ("Select a Persona to begin chatting")
            // instead, with the SAME input row shape a real chat has,
            // just disabled -- there is nowhere to send a message to yet.
            // No picker down here any more (a second copy of it, right
            // above -- see the section-header's own comment on why it's
            // un-gated from personaId now): one picker, not two. Picking a
            // Persona there calls handleStartNewChat (via PersonaBox's
            // onChange), which creates a real chat and switches personaId,
            // dropping this component into the normal ChatPane branch
            // above on the next render -- the disabled input here is
            // never wired to a draft, so nothing needs to carry over.
            //
            // items.id=543 (Section 2.1): clicking this empty rail body
            // itself, not just the PersonaBox above, also opens the same
            // forced selector popover -- the "no Persona active" case has
            // no real content to interact with otherwise. A plain div, not
            // a <button>, because it nests real interactive children (the
            // disabled input/send button below) -- same role="button" +
            // tabIndex + matching onKeyDown convention as PrivacyGuardianModal.tsx's
            // PgCell, for the same reason.
            //
            // items.id=501 slice 1: while Cloud Chat is the expanded region
            // this body is QR's collapsed row and no PersonaBox is rendered
            // (its header only shows while Chat is dominant), so a click
            // brings QR chat forward instead -- otherwise a user who entered
            // Cloud Chat with no Persona could not get back to QR chat.
            <div
              className="chat-pane"
              data-empty-persona-body=""
              role="button"
              tabIndex={0}
              aria-label={t('navShell.personaBox.popoverTitleChoose')}
              onClick={handleEmptyPersonaBodyActivate}
              onKeyDown={(e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                  e.preventDefault()
                  handleEmptyPersonaBodyActivate()
                }
              }}
            >
              <div className="chat-pane__transcript">
                <ul className="chat-pane__message-list">
                  <li className="chat-pane__message chat-pane__message--assistant">
                    <span className="chat-pane__message-content">
                      {t('navShell.content.cloudChatUnavailable')}
                    </span>
                  </li>
                </ul>
              </div>
              <div className="chat-pane__input-row">
                <label
                  className="chat-pane__input-label"
                  htmlFor="cloud-chat-access-pane-empty-input"
                >
                  {t('navShell.chat.inputLabel')}
                </label>
                <input
                  id="cloud-chat-access-pane-empty-input"
                  type="text"
                  className="chat-pane__input"
                  placeholder={t('navShell.chat.inputPlaceholder')}
                  disabled
                />
                <button type="button" disabled>
                  {t('navShell.chat.sendButton')}
                </button>
              </div>
            </div>
          )}
        </div>
      </div>

      {/* items.id=391 (tenth pass): this is the SECOND of the three peer
          bars/regions (Board's own bar/region lives in WorkspaceShell.tsx,
          above this component; QR's row is above, within .qr). Exactly
          one of the three is ever the fully-expanded region -- Cloud Chat gets
          the rail+content-pane split ONLY while it's the expanded one
          (!floor && dominant === 'cloudChat'); every other combination
          (floor, or dominant === 'chat') renders CloudChatCollapsedStrip
          instead, unconditionally -- Jason's own framing for this pass:
          "a Cloud Chat bar always visible" (originally worded "second
          opinion"; renamed per decisions.id=811). No redundant "back to
          Board" button here any more either -- WorkspaceShell's own
          board-bar already covers that whenever Board isn't expanded,
          which is exactly whenever Cloud Chat CAN be the expanded region. */}
      {!floor && dominant === 'cloudChat' ? (
        <>
          {/* items.id=391 (eleventh pass): promoted out of the rail
              column's own <h3> -- confirmed live (Jason): "the QR chat
              and Cloud Chat need consistent headers... expanded
              partially or fully." A heading buried inside the narrow
              220px rail column couldn't visually match QR's own
              full-width header bar no matter how it was styled; this bar
              is the SAME .section-header class QR's own header uses
              (NavShell.css), just title-only -- no controls, unlike QR's
              (History/persona picker have no Cloud Chat equivalent). */}
          <div className="cloud-chat-access-pane__section-header">
            <span className="cloud-chat-access-pane__section-header-name">
              {t('navShell.cloudChatAccessPane.heading')}
            </span>
          </div>
          <div className="cloud-chat-access-pane__split-area">
          <div className="cloud-chat-access-pane__rail-col">
            {providerError && (
              <p role="alert">
                {t('navShell.cloudChatAccessPane.providerError', {
                  message: sharedErrorText(t, providerError),
                })}
              </p>
            )}
            {providers.length === 0 && !providerError && (
              <p>{t('navShell.cloudChatAccessPane.loadingProviders')}</p>
            )}
            {providers.length > 0 && dominant === 'cloudChat' && (
              // items.id=359: the rail is persistent once the gate clears --
              // unlike the retired selector screen, it does not disappear
              // once a pane opens (TIER3_ACCESS_MODEL.md States section 3).
              // items.id=384 slice 4 bug fix: this used to gate on
              // reviewOutcome === 'approved', which is local component
              // state that resets to null on every remount (WorkspaceShell
              // unmounts this component whenever Board goes 'full'). That
              // made the rail's own provider list vanish on return even
              // though the pair itself (dominant/activeProviderId/
              // openProviderIds, all in NavState.workspace.pair) correctly
              // persisted -- confirmed live, 2026-09-01 verification pass.
              // dominant is the right signal: this whole block is already
              // inside the dominant === 'cloudChat' branch (see below), so this
              // check is really just making explicit what's already true --
              // dominant becomes 'cloudChat' when the user enters Cloud Chat
              // (the bar, enterCloudChat) or activates a provider -- since
              // items.id=501 slice 1 no Gate3 outcome is involved. It lives
              // in NavState, so it survives the remount that local state
              // such as reviewOutcome doesn't.
              <CloudChatSelector
                providers={providers}
                openPaneIds={openProviderIds}
                activeProviderId={activeProviderId}
                onActivate={activateAndPromote}
                onClose={handleClose}
              />
            )}
          </div>

          <div className="cloud-chat-access-pane__content-pane">
            {activeProviderId !== null && (
              // items.id=391 (Jason, 2026-09-02): the mockup's own
              // content-head/content-body both carry "click to collapse
              // Tier 3, bring QR chat forward" -- reclaimChat, the SAME
              // action the QR floor's own collapsed strip already
              // triggers, just from a second, more discoverable spot.
              // Only the head (not content-body) gets this here: the
              // active pane's own CEF texture composites directly into
              // .content-body's bounding rect (that element's own doc
              // comment), so a click handler there would fight the real
              // page's own interactivity -- every click meant for the
              // external provider's page would also collapse Cloud Chat.
              // The head is plain DOM chrome, nothing composited over it,
              // so it's a safe, always-available "back to chat" target.
              // This does NOT touch boardSize -- reclaimChat only ever
              // sets dominant back to 'chat'; Board stays exactly however
              // it was (minimized bar if that's where this session
              // started), never jumping to full/dominant the way the
              // rail's separate "Active Board" button deliberately does.
              <div
                className="cloud-chat-access-pane__content-head"
                onClick={reclaimChatAndPromote}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault()
                    reclaimChatAndPromote()
                  }
                }}
                role="button"
                tabIndex={0}
                title={t('navShell.cloudChatAccessPane.contentHeadReclaimTitle')}
              >
                <span className="cloud-chat-access-pane__content-head-name">
                  {activeProvider?.name ?? activeProviderId}
                </span>
                {/* items.id=853: the user's way out of a popup. Lives here,
                    in the head, because the head is outside the pane rect
                    (never under the GLArea texture) and the popup rect is
                    capped to the pane rect (pane_host.rs resolve_popup_rect),
                    so a popup cannot cover this button. Only while the
                    active pane's popup is open. Ctrl+W does the same
                    (PopupHitLayer). Wording is Chat-BRAND copy. */}
                {activeProviderId in activePopupRects && (
                  <button
                    type="button"
                    className="cloud-chat-access-pane__content-head-popup-close"
                    onClick={(e) => {
                      e.stopPropagation()
                      void commands.closeCloudChatPopup(activeProviderId)
                    }}
                    // The head's own Enter/Space handler reclaims Chat; a key
                    // press on this button must only activate the button.
                    onKeyDown={(e) => e.stopPropagation()}
                  >
                    {t('navShell.cloudChatAccessPane.popupCloseButton')}
                  </button>
                )}
                <button
                  type="button"
                  className="cloud-chat-access-pane__content-head-close"
                  title={t('navShell.cloudChatAccessPane.contentCloseButton')}
                  onClick={(e) => {
                    e.stopPropagation()
                    handleClose(activeProviderId)
                  }}
                >
                  &times;
                </button>
              </div>
            )}
            <div ref={contentBodyRef} className="cloud-chat-access-pane__content-body">
              {activeProviderId === null && (
                <p className="cloud-chat-access-pane__content-empty">
                  {t('navShell.cloudChatAccessPane.contentEmptyPrompt')}
                </p>
              )}
              {activeNotLoaded && (
                <div className="cloud-chat-access-pane__content-not-loaded" role="alert">
                  <p>{t('navShell.cloudChatAccessPane.notLoadedMessage')}</p>
                  <div>
                    <button type="button" onClick={() => handleRetry(activeProviderId)}>
                      {t('navShell.cloudChatAccessPane.notLoadedRetry')}
                    </button>
                    <button type="button" onClick={() => handleClose(activeProviderId)}>
                      {t('navShell.cloudChatAccessPane.notLoadedClose')}
                    </button>
                  </div>
                </div>
              )}
            </div>
          </div>
          </div>
        </>
      ) : (
        <CloudChatCollapsedStrip
          providers={providers}
          openProviderIds={openProviderIds}
          activeProviderId={activeProviderId}
          onExpand={activateAndPromote}
          onExpandRail={enterCloudChat}
        />
      )}

      {openError && (
        <p role="alert">
          {t('navShell.cloudChatAccessPane.openError', { message: sharedErrorText(t, openError) })}
        </p>
      )}
    </div>
  )
}
