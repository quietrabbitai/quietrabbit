// What a copy review says (items.id=416, 498): one notice for its state.
import { useTranslation } from 'react-i18next'
import type { CopyReview } from './useCopyReview'
import './CopyReviewNotice.css'

export function CopyReviewNotice({ review }: { review: CopyReview }) {
  const { t } = useTranslation()
  const { state } = review

  switch (state.phase) {
    case 'scanning':
      return (
        <p className="copy-review__notice" aria-live="polite">
          {t('navShell.chat.copyScanning')}
        </p>
      )
    case 'passed':
      return (
        <p className="copy-review__notice" aria-live="polite">
          {state.removed ? t('copyReview.removed') : t('navShell.chat.copyScanPassed')}
        </p>
      )
    case 'nothing-left':
      return (
        <p role="alert" className="copy-review__notice copy-review__notice--blocked">
          {t('copyReview.nothingLeft')}
        </p>
      )
    case 'ready':
      return (
        <p className="copy-review__notice" aria-live="polite">
          {t('copyReview.ready')}{' '}
          <button type="button" className="copy-review__copy-now" onClick={review.copyNow}>
            {t('copyReview.copyNow')}
          </button>
        </p>
      )
    case 'blocked':
      return (
        <p role="alert" className="copy-review__notice copy-review__notice--blocked">
          {state.message ?? t('navShell.chat.copyBlocked')}
        </p>
      )
    case 'failed':
      return (
        <p role="alert" className="copy-review__notice copy-review__notice--failed">
          {t('navShell.chat.copyFailed')}
        </p>
      )
    default:
      return null
  }
}
