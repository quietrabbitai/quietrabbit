// The line that stays while the app is open without a confirmed recovery phrase
// (items.id=637). It has no way to be dismissed; auth/firstRun.ts phraseReminder
// decides whether it is there and what it offers. The live region is mounted empty and filled once, so it is announced
// once, and the button is outside it.

import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import type { PhraseReminderKind } from '../auth/firstRun'

interface PhraseReminderProps {
  kind: PhraseReminderKind
  onMakeOne: () => void
}

export function PhraseReminder({ kind, onMakeOne }: PhraseReminderProps) {
  const { t } = useTranslation()
  const [filled, setFilled] = useState(false)
  useEffect(() => {
    const timer = window.setTimeout(() => setFilled(true), 0)
    return () => window.clearTimeout(timer)
  }, [])

  return (
    <div className="nav-shell__phrase-reminder">
      {/* <output> has role="status". */}
      <output>
        {filled &&
          {
            missing: t('auth.phraseReminder.text'),
            lost: t('auth.phraseReminder.lost'),
            unchecked: t('auth.phraseReminder.unchecked'),
          }[kind]}
      </output>
      {kind !== 'unchecked' && (
        <button type="button" onClick={onMakeOne}>
          {t('auth.phraseReminder.makeOne')}
        </button>
      )}
    </div>
  )
}
