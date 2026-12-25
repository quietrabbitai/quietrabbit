// items.id=1098: search of one Persona's past chats, in Library's Chat
// History. Results are drawn here and nowhere else: nothing found is put into
// a chat. Excerpts cannot be selected (ChatSearch.css), so no text leaves this
// screen without the copy review of the chat it opens.

import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import {
  commands,
  type ChatInfo,
  type ChatMeaningResults,
  type ChatSearchHit,
  type ChatWordResults,
} from '../bindings'
import { meaningView } from './meaningView'
import { latestReads } from '../lib/reads'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'
import { ChatSearchDownload } from './ChatSearchDownload'
import './ChatSearch.css'

const PAGE = 5
const DEBOUNCE_MS = 250

interface ChatSearchProps {
  personaId: string
  query: string
  onQueryChange: (query: string) => void
  onOpen: (chat: ChatInfo, messageId: string) => void
}

export function ChatSearch({ personaId, query, onQueryChange, onOpen }: ChatSearchProps) {
  const { t } = useTranslation()
  const asked = query.trim()
  return (
    <div className="chat-search">
      <input
        type="search"
        className="chat-search__box"
        value={query}
        maxLength={500}
        placeholder={t('navShell.chatSearch.box')}
        aria-label={t('navShell.chatSearch.box')}
        onChange={(e) => onQueryChange(e.target.value)}
      />
      {asked !== '' && (
        <ChatSearchResults key={asked} personaId={personaId} query={asked} onOpen={onOpen} />
      )}
      <ChatSearchDownload searching={asked !== ''} />
    </div>
  )
}

/** One query's results. Keyed by the query, so an earlier one's never show. */
function ChatSearchResults({
  personaId,
  query,
  onOpen,
}: {
  personaId: string
  query: string
  onOpen: (chat: ChatInfo, messageId: string) => void
}) {
  const { t } = useTranslation()
  const [found, setFound] = useState<ChatWordResults | null>(null)
  const [meaning, setMeaning] = useState<ChatMeaningResults | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [reads] = useState(latestReads)

  useEffect(() => {
    const timer = window.setTimeout(() => {
      const read = reads.begin()
      commands.searchChatWords(personaId, query).then((result) => {
        if (read.stale) return
        if (result.status === 'ok') setFound(result.data)
        else setError(result.error)
      })
      // Asked beside the words and shown when it arrives: it takes longer.
      commands.searchChatMeaning(personaId, query).then((result) => {
        if (read.stale) return
        if (result.status === 'ok') setMeaning(result.data)
        else setMeaning({ state: 'unavailable', hits: [], ready: 0, total: 0 })
      })
    }, DEBOUNCE_MS)
    return () => {
      window.clearTimeout(timer)
      reads.cancel()
    }
  }, [personaId, query, reads])

  if (error !== null) {
    return (
      <p role="alert">
        {error === 'chat_search_failed'
          ? t('navShell.chatSearch.failed')
          : sharedErrorText(t, error)}
      </p>
    )
  }
  if (found === null) return null
  const view = meaningView(found.hits, meaning)
  return (
    <>
      {view.noWords && <p className="chat-search__none">{t('navShell.chatSearch.noWords')}</p>}
      {view.nothing && <p className="chat-search__none">{t('navShell.chatSearch.nothing')}</p>}
      {found.hits.length > 0 && (
        <HitGroup title={t('navShell.chatSearch.wordsTitle')} hits={found.hits} onOpen={onOpen} />
      )}
      {view.hits.length > 0 && (
        <HitGroup title={t('navShell.chatSearch.meaningTitle')} hits={view.hits} onOpen={onOpen} />
      )}
      {view.preparing && (
        <p className="chat-search__none">{t('navShell.chatSearch.preparing', view.preparing)}</p>
      )}
      {view.unavailable && (
        <p className="chat-search__none">{t('navShell.chatSearch.unavailable')}</p>
      )}
    </>
  )
}

function HitGroup({
  title,
  hits,
  onOpen,
}: {
  title: string
  hits: ChatSearchHit[]
  onOpen: (chat: ChatInfo, messageId: string) => void
}) {
  const { t } = useTranslation()
  const [shown, setShown] = useState(PAGE)
  return (
    <section className="chat-search__group">
      <h3 className="chat-search__title">{title}</h3>
      <ul className="chat-search__hits">
        {hits.slice(0, shown).map((hit) => (
          <li key={hit.message_id}>
            <button
              type="button"
              className="chat-search__hit"
              onClick={() => onOpen(hit.chat, hit.message_id)}
            >
              <span className="chat-search__meta">
                <span className="chat-search__chat">
                  {hit.chat.title ?? t('navShell.chatHistoryList.untitled')}
                </span>
                <span>{new Date(hit.created_at).toLocaleString()}</span>
                <span>
                  {hit.sender === 'user'
                    ? t('navShell.chatSearch.you')
                    : t('navShell.chatSearch.reply')}
                </span>
              </span>
              <span className="chat-search__excerpt">{hit.excerpt}</span>
            </button>
          </li>
        ))}
      </ul>
      {hits.length > shown && (
        <button type="button" className="chat-search__more" onClick={() => setShown(shown + PAGE)}>
          {t('navShell.chatSearch.showMore')}
        </button>
      )}
    </section>
  )
}
