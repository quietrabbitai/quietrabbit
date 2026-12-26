// items.id=1088: which right-clicks keep the webview's own menu. On a box the
// person can type in, that is the edit menu (Paste and the like); anywhere else
// it is the page menu, which stays blocked (items.id=542). Pure, for npm test.

const TYPED_INPUTS = new Set(['text', 'password', 'email', 'search', 'tel', 'url', 'number'])

// The fields read, not the DOM types: the test build has no DOM library.
interface TypingBox {
  tagName: string
  type: string
  readOnly: boolean
  matches(selector: string): boolean
}

export function allowsEditMenu(target: EventTarget | null): boolean {
  const el = target as unknown as TypingBox | null
  if (!el) return false
  const typing = el.tagName === 'TEXTAREA' || (el.tagName === 'INPUT' && TYPED_INPUTS.has(el.type))
  return typing && !el.readOnly && !el.matches(':disabled')
}
