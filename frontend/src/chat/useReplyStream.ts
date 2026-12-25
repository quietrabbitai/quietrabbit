// items.id=1080: the replies being written, as this pane hears them.
//
// One listener for the pane's life, filled by run id: words can arrive before
// sendMessage has answered with the run's id. A screen that opens part way asks
// for what it missed (get_reply_stream). The words are display text: nothing
// here logs or stores them.

import { useCallback, useEffect, useRef, useState } from 'react'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { commands } from '../bindings'
import {
  applySnapshot,
  emptyBuffer,
  hearReply,
  type MessageDeltaPayload,
  type ReplyBuffer,
} from './replyStream.ts'

export function useReplyStream(activeRunId: string | null): ReplyBuffer | null {
  const buffers = useRef(new Map<string, ReplyBuffer>())
  const frame = useRef<number | null>(null)
  const shown = useRef<string | null>(null)
  const listening = useRef<Promise<void>>(Promise.resolve())
  // What the render reads: a copy of the buffers as of the last redraw.
  const [drawn, setDrawn] = useState<ReadonlyMap<string, ReplyBuffer>>(new Map())

  // A start and an end are drawn at once; words at most once per frame.
  const redraw = useCallback((now: boolean) => {
    if (now) {
      setDrawn(new Map(buffers.current))
    } else if (frame.current === null) {
      frame.current = window.requestAnimationFrame(() => {
        frame.current = null
        setDrawn(new Map(buffers.current))
      })
    }
  }, [])

  useEffect(() => {
    let cancelled = false
    let unlisten: UnlistenFn | undefined
    listening.current = listen<MessageDeltaPayload>('message-delta', ({ payload }) => {
      hearReply(buffers.current, payload, shown.current)
      redraw(payload.event.type !== 'delta')
    }).then((fn) => {
      if (cancelled) fn()
      else unlisten = fn
    })
    return () => {
      cancelled = true
      unlisten?.()
      if (frame.current !== null) window.cancelAnimationFrame(frame.current)
      frame.current = null
    }
  }, [redraw])

  // Ask for what was missed, once the listener is there to catch the rest.
  useEffect(() => {
    shown.current = activeRunId
    if (activeRunId === null) return
    const held = buffers.current
    let cancelled = false
    void listening.current
      .then(() => commands.getReplyStream(activeRunId))
      .then((result) => {
        if (cancelled || result.status !== 'ok' || result.data === null) return
        held.set(activeRunId, applySnapshot(held.get(activeRunId) ?? emptyBuffer, result.data))
        redraw(true)
      })
    return () => {
      cancelled = true
      // The run is no longer shown: its words are not kept.
      shown.current = null
      held.delete(activeRunId)
      redraw(true)
    }
  }, [activeRunId, redraw])

  return activeRunId === null ? null : (drawn.get(activeRunId) ?? null)
}
