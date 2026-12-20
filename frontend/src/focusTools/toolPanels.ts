// The Focus tools slot's registry (items.id=902 step 11, design D7 A): which
// tool panels this build can mount, and how each is laid out. No React, no
// Tauri, so a plain node test covers it (toolPanels.test.ts).
//
// WHICH FOCUS HOSTS WHICH PANEL IS SHIPPED DATA, not code. The backend reads the
// list from shared.db (focus_tool_panels, shared_054.sql) through
// get_focus_tool_panels and already drops ids it does not know. This module is
// the frontend's half of that contract: the component for each id lives in
// FocusToolsSlot.tsx, and an id this file does not list is dropped again here,
// so a panel can never be mounted from data alone. A test keeps this list equal
// to the Rust one (focus_display.rs KNOWN_TOOL_PANELS).

/** Every tool panel this build can mount, in the order the Rust list has them. */
export const KNOWN_TOOL_PANELS = ['collection_consent'] as const

export type ToolPanelId = (typeof KNOWN_TOOL_PANELS)[number]

/** inline      a block under the chat, the size of its content
 *  full_height a panel that takes the slot's whole height (the items.id=955
 *              rider); no shipped panel uses it yet. */
export type ToolPanelLayout = 'inline' | 'full_height'

export const TOOL_PANEL_LAYOUT: Readonly<Record<ToolPanelId, ToolPanelLayout>> = {
  collection_consent: 'inline',
}

export function isKnownToolPanel(id: string): id is ToolPanelId {
  return (KNOWN_TOOL_PANELS as readonly string[]).includes(id)
}

/** The panels to mount, in the order the backend gave them: unknown ids and
 *  repeats are dropped. */
export function panelsToMount(ids: readonly string[]): ToolPanelId[] {
  const out: ToolPanelId[] = []
  for (const id of ids) {
    if (isKnownToolPanel(id) && !out.includes(id)) out.push(id)
  }
  return out
}

/** The slot takes the whole height when any mounted panel asks for it. */
export function slotLayout(panels: readonly ToolPanelId[]): ToolPanelLayout {
  return panels.some((p) => TOOL_PANEL_LAYOUT[p] === 'full_height') ? 'full_height' : 'inline'
}
