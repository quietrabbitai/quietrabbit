// items.id=1105: state, progress, cancel and errors of one optional model's
// download. No screen's wording in here (items.id=580 uses it too).

import { useCallback, useEffect, useRef, useState } from 'react'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { commands, type OptionalModelStatus } from '../bindings'
import { latestReads } from '../lib/reads'
import { downloadPercent } from '../navShell/searchDownloadView'

const POLL_MS = 2000

/** task_progress::TaskProgressPayload, kept in step by hand (it is emitted). */
interface Progress {
  task_id: string
  kind: string
  current: number | null
  total: number | null
}

/** `pick` chooses the model among those offered. */
export function useModelDownload(pick: (model: OptionalModelStatus) => boolean) {
  const [status, setStatus] = useState<OptionalModelStatus | null>(null)
  const [failed, setFailed] = useState(false)
  const [percent, setPercent] = useState(0)
  /** A download ran while this was on the screen. */
  const [watched, setWatched] = useState(false)
  const [reads] = useState(latestReads)
  const expecting = useRef(false)
  const taskId = useRef<string | null>(null)
  const picking = useRef(pick)
  useEffect(() => {
    picking.current = pick
  })

  const refresh = useCallback(() => {
    const read = reads.begin()
    commands.listOptionalModels().then((result) => {
      if (read.stale || result.status !== 'ok') return
      const next = result.data.find(picking.current) ?? null
      taskId.current = next?.task_id ?? null
      if (next?.state === 'downloading') {
        expecting.current = true
        setWatched(true)
        setFailed(false)
      } else {
        if (expecting.current && next?.state === 'not_installed') setFailed(true)
        expecting.current = false
        setPercent(0)
      }
      setStatus(next)
    })
  }, [reads])

  useEffect(() => {
    refresh()
    return () => reads.cancel()
  }, [refresh, reads])

  const downloading = status?.state === 'downloading'
  const waiting = status?.state === 'not_installed'
  useEffect(() => {
    if (!downloading && !waiting) return
    const timer = downloading ? window.setInterval(refresh, POLL_MS) : undefined
    let unlisten: UnlistenFn | undefined
    let gone = false
    listen<Progress>('task-progress', ({ payload }) => {
      if (payload.kind !== 'ollama_pull') return
      if (payload.task_id === taskId.current) {
        setPercent((p) => downloadPercent(p, payload.current, payload.total))
      } else if (taskId.current === null) {
        // Another screen may have started this download.
        refresh()
      }
    }).then((fn) => {
      if (gone) fn()
      else unlisten = fn
    })
    return () => {
      gone = true
      window.clearInterval(timer)
      unlisten?.()
    }
  }, [downloading, waiting, refresh])

  const start = () => {
    if (status === null) return
    setFailed(false)
    commands.installLocalModel(status.provider_id).then((result) => {
      if (result.status !== 'ok') setFailed(true)
      else expecting.current = true
      refresh()
    })
  }
  const cancel = () => {
    const id = taskId.current
    if (id === null) return
    expecting.current = false
    setWatched(false)
    commands.cancelLocalModelInstall(id).then(refresh)
  }

  return { status, failed, percent, watched, start, cancel, refresh }
}
