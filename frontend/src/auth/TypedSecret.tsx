// What shows under a box that takes a secret (items.id=1076): the box itself
// stays a password box, so the input method is told it is sensitive, and the
// words or the password are written out here. The text is tied to its box with
// `aria-details`, which a screen reader does not read out by itself; no live
// region and no description. It is not selectable. The group names are
// placeholder wording, Chat-BRAND's.

import './TypedSecret.css'
import type { TypedView } from './typedSecretRules.ts'

export function TypedSecret({ id, label, view }: { id: string; label: string; view: TypedView }) {
  if (view === null) return null
  return (
    <fieldset id={id} className="typed-secret" aria-label={label}>
      {view.kind === 'text' ? (
        <span className="typed-secret__text">{view.text}</span>
      ) : (
        <ol className="typed-secret__words">
          {view.words.map((word, index) => (
            // A phrase can repeat a word, so the position is the key.
            <li key={index} className="typed-secret__word">
              <span className="typed-secret__index">{index + 1}</span>
              <span>{word}</span>
            </li>
          ))}
        </ol>
      )}
    </fieldset>
  )
}
