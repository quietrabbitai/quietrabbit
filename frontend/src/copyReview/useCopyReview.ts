// One copy review for one screen (items.id=498): every screen that copies
// saved text uses this, CopyReviewModal, CopyReviewNotice and, for selected
// text, useCopyGestures.
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { useEffect, useRef, useState } from 'react'
import { commands } from '../bindings'
import type { ConsentRequestPayload } from '../cloudChatAccess/PrivacyGuardianModal'
import { COPY_REVIEW_RUN_ID_PREFIX } from '../chat/copyDecisions'
import { devSimulatedCopyFlag } from '../chat/devSimulatedCopyFlag'
import { createCopyReviewFlow, recordedWrite, type CopyReviewState, type SlowReview } from './copyReviewFlow'

export function useCopyReview(personaId: string, slow: SlowReview) {
  const [state, setState] = useState<CopyReviewState<ConsentRequestPayload>>({ phase: 'idle' })
  const personaRef = useRef(personaId)
  useEffect(() => {
    personaRef.current = personaId
  })
  const [flow] = useState(() =>
    createCopyReviewFlow<ConsentRequestPayload>({
      slow,
      request: (text) =>
        commands.requestChatCopyGate3Review({
          persona_id: personaRef.current,
          content_text: text,
        }),
      submit: (runId, decisionsJson) =>
        commands.submitChatCopyConsentDecision({
          run_id: runId,
          persona_id: personaRef.current,
          decisions_json: decisionsJson,
        }),
      write: recordedWrite(
        () => commands.recordClipboardCopy(personaRef.current),
        (text) => navigator.clipboard.writeText(text),
      ),
      onState: setState,
      setTimeout: (fn, ms) => window.setTimeout(fn, ms),
      clearTimeout: (id) => window.clearTimeout(id),
      // Dev-only: stands in for flags/silent resolutions the Privacy Filter
      // would have produced (none exists in the dev build).
      // `import.meta.env.DEV` is a literal Vite replaces with `false` in a
      // production build, so this (and the whole module) is eliminated there.
      simulate: (text) =>
        import.meta.env.DEV
          ? devSimulatedCopyFlag(
              text,
              `${COPY_REVIEW_RUN_ID_PREFIX}${personaRef.current}-sim-${Date.now()}`,
            )
          : null,
    }),
  )

  // Unmounting drops whatever is pending.
  useEffect(() => () => flow.reset(), [flow])

  // The consent_request event carries a copy review's payload. Detached on
  // unmount per CLAUDE.md.
  useEffect(() => {
    let unlisten: UnlistenFn | undefined
    let cancelled = false
    listen<ConsentRequestPayload>('consent_request', (event) => {
      flow.receivePayload(event.payload)
    }).then((fn) => {
      if (cancelled) {
        fn()
      } else {
        unlisten = fn
      }
    })
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [flow])

  return { state, ...flow }
}

export type CopyReview = ReturnType<typeof useCopyReview>
