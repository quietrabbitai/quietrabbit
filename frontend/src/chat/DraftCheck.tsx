import { useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands } from '../bindings'
import type { CheckAnswer, Choice, MessageInfo } from '../bindings'
import { MOST_ASKED, checkLines, type CheckItem, type CheckRecord } from './draftCheckRules'
import './DraftCheck.css'

/** items.id=908: one draft check message, with its buttons. */
export function DraftCheck({
  row,
  record,
  personaId,
  contextKey,
  busy,
  onMessages,
  onWriteAgain,
}: {
  row: MessageInfo
  record: CheckRecord
  personaId: string
  contextKey: string
  busy: boolean
  onMessages: (messages: MessageInfo[]) => void
  onWriteAgain: () => void
}) {
  const { t } = useTranslation()
  const [chosen, setChosen] = useState<Record<number, CheckAnswer | undefined>>({})
  const [sending, setSending] = useState(false)
  const [failed, setFailed] = useState<string | null>(null)
  // The answers of a check whose draft is no longer the newest, waiting for Yes.
  const [late, setLate] = useState<CheckAnswer[] | null>(null)

  const lines = checkLines(row.content, record)
  const rewrite = record.items.length > MOST_ASKED
  const open = record.state !== 'answered' && record.items.some((i) => i.state === 'open')
  const disabled = busy || sending
  const openCount = record.items.filter((i) => i.state === 'open').length

  const send = (answers: CheckAnswer[], ontoNewest: boolean) => {
    setSending(true)
    setFailed(null)
    void commands
      .answerDraftCheck(personaId, contextKey, row.id, answers, ontoNewest)
      .then((result) => {
        if (result.status === 'error') {
          setFailed(result.error)
        } else if (result.data.stale) {
          setLate(answers)
        } else {
          setLate(null)
          setChosen({})
          onMessages(result.data.messages)
        }
      })
      .finally(() => setSending(false))
  }

  // One detail is answered by one press. With several, each is picked and they
  // are sent together.
  const pick = (index: number, choice: Choice, value: string | null) => {
    const answer = { index, choice, value }
    const next = { ...chosen, [index]: answer }
    setChosen(next)
    if (openCount === 1 && choice !== 'value') send([answer], false)
  }

  const ready = record.items.every(
    (item, i) =>
      item.state !== 'open' ||
      (chosen[i] && (chosen[i]?.choice !== 'value' || chosen[i]?.value?.trim())),
  )

  const button = (label: string, press: () => void, pressed?: boolean) => (
    <button
      type="button"
      className="draft-check__button"
      aria-pressed={pressed}
      disabled={disabled}
      onClick={press}
    >
      {label}
    </button>
  )

  const choices = (item: CheckItem, index: number) => {
    const is = (choice: Choice) => chosen[index]?.choice === choice
    return (
      <div className="draft-check__choices">
        {item.yours !== null ? (
          <>
            {button(item.yours, () => pick(index, 'yours', null), is('yours'))}
            {button(item.said, () => pick(index, 'keep', null), is('keep'))}
          </>
        ) : (
          <>
            {button(t('navShell.chat.draftCheck.keep'), () => pick(index, 'keep', null), is('keep'))}
            {button(
              t('navShell.chat.draftCheck.remove'),
              () => pick(index, 'remove', null),
              is('remove'),
            )}
          </>
        )}
        {button(
          t('navShell.chat.draftCheck.give'),
          () => pick(index, 'value', chosen[index]?.value ?? ''),
          is('value'),
        )}
        {is('value') && (
          <input
            className="draft-check__input"
            aria-label={t('navShell.chat.draftCheck.instead', { said: item.said })}
            placeholder={t('navShell.chat.draftCheck.instead', { said: item.said })}
            value={chosen[index]?.value ?? ''}
            maxLength={200}
            disabled={disabled}
            onChange={(e) =>
              setChosen((c) => ({
                ...c,
                [index]: { index, choice: 'value', value: e.target.value },
              }))
            }
            onKeyDown={(e) => {
              if (e.key !== 'Enter' || e.nativeEvent.isComposing) return
              e.preventDefault()
              if (ready) submit()
            }}
          />
        )}
      </div>
    )
  }

  const submit = () => {
    const answers = record.items.flatMap((item, i) => {
      const answer = chosen[i]
      return item.state === 'open' && answer ? [answer] : []
    })
    if (answers.length > 0) send(answers, false)
  }

  const needsSubmit =
    openCount > 1 || Object.values(chosen).some((a) => a?.choice === 'value')

  return (
    <div className="draft-check">
      {lines === null ? (
        <span className="chat-pane__message-content">{row.content}</span>
      ) : (
        <>
          {lines.lead.map((line, i) => (
            <p key={i}>{line}</p>
          ))}
          {!rewrite &&
            record.items.map((item, i) => (
              <div key={i} className="draft-check__item">
                <p>{lines.items[i]}</p>
                {record.state !== 'answered' && item.state === 'open' && choices(item, i)}
                {item.state === 'kept' && (
                  <p className="draft-check__done">{t('navShell.chat.draftCheck.kept')}</p>
                )}
              </div>
            ))}
          {!rewrite && open && needsSubmit && (
            <button
              type="button"
              className="draft-check__button draft-check__button--submit"
              disabled={disabled || !ready}
              onClick={submit}
            >
              {t('navShell.chat.draftCheck.apply')}
            </button>
          )}
          {rewrite && record.state === 'open' && (
            <div className="draft-check__choices">
              {button(t('navShell.chat.draftCheck.writeAgain'), () => {
                setSending(true)
                setFailed(null)
                void commands
                  .rewriteDraftFromFacts(personaId, contextKey, row.id)
                  .then((result) => {
                    if (result.status === 'error') setFailed(result.error)
                    else onWriteAgain()
                  })
                  .finally(() => setSending(false))
              })}
              {button(t('navShell.chat.draftCheck.keepThisOne'), () =>
                send(
                  record.items.map((_, index) => ({ index, choice: 'keep', value: null })),
                  false,
                ),
              )}
            </div>
          )}
          {lines.missing.map((line, i) => (
            <p key={i}>{line}</p>
          ))}
        </>
      )}
      {late && (
        <div className="draft-check__item">
          <p>{t('navShell.chat.draftCheck.newer')}</p>
          <div className="draft-check__choices">
            {button(t('navShell.chat.draftCheck.yes'), () => send(late, true))}
            {button(t('navShell.chat.draftCheck.no'), () => {
              setLate(null)
              setChosen({})
            })}
          </div>
        </div>
      )}
      {failed !== null && (
        <p role="alert" className="chat-pane__send-error">
          {failed === 'draft_check_partly'
            ? t('navShell.chat.draftCheck.partly')
            : t('navShell.chat.draftCheck.failed')}
        </p>
      )}
    </div>
  )
}
