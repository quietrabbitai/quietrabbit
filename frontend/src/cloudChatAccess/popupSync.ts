// items.id=1026 (PANE-10): popup rects live in the pane view's state, and the
// panes outlive the view (Board "full" unmounts it). A new mount lists the
// popups the host has and merges them in.

/** `changed` names the providers whose popup an event, or closing the pane,
 *  has settled since the list was asked for: the list is older than that. */
export function mergeListedPopups<R>(
  current: Record<string, R>,
  listed: ReadonlyArray<{ provider_id: string; rect: R }>,
  changed: ReadonlySet<string>,
): Record<string, R> {
  const next = { ...current }
  for (const { provider_id, rect } of listed) {
    if (!changed.has(provider_id)) next[provider_id] = rect
  }
  return next
}
