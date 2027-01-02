// items.id=1087: saved text leaves a screen only through the copy review. Every
// .tsx file under src/ stands in ONE list below; a file in none fails, so a new
// screen cannot be added without saying what its text may do.
//
//   node --experimental-strip-types src/copyReview/savedTextScan.test.ts
//
// (also wired as part of `npm test`.) The hook's own behaviour is checked in
// chat/transcriptDragOut.test.ts. LIMIT: a file listed as showing no saved text
// that later starts to show some is not noticed.
import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'

const src = new URL('../', import.meta.url)
const read = (path: string) =>
  readFileSync(new URL(path, src), 'utf8').replace(/\r\n/g, '\n')

// --- screens that guard their own element ---
interface Guarded {
  element: RegExp // the opening tag
  ref: string
  drag: string
  run: string
}
const GUARDED: Record<string, Guarded> = {
  'chat/ChatPane.tsx': {
    element: /<ul className="chat-pane__message-list"[^>]*>/,
    ref: 'messageListRef',
    drag: 'blockTranscriptDrag',
    run: "runCopyReview(text, 'native')",
  },
  'library/LibraryPane.tsx': {
    element: /<pre\s+className="library-pane__content"[^>]*>/,
    ref: 'contentRef',
    drag: 'blockContentDrag',
    run: "runCopyReview(text, 'native')",
  },
  'navShell/MyFactsView.tsx': {
    element: /<div className="my-facts" ref=[^>]*>/,
    ref: 'contentRef',
    drag: 'blockDrag',
    run: "copyReview.run(text, 'native')",
  },
  // NAMED EXCEPTION inside it (Jason, 2026-12-27): the Edit and Rename boxes are
  // not reviewed. The user opened the box to edit that detail.
  'chat/DeviceLibrary.tsx': {
    element: /<section\s+className="device-library"[^>]*>/,
    ref: 'contentRef',
    drag: 'blockDrag',
    run: "copyReview.run(text, 'native')",
  },
}

// --- parts drawn only inside a guarded element: file -> the guarded screen ---
const INSIDE: Record<string, string> = {
  'chat/DraftCheck.tsx': 'chat/ChatPane.tsx',
  'navShell/FactSharing.tsx': 'navShell/MyFactsView.tsx',
  'navShell/HeldNotice.tsx': 'navShell/MyFactsView.tsx',
  'navShell/StopUsingDialog.tsx': 'navShell/MyFactsView.tsx',
}

// --- saved text that cannot be selected: file -> [stylesheet, classes] ---
const UNSELECTABLE: Record<string, [string, string[]]> = {
  // items.id=1105: the line under a draft, never part of the message's text.
  'chat/DraftNote.tsx': ['chat/DraftNote.css', ['draft-note']],
  // A Library document's name is the first words of the request.
  'library/DocumentRow.tsx': ['library/DocumentRow.css', ['document-row__name']],
  'navShell/HistoryScreen.tsx': ['chat/ChatHistoryList.css', ['chat-history-list__item-title']],
  'navShell/ActiveBoardPane.tsx': ['navShell/ActiveBoardPane.css', ['active-board-pane__card-title']],
  'navShell/ChatSearch.tsx': ['navShell/ChatSearch.css', ['chat-search__hit', 'chat-search__chat']],
}
// The collapsed chat bar's snippet, drawn by the guarded ChatPane outside its list.
const UNSELECTABLE_ALSO: [string, string][] = [['chat/ChatPane.css', 'chat-pane__collapsed-snippet']]

// --- saved text left selectable on purpose ---
const EXCEPTIONS: Record<string, string> = {
  'cloudChatAccess/PrivacyGuardianModal.tsx':
    'the originals in the review window: the user is looking at that text on purpose (Jason)',
  'webSearch/SearchCard.tsx': 'the web search text, to be checked before it is sent (Jason)',
  'navShell/SharedLogView.tsx': 'What Quiet Rabbit shared: labels and the search text (Jason)',
  'stepReview/StepReviewHost.tsx': 'a review window',
  'navShell/CloudChatAccessPane.tsx': "hosts the provider's own page; Quiet Rabbit's text in it is fixed",
  'navShell/persona/PersonaIdentity.tsx': "a Persona's name, a label the user picks between",
}

// --- files that show no saved text of the user's ---
const NO_SAVED_TEXT = [
  'App.tsx',
  'ErrorBoundary.tsx',
  'main.tsx',
  'auth/AccountSecurityScreen.tsx',
  'auth/ChangePasswordForm.tsx',
  'auth/CreateAccountForm.tsx',
  'auth/DamagedData.tsx', // Persona names
  'auth/InterruptedChangeScreen.tsx',
  'auth/LoginForm.tsx',
  'auth/NewPasswordHint.tsx',
  'auth/NewRecoveryPhraseFlow.tsx', // secrets: RecoveryPhraseDisplay.css
  'auth/PasswordField.tsx',
  'auth/PhraseGate.tsx',
  'auth/RecoveryPhraseDisplay.tsx', // unselectable by its own stylesheet
  'auth/RecoveryWordsField.tsx',
  'auth/RestoreAccessForm.tsx',
  'auth/RotationErrorText.tsx',
  'auth/RotationProgress.tsx',
  'auth/SavedProviderKeys.tsx', // provider names
  'auth/SessionLockText.tsx',
  'auth/TypedSecret.tsx', // unselectable by its own stylesheet
  'auth/WriteFailedNotice.tsx',
  'auth/WritersPrompt.tsx',
  'chat/ChatHistoryList.tsx', // the toggle button only
  'chat/CollectionConsentConfirm.tsx',
  'chat/CollectionConsentManage.tsx',
  'chat/CollectionConsentSection.tsx',
  'chat/CrossPersonaConfirmModal.tsx', // field names, never values
  'chat/DeleteEverythingControl.tsx',
  'chat/FinalFailureNotice.tsx',
  'chat/WritingModelOffer.tsx',
  'cloudChatAccess/CloudChatSelector.tsx',
  'cloudChatAccess/PaneHitLayer.tsx',
  'cloudChatAccess/PaneTextTarget.tsx',
  'cloudChatAccess/PopupHitLayer.tsx',
  'copyReview/CopyReviewModal.tsx',
  'copyReview/CopyReviewNotice.tsx',
  'focusScreen/FocusSetUp.tsx', // a shipped question and its options
  'focusScreen/NewChatMenu.tsx',
  'focusTools/FocusToolsSlot.tsx',
  'library/BroughtIntoView.tsx',
  'library/ExportPanel.tsx',
  'middleZone/MiddleZone.tsx',
  'modelDownload/ModelDownload.tsx',
  'navShell/ChatSearchDownload.tsx',
  'navShell/ClearConsentHistoryDialog.tsx',
  'navShell/CloudChatCollapsedStrip.tsx',
  'navShell/DamagedPersonaFiles.tsx',
  'navShell/FocusSettingsControls.tsx',
  'navShell/FocusSettingsPane.tsx',
  'navShell/NavShell.tsx',
  'navShell/persona/FirstPersonaCard.tsx',
  'navShell/persona/PersonaBox.tsx',
  'navShell/persona/PersonaPillRow.tsx',
  'navShell/PersonaHub.tsx',
  'navShell/PhraseReminder.tsx',
  'navShell/WorkspaceShell.tsx',
  'navShell/YourFocuses.tsx', // Focus names
  'runPlan/PlanApprovedChip.tsx',
  'runPlan/RunStopNotice.tsx',
  'runPlan/StrategyChooser.tsx',
]

const escape = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')

function unselectable(css: string, cls: string): boolean {
  // The class's own rule (alone or first in its selector list).
  const rule = css.match(new RegExp(`(?:^|\\n)\\.${escape(cls)} \\{([^}]*)\\}`))
  return (
    rule !== null &&
    /(?:^|\n)\s*user-select: none;/.test(rule[1]) &&
    /-webkit-user-select: none;/.test(rule[1])
  )
}

/** Everything wrong with the files and their text. */
function problems(files: string[], text: (path: string) => string): string[] {
  const out: string[] = []
  const listed = [
    ...Object.keys(GUARDED),
    ...Object.keys(INSIDE),
    ...Object.keys(UNSELECTABLE),
    ...Object.keys(EXCEPTIONS),
    ...NO_SAVED_TEXT,
  ]
  for (const file of files) {
    const n = listed.filter((l) => l === file).length
    if (n !== 1) out.push(`${file}: in ${n} lists (guard it, or list it with its reason)`)
  }
  for (const file of listed) {
    if (!files.includes(file)) out.push(`${file}: listed but gone`)
  }
  for (const [file, g] of Object.entries(GUARDED)) {
    const code = text(file)
    const tag = code.match(g.element)?.[0] ?? ''
    if (!tag.includes(`ref={${g.ref}}`)) out.push(`${file}: the element has no ref`)
    if (!tag.includes(`onDragStart={${g.drag}}`)) out.push(`${file}: a drag is not refused`)
    const wired = new RegExp(`const ${g.drag} = useCopyGestures\\(\\s*\\(\\) => ${g.ref}\\.current,`)
    if (!wired.test(code)) out.push(`${file}: the guards are not wired`)
    if (!code.includes('useCopyReview(')) out.push(`${file}: no copy review`)
    if (!code.includes(g.run)) out.push(`${file}: a native copy is not reviewed`)
    // A selection can reach past the guarded element: no copy goes around the review.
    if (code.includes('clipboard.writeText')) out.push(`${file}: writes the clipboard itself`)
    if (!code.includes('<CopyReviewModal')) out.push(`${file}: no review window`)
  }
  for (const [file, screen] of Object.entries(INSIDE)) {
    const tag = `<${file.slice(file.lastIndexOf('/') + 1, -'.tsx'.length)}`
    if (!(screen in GUARDED) || !text(screen).includes(tag)) {
      out.push(`${file}: not drawn by the guarded ${screen}`)
    }
  }
  const styles = [
    ...Object.values(UNSELECTABLE).flatMap(([css, cls]) => cls.map((c) => [css, c])),
    ...UNSELECTABLE_ALSO,
  ]
  for (const [css, cls] of styles) {
    if (!unselectable(text(css), cls)) out.push(`${css}: .${cls} can be selected`)
  }
  return out
}

const files = readdirSync(src, { recursive: true, encoding: 'utf8' })
  .map((f) => f.replace(/\\/g, '/'))
  .filter((f) => f.endsWith('.tsx'))
  .sort()
assert.deepEqual(problems(files, read), [])

// --- the scan fails when it should ---
const changed = (path: string, from: string, to: string) => (p: string) => {
  const code = read(p)
  if (p !== path) return code
  assert.ok(code.includes(from), `${path} holds ${from}`)
  return code.replace(from, to)
}
assert.equal(problems([...files, 'navShell/NewScreen.tsx'], read).length, 1, 'a new screen fails')
for (const [path, from] of [
  ['navShell/MyFactsView.tsx', 'useCopyGestures(\n'],
  ['chat/DeviceLibrary.tsx', 'onDragStart={blockDrag}'],
  ['library/DocumentRow.css', '  -webkit-user-select: none;\n  user-select: none;\n'],
]) {
  assert.ok(problems(files, changed(path, from, '')).length > 0, `${path} without ${from}`)
}

for (const path of Object.keys(GUARDED)) {
  const direct = changed(path, 'useCopyReview(', 'navigator.clipboard.writeText(text); useCopyReview(')
  assert.equal(problems(files, direct).length, 1, `${path} writing the clipboard`)
}

console.log('savedTextScan.test.ts: all assertions passed')
