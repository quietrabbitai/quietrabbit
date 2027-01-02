// "Forgot password": restore access with the 24-word recovery phrase and
// choose a new password (items.id=769 stage 4). The backend unseals the data
// key with the words, proves it against the account's data, re-locks
// everything under a new key and the new password, and signs the person in
// (restoreWithRecoveryPhrase). It opens no session (items.id=778): the backend
// announces `session-locked` and the user signs in with the new password, so
// success returns to the login screen. If a change was interrupted earlier, the
// same call finishes it with the words and the account ends on the password
// typed here.
//
// Before the rotation starts, the backend drains any running chat reply or
// Focus run (items.id=778): useWritersFlow shows the finish-or-stop prompt and
// repeats the call with the answer, holding what was typed only while the
// prompt is up (dropped on cancel, on error and on completion).
//
// Both passwords are cleared as soon as the form is submitted. The typed phrase
// stays while it can still be used (items.id=696, Jason's ruling 2027-01-01,
// restoreSubmit.ts): after a mistake the form catches, and after the backend
// answers that the words do not open the account; it is cleared on success, on
// Back and after any other answer. None of them is ever stored, logged or
// copied.

import './RestoreAccessForm.css'
import { useState, type FormEvent } from 'react'
import { useTranslation } from 'react-i18next'
import { commands, type KeyRotationError } from '../bindings'
import { NewPasswordHint } from './NewPasswordHint'
import { PasswordField } from './PasswordField'
import { RecoveryWordsField } from './RecoveryWordsField'
import { joinWords, PHRASE_WORD_COUNT, splitWords } from './recoveryWords'
import { keepsWordsAfterAnswer, restoreSubmit } from './restoreSubmit'
import { RotationErrorText } from './RotationErrorText'
import { beginRotationTask } from './rotationTask'
import { useWritersFlow } from './useWritersFlow'
import { WritersPrompt } from './WritersPrompt'

export interface RestoreAccessFormProps {
  initialDisplayName: string
  onBack: () => void
}

export function RestoreAccessForm({ initialDisplayName, onBack }: RestoreAccessFormProps) {
  const { t } = useTranslation()
  const [displayName, setDisplayName] = useState(initialDisplayName)
  const [phrase, setPhrase] = useState('')
  const [next, setNext] = useState('')
  const [confirm, setConfirm] = useState('')
  const [mismatch, setMismatch] = useState(false)
  const [error, setError] = useState<KeyRotationError | null>(null)
  const [submitting, setSubmitting] = useState(false)

  const wordCount = splitWords(phrase).length

  const flow = useWritersFlow(({ result }) => {
    setSubmitting(false)
    if (!keepsWordsAfterAnswer(result)) setPhrase('')
    if (result === null) return // cancelled: nothing was changed
    if (result.status !== 'ok') {
      setError(result.error)
      return
    }
    // Done: back to the login screen, where the session-locked notice says the
    // password was changed.
    onBack()
  })

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    const submittedPhrase = phrase
    const submittedNext = next
    const outcome = restoreSubmit(submittedPhrase, next, confirm)
    // The passwords are cleared on every submit; the words stay until the
    // backend's answer decides (restoreSubmit.ts).
    setNext('')
    setConfirm('')
    setError(null)
    setMismatch(false)
    if (outcome.kind === 'phrase_invalid') {
      setError({ code: 'phrase_invalid' })
      return
    }
    if (outcome.kind === 'password') {
      if (outcome.problem === 'mismatch') setMismatch(true)
      else
        setError({
          code: outcome.problem === 'empty' ? 'new_password_empty' : 'new_password_too_short',
        })
      return
    }

    setSubmitting(true)
    flow.begin(
      (writers) =>
        commands.restoreWithRecoveryPhrase(displayName, joinWords(submittedPhrase), submittedNext, writers),
      beginRotationTask('restore'),
    )
  }

  if (flow.state.kind !== 'idle') {
    return (
      <WritersPrompt
        state={flow.state}
        onChoose={flow.choose}
        onCancel={flow.cancel}
        onDismiss={flow.dismiss}
      />
    )
  }

  return (
    <form className="restore-access-form" onSubmit={handleSubmit}>
      <h3 className="restore-access-form__heading">{t('auth.restore.heading')}</h3>
      <p className="restore-access-form__text">{t('auth.restore.intro')}</p>

      <div className="restore-access-form__field">
        <label htmlFor="restore-display-name">{t('auth.displayNameLabel')}</label>
        <input
          id="restore-display-name"
          type="text"
          value={displayName}
          onChange={(event) => setDisplayName(event.target.value)}
          autoComplete="username"
          disabled={submitting}
          required
        />
      </div>

      <div className="restore-access-form__field">
        <label htmlFor="restore-phrase">{t('auth.restore.phraseLabel')}</label>
        <RecoveryWordsField
          id="restore-phrase"
          value={phrase}
          onValueChange={setPhrase}
          disabled={submitting}
          required
        />
        <span className="restore-access-form__count">
          {t('auth.restore.wordCount', { count: wordCount, total: PHRASE_WORD_COUNT })}
        </span>
      </div>

      <div className="restore-access-form__field">
        <label htmlFor="restore-new-password">{t('auth.restore.newPasswordLabel')}</label>
        <PasswordField
          id="restore-new-password"
          value={next}
          onChange={(event) => setNext(event.target.value)}
          autoComplete="new-password"
          aria-describedby="restore-new-password-hint"
          disabled={submitting}
          required
        />
        <NewPasswordHint id="restore-new-password-hint" password={next} />
      </div>

      <div className="restore-access-form__field">
        <label htmlFor="restore-confirm-password">{t('auth.restore.confirmLabel')}</label>
        <PasswordField
          id="restore-confirm-password"
          value={confirm}
          onChange={(event) => setConfirm(event.target.value)}
          autoComplete="new-password"
          disabled={submitting}
          required
        />
      </div>

      <div className="restore-access-form__buttons">
        <button type="button" onClick={onBack} disabled={submitting}>
          {t('auth.restore.back')}
        </button>
        <button type="submit" disabled={submitting}>
          {submitting ? t('auth.restore.submitting') : t('auth.restore.submit')}
        </button>
      </div>

      {mismatch && (
        <p role="alert" className="restore-access-form__error">
          {t('auth.restore.mismatch')}
        </p>
      )}
      <RotationErrorText error={error} context="restore" />
    </form>
  )
}
