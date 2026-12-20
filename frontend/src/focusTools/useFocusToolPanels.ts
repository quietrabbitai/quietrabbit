// Reads the tool panels a Focus hosts (get_focus_tool_panels), one read per
// Focus. The slot is keyed on the Persona and the Focus, so state never carries
// over. A failed read mounts nothing: the panels are additions to the chat, and
// the one shipped panel (collection consent) protects nothing by being shown,
// because without a decision the backend already saves nothing.
import { useEffect, useState } from 'react'
import { commands } from '../bindings'
import { panelsToMount, type ToolPanelId } from './toolPanels'

export function useFocusToolPanels(focusId: string): ToolPanelId[] {
  const [panels, setPanels] = useState<ToolPanelId[]>([])
  useEffect(() => {
    let live = true
    void commands.getFocusToolPanels(focusId).then((result) => {
      if (!live) return
      if (result.status === 'ok') {
        setPanels(panelsToMount(result.data))
      } else {
        console.warn('focus tool panels unavailable', result.error)
        setPanels([])
      }
    })
    return () => {
      live = false
    }
  }, [focusId])
  return panels
}
