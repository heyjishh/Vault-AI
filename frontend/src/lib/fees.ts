/** Fee money + access rules (Phase 3). Money is exact integer
 *  paise end to end: formatting/parsing is string math, never
 *  float rupees, so ₹ amounts cannot drift by a paise. The API
 *  fee gate is the authority — hasFeeAccess only decides what
 *  the UI offers (owner, or editor with an explicit grant). */
import type { SpaceMember } from '../api/types'

/** Server money cap (cases::MAX_MONEY_PAISE): one amount may not
 *  exceed 10^13 paise. Parsing refuses above it; formatting never
 *  throws, so a legacy/aggregate value cannot crash the tab. */
export const MAX_MONEY_PAISE = 10_000_000_000_000

export const hasFeeAccess = (
  member?: Pick<SpaceMember, 'role' | 'fee_access'> | null,
): boolean =>
  member?.role === 'owner' || (member?.role === 'editor' && member.fee_access === true)

/** Indian digit grouping: last 3, then pairs (1,23,456). */
function groupIndian(intPart: string): string {
  if (intPart.length <= 3) return intPart
  const tail = intPart.slice(-3)
  const head = intPart.slice(0, -3).replace(/\B(?=(\d{2})+(?!\d))/g, ',')
  return `${head},${tail}`
}

/** 12345678 paise -> "₹1,23,456.78"; negatives "-₹…". BigInt
 *  string math: any integer renders, even beyond JS safe integers
 *  (aggregates/legacy rows), instead of throwing on render. */
export function formatPaise(paise: number): string {
  if (!Number.isInteger(paise)) throw new RangeError(`not exact paise: ${paise}`)
  const sign = paise < 0 ? '-' : ''
  const digits = String(BigInt(Math.abs(paise))).padStart(3, '0')
  return `${sign}₹${groupIndian(digits.slice(0, -2))}.${digits.slice(-2)}`
}

/** "1,23,456.78" / "₹ 100.5" -> paise; null when not an exact
 *  non-negative amount with at most 2dp (never rounded). */
export function parseRupeesToPaise(input: string): number | null {
  const m = /^₹?\s*(\d[\d,]*)(?:\.(\d{1,2}))?$/.exec(input.trim())
  if (!m) return null
  const paise = BigInt(m[1].replace(/,/g, '')) * 100n
    + BigInt((m[2] ?? '').padEnd(2, '0') || '0')
  return paise <= BigInt(MAX_MONEY_PAISE) ? Number(paise) : null
}

/** Tax percent as typed ("18.5") -> basis points (1850); null
 *  when not exact to the bp (at most 2dp of percent). */
export function parsePercentToBps(input: string): number | null {
  const m = /^(\d+)(?:\.(\d{1,2}))?$/.exec(input.trim())
  if (!m) return null
  const bps = Number(m[1]) * 100 + Number((m[2] ?? '').padEnd(2, '0'))
  // Server accepts 0..10000 bps (0-100% tax).
  return Number.isSafeInteger(bps) && bps <= 10_000 ? bps : null
}

/** 1850 -> "18.5%", 1800 -> "18%". */
export function formatBps(bps: number): string {
  const whole = Math.trunc(bps / 100)
  const frac = String(Math.abs(bps % 100)).padStart(2, '0').replace(/0+$/, '')
  return frac ? `${whole}.${frac}%` : `${whole}%`
}
