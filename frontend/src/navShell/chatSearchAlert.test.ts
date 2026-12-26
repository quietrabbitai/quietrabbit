import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { searchAlert } from './chatSearchAlert.ts'

// While the chats file is damaged, a failed search has nothing of its own to
// add: the banner and the line under the box say it.
assert.equal(searchAlert('chat_search_failed', true), 'none')
assert.equal(searchAlert('chat_search_failed', false), 'failed')
// Any other error stays, damaged file or not.
for (const other of ['persona_not_found', 'not logged in', 'Something went wrong.']) {
  assert.equal(searchAlert(other, true), 'shared', other)
  assert.equal(searchAlert(other, false), 'shared', other)
}

const here = path.dirname(fileURLToPath(import.meta.url))
const read = (name: string) => fs.readFileSync(path.join(here, name), 'utf8')
// The search is told by the kind of the chat list's own error, the same test
// that puts "Nothing can be shown here" under the box, so a search that says
// nothing never looks like one that found nothing.
const history = read('HistoryScreen.tsx')
assert.match(history, /fileDamaged=\{isDamagedFileText\(error\)\}/)
assert.match(history, /\{isDamagedFileText\(error\) && \(\s*<p[^>]*>\{t\('screenErrors\.hiddenWhileDamaged'\)\}/)
assert.match(read('ChatSearch.tsx'), /searchAlert\(error, fileDamaged\)/)
console.log('chatSearchAlert.test.ts: all assertions passed')
