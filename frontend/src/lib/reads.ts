// One cancel-token pattern for reads (handoff 4 task 16; code review FE-1 to
// FE-5, IPC-3, G5-3, G5-4, G5-6). No React; covered by reads.test.ts.
//
// Every read whose answer lands in state takes a token when it starts and
// checks it first when the answer arrives:
//
//   const read = reads.begin()
//   commands.listX(...).then((result) => {
//     if (read.stale) return
//     ...
//   })
//
// A token goes stale when a newer read of the same thing starts, when the
// thing it was for changes (another Persona, chat or filter), or when the
// component that asked is gone. A stale answer is dropped, so an older reply
// can never overwrite a newer one.

/** True once the answer of this read must be dropped. */
export interface ReadToken {
  readonly stale: boolean
}

function token(isCurrent: () => boolean): ReadToken {
  return {
    get stale() {
      return !isCurrent()
    },
  }
}

/** Reads where only the newest answer counts. */
export interface LatestReads {
  /** Starts a read; every earlier token goes stale. */
  begin(): ReadToken
  /** Makes every token so far stale (an effect's cleanup, an unmount). */
  cancel(): void
}

export function latestReads(): LatestReads {
  let generation = 0
  return {
    begin() {
      const mine = ++generation
      return token(() => mine === generation)
    },
    cancel() {
      generation++
    },
  }
}

/** Several reads at once, one per key, all for one scope (a Persona and a
 *  filter, say). Opening a second key does not drop the first; a new scope
 *  drops all of them. */
export interface ScopedReads {
  /** A token for `key` the first time it is asked for in `scope`, or null if
   *  it was already asked for there. A new scope forgets every earlier key
   *  and makes every earlier token stale. */
  claim(scope: string, key: string): ReadToken | null
  /** Forgets every key and makes every token stale, so each key is read
   *  again (after the data was cleared, or on unmount). */
  reset(): void
}

export function scopedReads(): ScopedReads {
  let generation = 0
  let currentScope: string | null = null
  let claimed = new Set<string>()
  const reset = () => {
    generation++
    claimed = new Set()
  }
  return {
    claim(scope, key) {
      if (scope !== currentScope) {
        reset()
        currentScope = scope
      }
      if (claimed.has(key)) return null
      claimed.add(key)
      const mine = generation
      return token(() => mine === generation)
    },
    reset,
  }
}

/** At most one send at a time (FE-3: a double Enter sent the same turn twice). */
export interface SendGuard {
  /** False while a send is already running; otherwise marks one as running. */
  tryBegin(): boolean
  /** The send is over (call it in `finally`). */
  end(): void
  readonly busy: boolean
}

export function sendGuard(): SendGuard {
  let busy = false
  return {
    tryBegin() {
      if (busy) return false
      busy = true
      return true
    },
    end() {
      busy = false
    },
    get busy() {
      return busy
    },
  }
}
