// items.id=1076: the hidden textarea a Cloud Chat pane or popup is typed into.
// CEF draws off screen, so the input method needs a real text field in QR's own
// webview. It holds only the text being composed, is emptied after each commit,
// and sits where CEF says the composition ends. What its events send is
// paneText.ts.

import { useEffect, useImperativeHandle, useRef, useState, type KeyboardEvent, type Ref } from 'react'
import { listen } from '@tauri-apps/api/event'
import { commands, type PaneEventModifiers, type TextInput } from '../bindings'
import { sendInput } from './inputQueue'
import type { PaneKeyStroke } from './paneKeys'
import { caretSpot, createPaneTyping } from './paneText'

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

function typingFor(providerId: string, popup: boolean) {
  return createPaneTyping<PaneEventModifiers>({
    key({ type, keyCode, code, character }: PaneKeyStroke, modifiers) {
      sendInput(() =>
        popup
          ? commands.forwardPopupKey(providerId, type, keyCode, code, character, modifiers)
          : commands.forwardPaneKey(providerId, type, keyCode, code, character, modifiers),
      )
    },
    text(step: TextInput) {
      sendInput(() =>
        popup ? commands.forwardPopupText(providerId, step) : commands.forwardPaneText(providerId, step),
      )
    },
  })
}

export function PaneTextTarget({ providerId, popup, label, left, top, intercept, ref }: PaneTextTargetProps) {
  const field = useRef<HTMLTextAreaElement>(null)
  // One per pane or popup: the hit layers key this component by provider id.
  const [typing] = useState(() => typingFor(providerId, popup))
  const [spot, setSpot] = useState({ x: 0, y: 0, height: 16 })

  useImperativeHandle(
    ref,
    () => ({
      pointerDown(x, y) {
        typing.pointerDown()
        setSpot({ x, y, height: 16 })
        field.current?.focus({ preventScroll: true })
      },
      finish: typing.pointerDown,
    }),
    [typing],
  )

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

  const clear = () => {
    if (field.current) field.current.value = ''
  }

  return (
    <textarea
      ref={field}
      aria-label={label}
      tabIndex={-1}
      rows={1}
      wrap="off"
      spellCheck={false}
      autoCorrect="off"
      autoCapitalize="off"
      autoComplete="off"
      style={{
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
      }}
      onKeyDown={(e) => {
        if (intercept?.(e.nativeEvent)) {
          e.preventDefault()
          return
        }
        if (typing.keyDown(e.nativeEvent, domModifiers(e))) e.preventDefault()
      }}
      onKeyUp={(e) => {
        e.preventDefault()
        typing.keyUp(e.nativeEvent, domModifiers(e))
      }}
      onCompositionStart={typing.compositionStart}
      onCompositionUpdate={(e) => typing.compositionUpdate(e.data)}
      onCompositionEnd={(e) => {
        typing.compositionEnd(e.data)
        // Not on an empty end: the input method may still be entering the text.
        if (e.data !== '') clear()
      }}
      onInput={(e) => {
        const { inputType, data, isComposing } = e.nativeEvent as InputEvent
        typing.input(inputType, data, isComposing)
        // Only this type: emptying the field mid-composition stops the input
        // method from composing (recorded with Fcitx 5).
        if (inputType === 'insertText' && !isComposing) clear()
      }}
      onBlur={typing.leave}
      // The webview offers its edit menu on any textarea (items.id=1088), and
      // the Menu key would open it on this unseen one.
      onContextMenu={(e) => e.preventDefault()}
    />
  )
}
