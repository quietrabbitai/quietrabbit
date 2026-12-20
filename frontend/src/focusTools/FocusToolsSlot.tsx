// The Focus tools slot (items.id=902 step 11, design D7 A): the place on a
// Focus's chat screen where its tool panels sit. Which panels a Focus has is
// shipped data (useFocusToolPanels); which component each id mounts is this
// file's one switch. Adding a panel means a row in focus_tool_panels, its id in
// both KNOWN_TOOL_PANELS lists and a case here; there is no per-Focus code.
import { CollectionConsentSection } from '../chat/CollectionConsentSection'
import { slotLayout, TOOL_PANEL_LAYOUT, type ToolPanelId } from './toolPanels'
import { useFocusToolPanels } from './useFocusToolPanels'
import './FocusToolsSlot.css'

export interface FocusToolsSlotProps {
  personaId: string
  focusId: string
}

function renderPanel(id: ToolPanelId, personaId: string, focusId: string) {
  switch (id) {
    case 'collection_consent':
      return <CollectionConsentSection personaId={personaId} focusId={focusId} />
  }
}

export function FocusToolsSlot({ personaId, focusId }: FocusToolsSlotProps) {
  const panels = useFocusToolPanels(focusId)
  if (panels.length === 0) return null
  return (
    <div
      className={
        slotLayout(panels) === 'full_height'
          ? 'focus-tools-slot focus-tools-slot--full-height'
          : 'focus-tools-slot focus-tools-slot--inline'
      }
    >
      {panels.map((id) => (
        <div
          key={id}
          className={
            TOOL_PANEL_LAYOUT[id] === 'full_height'
              ? 'focus-tools-slot__panel focus-tools-slot__panel--full-height'
              : 'focus-tools-slot__panel focus-tools-slot__panel--inline'
          }
        >
          {renderPanel(id, personaId, focusId)}
        </div>
      ))}
    </div>
  )
}
