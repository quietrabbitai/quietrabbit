// The one box for recovery words (items.id=1076, Jason's ruling 2026-12-26): the
// phrase on the restore and interrupted-change screens, and each word of the word
// check. It is always a password box, the one mark every webview gives the input
// method so that it does not learn or send the words; they show underneath.
// Never make it a textarea or a text box.
//
// autocomplete is "off": the words are not a password to store. The app's
// webviews offer no saving (WebKitGTK and WKWebView have no save prompt of
// their own in an app; WebView2's password saving is off unless switched on).

import { useId, type ClipboardEvent, type DragEvent } from 'react'
import { useTranslation } from 'react-i18next'
import { TypedSecret } from './TypedSecret'
import { pasteInto, typedView } from './typedSecretRules.ts'

export interface RecoveryWordsFieldProps {
  id: string
  value: string
  onValueChange: (value: string) => void
  /** One word of the word check: shown without a number. */
  single?: boolean
  disabled: boolean
  required?: boolean
}

export function RecoveryWordsField({ id, value, onValueChange, single = false, disabled, required }: RecoveryWordsFieldProps) {
  const { t } = useTranslation()
  const typedId = `${useId()}-typed`
  const view = typedView(value, single ? 'word' : 'words', disabled)

  // Pasted and dropped text is put in by hand: left to the webview, a line break
  // may be removed from a password box and join two words.
  const insert = (input: HTMLInputElement, pasted: string) => {
    const end = input.value.length
    const next = pasteInto(input.value, input.selectionStart ?? end, input.selectionEnd ?? end, pasted)
    input.value = next.value
    input.setSelectionRange(next.caret, next.caret)
    onValueChange(next.value)
  }
  const handlePaste = (event: ClipboardEvent<HTMLInputElement>) => {
    event.preventDefault()
    const pasted = event.clipboardData.getData('text/plain')
    if (pasted !== '') insert(event.currentTarget, pasted)
  }
  const handleDrop = (event: DragEvent<HTMLInputElement>) => {
    event.preventDefault()
    const dropped = event.dataTransfer.getData('text/plain')
    if (dropped !== '') insert(event.currentTarget, dropped)
  }

  return (
    <>
      <input
        id={id}
        type="password"
        value={value}
        onChange={(event) => onValueChange(event.target.value)}
        onPaste={handlePaste}
        onDrop={handleDrop}
        autoComplete="off"
        autoCapitalize="none"
        autoCorrect="off"
        spellCheck={false}
        disabled={disabled}
        required={required}
        aria-details={view ? typedId : undefined}
      />
      <TypedSecret id={typedId} label={t(single ? 'auth.typedSecret.word' : 'auth.typedSecret.words')} view={view} />
    </>
  )
}
