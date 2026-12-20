// Money for the run plan screen (items.id=904). No React, no Tauri: covered by
// planCards.test.ts.
//
// The backend sends every amount as micro-USD in a decimal string (commands/run_plan.rs).
// Everything here works on those strings with BigInt, never a float, so an amount is
// never shown or sent as a cent less than the backend holds.

const MICROS_PER_CENT = 10_000n
const MICROS_PER_DOLLAR = 1_000_000n

/** A micro-USD decimal string as a BigInt, or null when it is not one (digits only). */
export function microsOf(text: string | null | undefined): bigint | null {
  if (typeof text !== 'string' || !/^\d{1,20}$/.test(text)) return null
  return BigInt(text)
}

/** Rounds up to a whole cent, so an estimate shown is never below the real one. */
export function roundUpToCent(micros: bigint): bigint {
  return ((micros + MICROS_PER_CENT - 1n) / MICROS_PER_CENT) * MICROS_PER_CENT
}

/** Rounds down to a whole cent, for a most-allowed amount. */
export function roundDownToCent(micros: bigint): bigint {
  return (micros / MICROS_PER_CENT) * MICROS_PER_CENT
}

/** "$1.25" from micro-USD, rounded UP to the cent. */
export function formatUsdUp(micros: bigint): string {
  return dollars(roundUpToCent(micros))
}

/** "$25.00" from micro-USD, rounded DOWN to the cent. */
export function formatUsdDown(micros: bigint): string {
  return dollars(roundDownToCent(micros))
}

function dollars(wholeCents: bigint): string {
  const whole = wholeCents / MICROS_PER_DOLLAR
  const cents = (wholeCents % MICROS_PER_DOLLAR) / MICROS_PER_CENT
  return `$${whole.toString()}.${cents.toString().padStart(2, '0')}`
}

/** A dollar amount the user typed ("3", "3.5", "$3.50") as micro-USD, or null. At most two
 *  decimals and at most 1,000,000 dollars; nothing else is read as a number. */
export function parseUsd(text: string): bigint | null {
  const m = /^\s*\$?\s*(\d{1,7})(?:\.(\d{1,2}))?\s*$/.exec(text)
  if (!m) return null
  const whole = BigInt(m[1])
  const cents = BigInt((m[2] ?? '').padEnd(2, '0'))
  return whole * MICROS_PER_DOLLAR + cents * MICROS_PER_CENT
}

/** The amount as a dollar string for an input box ("3.50"), rounded up to the cent. */
export function inputUsd(micros: bigint): string {
  return formatUsdUp(micros).slice(1)
}
