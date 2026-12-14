// Saved provider keys section of the account security panel (K-1, handoff 4
// task 10). Lists the outside AI services that have a saved API key, by name
// only, and removes one after a confirmation. Removing blanks the stored value.

import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands, type SavedProviderKey } from '../bindings'
import { afterRemove } from './savedProviderKeyRules'

export function SavedProviderKeys({ busy }: { busy: boolean }) {
  const { t } = useTranslation()
  const [keys, setKeys] = useState<SavedProviderKey[] | null>(null)
  const [loadFailed, setLoadFailed] = useState(false)
  const [confirming, setConfirming] = useState<SavedProviderKey | null>(null)
  const [working, setWorking] = useState(false)
  const [message, setMessage] = useState<string | null>(null)

  useEffect(() => {
    let cancelled = false
    void commands.listSavedProviderKeys().then((result) => {
      if (cancelled) return
      if (result.status === 'ok') setKeys(result.data)
      else setLoadFailed(true)
    })
    return () => {
      cancelled = true
    }
  }, [])

  async function remove(key: SavedProviderKey) {
    if (working) return
    setWorking(true)
    const result = await commands.removeProviderKey(key.provider_id)
    const next = afterRemove(keys ?? [], key.provider_id, result)
    setKeys(next.keys)
    setMessage(t(`auth.accountSecurity.providerKeys.${next.message}`, { provider: key.display_name }))
    setConfirming(null)
    setWorking(false)
  }

  const disabled = busy || working
  return (
    <>
      <p className="account-security__text">{t('auth.accountSecurity.providerKeys.intro')}</p>
      {loadFailed && <p className="account-security__text">{t('auth.accountSecurity.providerKeys.loadFailed')}</p>}
      {keys !== null && keys.length === 0 && (
        <p className="account-security__text">{t('auth.accountSecurity.providerKeys.none')}</p>
      )}
      {keys !== null && keys.length > 0 && (
        <ul className="account-security__list">
          {keys.map((key) => (
            <li key={key.provider_id}>
              <span>{key.display_name}</span>{' '}
              {confirming?.provider_id === key.provider_id ? (
                <>
                  <span className="account-security__text">
                    {t('auth.accountSecurity.providerKeys.confirm', { provider: key.display_name })}
                  </span>{' '}
                  <button type="button" onClick={() => void remove(key)} disabled={disabled}>
                    {t('auth.accountSecurity.providerKeys.confirmRemove')}
                  </button>{' '}
                  <button type="button" onClick={() => setConfirming(null)} disabled={working}>
                    {t('auth.accountSecurity.providerKeys.keep')}
                  </button>
                </>
              ) : (
                <button
                  type="button"
                  onClick={() => {
                    setMessage(null)
                    setConfirming(key)
                  }}
                  disabled={disabled}
                >
                  {t('auth.accountSecurity.providerKeys.remove')}
                </button>
              )}
            </li>
          ))}
        </ul>
      )}
      {message !== null && (
        <p className="account-security__text" role="status">
          {message}
        </p>
      )}
    </>
  )
}
