// items.id=1088: without a boundary a render error blanks the whole window. This
// one shows what happened in plain words and a way back. It keeps nothing of the
// error and logs one fixed line: an error message can hold personal text.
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
