// items.id=1088: whether a key press closes the document being read. While the
// copy review's dialog is open, Escape is the dialog's.

export function escapeClosesView(key: string, action: string | null, copyPhase: string): boolean {
  return key === 'Escape' && action === 'view' && copyPhase !== 'awaiting-consent'
}
