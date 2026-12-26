// items.id=1088: whether a key press closes the document being read. While the
// copy review's dialog is open, Escape is the dialog's.

export function escapeClosesView(
  key: string,
  action: string | null,
  copyPhase: string,
  exportSaving = false,
): boolean {
  if (key !== 'Escape' || copyPhase === 'awaiting-consent') return false
  // The export panel: as Cancel, but not while the file is being written, so its
  // outcome is seen.
  return action === 'view' || (action === 'export' && !exportSaving)
}
