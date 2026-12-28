import type { ReactNode } from 'react'
import { useTranslation } from 'react-i18next'
import type { OptionalModelStatus } from '../bindings'
import { gigabytes, type ModelDownloadView } from './modelDownloadView'
import './ModelDownload.css'

/** items.id=1105: one optional model's size, licence, download, progress and
 *  errors. `extra` adds a caller's own button beside them. */
export function ModelDownload({
  view,
  model,
  percent,
  onStart,
  onCancel,
  extra,
}: {
  view: ModelDownloadView
  model: OptionalModelStatus
  percent: number
  onStart: () => void
  onCancel: () => void
  extra?: ReactNode
}) {
  const { t } = useTranslation()
  const size = gigabytes(model.download_megabytes)
  const offering = view === 'offer' || view === 'failed' || view === 'no_space'
  return (
    <div className="model-download">
      {offering && (
        <p className="model-download__facts">
          {t('modelDownload.facts', {
            name: model.model_name,
            size,
            licence: model.licence,
            interpolation: { escapeValue: false },
          })}
        </p>
      )}
      {view === 'failed' && <p role="alert">{t('modelDownload.failed')}</p>}
      {view === 'no_space' && <p role="alert">{t('modelDownload.noSpace', { size })}</p>}
      {view === 'downloading' && <output>{t('modelDownload.downloading', { percent })}</output>}
      <div className="model-download__actions">
        {(view === 'offer' || view === 'failed') && (
          <button type="button" onClick={onStart}>
            {t(view === 'offer' ? 'modelDownload.download' : 'modelDownload.tryAgain')}
          </button>
        )}
        {view === 'downloading' && (
          <button type="button" onClick={onCancel}>
            {t('modelDownload.cancel')}
          </button>
        )}
        {extra}
      </div>
    </div>
  )
}
