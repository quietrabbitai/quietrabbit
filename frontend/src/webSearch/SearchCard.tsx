// items.id=939 (decisions.id=1007): the card under a QR chat reply. It shows the
// exact search, and nothing is sent until one of its Search buttons is pressed.
// No button is focused or submitted by default, and no form wraps them.
//
// ChatPane remounts this card (its key) when the chat changes or a message is
// sent. It never dismisses the backend's card on unmount: a send must not cancel
// the detection that follows it (ChatPane dismisses when the chat is left).

import { useCallback, useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { listen } from '@tauri-apps/api/event'
import { commands } from '../bindings'
import type { WebSearchCard, WebSearchChoice } from '../bindings'
import { sharedErrorText } from '../i18n/sharedErrorText'
import {
  editKeptAfterRefusal,
  editKeptWithCard,
  isThisChat,
  offersSearch,
  offerSurvives,
  webSearchErrorText,
  type CardEvent,
  type T,
} from './webSearchRules'
import './SearchCard.css'

interface SearchCardProps {
  personaId: string
  contextKey: string
}

type Done = { kind: 'opened' | 'open_failed'; query: string } | { kind: 'cancelled' }

export function SearchCard({ personaId, contextKey }: SearchCardProps) {
  const { t } = useTranslation()
  const tt = t as unknown as T
  const [card, setCard] = useState<WebSearchCard | null>(null)
  const [done, setDone] = useState<Done | null>(null)
  const [edit, setEdit] = useState<string | null>(null)
  // items.id=696: the person's edited search after a refusal ended the offer,
  // or after the edit's answer was a notice that offers nothing.
  const [kept, setKept] = useState<string | null>(null)
  // The last edit the backend accepted as an offer: a refused Search press
  // keeps it.
  const [lastEdit, setLastEdit] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [copied, setCopied] = useState(false)

  useEffect(() => {
    let left = false
    let unlisten: (() => void) | null = null
    const read = () => {
      commands.getWebSearchCard(personaId, contextKey).then((result) => {
        if (left || result.status !== 'ok' || result.data === null) return
        setCard(result.data)
        setDone(null)
        setEdit(null)
        setKept(null)
        setLastEdit(null)
        setError(null)
        setCopied(false)
      })
    }
    listen<CardEvent>('web-search-card', (event) => {
      if (isThisChat(event.payload, personaId, contextKey)) read()
    }).then((fn) => {
      if (left) {
        fn()
        return
      }
      unlisten = fn
      // Read after listening, so a card put up in between is not missed.
      read()
    })
    return () => {
      left = true
      unlisten?.()
    }
  }, [personaId, contextKey])

  // `edited`: the text the person sent to be checked, if any.
  const refused = useCallback((code: string, edited: string | null = null) => {
    setError(code)
    if (!offerSurvives(code)) {
      setKept(editKeptAfterRefusal(code, edited))
      setCard(null)
      setEdit(null)
    }
  }, [])

  const answer = useCallback(
    (searchId: string, choice: WebSearchChoice) => {
      setBusy(true)
      setError(null)
      commands
        .answerWebSearch(personaId, contextKey, searchId, choice)
        .then((result) => {
          if (result.status !== 'ok') {
            refused(result.error, lastEdit)
            return
          }
          setDone(result.data)
          setCard(null)
          setEdit(null)
          setLastEdit(null)
        })
        .finally(() => setBusy(false))
    },
    [personaId, contextKey, refused, lastEdit],
  )

  const check = useCallback(
    (searchId: string, text: string) => {
      setBusy(true)
      setError(null)
      commands
        .editWebSearch(personaId, contextKey, searchId, text)
        .then((result) => {
          if (result.status !== 'ok') {
            refused(result.error, text)
            return
          }
          setCard(result.data)
          setEdit(null)
          setLastEdit(offersSearch(result.data.kind) ? text : null)
          setKept(editKeptWithCard(result.data.kind, text))
        })
        .finally(() => setBusy(false))
    },
    [personaId, contextKey, refused],
  )

  const copy = (query: string) => {
    navigator.clipboard.writeText(query).then(
      () => setCopied(true),
      () => setCopied(false),
    )
  }

  const errorText =
    error === null ? null : sharedErrorText(t, webSearchErrorText(tt, error))

  if (card === null && done === null && errorText === null && kept === null) return null

  const history = <p className="web-search__note">{t('navShell.webSearch.history')}</p>

  const button = (label: string, onClick: () => void) => (
    <button type="button" className="web-search__button" disabled={busy} onClick={onClick}>
      {label}
    </button>
  )

  const offer = (searchId: string, prefill: string, buttons: React.ReactNode) =>
    edit === null ? (
      <>
        {history}
        <div className="web-search__buttons">
          {buttons}
          {button(t('navShell.webSearch.edit'), () => setEdit(prefill))}
          {button(t('navShell.webSearch.cancel'), () => answer(searchId, 'cancel'))}
        </div>
      </>
    ) : (
      <>
        <textarea
          className="web-search__edit"
          aria-label={t('navShell.webSearch.title')}
          rows={3}
          value={edit}
          onChange={(e) => setEdit(e.target.value)}
        />
        {history}
        <div className="web-search__buttons">
          {button(t('navShell.webSearch.check'), () => check(searchId, edit))}
          {button(t('navShell.webSearch.cancel'), () => answer(searchId, 'cancel'))}
        </div>
      </>
    )

  return (
    <section className="web-search" aria-label={t('navShell.webSearch.title')}>
      {card !== null && (card.kind === 'plain' || card.kind === 'sensitive') && (
        <h3 className="web-search__title">{t('navShell.webSearch.title')}</h3>
      )}

      {card?.kind === 'plain' && (
        <>
          <p>{t('navShell.webSearch.plain')}</p>
          {edit === null && <p className="web-search__query">{card.text}</p>}
          {offer(
            card.id,
            card.text,
            button(t('navShell.webSearch.search'), () => answer(card.id, 'search')),
          )}
        </>
      )}

      {card?.kind === 'sensitive' && (
        <>
          <p>
            {card.edited
              ? t('navShell.webSearch.editedPrivate')
              : t('navShell.webSearch.sensitive')}
          </p>
          {edit === null && (
            <dl className="web-search__versions">
              {card.cleaned !== null && (
                <>
                  <dt>{t('navShell.webSearch.labelCleaned')}</dt>
                  <dd className="web-search__query">{card.cleaned}</dd>
                </>
              )}
              <dt>{t('navShell.webSearch.labelAsWritten')}</dt>
              <dd className="web-search__query">{card.as_written}</dd>
            </dl>
          )}
          {offer(
            card.id,
            card.cleaned ?? card.as_written,
            <>
              {card.cleaned !== null &&
                button(t('navShell.webSearch.searchCleaned'), () => answer(card.id, 'cleaned'))}
              {button(t('navShell.webSearch.searchAsWritten'), () =>
                answer(card.id, 'as_written'),
              )}
            </>,
          )}
        </>
      )}

      {card?.kind === 'local_only' && <p>{t('navShell.webSearch.localOnly')}</p>}
      {card?.kind === 'setting_unreadable' && (
        <p>{t('navShell.webSearch.settingUnreadable')}</p>
      )}
      {card?.kind === 'check_not_ready' && <p>{t('navShell.webSearch.checkNotReady')}</p>}
      {card?.kind === 'check_failed' && <p>{t('navShell.webSearch.checkFailed')}</p>}

      {done?.kind === 'cancelled' && <output className="web-search__status">{t('navShell.webSearch.cancelled')}</output>}
      {(done?.kind === 'opened' || done?.kind === 'open_failed') && (
        <>
          <output className="web-search__status">
            {done.kind === 'opened'
              ? t('navShell.webSearch.opened')
              : t('navShell.webSearch.openFailed')}
          </output>
          <p className="web-search__query">{done.query}</p>
          <div className="web-search__buttons">
            {button(t('navShell.webSearch.copy'), () => copy(done.query))}
            {copied && <output>{t('navShell.webSearch.copied')}</output>}
          </div>
          <p>{t('navShell.webSearch.pasteHint')}</p>
          {history}
        </>
      )}

      {errorText !== null && <p role="alert">{errorText}</p>}
      {kept !== null && (
        <>
          <p>{t('navShell.webSearch.keptEdit')}</p>
          <textarea
            className="web-search__edit"
            aria-label={t('navShell.webSearch.keptEdit')}
            rows={3}
            readOnly
            value={kept}
          />
        </>
      )}
    </section>
  )
}
