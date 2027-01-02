// items.id=1076: what a Cloud Chat pane or popup is typed into. CEF draws off
// screen, so the input method needs a real field in QR's own webview. There are
// three, and the kind of the focused box in the page says which has the
// keyboard: a textarea (ordinary), a password box (sensitive or unknown), and,
// where the input path carries no password mark, a bare element that no input
// method works on. They hold only the text being composed, are emptied after
// each commit, and sit where CEF says the composition ends. What their events
// send, and which is used, is paneText.ts.

import { useCallback, useEffect, useImperativeHandle, useLayoutEffect, useRef, useState, type KeyboardEvent, type Ref, type SyntheticEvent, type CompositionEvent as ReactCompositionEvent } from 'react'
import { listen } from '@tauri-apps/api/event'
import { commands, type PaneEventModifiers, type PaneFieldKindPayload, type TextInput } from '../bindings'
import { sendInput } from './inputQueue'
import type { PaneKeyStroke } from './paneKeys'
import { caretSpot, createPaneTyping, type PaneField } from './paneText'

export interface PaneTextHandle {
  /** Call before the pointer-down is forwarded, with its position from the
   *  pane's or popup's top left corner. Takes the keyboard. */
  pointerDown(x: number, y: number): void
  /** Ends the composition, keeping its text. */
  finish(): void
}

/** Mirrors Rust's `PaneCaretPayload` (commands/cloud_chat_pane.rs). */
interface PaneCaretPayload {
  provider_id: string
  popup: boolean
  x: number
  y: number
  width: number
  height: number
}

export interface PaneTextTargetProps {
  providerId: string
  popup: boolean
  /** What a screen reader calls the field: the provider's name. */
  label: string
  /** The pane's or popup's top left corner, as CSS lengths or pixels. */
  left: number | string
  top: number | string
  /** A key this returns true for is the app's own and is not sent. */
  intercept?: (e: globalThis.KeyboardEvent) => boolean
  ref: Ref<PaneTextHandle>
}

function domModifiers(e: KeyboardEvent): PaneEventModifiers {
  return { shift: e.shiftKey, ctrl: e.ctrlKey, alt: e.altKey, meta: e.metaKey }
}

/** The move, filled in once the fields exist: the typing is made before. */
function createMover() {
  let move: (to: PaneField) => void = () => {}
  return {
    set(next: (to: PaneField) => void) {
      move = next
    },
    run: (to: PaneField) => move(to),
  }
}

/** Empties the field an event came from. */
function clear(e: SyntheticEvent) {
  const from = e.target as HTMLInputElement
  if (from.value) from.value = ''
}

function typingFor(providerId: string, popup: boolean, field: (to: PaneField) => void) {
  return createPaneTyping<PaneEventModifiers>({
    field,
    later: (run) => void setTimeout(run, 0),
    key({ type, keyCode, code, character }: PaneKeyStroke, modifiers) {
      sendInput(() =>
        popup
          ? commands.forwardPopupKey(providerId, type, keyCode, code, character, modifiers)
          : commands.forwardPaneKey(providerId, type, keyCode, code, character, modifiers),
      'typed')
    },
    text(step: TextInput) {
      sendInput(() =>
        popup ? commands.forwardPopupText(providerId, step) : commands.forwardPaneText(providerId, step),
      'typed')
    },
  })
}

export function PaneTextTarget({ providerId, popup, label, left, top, intercept, ref }: PaneTextTargetProps) {
  const textRef = useRef<HTMLTextAreaElement>(null)
  const passwordRef = useRef<HTMLInputElement>(null)
  const noneRef = useRef<HTMLDivElement>(null)
  const element = useCallback(
    (which: PaneField): HTMLElement | null =>
      ({ text: textRef, password: passwordRef, none: noneRef })[which].current,
    [],
  )
  // How a move is done, set once the fields exist.
  const [mover] = useState(createMover)
  // One per pane or popup: the hit layers key this component by provider id.
  const [typing] = useState(() => typingFor(providerId, popup, mover.run))
  useLayoutEffect(() => {
    mover.set((to) => {
      const had = [textRef, passwordRef, noneRef].some((r) => r.current === document.activeElement)
      if (textRef.current) textRef.current.value = ''
      if (passwordRef.current) passwordRef.current.value = ''
      if (had) element(to)?.focus({ preventScroll: true })
    })
  }, [mover, element])
  const [spot, setSpot] = useState({ x: 0, y: 0, height: 16 })

  useImperativeHandle(
    ref,
    () => ({
      pointerDown(x, y) {
        typing.pointerDown()
        setSpot({ x, y, height: 16 })
        element(typing.field())?.focus({ preventScroll: true })
      },
      finish: typing.pointerDown,
    }),
    [typing, element],
  )

  // What kind of box has the focus: listen first, then ask what it is now, so
  // that nothing falls between. Until both answer, the keyboard is where no
  // input method can use it.
  useEffect(() => {
    let cancelled = false
    let unlisten: (() => void) | undefined
    void listen<PaneFieldKindPayload>('cloud-chat-field-kind', (event) => {
      const said = event.payload
      if (said.provider_id === providerId && said.popup === popup) typing.heard(said)
    }).then(async (fn) => {
      if (cancelled) {
        fn()
        return
      }
      unlisten = fn
      const now = await commands.paneFieldKind(providerId, popup)
      if (!cancelled && now.status === 'ok') typing.heard(now.data)
    })
    void commands.panePasswordRoute().then((answer) => {
      if (!cancelled && answer.status === 'ok') typing.route(answer.data)
    })
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [providerId, popup, typing])

  // A pane or popup that is gone has no listener left, so a late caret is
  // dropped.
  useEffect(() => {
    let cancelled = false
    let unlisten: (() => void) | undefined
    void listen<PaneCaretPayload>('cloud-chat-caret', (event) => {
      const caret = event.payload
      if (caret.provider_id !== providerId || caret.popup !== popup) return
      setSpot(caretSpot(caret, window.devicePixelRatio))
    }).then((fn) => {
      if (cancelled) fn()
      else unlisten = fn
    })
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [providerId, popup])

  // Removing a focused element does not reliably blur it.
  useEffect(() => () => typing.leave(), [typing])

  /** Only the field that has the keyboard is heard: the one a move leaves may
   *  still commit what it held, and its blur is not a leave. */
  const heardFrom =
    <E extends SyntheticEvent>(handle: (e: E) => void) =>
    (e: E) => {
      if ((e.target as HTMLElement).dataset.field === typing.field()) handle(e)
    }

  const shared = {
    'aria-label': label,
    tabIndex: -1,
    spellCheck: false,
    autoCorrect: 'off',
    autoCapitalize: 'off',
    style: {
      position: 'absolute',
      left: typeof left === 'number' ? left + spot.x : `calc(${left} + ${spot.x}px)`,
      top: typeof top === 'number' ? top + spot.y : `calc(${top} + ${spot.y}px)`,
      width: 1,
      height: spot.height,
      padding: 0,
      border: 0,
      outline: 'none',
      resize: 'none',
      overflow: 'hidden',
      opacity: 0,
      pointerEvents: 'none',
    } as const,
    onKeyDown: heardFrom((e: KeyboardEvent) => {
      if (intercept?.(e.nativeEvent)) {
        e.preventDefault()
        return
      }
      if (typing.keyDown(e.nativeEvent, domModifiers(e))) e.preventDefault()
    }),
    onKeyUp: heardFrom((e: KeyboardEvent) => {
      e.preventDefault()
      typing.keyUp(e.nativeEvent, domModifiers(e))
    }),
    onCompositionStart: heardFrom(() => typing.compositionStart()),
    onCompositionUpdate: heardFrom((e: ReactCompositionEvent) => typing.compositionUpdate(e.data)),
    onCompositionEnd: heardFrom((e: ReactCompositionEvent) => {
      typing.compositionEnd(e.data)
      // Not on an empty end: the input method may still be entering the text.
      if (e.data !== '') clear(e)
    }),
    onInput: heardFrom((e: SyntheticEvent) => {
      const { inputType, data, isComposing } = e.nativeEvent as InputEvent
      typing.input(inputType, data, isComposing)
      // Only this type: emptying the field mid-composition stops the input
      // method from composing (recorded with Fcitx 5).
      if (inputType === 'insertText' && !isComposing) clear(e)
    }),
    onBlur: heardFrom(() => typing.leave()),
    // The webview offers its edit menu on any field (items.id=1088), and the
    // Menu key would open it on this unseen one.
    onContextMenu: (e: SyntheticEvent) => e.preventDefault(),
  }

  return (
    <>
      <textarea ref={textRef} data-field="text" rows={1} wrap="off" autoComplete="off" {...shared} />
      <input ref={passwordRef} data-field="password" type="password" autoComplete="off" {...shared} />
      <div ref={noneRef} data-field="none" role="application" {...shared} />
    </>
  )
}
