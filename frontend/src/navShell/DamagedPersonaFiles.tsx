// One damaged file of the open Persona (items.id=1083): says which, and offers
// to set it aside and start a new one. Nothing is deleted. It renders nothing
// almost always. It is in the layout column, so the native Cloud Chat pane
// starts under it.

import '../auth/DamagedData.css'
import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands, type DamagedKind } from '../bindings'

export function DamagedPersonaFiles({ personaId }: { personaId: string }) {
  const { t } = useTranslation()
  const [kinds, setKinds] = useState<DamagedKind[]>([])
  const [failed, setFailed] = useState(false)
  const [busy, setBusy] = useState(false)
  const [moved, setMoved] = useState(false)

  useEffect(() => {
    let gone = false
    commands
      .listDamagedPersonaFiles(personaId)
      .then((result) => {
        if (!gone && result.status === 'ok') setKinds(result.data)
      })
      .catch(() => {
        // No Tauri bridge (plain browser).
      })
    return () => {
      gone = true
    }
  }, [personaId])

  if (kinds.length === 0 && !moved) return null

  // Only the three kinds a Persona's files have.
  const lines: Partial<Record<DamagedKind, string>> = {
    personal_facts: t('navShell.damagedPersonaFile.personalFacts'),
    chat_history: t('navShell.damagedPersonaFile.chatHistory'),
    saved_results: t('navShell.damagedPersonaFile.savedResults'),
  }

  const setAside = async (kind: DamagedKind) => {
    setBusy(true)
    setFailed(false)
    const result = await commands.setAsideDamagedPersonaFile(personaId, kind)
    setBusy(false)
    if (result.status === 'ok') {
      setKinds((all) => all.filter((k) => k !== kind))
      setMoved(true)
      return
    }
    setFailed(true)
  }

  return (
    <div role="alert" className="damaged-data damaged-data--notice">
      {kinds.map((kind) => (
        <div key={kind}>
          <p>{lines[kind]}</p>
          <div className="damaged-data__buttons">
            <button type="button" disabled={busy} onClick={() => void setAside(kind)}>
              {t('navShell.damagedPersonaFile.setAside')}
            </button>
          </div>
        </div>
      ))}
      {moved && <p>{t('navShell.damagedPersonaFile.restart')}</p>}
      {failed && <p>{t('navShell.damagedPersonaFile.failed')}</p>}
    </div>
  )
}
