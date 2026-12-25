// items.id=1079 (Jason's ruling, 2026-12-24): a reply of Quiet Rabbit Chat that
// reached its length limit can be gone on with by one button. It sends an
// ordinary message, seen in the chat like any other.
//
// NOT under a stopped reply, though the ruling asked for it there if it works:
// measured on the bundled sidecar (conductor/continue_reply_measure.rs),
// llama3.1:8b went on from the right place in 11 of 16 stopped replies, under
// the mark of 8 in 10. It tended to jump to the next item and leave the
// unfinished one. Cut replies passed (16 of 19, both models).

// '../bindings.ts' with the extension: see frictionGateDetail.ts on TS2835.
import type { MessageInfo } from '../bindings.ts'

/** The message the button sends. Chosen by a probe on llama3.1:8b in the app's
 *  layout (2026-12-24): "Continue" went on from the right place in 9 of 10 cut
 *  replies; "Give me the rest" and a full sentence skipped or repeated more. It
 *  is what the model reads, not a label, so it is not translated. */
export const CONTINUE_MESSAGE = 'Continue'

/** The id of the message the button stands under, or null for no button: the
 *  chat's newest message, when it is a local reply with text that reached its
 *  length limit. None while a reply is being written or a send is in flight.
 *  A chat with an outside provider has no button (a press can cost money),
 *  and neither has a broken ('cut') reply: it was not tested. */
export function continuableReplyId(
  messages: readonly MessageInfo[],
  busy: boolean,
): string | null {
  const m = messages[messages.length - 1]
  if (busy || !m) return null
  if (m.sender !== 'assistant' || m.is_error || m.content === '') return null
  if (m.provider_id !== null) return null
  return m.reply_status === 'truncated' ? m.id : null
}
