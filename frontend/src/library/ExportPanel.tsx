// items.id=1051: Export to Word, inline under the Library list.
import { useEffect, useState, type FormEvent } from 'react'
import { useTranslation } from 'react-i18next'
import { commands } from '../bindings'
import { joinList } from '../navShell/sharedLogFormat.ts'
import { afterCheck, afterExport, canSave, kindSuffixes, problem, type ExportPhase } from './exportFlow.ts'

export function ExportPanel({
  outputId,
  personaId,
  onSaved,
  onClose,
}: {
  outputId: string
  personaId: string
  onSaved: () => void
  onClose: () => void
}) {
  const { t } = useTranslation()
  const [state, setState] = useState<ExportPhase>({ phase: 'checking' })
  const [belongs, setBelongs] = useState(false)
  const [password, setPassword] = useState('')

  useEffect(() => {
    let cancelled = false
    commands.checkDocumentExport(outputId, personaId).then((answer) => {
      if (!cancelled) setState(afterCheck(answer))
    })
    return () => {
      cancelled = true
    }
  }, [outputId, personaId])

  useEffect(() => {
    if (state.phase === 'idle') onClose()
  }, [state, onClose])

  const save = (event: FormEvent, kinds: string[]) => {
    event.preventDefault()
    if (!canSave(kinds, belongs, password)) return
    setState({ phase: 'saving' })
    const typed = kinds.length === 0 ? null : password
    setPassword('')
    commands.exportDocument(outputId, personaId, typed).then((answer) => {
      if (answer.status === 'ok' && answer.data.saved) onSaved()
      setState(afterExport(kinds, answer))
    })
  }

  const words = (error: Parameters<typeof problem>[0]) => {
    const { password, suffix, params } = problem(error)
    return password
      ? t(`auth.rotationErrors.${suffix}`, params)
      : t(`navShell.libraryPane.export.error.${suffix}`, params)
  }

  return (
    <div className="library-pane__action-pane">
      {state.phase === 'saving' && <p data-export-saving>{t('navShell.libraryPane.export.saving')}</p>}
      {state.phase === 'confirm' && (
        <form onSubmit={(event) => save(event, state.kinds)}>
          <p>{t('navShell.libraryPane.export.warning')}</p>
          {state.kinds.length > 0 && (
            <>
              <p>
                {t('navShell.libraryPane.export.found', {
                  kinds: joinList(
                    kindSuffixes(state.kinds).map((k) => t(`navShell.libraryPane.export.kind.${k}`)),
                  ),
                })}
              </p>
              <label className="library-pane__export-field">
                <input
                  type="checkbox"
                  checked={belongs}
                  onChange={(e) => setBelongs(e.target.checked)}
                />
                <span>{t('navShell.libraryPane.export.belongs')}</span>
              </label>
              <label className="library-pane__export-field">
                <span>{t('navShell.libraryPane.export.password')}</span>
                <input
                  type="password"
                  autoComplete="current-password"
                  value={password}
                  onChange={(e) => setPassword(e.target.value)}
                />
              </label>
            </>
          )}
          {state.error && <p role="alert">{words(state.error)}</p>}
          <div className="library-pane__export-buttons">
            <button type="submit" disabled={!canSave(state.kinds, belongs, password)}>
              {t('navShell.libraryPane.export.saveButton')}
            </button>
            <button type="button" onClick={onClose}>
              {t('navShell.libraryPane.export.cancelButton')}
            </button>
          </div>
        </form>
      )}
      {state.phase === 'saved' && (
        <output>
          <p>
            {t(
              state.marked
                ? 'navShell.libraryPane.export.saved'
                : 'navShell.libraryPane.export.savedNotMarked',
            )}
          </p>
        </output>
      )}
      {state.phase === 'failed' && <p role="alert">{words(state.error)}</p>}
      {(state.phase === 'saved' || state.phase === 'failed') && (
        <button type="button" onClick={onClose}>
          {t('navShell.libraryPane.closeView')}
        </button>
      )}
    </div>
  )
}
