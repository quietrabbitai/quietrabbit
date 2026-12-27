// items.id=1076: typing into one Cloud Chat pane or popup. PaneTextTarget's
// textarea feeds its events in here; what comes out goes to CEF: keys as
// paneKeys.ts builds them, composed text as TextInput steps. Free of DOM types,
// so the plain-node test can import it.
//
// The event orders are recorded ones (paneText.test.ts). With Fcitx 5 the text
// arrives on compositionend. GTK's own dead keys and Compose end with an EMPTY
// compositionend and then an insertText. An input method also commits some
// punctuation by insertText with no composition. No typed or composed text is
// logged, kept or stored here.

import type { TextInput } from '../bindings.ts'
import { keyDownStrokes, keyUpStrokes, type PaneKeyStroke, type PaneKeyboardEvent } from './paneKeys.ts'

export interface TypingSink<M> {
  key(stroke: PaneKeyStroke, modifiers: M): void
  text(step: TextInput): void
}

/** `idle`; `composing`: CEF has a composition; `abandoned`: QR ended it itself
 *  and the input method has not yet; `swallow`: it now has, and the insertText
 *  that may follow would enter the text a second time. */
type Phase = 'idle' | 'composing' | 'abandoned' | 'swallow'

/** `keyCode` of a key-down an input method has taken. */
const IME_KEY_CODE = 229

const keyId = (e: PaneKeyboardEvent) => e.code || e.key

export function createPaneTyping<M>(sink: TypingSink<M>) {
  let phase: Phase = 'idle'
  /** Keys whose key-down CEF was sent, by their DOM keyCode. */
  const down = new Map<string, number>()

  /** Ends CEF's composition, keeping its text. */
  const end = () => {
    if (phase !== 'composing') return
    phase = 'abandoned'
    sink.text({ step: 'Finish' })
  }

  const commit = (text: string) => sink.text({ step: 'Commit', text })

  return {
    /** True if the textarea's own handling of the key must be prevented: the
     *  key was forwarded. An input method's key is left to it. */
    keyDown(e: PaneKeyboardEvent, modifiers: M): boolean {
      if (phase === 'swallow') phase = 'idle'
      const strokes = keyDownStrokes(e)
      if (strokes.length === 0) return false
      down.set(keyId(e), e.keyCode)
      for (const stroke of strokes) sink.key(stroke, modifiers)
      return true
    },

    /** Only a key CEF saw go down goes up, composing or not: the Enter or
     *  Escape that ends a composition never reaches the page. */
    keyUp(e: PaneKeyboardEvent, modifiers: M): void {
      const keyCode = down.get(keyId(e))
      if (keyCode === undefined) return
      down.delete(keyId(e))
      const up = {
        key: e.key,
        code: e.code,
        keyCode: e.keyCode === IME_KEY_CODE ? keyCode : e.keyCode,
        isComposing: false,
      }
      for (const stroke of keyUpStrokes(up)) sink.key(stroke, modifiers)
    },

    compositionStart(): void {
      phase = 'idle'
    },

    compositionUpdate(text: string): void {
      if (phase === 'abandoned' || text === '') return
      phase = 'composing'
      sink.text({ step: 'Compose', text })
    },

    compositionEnd(text: string): void {
      if (phase === 'abandoned') {
        phase = 'swallow'
        return
      }
      if (text !== '') commit(text)
      else if (phase === 'composing') sink.text({ step: 'Cancel' })
      phase = 'idle'
    },

    /** The textarea's `input` event. Only `insertText` enters text: every
     *  other type repeats what the composition events already said, or is an
     *  edit CEF makes itself. */
    input(inputType: string, data: string | null, isComposing: boolean): void {
      if (inputType !== 'insertText' || isComposing || !data) return
      if (phase === 'swallow') return
      commit(data)
    },

    /** Before a pointer-down is forwarded: the page may end a composition by
     *  itself, and QR does not learn it. */
    pointerDown: end,

    /** The textarea lost the keyboard, or is going away. */
    leave(): void {
      end()
      down.clear()
    },
  }
}

export type PaneTyping<M> = ReturnType<typeof createPaneTyping<M>>

/** Where the textarea goes, in CSS pixels from its pane's or popup's top left
 *  corner: the input method puts its candidate window at its caret. CEF's box
 *  is the last composed character, in view pixels, `scale` to one CSS pixel. */
export function caretSpot(
  box: { x: number; y: number; width: number; height: number },
  scale: number,
): { x: number; y: number; height: number } {
  return { x: (box.x + box.width) / scale, y: box.y / scale, height: box.height / scale }
}
