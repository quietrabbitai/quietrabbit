// What a damaged database costs, said twice (items.id=1028): DamagedDataConfirm
// asks before a password or recovery phrase change leaves it behind (nothing
// has changed yet), and DamagedDataNotice says after sign-in what was left
// behind, until the person dismisses it. Wording: en.json auth.damagedData.

import './DamagedData.css'
import { useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands, type DamagedData } from '../bindings'
import { damagedLines } from './damagedDataLines'

export interface DamagedDataConfirmProps {
  items: DamagedData[]
  onContinue: () => void
  onCancel: () => void
}

export function DamagedDataConfirm({ items, onContinue, onCancel }: DamagedDataConfirmProps) {
  const { t } = useTranslation()
  const safe = useRef<HTMLButtonElement | null>(null)

  // Cancel has focus: the other choice cannot be undone.
  useEffect(() => {
    safe.current?.focus()
  }, [])

  return (
    <section className="damaged-data" aria-labelledby="damaged-data-title">
      <h3 id="damaged-data-title" className="damaged-data__title">
        {t('auth.damagedData.confirmTitle')}
      </h3>
      <ul className="damaged-data__list">
        {damagedLines(items).map((line) => (
          <li key={`${line.suffix}:${line.personaName}`}>
            {t(`auth.damagedData.confirm.${line.suffix}`, {
              persona:
                line.personaName === null
                  ? t('auth.damagedData.unnamedPersona')
                  : `“${line.personaName}”`,
            })}
          </li>
        ))}
      </ul>
      <p className="damaged-data__footer">{t('auth.damagedData.confirmFooter')}</p>
      <div className="damaged-data__buttons">
        <button type="button" onClick={onContinue}>
          {t('auth.damagedData.continue')}
        </button>
        <button type="button" ref={safe} onClick={onCancel}>
          {t('auth.damagedData.cancel')}
        </button>
      </div>
    </section>
  )
}

/** Mounted while someone is signed in. Renders nothing almost always. */
export function DamagedDataNotice() {
  const { t } = useTranslation()
  const [items, setItems] = useState<DamagedData[]>([])

  useEffect(() => {
    let gone = false
    commands
      .getDamagedDataNotice()
      .then((result) => {
        if (!gone && result.status === 'ok') setItems(result.data)
      })
      .catch(() => {
        // No Tauri bridge (plain browser). It is asked again at the next sign-in.
      })
    return () => {
      gone = true
    }
  }, [])

  if (items.length === 0) return null

  const dismiss = () => {
    setItems([])
    void commands.dismissDamagedDataNotice()
  }

  return (
    <div role="alert" className="damaged-data damaged-data--notice">
      <h3 className="damaged-data__title">{t('auth.damagedData.noticeTitle')}</h3>
      <ul className="damaged-data__list">
        {damagedLines(items).map((line) => (
          <li key={`${line.suffix}:${line.personaName}`}>
            {t(`auth.damagedData.notice.${line.suffix}`, {
              persona:
                line.personaName === null
                  ? t('auth.damagedData.unnamedPersona')
                  : `“${line.personaName}”`,
            })}
          </li>
        ))}
      </ul>
      <p className="damaged-data__footer">
        {items.some(
          (item) => item.kind === 'settings_file' || item.kind === 'settings_unreadable',
        )
          ? t('auth.damagedData.noticeFooterSettings')
          : t('auth.damagedData.noticeFooter')}
      </p>
      <div className="damaged-data__buttons">
        <button type="button" onClick={dismiss}>
          {t('auth.damagedData.ok')}
        </button>
      </div>
    </div>
  )
}
