// The Privacy Guardian window of a flagged copy (items.id=501, 498).
import {
  PrivacyGuardianModal,
  type PrivacyGuardianModalLabels,
} from '../cloudChatAccess/PrivacyGuardianModal'
import type { CopyReview } from './useCopyReview'

export function CopyReviewModal({
  review,
  labels,
}: {
  review: CopyReview
  labels?: PrivacyGuardianModalLabels
}) {
  const { state } = review
  return (
    <PrivacyGuardianModal
      open={state.phase === 'awaiting-consent'}
      payload={state.phase === 'awaiting-consent' ? state.payload : null}
      onResolve={review.resolve}
      onCancel={review.decline}
      onDecline={review.decline}
      labels={labels}
      destination={{ kind: 'copy' }}
    />
  )
}
