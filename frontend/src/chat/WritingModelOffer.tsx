import { useTranslation } from 'react-i18next'
import { commands } from '../bindings'
import { ModelDownload } from '../modelDownload/ModelDownload'
import { cardView } from '../modelDownload/modelDownloadView'
import { useModelDownload } from '../modelDownload/useModelDownload'
import './WritingModelOffer.css'

/** items.id=1105: the offer of the larger writing model, in the chat of the
 *  Focus that uses it. The download itself is the shared part. */
export function WritingModelOffer({ focusId }: { focusId: string }) {
  const { t } = useTranslation()
  const { status, failed, percent, watched, start, cancel, refresh } = useModelDownload(
    (m) => m.focus_id === focusId,
  )
  const view = cardView(status, failed, watched)
  if (status === null || view === 'none') return null
  const notNow = () => {
    commands.hideOptionalModelCard(status.provider_id).then(refresh)
  }
  return (
    <aside className="writing-model-offer">
      {(view === 'offer' || view === 'failed' || view === 'no_space') && (
        <p>{t('writingModelOffer.offer')}</p>
      )}
      {view === 'downloading' && <p>{t('writingModelOffer.meanwhile')}</p>}
      {view === 'installed' ? (
        <output>{t('writingModelOffer.ready')}</output>
      ) : (
        <ModelDownload
          view={view}
          model={status}
          percent={percent}
          onStart={start}
          onCancel={cancel}
          extra={
            view === 'downloading' ? null : (
              <button type="button" onClick={notNow}>
                {t('writingModelOffer.notNow')}
              </button>
            )
          }
        />
      )}
    </aside>
  )
}
