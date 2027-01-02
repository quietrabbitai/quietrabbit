import { useCallback, useEffect, useRef, useState } from 'react'
import { commands, type FocusLaunchConfig, type LaunchState } from '../bindings'
import { PLAIN_CHAT_FOCUS_ID } from '../chat/plainChat'
import { latestReads } from '../lib/reads'
import { mustAsk, setUpQuestion, type FocusChatPhase } from './focusChat'

interface Loaded {
  key: string
  config: FocusLaunchConfig | null
  state: LaunchState | null
  error: string | null
}

/** items.id=902: the Focus of the chat shown: its name and set-up (shipped data) and
 *  what this chat answered. A plain chat reads nothing. */
export function useFocusChat(personaId: string | null, contextKey: string, focusId: string) {
  const plain = personaId === null || contextKey === '' || focusId === PLAIN_CHAT_FOCUS_ID
  const key = `${personaId}:${contextKey}:${focusId}`
  const [loaded, setLoaded] = useState<Loaded | null>(null)
  const [reads] = useState(latestReads)

  const shownKey = useRef(key)
  const load = useCallback(() => {
    // Asked again too late, for a chat that was left: its read would end this one's.
    if (plain || personaId === null || shownKey.current !== key) return
    const read = reads.begin()
    const failed = (error: string) => setLoaded({ key, config: null, state: null, error })
    Promise.all([
      commands.getFocusLaunchConfig(focusId),
      commands.getLaunchState(personaId, contextKey, focusId),
    ])
      .then(([config, state]) => {
        if (read.stale) return
        if (config.status !== 'ok') failed(config.error)
        else if (state.status !== 'ok') failed(state.error)
        else setLoaded({ key, config: config.data, state: state.data, error: null })
      })
      .catch(() => {
        if (!read.stale) failed('launch_unavailable')
      })
  }, [plain, personaId, contextKey, focusId, key, reads])

  useEffect(() => {
    shownKey.current = key
    load()
    return () => reads.cancel()
  }, [key, load, reads])

  /** A submit's answer: the chat's new state. Dropped when the chat was left. */
  const answered = useCallback(
    (state: LaunchState) => setLoaded((l) => (l?.key === key ? { ...l, state } : l)),
    [key],
  )

  // What was read for another chat is never this one's.
  const mine = loaded?.key === key ? loaded : null
  const config = mine?.config ?? null
  const state = mine?.state ?? null
  const question = config === null ? null : setUpQuestion(config)
  let phase: FocusChatPhase = 'loading'
  if (plain) phase = 'plain'
  else if (mine?.error) phase = 'failed'
  else if (state !== null) phase = mustAsk(question, state) ? 'ask' : 'ready'
  return { phase, name: config?.display_name ?? null, question, state, error: mine?.error ?? null, load, answered }
}
