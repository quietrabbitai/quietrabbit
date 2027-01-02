// Handoff 4 task 16: the read and send races of code review FE-1 to FE-5,
// IPC-3, G5-3, G5-4 and G5-6, checked as source text. The repo has no DOM or
// component test runner, so these pin the shape of each fix; reads.test.ts
// checks the helpers' behaviour. Plain node:assert, like the other tests:
//
//   node --experimental-strip-types src/lib/frontendRaces.test.ts
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const SRC = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const read = (file: string) => fs.readFileSync(path.join(SRC, file), 'utf8')

/** The body of the first `.then(` handler after `call`, from its opening
 *  brace: the text up to the handler's first statement and that statement. */
function firstStatementsAfter(source: string, call: string, from = 0): string[] {
  const out: string[] = []
  let at = source.indexOf(call, from)
  while (at !== -1) {
    const then = source.indexOf('.then(', at)
    const brace = source.indexOf('{', then)
    const rest = source.slice(brace + 1).trimStart()
    out.push(rest.slice(0, rest.indexOf('\n')))
    at = source.indexOf(call, at + call.length)
  }
  return out
}

function everyAnswerChecksItsToken(file: string, call: string, within?: [string, string]) {
  let source = read(file)
  if (within) source = source.slice(source.indexOf(within[0]), source.indexOf(within[1]))
  const firsts = firstStatementsAfter(source, call)
  assert.ok(firsts.length > 0, `${file}: no ${call}`)
  for (const first of firsts) {
    assert.match(first, /^if \(\w+\.stale\) return/, `${file}: ${call} answer not checked: ${first}`)
  }
}

const failures: string[] = []
function check(name: string, body: () => void) {
  try {
    body()
  } catch (error) {
    failures.push(`${name}: ${(error as Error).message.split('\n')[0]}`)
  }
}

// FE-1: group loads survive opening another group; `items` is not a
// dependency of the load effect, and each answer checks its token.
check('FE-1', () => {
  const src = read('navShell/SharedLogView.tsx')
  const at = src.indexOf('getSharedLogGroupItems')
  const deps = src.slice(at, src.indexOf('])', at) + 2)
  assert.doesNotMatch(deps, /\bitems\b/, 'FE-1: the group load effect still depends on items')
  everyAnswerChecksItsToken('navShell/SharedLogView.tsx', 'commands\n        .getSharedLogGroupItems(')
})

// FE-2 and FE-4: list and read answers check their token.
check('FE-2', () =>
  // The transcript reads of the chat-switch effect. The run-polling effect's
  // own reads further down already check that effect's cancel flag.
  everyAnswerChecksItsToken('chat/ChatPane.tsx', 'chatApi.listMessages(personaId, contextKey).then(', [
    '// Re-fetch on mount / contextKey change',
    'mountRecheckTimeoutIds.forEach',
  ]),
)
check('FE-4 lists', () => {
  everyAnswerChecksItsToken('library/LibraryPane.tsx', 'commands.listOutputs(')
  everyAnswerChecksItsToken('library/LibraryPane.tsx', 'commands.getOutput(')
  everyAnswerChecksItsToken('navShell/HistoryScreen.tsx', 'commands.listChats(')
})

// FE-4: the Documents and Chat history views start fresh for each Persona.
check('FE-4 keys', () => {
  const src = read('navShell/HistoryScreen.tsx')
  assert.match(src, /<LibraryPane\s+key=\{libraryFilter\}/, 'FE-4: LibraryPane is not keyed by Persona')
  assert.match(src, /<ChatHistoryAction\s+key=\{libraryFilter\}/, 'FE-4: ChatHistoryAction is not keyed by Persona')
})

// FE-3, IPC-3, FE-4 and G5-6 in ChatPane's send.
check('FE-3, IPC-3, FE-4, G5-6', () => {
  const src = read('chat/ChatPane.tsx')
  const send = src.slice(src.indexOf('const handleSend = useCallback('), src.indexOf('// The transcript row that should render liveContent'))
  assert.match(send, /if \(!sendGuard\.tryBegin\(\)\) return/, 'FE-3: no in-flight guard on send')
  assert.match(send, /sendGuard\.end\(\)/, 'FE-3: the send guard is never released')
  assert.match(src, /disabled=\{draft\.trim\(\)\.length === 0 \|\| sending\}/, 'FE-3: Send stays enabled while sending')
  // items.id=823 IPC-7 (task 200 F3): a turn already saved is not held back for later.
  assert.match(send, /if \(chat\.stale\) \{\s*if \(result\.status !== 'ok'( && !savedAnyway\(result\.error\))?\) keep\(true\)\s*return\s*\}/, 'FE-4: a send answer is painted onto another chat')
  assert.match(send, /\bkeep\(false\)\s*\}\s*\}\)/, 'IPC-3: a refused send loses the draft')
  const contextEffect = src.slice(src.indexOf('// Re-fetch on mount / contextKey change'), src.indexOf('commands.listMessages(userId, personaId, contextKey)'))
  assert.match(contextEffect, /crossPersonaResolverRef\.current\?\.\(null\)/, 'G5-6: a Persona or chat switch leaves the cross-Persona prompt up')
})

// FE-5: a late open result does not override a later choice.
check('FE-5', () => {
  const src = read('navShell/useDominancePair.ts')
  const open = src.slice(src.indexOf('commands.openCloudChatPanes([providerId]).then('))
  assert.match(open, /const laterChoiceMade = choice\.stale/, 'FE-5: the open result ignores later choices')
  assert.match(open, /afterOpen\(prev, providerId, laterChoiceMade\)/, 'FE-5: the open result ignores later choices')
  assert.match(src, /const choice = choices\.begin\(\)/, 'FE-5: activate takes no choice token')
})

// G5-3: back from the writers prompt, the confirm step shows, and errors
// show on both steps.
check('G5-3', () => {
  const flow = read('auth/NewRecoveryPhraseFlow.tsx')
  assert.match(flow, /mnemonic=\{pending\.mnemonic\}/, 'G5-3: the flow passes an empty phrase instead of null')
  const display = read('auth/RecoveryPhraseDisplay.tsx')
  assert.match(display, /useState<string\[\] \| null>\(\(\) => wordsToShow\(mnemonic\)\)/, 'G5-3: an empty phrase renders an empty word list')
  assert.equal((display.match(/\{error\}/g) ?? []).length, 2, 'G5-3: the error shows on one step only')
})

// G5-4: two account-security flows do not share one busy flag.
check('G5-4', () => {
  const src = read('auth/AccountSecurityScreen.tsx')
  assert.match(src, /const busy = passwordBusy \|\| phraseBusy/, 'G5-4: one busy flag shared by two flows')
})

assert.deepEqual(failures, [], `\n${failures.join('\n')}`)
console.log('frontendRaces.test.ts: ok')
