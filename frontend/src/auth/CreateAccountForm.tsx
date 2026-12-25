// The install's first account (items.id=637): display name, the password twice.
// The server enforces every rule again (and the blocklist), so the check here
// only saves a round trip. A successful create is signed in; the app then shows
// the recovery phrase (PhraseGate).

import { useState, type FormEvent } from 'react'
import { useTranslation } from 'react-i18next'
import { commands } from '../bindings'
import { finishSignIn } from './finishSignIn'
import { createErrorSuffix } from './firstRun'
import { NewPasswordHint } from './NewPasswordHint'
import { PasswordField } from './PasswordField'
import { validateNewPassword, type NewPasswordProblem } from './passwordRules'

export interface CreateAccountFormProps {
  onCreated: () => void
  /** There is an account after all: go to sign-in. `message` is set when it was
   *  just created and only the follow-up read failed. */
  onAccountExists: (message: string | null) => void
}

const PROBLEM_CODES: Record<NewPasswordProblem, string> = {
  empty: 'password_empty',
  too_short: 'password_too_short',
  mismatch: 'password_mismatch',
}

export function CreateAccountForm({ onCreated, onAccountExists }: CreateAccountFormProps) {
  const { t } = useTranslation()
  const [displayName, setDisplayName] = useState('')
  const [password, setPassword] = useState('')
  const [confirmation, setConfirmation] = useState('')
  const [failure, setFailure] = useState<string | null>(null)
  const [submitting, setSubmitting] = useState(false)

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    const typed = password
    const again = confirmation
    setFailure(null)
    if (displayName.trim() === '') {
      setFailure('name_empty')
      return
    }
    const problem = validateNewPassword(typed, again)
    if (problem !== null) {
      // A short password stays in its field to be lengthened.
      if (problem === 'mismatch') {
        setPassword('')
        setConfirmation('')
      }
      setFailure(PROBLEM_CODES[problem])
      return
    }

    setPassword('')
    setConfirmation('')
    setSubmitting(true)
    let result: Awaited<ReturnType<typeof commands.createAccount>>
    try {
      result = await commands.createAccount(displayName, typed, again)
    } catch {
      result = { status: 'error', error: 'internal error' }
    }
    if (result.status !== 'ok') {
      setSubmitting(false)
      if (createErrorSuffix(result.error) === 'exists') {
        onAccountExists(null)
        return
      }
      setFailure(result.error)
      return
    }

    const finished = await finishSignIn()
    if (finished.status !== 'ok') {
      onAccountExists(
        finished.status === 'error' ? finished.message : t('auth.sessionMissingAfterLogin'),
      )
      return
    }
    onCreated()
  }

  // Member access keeps the t() key statically checkable.
  const failureView = failure !== null && { suffix: createErrorSuffix(failure), message: failure }

  return (
    <form className="login-form" onSubmit={handleSubmit} noValidate>
      <h2>{t('auth.createAccount.heading')}</h2>
      <p>{t('auth.createAccount.intro')}</p>
      <div>
        <label htmlFor="create-display-name">{t('auth.displayNameLabel')}</label>
        <input
          id="create-display-name"
          type="text"
          value={displayName}
          onChange={(event) => setDisplayName(event.target.value)}
          autoComplete="username"
          disabled={submitting}
        />
      </div>
      <div>
        <label htmlFor="create-password">{t('auth.passwordLabel')}</label>
        <PasswordField
          id="create-password"
          value={password}
          onChange={(event) => setPassword(event.target.value)}
          autoComplete="new-password"
          aria-describedby="create-password-hint"
          disabled={submitting}
        />
        <NewPasswordHint id="create-password-hint" password={password} />
      </div>
      <div>
        <label htmlFor="create-password-again">{t('auth.createAccount.confirmLabel')}</label>
        <PasswordField
          id="create-password-again"
          value={confirmation}
          onChange={(event) => setConfirmation(event.target.value)}
          autoComplete="new-password"
          disabled={submitting}
        />
      </div>
      <button type="submit" disabled={submitting}>
        {submitting ? t('auth.createAccount.submitting') : t('auth.createAccount.submit')}
      </button>
      {failureView &&
        (failureView.suffix !== null ? (
          <p role="alert">{t(`auth.createAccount.errors.${failureView.suffix}`)}</p>
        ) : (
          <p role="alert">{t('auth.createAccount.failed', { message: failureView.message })}</p>
        ))}
    </form>
  )
}
