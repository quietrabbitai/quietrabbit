// Change-password form (items.id=769 stage 2). Re-verifies the current
// password server-side, then the backend rotates the data key (a long task:
// progress is the RotationProgress overlay's job, not this form's). The form
// registers as the rotation's starter (rotationTask) so it, not the overlay,
// reports how the change ended.
//
// Before the rotation starts, the backend drains any running chat reply or
// Focus run (items.id=778): useWritersFlow shows the finish-or-stop prompt and
// repeats the call with the answer. What was typed is held by the flow only
// while the prompt is up and is dropped on cancel, on error and on completion.
//
// A completed change shows nothing here: the backend ends the session and the
// app returns to the login screen with the reason (items.id=778, session-locked,
// sessionLock.ts). The same holds for a change that did not finish
// (needs_resume).
//
// If some data is damaged and cannot be carried over, nothing is changed and
// the person is asked first (items.id=1028). What was typed is held for that
// question only and dropped on either answer.
//
// Every field is cleared as soon as it is submitted. On epoch_changed the
// session no longer matches the account's key, so the app signs the user out
// and the login screen carries the same message.

import './ChangePasswordForm.css'
import { useRef, useState, type FormEvent } from 'react'
import { useTranslation } from 'react-i18next'
import { commands, type DamagedData, type KeyRotationError } from '../bindings'
import { DamagedDataConfirm } from './DamagedData'
import { NewPasswordHint } from './NewPasswordHint'
import { PasswordField } from './PasswordField'
import { canSubmitPasswordChange } from './passwordForm'
import { validateNewPassword } from './passwordRules'
import { RotationErrorText } from './RotationErrorText'
import { requiresSignOut, type SignOutNotice } from './rotationErrors'
import { beginRotationTask } from './rotationTask'
import { useWritersFlow } from './useWritersFlow'
import { WritersPrompt } from './WritersPrompt'

export interface ChangePasswordFormProps {
  /** The signed-in display name, for the hidden username field that lets a
   *  password manager update the right saved login. */
  displayName: string
  /** Reported so the surrounding panel cannot be closed mid-change. */
  onBusyChange: (busy: boolean) => void
  onSignOut: (notice: SignOutNotice) => void
}

export function ChangePasswordForm({ displayName, onBusyChange, onSignOut }: ChangePasswordFormProps) {
  const { t } = useTranslation()
  const [current, setCurrent] = useState('')
  const [next, setNext] = useState('')
  const [confirm, setConfirm] = useState('')
  const [mismatch, setMismatch] = useState(false)
  const [error, setError] = useState<KeyRotationError | null>(null)
  const [submitting, setSubmitting] = useState(false)
  const [damaged, setDamaged] = useState<{ token: string; items: DamagedData[] } | null>(null)
  const held = useRef<{ current: string; next: string } | null>(null)

  const flow = useWritersFlow(({ result }) => {
    setSubmitting(false)
    onBusyChange(false)
    if (result?.status === 'error' && result.error.code === 'data_damaged') {
      setDamaged({ token: result.error.token, items: result.error.items })
      return
    }
    held.current = null
    if (result === null) return // cancelled: nothing was changed
    // ok: the backend has ended the session; session-locked returns the app to
    // the login screen with the message.
    if (result.status === 'ok') return
    if (requiresSignOut(result.error.code)) {
      onSignOut({ error: result.error, context: 'changePassword' })
      return
    }
    setError(result.error)
  })

  const start = (acceptedDamage: string | null) => {
    const typed = held.current
    if (typed === null) return
    setDamaged(null)
    setSubmitting(true)
    onBusyChange(true)
    flow.begin(
      (writers) => commands.changePassword(typed.current, typed.next, writers, acceptedDamage),
      beginRotationTask('password_change'),
    )
  }

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    const submittedCurrent = current
    const submittedNext = next
    const problem = validateNewPassword(next, confirm)
    // Cleared on every submit, valid or not: nothing typed lingers in state.
    setCurrent('')
    setNext('')
    setConfirm('')
    setError(null)
    setMismatch(false)
    if (problem === 'empty') {
      setError({ code: 'new_password_empty' })
      return
    }
    if (problem === 'too_short') {
      setError({ code: 'new_password_too_short' })
      return
    }
    if (problem === 'mismatch') {
      setMismatch(true)
      return
    }

    held.current = { current: submittedCurrent, next: submittedNext }
    start(null)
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

  if (damaged !== null) {
    return (
      <DamagedDataConfirm
        items={damaged.items}
        onContinue={() => start(damaged.token)}
        onCancel={() => {
          held.current = null
          setDamaged(null)
        }}
      />
    )
  }

  return (
    <form className="change-password-form" onSubmit={handleSubmit}>
      <p className="change-password-form__intro">{t('auth.accountSecurity.changePassword.intro')}</p>

      {/* Not shown: tells a password manager which saved login this new
          password belongs to. */}
      <input
        type="text"
        className="change-password-form__username"
        value={displayName}
        autoComplete="username"
        readOnly
        tabIndex={-1}
        aria-hidden="true"
      />

      <div>
        <label htmlFor="change-password-current">{t('auth.accountSecurity.changePassword.currentLabel')}</label>
        <PasswordField
          id="change-password-current"
          value={current}
          onChange={(event) => setCurrent(event.target.value)}
          autoComplete="current-password"
          disabled={submitting}
          required
        />
      </div>

      <div>
        <label htmlFor="change-password-new">{t('auth.accountSecurity.changePassword.newLabel')}</label>
        <PasswordField
          id="change-password-new"
          value={next}
          onChange={(event) => setNext(event.target.value)}
          autoComplete="new-password"
          aria-describedby="change-password-new-hint"
          disabled={submitting}
          required
        />
        <NewPasswordHint id="change-password-new-hint" password={next} />
      </div>

      <div>
        <label htmlFor="change-password-confirm">{t('auth.accountSecurity.changePassword.confirmLabel')}</label>
        <PasswordField
          id="change-password-confirm"
          value={confirm}
          onChange={(event) => setConfirm(event.target.value)}
          autoComplete="new-password"
          disabled={submitting}
          required
        />
      </div>

      <button type="submit" disabled={submitting || !canSubmitPasswordChange(current, next, confirm)}>
        {submitting
          ? t('auth.accountSecurity.changePassword.submitting')
          : t('auth.accountSecurity.changePassword.submit')}
      </button>

      {mismatch && (
        <p role="alert" className="change-password-form__mismatch">
          {t('auth.accountSecurity.changePassword.mismatch')}
        </p>
      )}
      <RotationErrorText error={error} context="changePassword" />
    </form>
  )
}
