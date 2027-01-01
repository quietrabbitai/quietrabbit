import { useTranslation } from 'react-i18next'
import './DraftNote.css'

/** items.id=1105: asks the user to check a draft. It stands outside the draft's
 * own text and cannot be selected, so no copy or export carries it. */
export function DraftNote() {
  const { t } = useTranslation()
  return <span className="draft-note">{t('draftNote.checkAboutYou')}</span>
}
