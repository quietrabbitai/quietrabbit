// items.id=580 with 400 (decisions.id=1052 point 2): the flat "Your Focuses" list of
// one Persona, in the Library screen. A Focus opens its FocusSettingsPane in place,
// one at a time; that pane holds the one setting, where the Focus can send things.
// The grouped Persona screen stays with items.id=400 (PersonaHub.tsx).
//
// HistoryScreen mounts it keyed by Persona, so nothing of one Persona survives a
// switch. Closing a pane with a question open answers nothing: nothing is saved.

import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands } from '../bindings'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'
import { thrownText } from '../lib/commandError'
import { FocusSettingsPane } from './FocusSettingsPane'
import { readYourFocuses, type YourFocuses as Read } from './focusList.ts'
import './YourFocuses.css'

export interface YourFocusesProps {
  userId: string
  personaId: string
}

export function YourFocuses({ userId, personaId }: YourFocusesProps) {
  const { t } = useTranslation()
  const [read, setRead] = useState<Read | null>(null)
  const [openId, setOpenId] = useState<string | null>(null)

  useEffect(() => {
    let cancelled = false
    readYourFocuses(commands, personaId)
      .catch((e: unknown): Read => ({ status: 'error', error: thrownText(e) }))
      .then((result) => {
        if (!cancelled) setRead(result)
      })
    return () => {
      cancelled = true
    }
  }, [personaId])

  return (
    <div className="your-focuses">
      <h2 className="your-focuses__title">{t('navShell.yourFocuses.heading')}</h2>
      {read === null && <p>{t('navShell.yourFocuses.loading')}</p>}
      {read?.status === 'error' && (
        <p role="alert">
          {t('navShell.yourFocuses.loadError', { message: sharedErrorText(t, read.error) })}
        </p>
      )}
      {read?.status === 'ok' && read.rows.length === 0 && (
        <p>{t('navShell.yourFocuses.empty')}</p>
      )}
      {read?.status === 'ok' && read.rows.length > 0 && (
        <ul className="your-focuses__list">
          {read.rows.map((focus) => (
            <li key={focus.id}>
              <button
                type="button"
                className="your-focuses__row"
                aria-expanded={openId === focus.id}
                onClick={() => setOpenId(openId === focus.id ? null : focus.id)}
              >
                {focus.name}
              </button>
              {openId === focus.id && (
                <FocusSettingsPane
                  userId={userId}
                  personaId={personaId}
                  focusId={focus.id}
                  focusName={focus.name}
                />
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}
