// items.id=321 -- Focus settings screen. Thin wrapper: heading, read-only
// context for the fields this pass doesn't expose controls for
// (context_flow/library_visibility/focus_profile -- out of scope, see
// decisions.id=729), and the real editable control via
// FocusSettingsControls. Opened from the "Your Focuses" list (YourFocuses.tsx).

import { useTranslation } from 'react-i18next'
import { FocusSettingsControls } from './FocusSettingsControls'

export interface FocusSettingsPaneProps {
  userId: string
  personaId: string
  focusId: string
  /** The Focus's display name, from its shipped data. */
  focusName: string
}

export function FocusSettingsPane({ userId, personaId, focusId, focusName }: FocusSettingsPaneProps) {
  const { t } = useTranslation()

  return (
    <div className="focus-settings-pane">
      <h2>{t('navShell.focusSettings.heading', { focusName })}</h2>
      <FocusSettingsControls
        userId={userId}
        personaId={personaId}
        focusId={focusId}
      />
    </div>
  )
}
