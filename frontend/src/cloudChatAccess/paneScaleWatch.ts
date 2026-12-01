// items.id=1006: reports a devicePixelRatio change. Its own module, free of DOM
// types, so the plain-node test can import it.

/** The two `window` members the watcher below needs. */
export interface ScaleSource {
  readonly devicePixelRatio: number
  matchMedia(query: string): {
    addEventListener(type: 'change', listener: () => void): void
    removeEventListener(type: 'change', listener: () => void): void
  }
}

/** items.id=1006: calls `onChange` each time `devicePixelRatio` changes. A
 *  resolution media query only says "no longer this value", so a new one is
 *  armed for the new value after every change. Returns the cleanup. */
export function watchDevicePixelRatio(source: ScaleSource, onChange: () => void): () => void {
  let release = () => {}
  const arm = () => {
    const query = source.matchMedia(`(resolution: ${source.devicePixelRatio}dppx)`)
    const listener = () => {
      release()
      arm()
      onChange()
    }
    query.addEventListener('change', listener)
    release = () => query.removeEventListener('change', listener)
  }
  arm()
  return () => release()
}
