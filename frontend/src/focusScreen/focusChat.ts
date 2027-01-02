// items.id=902: which Focus a chat belongs to, which Focuses a person can start,
// and what holds the chat's messages back until "What are you writing?" is answered.
// Pure, so a node test covers it (focusChat.test.ts).
import type { ChatInfo, FocusInfo, FocusLaunchConfig, LaunchQuestionView, LaunchState } from '../bindings.ts'
import { PLAIN_CHAT_FOCUS_ID } from '../chat/plainChat.ts'

/** The Focuses that have a screen. Any other is never offered, whatever the
 *  Persona has. */
export const FOCUSES_WITH_A_SCREEN: readonly string[] = ['writing-assistant']

/** chats.focus_id: null is the plain chat. */
export function focusOfChat(chat: Pick<ChatInfo, 'focus_id'> | null): string {
  return chat?.focus_id ?? PLAIN_CHAT_FOCUS_ID
}

/** The Focuses of a Persona that "New chat" offers, in the order above. */
export function startable(personas: readonly Pick<FocusInfo, 'focus_id'>[]): string[] {
  return FOCUSES_WITH_A_SCREEN.filter((id) => personas.some((f) => f.focus_id === id))
}

/** What set-up asks: the first choice question. How much care goes in is not asked
 *  (D3): the shipped default applies. */
export function setUpQuestion(config: Pick<FocusLaunchConfig, 'questions'>): LaunchQuestionView | null {
  return config.questions.find((q) => q.asked && q.kind === 'choice') ?? null
}

/** The stored answer to `question`, or null when there is none a run could use. */
export function storedAnswer(question: LaunchQuestionView, state: LaunchState): string | null {
  const answer = state.questions.find((q) => q.question_id === question.id)
  return answer === undefined || answer.stale ? null : answer.answer
}

/** What the header names beside the Focus: the option chosen. Null while nothing is
 *  chosen, and for a type this list does not hold. */
export function chosenLabel(question: LaunchQuestionView | null, state: LaunchState): string | null {
  if (question === null) return null
  const answer = storedAnswer(question, state)
  return question.options.find((o) => o.id === answer)?.label ?? null
}

/** Whether set-up still has to ask. Nothing can be saved in a one-time chat, so it
 *  goes on with the defaults. */
export function mustAsk(question: LaunchQuestionView | null, state: LaunchState): boolean {
  return question !== null && !state.one_time_chat && storedAnswer(question, state) === null
}

export type FocusChatPhase = 'plain' | 'loading' | 'failed' | 'ask' | 'ready'

export interface FocusChatView {
  card: 'none' | 'question' | 'error'
  /** No message may go out: it would run under a default nobody chose. The chat
   *  itself stays on screen, with whatever it has to say. */
  blocked: boolean
  /** "Change": only while the chat is `fresh`, and never where nothing is saved. */
  change: boolean
}

/** `fresh`: the chat is read, has no message and none is on its way. `changing`:
 *  "Change" was pressed in it. */
export function focusChatView(
  phase: FocusChatPhase,
  { fresh, changing, oneTime }: { fresh: boolean; changing: boolean; oneTime: boolean },
): FocusChatView {
  const asking = phase === 'ask' || (phase === 'ready' && changing && fresh)
  return {
    card: phase === 'failed' ? 'error' : asking ? 'question' : 'none',
    blocked: asking || phase === 'loading' || phase === 'failed',
    change: phase === 'ready' && fresh && !asking && !oneTime,
  }
}
