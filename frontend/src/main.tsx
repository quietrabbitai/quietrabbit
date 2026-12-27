import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import './index.css'
import './i18n'
import App from './App.tsx'
import { ErrorBoundary, logRenderError } from './ErrorBoundary.tsx'

// items.id=1088: React's own logging prints the error and its message.
createRoot(document.getElementById('root')!, {
  onCaughtError: logRenderError,
  onUncaughtError: logRenderError,
}).render(
  <StrictMode>
    <ErrorBoundary>
      <App />
    </ErrorBoundary>
  </StrictMode>,
)
