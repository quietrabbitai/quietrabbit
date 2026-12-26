// items.id=1098: the optional download that search by meaning needs. Nothing
// downloads until the user has seen its name, maker, size and terms and said
// so.

import { useCallback, useEffect, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import { useTranslation } from 'react-i18next'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { commands, type SearchModelStatus, type SearchTermsPage } from '../bindings'
import { latestReads } from '../lib/reads'
import { downloadPercent, downloadView } from './searchDownloadView'

const POLL_MS = 2000
/** What is shown. Rust holds the address that opens (chat_search.rs). */
const TERMS_PAGES: [SearchTermsPage, string][] = [
  ['terms', 'ai.google.dev/gemma/terms'],
  ['prohibited_use', 'ai.google.dev/gemma/prohibited_use_policy'],
]

/** task_progress::TaskProgressPayload, kept in step by hand: it is emitted,
 *  not returned by a command, so bindings.ts does not have it. */
interface Progress {
  task_id: string
  current: number | null
  total: number | null
}

export function ChatSearchDownload({
  searching,
  footer,
}: {
  searching: boolean
  /** Where the two quiet links stand: below the chat list. The offer, its
   *  progress and its errors stay here, under the results. */
  footer: HTMLElement | null
}) {
  const { t } = useTranslation()
  const [status, setStatus] = useState<SearchModelStatus | null>(null)
  const [details, setDetails] = useState(false)
  const [failed, setFailed] = useState(false)
  const [percent, setPercent] = useState(0)
  const [notOpened, setNotOpened] = useState(false)
  const [reads] = useState(latestReads)
  /** A download was running and the user has not cancelled it. */
  const expecting = useRef(false)
  const taskId = useRef<string | null>(null)

  const refresh = useCallback(() => {
    const read = reads.begin()
    commands.chatSearchModelStatus().then((result) => {
      if (read.stale || result.status !== 'ok') return
      const next = result.data
      taskId.current = next.task_id
      if (next.state === 'downloading') {
        expecting.current = true
      } else {
        if (expecting.current && next.state === 'not_installed') setFailed(true)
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
  useEffect(() => {
    if (!downloading) return
    const timer = window.setInterval(refresh, POLL_MS)
    let unlisten: UnlistenFn | undefined
    let gone = false
    listen<Progress>('task-progress', ({ payload }) => {
      if (payload.task_id !== taskId.current) return
      setPercent((p) => downloadPercent(p, payload.current, payload.total))
    }).then((fn) => {
      if (gone) fn()
      else unlisten = fn
    })
    return () => {
      gone = true
      window.clearInterval(timer)
      unlisten?.()
    }
  }, [downloading, refresh])

  const download = () => {
    setDetails(false)
    setFailed(false)
    commands.downloadChatSearchModel().then((result) => {
      if (result.status !== 'ok') {
        setFailed(true)
        return
      }
      expecting.current = true
      refresh()
    })
  }
  const cancel = () => {
    const id = taskId.current
    if (id === null) return
    expecting.current = false
    commands.cancelLocalModelInstall(id).then(refresh)
  }
  const notNow = () => {
    commands.hideChatSearchOffer().then(refresh)
  }
  const remove = () => {
    commands.removeChatSearchModel().then(refresh)
  }

  const openTerms = (page: SearchTermsPage) => {
    setNotOpened(false)
    commands.openChatSearchTerms(page).then(
      (result) => setNotOpened(result.status !== 'ok'),
      () => setNotOpened(true),
    )
  }

  /** The panel opened from the foot of a long list is brought into sight. */
  const reveal = useCallback((panel: HTMLDivElement | null) => {
    panel?.scrollIntoView({ block: 'nearest' })
  }, [])

  const view = downloadView({ status, searching, details, failed })
  if (view === 'none') return null
  if (view === 'link' || view === 'remove') {
    if (footer === null) return null
    return createPortal(
      <button
        type="button"
        className="chat-search__more"
        onClick={view === 'link' ? () => setDetails(true) : remove}
      >
        {t(view === 'link' ? 'navShell.chatSearch.setUp' : 'navShell.chatSearch.remove')}
      </button>,
      footer,
    )
  }
  return (
    <div className="chat-search__download">
      {view === 'offer' && (
        <>
          <p>{t('navShell.chatSearch.offer')}</p>
          <div className="chat-search__actions">
            <button type="button" onClick={() => setDetails(true)}>
              {t('navShell.chatSearch.download')}
            </button>
            <button type="button" onClick={notNow}>
              {t('navShell.chatSearch.notNow')}
            </button>
            <button type="button" onClick={() => setDetails(true)}>
              {t('navShell.chatSearch.terms')}
            </button>
          </div>
        </>
      )}
      {view === 'details' && (
        <div ref={reveal} className="chat-search__download">
          <p>{t('navShell.chatSearch.what')}</p>
          <p>{t('navShell.chatSearch.termsApply')}</p>
          {TERMS_PAGES.map(([page, address]) => (
            <p key={page}>
              <button type="button" className="chat-search__link" onClick={() => openTerms(page)}>
                {address}
              </button>
            </p>
          ))}
          {notOpened && <p role="alert">{t('navShell.chatSearch.notOpened')}</p>}
          <div className="chat-search__actions">
            <button type="button" onClick={download}>
              {t('navShell.chatSearch.download')}
            </button>
            <button type="button" onClick={() => setDetails(false)}>
              {t('navShell.chatSearch.cancel')}
            </button>
          </div>
        </div>
      )}
      {view === 'downloading' && (
        <>
          <output>{t('navShell.chatSearch.downloading', { percent })}</output>
          <div className="chat-search__actions">
            <button type="button" onClick={cancel}>
              {t('navShell.chatSearch.cancel')}
            </button>
          </div>
        </>
      )}
      {view === 'failed' && (
        <>
          <p role="alert">{t('navShell.chatSearch.downloadFailed')}</p>
          <div className="chat-search__actions">
            <button type="button" onClick={() => setDetails(true)}>
              {t('navShell.chatSearch.tryAgain')}
            </button>
          </div>
        </>
      )}
    </div>
  )
}
