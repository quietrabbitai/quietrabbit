import { useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands, type LaunchQuestionView, type LaunchState } from '../bindings'
import { launchErrorText } from './launchErrorText'
import './FocusSetUp.css'

/** items.id=902: the one set-up question of a Focus ("What are you writing?"). Its
 *  words and options are shipped data. Nothing is chosen for the person: Start waits
 *  for a choice. */
export function FocusSetUp({
  personaId,
  contextKey,
  focusId,
  question,
  current,
  takeFocus,
  onAnswered,
  onOneTime,
}: {
  personaId: string
  contextKey: string
  focusId: string
  question: LaunchQuestionView
  /** The answer being changed, or null. */
  current: string | null
  /** The chat is new: the keyboard goes to the question. */
  takeFocus: boolean
  onAnswered: (state: LaunchState) => void
  /** The chat turned out to be one-time: nothing is saved, and the chat goes on. */
  onOneTime: () => void
}) {
  const { t } = useTranslation()
  const [choice, setChoice] = useState(current)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const firstRef = useRef<HTMLInputElement>(null)
  useEffect(() => {
    if (takeFocus) firstRef.current?.focus()
  }, [takeFocus])

  const start = async () => {
    if (choice === null || busy) return
    setBusy(true)
    setError(null)
    const result = await commands
      // The whole per-run change is sent with every submit; this screen has none.
      .submitLaunchAnswers(personaId, contextKey, focusId, [{ question_id: question.id, value: choice }], null)
      .catch(() => ({ status: 'error' as const, error: 'launch_unavailable' }))
    setBusy(false)
    if (result.status === 'ok') onAnswered(result.data)
    else if (result.error === 'one_time_chat') onOneTime()
    else setError(result.error)
  }

  return (
    <form
      className="focus-set-up"
      onSubmit={(e) => {
        e.preventDefault()
        void start()
      }}
    >
      <fieldset className="focus-set-up__question" disabled={busy}>
        <legend>{question.prompt}</legend>
        {question.options.map((option, i) => (
          <label key={option.id} className="focus-set-up__option">
            <input
              ref={i === 0 ? firstRef : undefined}
              type="radio"
              name={`focus-set-up-${contextKey}`}
              value={option.id}
              checked={choice === option.id}
              onChange={() => setChoice(option.id)}
            />
            <span>
              {option.label}
              {option.hint !== '' && <span className="focus-set-up__hint">{option.hint}</span>}
            </span>
          </label>
        ))}
      </fieldset>
      {error !== null && <p role="alert">{launchErrorText(t, error)}</p>}
      <button type="submit" disabled={choice === null || busy}>
        {t('focusScreen.start')}
      </button>
    </form>
  )
}

/** The set-up could not be read: said, with a way to try again. */
export function FocusSetUpError({ error, onRetry }: { error: string; onRetry: () => void }) {
  const { t } = useTranslation()
  return (
    <div className="focus-set-up">
      <p role="alert">{launchErrorText(t, error)}</p>
      <button type="button" onClick={onRetry}>
        {t('focusScreen.tryAgain')}
      </button>
    </div>
  )
}
