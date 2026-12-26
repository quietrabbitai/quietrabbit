// The signed-out screen (items.id=267). It asks get_bootstrap_state whether
// this install has an account (items.id=637): none shows CreateAccountForm,
// one shows the sign-in form. A failed check offers Try again and never guesses
// that there is no account. Signing in creates nothing.
//
// login() itself returns null on success (CLAUDE.md: master key/session
// state never cross IPC), so a successful submit immediately follows up
// with finishSignIn() (commands.getSession() plus navShellConfig.ts's
// setCurrentUserId()) before calling onLoggedIn().
//
// items.id=769 stage 4: this screen also hosts the two credential-recovery
// views. "Forgot your password?" switches to RestoreAccessForm (recovery
// phrase + a new password), and the login() answer "rotation_interrupted" (the
// OLD password typed while a change is pending) switches to
// InterruptedChangeScreen. login() answers are plain strings; classifyLoginError
// (rotationErrors.ts) recognises the few that have their own wording and
// everything else keeps the original "Could not log in: ..." message. The
// password field is cleared on every submit. login() registers as the
// rotation's starter (rotationTask) because typing the new password resumes an
// interrupted rotation inside it: the form reports the outcome, and the
// progress overlay (mounted above this screen) shows the progress.

import { useEffect, useState, type FormEvent } from 'react'
import { useTranslation } from 'react-i18next'
import { commands, SUPPORT_ADDRESS } from '../bindings'
import { CreateAccountForm } from './CreateAccountForm'
import { finishSignIn } from './finishSignIn'
import { LOGIN_NO_ACCOUNT } from './firstRun'
import { InterruptedChangeScreen } from './InterruptedChangeScreen'
import { PasswordField } from './PasswordField'
import { RestoreAccessForm } from './RestoreAccessForm'
import {
  classifyLoginError,
  loginErrorParams,
  loginErrorSuffix,
  type LoginProblem,
} from './rotationErrors'
import { beginRotationTask } from './rotationTask'

export interface LoginFormProps {
  onLoggedIn: () => void
}

type Mode = 'checking' | 'checkFailed' | 'create' | 'login' | 'restore' | 'interrupted'
/** Why the screen changed between signing in and creating. */
type Switched = 'accountExists' | 'noAccount'

interface LoginFailure {
  problem: LoginProblem
  message: string
}

export function LoginForm({ onLoggedIn }: LoginFormProps) {
  const { t } = useTranslation()
  const [mode, setMode] = useState<Mode>('checking')
  const [switched, setSwitched] = useState<Switched | null>(null)
  const [checkError, setCheckError] = useState('')
  const [attempt, setAttempt] = useState(0)
  const [displayName, setDisplayName] = useState('')
  const [password, setPassword] = useState('')
  const [failure, setFailure] = useState<LoginFailure | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [submitting, setSubmitting] = useState(false)

  useEffect(() => {
    let cancelled = false
    commands
      .getBootstrapState()
      .catch(() => ({ status: 'error' as const, error: 'internal error' }))
      .then((result) => {
        if (cancelled) return
        if (result.status === 'ok') {
          setMode(result.data.has_users ? 'login' : 'create')
        } else {
          setCheckError(result.error)
          setMode('checkFailed')
        }
      })
    return () => {
      cancelled = true
    }
  }, [attempt])

  const performLogin = async (name: string, pass: string) => {
    setError(null)
    setFailure(null)
    setSwitched(null)
    setSubmitting(true)

    const release = beginRotationTask('resume')
    let loginResult: Awaited<ReturnType<typeof commands.login>>
    try {
      loginResult = await commands.login(name, pass)
    } catch {
      loginResult = { status: 'error', error: 'internal error' }
    } finally {
      release()
    }
    if (loginResult.status !== 'ok') {
      const problem = classifyLoginError(loginResult.error)
      setSubmitting(false)
      if (loginResult.error === LOGIN_NO_ACCOUNT) {
        setSwitched('noAccount')
        setMode('create')
        return
      }
      if (problem === 'interrupted') {
        setMode('interrupted')
        return
      }
      setFailure({ problem, message: loginResult.error })
      return
    }

    const finished = await finishSignIn()
    if (finished.status === 'error') {
      setError(finished.message)
      setSubmitting(false)
      return
    }
    if (finished.status === 'sessionMissing') {
      // Should be impossible immediately after a successful login() --
      // surfaced distinctly rather than silently retried, same discipline
      // commands/auth.rs uses for its own "should be impossible" cases.
      setError(t('auth.sessionMissingAfterLogin'))
      setSubmitting(false)
      return
    }

    onLoggedIn()
  }

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    const submitted = password
    setPassword('')
    await performLogin(displayName, submitted)
  }

  // items.id=1088: an error from before the other screen is not about what comes next.
  const backToLogin = () => {
    setFailure(null)
    setError(null)
    setSwitched(null)
    setMode('login')
  }

  if (mode === 'checking') {
    return <p>{t('auth.checkingSession')}</p>
  }

  if (mode === 'checkFailed') {
    return (
      <div className="login-form">
        <p role="alert">
          {checkError === 'account_list_lost'
            ? t('auth.createAccount.listLost', { contact: SUPPORT_ADDRESS })
            : t('auth.createAccount.checkFailed', { message: checkError })}
        </p>
        <button
          type="button"
          onClick={() => {
            setMode('checking')
            setAttempt((n) => n + 1)
          }}
        >
          {t('auth.createAccount.tryAgain')}
        </button>
      </div>
    )
  }

  if (mode === 'create') {
    return (
      <>
        {switched === 'noAccount' && <p role="alert">{t('auth.createAccount.noAccount')}</p>}
        <CreateAccountForm
          onCreated={onLoggedIn}
          onAccountExists={(message) => {
            setSwitched('accountExists')
            setError(message)
            setSubmitting(false)
            setMode('login')
          }}
        />
      </>
    )
  }

  if (mode === 'restore') {
    return (
      <RestoreAccessForm
        initialDisplayName={displayName}
        onBack={backToLogin}
      />
    )
  }

  if (mode === 'interrupted') {
    return (
      <InterruptedChangeScreen
        displayName={displayName}
        onSignInWithNewPassword={backToLogin}
        onUseRecoveryPhrase={() => setMode('restore')}
        onBack={backToLogin}
      />
    )
  }

  // Member access keeps the t() key below statically checkable by
  // styleAndI18nConsistency.test.ts.
  const failureView = failure && {
    suffix: loginErrorSuffix(failure.problem),
    message: failure.message,
  }

  return (
    <form className="login-form" onSubmit={handleSubmit}>
      <div>
        <label htmlFor="login-display-name">
          {t('auth.displayNameLabel')}
        </label>
        <input
          id="login-display-name"
          type="text"
          value={displayName}
          onChange={(event) => setDisplayName(event.target.value)}
          autoComplete="username"
          required
        />
      </div>

      <div>
        <label htmlFor="login-password">{t('auth.passwordLabel')}</label>
        <PasswordField
          id="login-password"
          value={password}
          onChange={(event) => setPassword(event.target.value)}
          autoComplete="current-password"
          required
        />
      </div>

      {switched === 'accountExists' && error === null && (
        <p role="alert">{t('auth.createAccount.errors.exists')}</p>
      )}

      <button type="submit" disabled={submitting}>
        {t('auth.submitButton')}
      </button>

      <button type="button" onClick={() => setMode('restore')} disabled={submitting}>
        {t('auth.forgotPassword')}
      </button>

      {failureView &&
        (failureView.suffix !== null ? (
          <p role="alert">
            {t(`auth.loginErrors.${failureView.suffix}`, loginErrorParams(failureView.message))}
          </p>
        ) : (
          <p role="alert">{t('auth.loginError', { message: failureView.message })}</p>
        ))}
      {error && <p role="alert">{t('auth.loginError', { message: error })}</p>}
    </form>
  )
}
