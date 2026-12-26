// items.id=1088: the avatar letter. The first whole character as a person sees
// it, so an emoji or an accented letter is not cut in half.
export function initialOf(name: string): string {
  const first = new Intl.Segmenter().segment(name.trim())[Symbol.iterator]().next()
  return first.done ? '' : first.value.segment.toUpperCase()
}
