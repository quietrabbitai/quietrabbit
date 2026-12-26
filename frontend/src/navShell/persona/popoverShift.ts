// items.id=1098: how far to move the Persona popover so that it stays inside
// the window. Pure, so it is tested with node (popoverShift.test.ts).

const EDGE = 8

/** `box` is where the popover stands unmoved. Positive moves it right. */
export function popoverShift(box: { left: number; right: number }, windowWidth: number): number {
  const fromRight = Math.min(0, windowWidth - EDGE - box.right)
  return box.left + fromRight < EDGE ? EDGE - box.left : fromRight
}
