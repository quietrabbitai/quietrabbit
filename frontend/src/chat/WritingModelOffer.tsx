import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { commands } from '../bindings'
import { ModelDownload } from '../modelDownload/ModelDownload'
import { cardView } from '../modelDownload/modelDownloadView'
import { useModelDownload } from '../modelDownload/useModelDownload'
import './WritingModelOffer.css'

/** items.id=1105: says the Focus needs its writing model and gets it, in the
 *  chat. The download itself is the shared part. `refused` is true after a send
 *  was turned away for want of the model: the state is read again. */
export function WritingModelOffer({ focusId, refused }: { focusId: string; refused: boolean }) {
  const { t } = useTranslation()
  const { status, failed, percent, watched, start, cancel, refresh } = useModelDownload(
    (m) => m.focus_id === focusId,
  )
  const [notTurnedOn, setNotTurnedOn] = useState(false)
  useEffect(() => {
    if (refused) refresh()
  }, [refused, refresh])
  const view = cardView(status, failed, watched)
  if (status === null || view === 'none') return null
  const turnOn = () => {
    setNotTurnedOn(false)
    commands.enableLocalModel(status.provider_id).then((result) => {
      setNotTurnedOn(result.status !== 'ok')
      refresh()
    })
  }
  return (
    <aside className="writing-model-offer">
      {(view === 'offer' || view === 'failed' || view === 'no_space') && (
        <p>{t('writingModelOffer.needed')}</p>
      )}
      {view === 'downloading' && <p>{t('writingModelOffer.meanwhile')}</p>}
      {view === 'installed' && <output>{t('writingModelOffer.ready')}</output>}
      {view === 'turned_off' && (
        <>
          <p>{t('writingModelOffer.turnedOff')}</p>
          {notTurnedOn && <p role="alert">{t('writingModelOffer.notTurnedOn')}</p>}
          <button type="button" onClick={turnOn}>
            {t('writingModelOffer.turnOn')}
          </button>
        </>
      )}
      {view !== 'installed' && view !== 'turned_off' && (
        <ModelDownload
          view={view}
          model={status}
          percent={percent}
          onStart={start}
          onCancel={cancel}
        />
      )}
    </aside>
  )
}
