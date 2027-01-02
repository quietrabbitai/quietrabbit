// items.id=1088: without a boundary a render error blanks the whole window. This
// one shows what happened in plain words and a way back. It keeps nothing of the
// error and logs one fixed line: an error message can hold personal text.
//
// items.id=696 (task 227 (a)): each panel also has its own PanelBoundary, so a
// drawing error in one panel replaces that panel only; the others keep what was
// typed in them. ErrorBoundary stays around the whole app as the last resort.
import { Component, type ReactNode } from 'react'
import { useTranslation } from 'react-i18next'
import { commands } from './bindings'
import './ErrorBoundary.css'

export function logRenderError(): void {
  console.error('A screen failed to draw.')
}

function ErrorScreen() {
  const { t } = useTranslation()
  return (
    <main className="error-screen" role="alert">
      <h1 className="error-screen__title">{t('errorScreen.title')}</h1>
      <p>{t('errorScreen.body')}</p>
      {/* The session lives in the backend, so a reload comes back signed in. */}
      <button type="button" onClick={() => window.location.reload()}>
        {t('errorScreen.reload')}
      </button>
    </main>
  )
}

export class ErrorBoundary extends Component<{ children: ReactNode }, { failed: boolean }> {
  state = { failed: false }

  static getDerivedStateFromError() {
    return { failed: true }
  }

  componentDidCatch() {
    // A native Cloud Chat pane is drawn above the webview.
    commands.setPaneLayout([], window.devicePixelRatio).catch(() => {})
  }

  render() {
    return this.state.failed ? <ErrorScreen /> : this.props.children
  }
}

function PanelErrorNotice({ onRetry }: { onRetry: () => void }) {
  const { t } = useTranslation()
  return (
    <section className="panel-error" role="alert">
      <p className="panel-error__title">{t('panelError.title')}</p>
      <p>{t('panelError.body')}</p>
      {/* Draws the panel again from what is saved; its unsent text is gone. */}
      <button type="button" onClick={onRetry}>
        {t('panelError.retry')}
      </button>
    </section>
  )
}

/** One panel's boundary. `hidesPanes` is for the panel that holds the native
 *  Cloud Chat pane, which is drawn above the webview and would cover the
 *  notice; another panel's failure leaves a working pane where it is. Nothing
 *  of the error is kept; createRoot's onCaughtError logs one fixed line. */
export class PanelBoundary extends Component<
  { children: ReactNode; hidesPanes?: boolean },
  { failed: boolean }
> {
  state = { failed: false }

  static getDerivedStateFromError() {
    return { failed: true }
  }

  componentDidCatch() {
    if (this.props.hidesPanes) {
      commands.setPaneLayout([], window.devicePixelRatio).catch(() => {})
    }
  }

  render() {
    return this.state.failed ? (
      <PanelErrorNotice onRetry={() => this.setState({ failed: false })} />
    ) : (
      this.props.children
    )
  }
}
