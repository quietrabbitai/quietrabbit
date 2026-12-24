// Between signing in and the app (items.id=637): the app opens only once the
// account's recovery phrase is confirmed. The backend keeps that record.
//
//   first phrase  the account was just made and its words are still in memory.
//                 They can be shown again until confirmed.
//   new phrase    nothing to show (the app was closed on the phrase screen, or
//                 the account is from before this item): the new-phrase change.
//                 Only if that change is refused can the person open the app,
//                 for this session.
//
// A failed check never counts as confirmed: it offers Try again and Sign out.
// The words are held here only until the display hides them.

import './PhraseGate.css'
import { useCallback, useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands, type WordAnswer } from '../bindings'
import { sharedErrorText } from '../i18n/sharedErrorText'
import { afterWrongWords, gateView, NO_PENDING_PHRASE, WRONG_WORDS, type GateView } from './firstRun'
import { NewRecoveryPhraseFlow } from './NewRecoveryPhraseFlow'
import { RecoveryPhraseDisplay } from './RecoveryPhraseDisplay'
import type { SignOutNotice } from './rotationErrors'

export interface PhraseGateProps {
  onSettled: () => void
  onSignOut: (notice?: SignOutNotice) => void
}

interface Shown {
  /** null once the words have been hidden. */
  mnemonic: string | null
  positions: number[]
  /** Remounts the display, which keeps its own copy of the words. */
  round: number
}

type Message = 'wrongWords' | 'shownAgain' | null

export function PhraseGate({ onSettled, onSignOut }: PhraseGateProps) {
  const { t } = useTranslation()
  const [view, setView] = useState<GateView | null>(null)
  const [failure, setFailure] = useState<string | null>(null)
  const [shown, setShown] = useState<Shown | null>(null)
  const [message, setMessage] = useState<Message>(null)
  const [tries, setTries] = useState(0)
  const [busy, setBusy] = useState(false)
  const [refused, setRefused] = useState(false)
  // Bumped to ask the backend again.
  const [check, setCheck] = useState(0)
  const [round, setRound] = useState(0)

  const askAgain = useCallback(() => {
    setView(null)
    setShown(null)
    setFailure(null)
    setCheck((n) => n + 1)
  }, [])

  useEffect(() => {
    let cancelled = false
    commands
      .getRecoveryPhraseStatus()
      .catch(() => ({ status: 'error' as const, error: 'internal error' }))
      .then((result) => {
        if (cancelled) return
        if (result.status === 'ok') setView(gateView(result.data))
        else setFailure(result.error)
      })
    return () => {
      cancelled = true
    }
  }, [check])

  useEffect(() => {
    if (view === 'open') onSettled()
  }, [view, onSettled])

  useEffect(() => {
    if (view !== 'firstPhrase') return
    let cancelled = false
    commands
      .getRecoveryKeyDisplay()
      .catch(() => ({ status: 'error' as const, error: 'internal error' }))
      .then((result) => {
        if (cancelled) return
        if (result.status === 'ok') {
          setShown({
            mnemonic: result.data.mnemonic,
            positions: result.data.confirm_positions,
            round,
          })
        } else if (result.error === NO_PENDING_PHRASE) {
          askAgain()
        } else {
          setFailure(result.error)
        }
      })
    return () => {
      cancelled = true
    }
  }, [view, round, askAgain])

  const confirm = async (answers: WordAnswer[]) => {
    setBusy(true)
    setMessage(null)
    let result: Awaited<ReturnType<typeof commands.confirmFirstRecoveryPhrase>>
    try {
      result = await commands.confirmFirstRecoveryPhrase(answers)
    } catch {
      result = { status: 'error', error: 'internal error' }
    }
    setBusy(false)
    if (result.status === 'ok') {
      setShown(null)
      onSettled()
      return
    }
    if (result.error === NO_PENDING_PHRASE) {
      askAgain()
      return
    }
    if (result.error !== WRONG_WORDS) {
      setFailure(result.error)
      return
    }
    const next = afterWrongWords(tries)
    setTries(next.tries)
    setMessage(next.showAgain ? 'shownAgain' : 'wrongWords')
    if (next.showAgain) {
      setShown(null)
      setRound((n) => n + 1)
    }
  }

  const signOutButton = (
    <button type="button" onClick={() => onSignOut()}>
      {t('auth.phraseGate.signOut')}
    </button>
  )

  if (failure !== null) {
    return (
      <div className="phrase-gate">
        <p role="alert">{t('auth.phraseGate.checkFailed', { message: sharedErrorText(t, failure) })}</p>
        <button type="button" onClick={askAgain}>
          {t('auth.phraseGate.tryAgain')}
        </button>
        {signOutButton}
      </div>
    )
  }

  if (view === 'newPhrase') {
    return (
      <div className="phrase-gate">
        <h2 className="phrase-gate__heading">{t('auth.phraseGate.newHeading')}</h2>
        <NewRecoveryPhraseFlow
          intro={t('auth.phraseGate.newIntro')}
          cancelLabel={t('auth.phraseGate.signOut')}
          onClose={() => onSignOut()}
          onBusyChange={setBusy}
          onSignOut={onSignOut}
          onRefused={() => setRefused(true)}
        />
        {refused && (
          <>
            <p>{t('auth.phraseGate.skipNote')}</p>
            <button type="button" onClick={onSettled} disabled={busy}>
              {t('auth.phraseGate.skip')}
            </button>
          </>
        )}
      </div>
    )
  }

  if (view !== 'firstPhrase' || shown === null) {
    return (
      <div className="phrase-gate">
        <p>{t('auth.phraseGate.checking')}</p>
      </div>
    )
  }

  return (
    <div className="phrase-gate">
      {message === 'shownAgain' && <p role="alert">{t('auth.phraseGate.shownAgain')}</p>}
      <RecoveryPhraseDisplay
        key={shown.round}
        mnemonic={shown.mnemonic}
        confirmPositions={shown.positions}
        onWordsHidden={() => {
          setMessage(null)
          setShown((prev) => (prev ? { ...prev, mnemonic: null } : prev))
        }}
        onConfirm={(answers) => void confirm(answers)}
        onCancel={() => onSignOut()}
        submitLabel={t('auth.phraseGate.confirm')}
        busy={busy}
        text={{
          heading: t('auth.phraseGate.heading'),
          intro: t('auth.phraseGate.intro'),
          warning: t('auth.phraseGate.warning'),
          cancel: t('auth.phraseGate.signOut'),
        }}
        error={message === 'wrongWords' && <p role="alert">{t('auth.phraseGate.wrongWords')}</p>}
      />
    </div>
  )
}
