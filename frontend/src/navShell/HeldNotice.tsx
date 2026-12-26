// items.id=973: under a saved detail that stays on this computer. Says why, and
// makes it an ordinary fact after one confirmation (decisions.id=1012 point 4).
import { useState } from 'react'
import { useTranslation } from 'react-i18next'
import type { HeldView } from '../bindings'
import { heldAction, heldReason, type HeldText } from '../lib/heldDetail.ts'

export interface HeldNoticeProps {
  held: HeldView
  busy: boolean
  onRelease: () => void
}

export function HeldNotice({ held, busy, onRelease }: HeldNoticeProps) {
  const { t } = useTranslation()
  const tt = t as unknown as HeldText
  const [asking, setAsking] = useState(false)
  const action = heldAction(tt, held)
  return (
    <div className="held-notice">
      <p>{heldReason(tt, held)}</p>
      {action !== null && !asking && (
        <button type="button" disabled={busy} onClick={() => setAsking(true)}>
          {action}
        </button>
      )}
      {asking && (
        <>
          <p>{t('navShell.held.confirmText')}</p>
          <button
            type="button"
            disabled={busy}
            onClick={() => {
              setAsking(false)
              onRelease()
            }}
          >
            {t('navShell.held.confirm')}
          </button>
          <button type="button" onClick={() => setAsking(false)}>
            {t('navShell.held.cancel')}
          </button>
        </>
      )}
    </div>
  )
}
