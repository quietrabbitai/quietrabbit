// items.id=685 (decisions.id=867 point 2): what an account with no Persona sees
// in place of the workspace (a creation that failed, or an older account). One
// action, which creates "Personal".

import { useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands, type PersonaInfo } from '../../bindings'
import { sharedErrorText } from '../../i18n/sharedErrorText.ts'
import { createFirstPersona } from '../firstPersona'
import './FirstPersonaCard.css'

export interface FirstPersonaCardProps {
  onReady: (personas: PersonaInfo[]) => void
}

export function FirstPersonaCard({ onReady }: FirstPersonaCardProps) {
  const { t } = useTranslation()
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const handleCreate = async () => {
    setBusy(true)
    setError(null)
    const result = await createFirstPersona({
      list: () => commands.listPersonas(),
      create: (name) =>
        commands.createPersona({ name, color: null, persona_type: 'standard' }),
    })
    setBusy(false)
    if (result.status === 'ok') {
      onReady(result.personas)
    } else {
      setError(result.error)
    }
  }

  return (
    <section className="first-persona-card">
      <h2>{t('navShell.firstPersona.title')}</h2>
      <p>{t('navShell.firstPersona.body')}</p>
      {error && (
        <p role="alert">
          {t('navShell.firstPersona.error', { message: sharedErrorText(t, error) })}
        </p>
      )}
      <button type="button" disabled={busy} onClick={() => void handleCreate()}>
        {busy ? t('navShell.firstPersona.creating') : t('navShell.firstPersona.create')}
      </button>
    </section>
  )
}
