// No raw database, migration or file-system text reaches a screen
// (items.id=1083). Every command's error passes through `cleanError` in the
// generated typedError (src-tauri/src/ipc.rs), so a screen never has to. Pure:
// covered by plainError.test.ts.

export type HiddenKind = 'damaged' | 'internal'

// SQLite's own words for a file that is damaged or does not open under its
// key, and the migration runner's sentence for a failed integrity check.
const DAMAGED =
  /file is not a database|database disk image is malformed|\(code: (?:11|26|267|779)\)|found a problem with its database/i

const INTERNAL = new RegExp(
  [
    'error returned from database',
    '\\(code: \\d+\\)',
    '\\(os error \\d+\\)',
    'database (?:is locked|table is locked|or disk is full|error|cannot be opened|could not be opened)',
    'database: ',
    'unable to open database',
    'readonly database',
    'disk i/o error',
    '\\bi/o error\\b',
    'no such (?:table|column)',
    'constraint failed',
    'no rows returned',
    'occurred while decoding',
    'pool timed out',
    'closed pool',
    'error with configuration',
    'migration (?:error|failed|lock)',
    'sqlx|sqlcipher|sqlite',
    '\\bpragma\\b',
    '\\.db\\b',
    '(?:/home/|/users/|/var/|/tmp/|[a-z]:\\\\)',
  ].join('|'),
  'i',
)

/** What kind of internal text `text` is, with SQLite's result code if it names
 *  one; null for a code or a sentence written for people. */
export function rawError(text: string): { kind: HiddenKind; code: number | null } | null {
  const kind = DAMAGED.test(text) ? 'damaged' : INTERNAL.test(text) ? 'internal' : null
  if (kind === null) return null
  const code = /\(code: (\d+)\)/.exec(text)
  return { kind, code: code ? Number(code[1]) : null }
}

// Fields of an error that hold what the user named, or a token the next call
// sends back: never read as a message, whatever they look like.
const KEPT = new Set(['persona_name', 'personaName', 'name', 'token'])

/** `error` with every raw text in it replaced by `say(kind)`. `note` is told
 *  the kind and the code, never the text. */
export function cleanError(
  error: unknown,
  say: (kind: HiddenKind) => string,
  note: (kind: HiddenKind, code: number | null) => void,
): unknown {
  if (typeof error === 'string') {
    const raw = rawError(error)
    if (raw === null) return error
    note(raw.kind, raw.code)
    return say(raw.kind)
  }
  if (Array.isArray(error)) return error.map((item) => cleanError(item, say, note))
  if (error !== null && typeof error === 'object') {
    return Object.fromEntries(
      Object.entries(error).map(([key, value]) => [
        key,
        KEPT.has(key) ? value : cleanError(value, say, note),
      ]),
    )
  }
  return error
}
