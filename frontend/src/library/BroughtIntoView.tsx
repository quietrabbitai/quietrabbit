// items.id=1098: a panel opened under its row is scrolled into sight, when it
// opens and whenever its size changes (the export check draws its form late).

import { useCallback, type ReactNode } from 'react'

export function BroughtIntoView({ children }: { children: ReactNode }) {
  const watch = useCallback((element: HTMLDivElement | null) => {
    if (!element) return
    // Reports once on observing, then on every change of size.
    const observer = new ResizeObserver(() => {
      if (element.offsetHeight > 0) element.scrollIntoView({ block: 'nearest' })
    })
    observer.observe(element)
    return () => observer.disconnect()
  }, [])
  return (
    <div ref={watch} className="library-pane__under-row">
      {children}
    </div>
  )
}
