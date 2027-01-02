// Navigation shell -- items.id=404 rework. Previously IA_SPEC Section 2's
// flat top strip (fixed buttons + Persona cluster + temporary-button
// chain) dispatching to whatever ContentDescriptor currentContent()
// resolved. That entire model is superseded by
// Specifications/HIERARCHICAL_NAV_SHELL_DESIGN_20260902.md: there is no
// flat top strip in the target design at all. This file now just fetches
// the two small pieces of shared data every rail needs (personas, the
// current session id) and mounts WorkspaceShell -- the 4-rail dock -- as
// the only thing this screen ever shows.
//
// What used to live here and is now gone, not just unwired: the top-strip
// JSX itself, the Persona-button cluster, the temporary-button/breadcrumb
// chain, and NavShellContent's whole dispatch-by-ContentDescriptor
// function. Nothing in the new UI can construct a personaHub/focusSettings
// destination any more (PersonaHub.tsx's own action-row callbacks were the
// only thing that ever did) -- see navShellConfig.ts's own header comment
// for the full reasoning and what got deleted vs. what didn't.
//
// PersonaHub.tsx and FocusSettingsPane.tsx themselves are UNTOUCHED, just
// unimported here now -- their disposition is items.id=400's scope, not
// this item's. Concrete consequence: there is currently no UI path to
// view a Persona's Focus list at all. Flagged in this item's session
// handoff, confirmed acceptable by Jason for this build (temporary, until
// items.id=400's chain lands) -- not silently absorbed or worked around.

import { useEffect, useState } from 'react'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { useTranslation } from 'react-i18next'
import './NavShell.css'
import { commands, type PersonaInfo, type PrivacyFilterStatus } from '../bindings'
import { AccountSecurityScreen } from '../auth/AccountSecurityScreen'
import { PhraseReminder } from './PhraseReminder'
import { DamagedPersonaFiles } from './DamagedPersonaFiles'
import type { PhraseReminderKind } from '../auth/firstRun'
import type { SignOutNotice } from '../auth/rotationErrors'
import { StepReviewHost } from '../stepReview/StepReviewHost'
import { WorkspaceShell } from './WorkspaceShell'
import { PanelBoundary } from '../ErrorBoundary'
import { showFirstPersonaCard } from './firstPersona'
import { FirstPersonaCard } from './persona/FirstPersonaCard'
import { showPrivacyCheckBanner, showPrivacyRetry } from './privacyCheckBanner'
import {
  effectOfProgress,
  isPrivacyModelProgress,
  mergeHealthRead,
  TASK_PROGRESS_EVENT,
} from './privacyModelProgress'
import {
  DEFAULT_NAV_STATE,
  getCurrentUserId,
  requireCurrentUserId,
  setActivePersonaId,
  setBoardDensity,
  setDominantRail,
  updateWorkspacePair,
  type DockRailId,
  type DominancePairState,
  type NavState,
} from './navShellConfig'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'

export interface NavShellProps {
  /** Sign out of the session, optionally leaving a message on the login screen.
   *  Owned by App (items.id=769); the Account security panel calls it. */
  onSignOut: (notice?: SignOutNotice) => void
  /** No confirmed recovery phrase: the reminder stays up (items.id=637). */
  phraseReminder: PhraseReminderKind | null
}

export function NavShell({ onSignOut, phraseReminder }: NavShellProps) {
  const { t } = useTranslation()
  // 'recoveryPhrase': opened from the reminder, on that section.
  const [accountSecurityOpen, setAccountSecurityOpen] = useState<boolean | 'recoveryPhrase'>(false)
  const [navState, setNavState] = useState<NavState>(DEFAULT_NAV_STATE)
  // null until the list has loaded (items.id=685: an empty list shows the card).
  const [personas, setPersonas] = useState<PersonaInfo[] | null>(null)
  const [personaError, setPersonaError] = useState<string | null>(null)
  // items.id=618, 678: a read on mount, then live updates from the model setup
  // task's "task-progress" events (see privacyModelProgress.ts). A failed
  // get_health leaves this null (no banner): the status is unknown, not
  // known-unavailable.
  const [privacyFilter, setPrivacyFilter] = useState<PrivacyFilterStatus | null>(null)

  useEffect(() => {
    // NavShell only mounts once App.tsx's login gate has confirmed a
    // session, so this should always be non-null in practice -- guarded
    // anyway rather than assumed, since this effect doesn't itself know
    // that invariant holds.
    const userId = getCurrentUserId()
    if (!userId) return
    commands.listPersonas().then((result) => {
      if (result.status === 'ok') {
        setPersonas(result.data)
      } else {
        setPersonaError(result.error)
      }
    })
  }, [])

  // The listener is registered BEFORE the first read, so no event can fall in
  // the gap; a read that answers after an event arrived is ignored as stale. The
  // cancelled flag covers React StrictMode's mount-unmount-mount: listen()
  // resolves asynchronously, so a cleanup that runs first must detach the
  // listener the moment it arrives.
  useEffect(() => {
    let cancelled = false
    let unlisten: UnlistenFn | undefined
    let eventSeen = false
    const readHealth = (authoritative: boolean) => {
      commands.getHealth().then((result) => {
        if (cancelled || result.status !== 'ok') return
        const read = result.data.privacy_filter
        setPrivacyFilter((current) => mergeHealthRead(eventSeen && !authoritative, current, read))
      })
    }
    listen<unknown>(TASK_PROGRESS_EVENT, (event) => {
      if (!isPrivacyModelProgress(event.payload)) return
      const effect = effectOfProgress(event.payload)
      if (effect.kind === 'ignore') return
      eventSeen = true
      if (effect.kind === 'status') setPrivacyFilter(effect.status)
      else readHealth(true)
    })
      .then((fn) => {
        if (cancelled) fn()
        else unlisten = fn
      })
      .catch(() => {
        // No Tauri bridge (plain browser): the read below still works where
        // commands do, and there is nothing else to do.
      })
      .then(() => {
        if (!cancelled) readHealth(false)
      })
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [])

  const handleRetryPrivacyModel = () => {
    // The answer is the status right after the request; progress events follow.
    // A refusal (a build without the filter, a developer model) changes nothing.
    commands.retryPrivacyModelSetup().then((result) => {
      if (result.status === 'ok') setPrivacyFilter(result.data)
    })
  }

  const handleSetActivePersonaId = (personaId: string) => {
    setNavState(setActivePersonaId(personaId))
  }

  const handleSetDominantRail = (rail: DockRailId) => {
    setNavState(setDominantRail(rail))
  }

  const handleSetBoardDensity = (density: 'full' | 'compact') => {
    setNavState(setBoardDensity(density))
  }

  const handleUpdatePair = (
    updater: (prev: DominancePairState) => DominancePairState,
  ) => {
    setNavState(updateWorkspacePair(updater))
  }

  return (
    <main className="nav-shell">
      {/* items.id=637: first in the column, so it takes its own space and the
          native Cloud Chat pane below starts under it. Nothing dismisses it. */}
      {phraseReminder && (
        <PhraseReminder
          kind={phraseReminder}
          onMakeOne={() => setAccountSecurityOpen('recoveryPhrase')}
        />
      )}
      {navState.activePersonaId && (
        <DamagedPersonaFiles
          // Its own key: two siblings with the same one leave elements behind.
          key={`damaged-${navState.activePersonaId}`}
          personaId={navState.activePersonaId}
        />
      )}
      {personaError && (
        <p role="alert" className="nav-shell__persona-load-error">
          {t('navShell.personaLoadError', { message: sharedErrorText(t, personaError) })}
        </p>
      )}
      {showPrivacyCheckBanner(privacyFilter) && (
        // CHAT-BRAND REVIEW: copy, placement (strip vs corner chip), per-state
        // wording, severity and the Cloud Chat native-pane z-order.
        <output className="nav-shell__privacy-check">
          {t('navShell.privacyCheck.placeholder')}
          {showPrivacyRetry(privacyFilter) && (
            <button
              type="button"
              className="nav-shell__privacy-check-retry"
              onClick={handleRetryPrivacyModel}
            >
              {t('navShell.privacyCheck.retryPlaceholder')}
            </button>
          )}
        </output>
      )}
      <div className="nav-shell__content">
        {showFirstPersonaCard(personas) ? (
          <PanelBoundary>
            <FirstPersonaCard onReady={setPersonas} />
          </PanelBoundary>
        ) : (
          <WorkspaceShell
            userId={requireCurrentUserId()}
            activePersonaId={navState.activePersonaId}
            onActivePersonaIdChange={handleSetActivePersonaId}
            personas={personas ?? []}
            dominantRail={navState.workspace.dominantRail}
            onDominantRailChange={handleSetDominantRail}
            boardDensity={navState.workspace.boardDensity}
            onBoardDensityChange={handleSetBoardDensity}
            pair={navState.workspace.pair}
            onUpdatePair={handleUpdatePair}
          />
        )}
      </div>
      {/* items.id=769: Account security entry point -- a corner button, not a
          fifth dock rail (decisions in the item's approved plan, Q1). */}
      <button
        type="button"
        className="nav-shell__account-button"
        onClick={() => setAccountSecurityOpen(true)}
      >
        {t('auth.accountSecurity.openButton')}
      </button>
      {/* items.id=884: the outbound review of an external step's prompt. One host
          for every run of the active Persona (keyed by it, so nothing carries over a
          Persona switch); it hides the native Cloud Chat pane itself while it shows. */}
      {navState.activePersonaId && (
        <PanelBoundary key={`review-${navState.activePersonaId}`}>
          <StepReviewHost personaId={navState.activePersonaId} />
        </PanelBoundary>
      )}
      {accountSecurityOpen !== false && (
        <PanelBoundary>
        <AccountSecurityScreen
          openRecoveryPhrase={accountSecurityOpen === 'recoveryPhrase'}
          onClose={() => setAccountSecurityOpen(false)}
          onSignOut={onSignOut}
        />
        </PanelBoundary>
      )}
    </main>
  )
}
