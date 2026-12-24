// The line that stays while the app is open without a confirmed recovery phrase
// (items.id=637). It has no way to be dismissed; App decides whether it is
// there. The live region is mounted empty and filled once, so it is announced
// once, and the button is outside it.

import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'

export function PhraseReminder({ onMakeOne }: { onMakeOne: () => void }) {
  const { t } = useTranslation()
  const [filled, setFilled] = useState(false)
  useEffect(() => {
    const timer = window.setTimeout(() => setFilled(true), 0)
    return () => window.clearTimeout(timer)
  }, [])

  return (
    <div className="nav-shell__phrase-reminder">
      {/* <output> has role="status". */}
      <output>{filled ? t('auth.phraseReminder.text') : ''}</output>
      <button type="button" onClick={onMakeOne}>
        {t('auth.phraseReminder.makeOne')}
      </button>
    </div>
  )
}
