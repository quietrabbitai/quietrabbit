import { useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands } from '../bindings'
import { PLAIN_CHAT_FOCUS_ID } from '../chat/plainChat'
import { startable } from './focusChat'
import '../chat/ChatHistoryList.css'
import '../navShell/persona/persona.css'

/** items.id=902 (D2, decisions.id=1051 point 5): "New chat", with the Focuses this
 *  Persona can start. Each name is shipped data, read when the menu opens; a name
 *  that cannot be read leaves its Focus out, and Chat is always there. */
export function NewChatMenu({
  personaId,
  onStart,
}: {
  personaId: string
  onStart: (focusId: string) => void
}) {
  const { t } = useTranslation()
  const [open, setOpen] = useState(false)
  const [focuses, setFocuses] = useState<{ id: string; name: string }[]>([])
  const wrapRef = useRef<HTMLDivElement>(null)
  const buttonRef = useRef<HTMLButtonElement>(null)

  useEffect(() => {
    if (!open) return
    let closed = false
    const read = async () => {
      const listed = await commands.listFocuses(personaId)
      if (listed.status !== 'ok') return
      const configs = await Promise.all(startable(listed.data).map((id) => commands.getFocusLaunchConfig(id)))
      if (closed) return
      setFocuses(configs.flatMap((c) => (c.status === 'ok' ? [{ id: c.data.focus_id, name: c.data.display_name }] : [])))
    }
    read().catch(() => undefined)
    const outside = (e: PointerEvent) => {
      if (!wrapRef.current?.contains(e.target as Node)) setOpen(false)
    }
    const escape = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      setOpen(false)
      buttonRef.current?.focus()
    }
    document.addEventListener('pointerdown', outside)
    document.addEventListener('keydown', escape)
    return () => {
      closed = true
      document.removeEventListener('pointerdown', outside)
      document.removeEventListener('keydown', escape)
    }
  }, [open, personaId])

  const start = (focusId: string) => {
    setOpen(false)
    buttonRef.current?.focus()
    onStart(focusId)
  }

  return (
    <div ref={wrapRef} className="persona-box-wrap">
      <button
        ref={buttonRef}
        type="button"
        className="chat-history-list__toggle"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        {t('navShell.cloudChatAccessPane.newChatButton')}
        <span className="persona-box__chevron" aria-hidden="true">
          ▾
        </span>
      </button>
      {open && (
        <div
          className="persona-selector-popover"
          role="group"
          aria-label={t('navShell.cloudChatAccessPane.newChatButton')}
        >
          <button
            type="button"
            className="persona-selector-popover__option"
            onClick={() => start(PLAIN_CHAT_FOCUS_ID)}
          >
            {t('focusScreen.plainChat')}
          </button>
          {focuses.map((f) => (
            <button
              key={f.id}
              type="button"
              className="persona-selector-popover__option"
              onClick={() => start(f.id)}
            >
              {f.name}
            </button>
          ))}
        </div>
      )}
    </div>
  )
}
