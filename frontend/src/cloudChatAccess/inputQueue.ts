// items.id=1026 (PANE-6): every forwarded input event is its own async IPC
// command, and two in flight can reach Rust in either order (a Char before its
// key-down, a key before the click that focused the field). Panes and popups
// share this one queue: each call waits for the one before it.

export function createInputQueue() {
  let tail: Promise<unknown> = Promise.resolve()
  return (call: () => Promise<unknown>): void => {
    // A failed call must not stop the ones behind it.
    tail = tail.then(call).catch(() => {})
  }
}

export const sendInput = createInputQueue()
