// items.id=1026 (PANE-6): every forwarded input event is its own async IPC
// command, and two in flight can reach Rust in either order (a Char before its
// key-down, a key before the click that focused the field). Panes and popups
// share this one queue: each call waits for the one before it.
//
// items.id=696 (task 227 (d)): a key, a text or a click that could not be
// forwarded (the backend refused it, or the call itself failed) is not silent:
// the queue tells its listener, and the Cloud Chat pane shows one plain line.
// Nothing of what was typed is kept, shown or logged. A pointer move or a wheel
// that fails loses nothing the person typed and stays silent.

/** `typed`: a key, a text or a click. `pointer`: a move or a wheel. */
export type InputKind = 'typed' | 'pointer'

/** The bindings answer a refused command with an error result; they do not throw. */
function refused(result: unknown): boolean {
  return (
    typeof result === 'object' &&
    result !== null &&
    (result as { status?: unknown }).status === 'error'
  )
}

export function createInputQueue(onLost: () => void = () => {}) {
  let tail: Promise<unknown> = Promise.resolve()
  const lost = (kind: InputKind) => {
    if (kind !== 'typed') return
    try {
      onLost()
    } catch {
      // The notice must never stop the queue.
    }
  }
  return (call: () => Promise<unknown>, kind: InputKind = 'pointer'): void => {
    // A failed call must not stop the ones behind it.
    tail = tail
      .then(call)
      .then(
        (result) => {
          if (refused(result)) lost(kind)
        },
        () => lost(kind),
      )
      .catch(() => {})
  }
}

const listeners = new Set<() => void>()

/** Be told when a key, a text or a click could not be forwarded. Returns the
 *  unsubscribe, for an effect's cleanup. */
export function onInputLost(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

export const sendInput = createInputQueue(() => listeners.forEach((listener) => listener()))
