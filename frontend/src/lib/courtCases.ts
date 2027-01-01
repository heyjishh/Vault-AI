/** Court case lookup helpers (Phase B): search params from the
 *  dropdown selection + number/year, and display formatting. */

export interface CourtCaseSearchInput {
  court?: string
  bench?: string
  caseType?: string
  number?: string
  year?: string
  cnr?: string
  q?: string
}

/** Only set fields are sent; year must be a 4-digit year. */
export function courtCaseSearchParams(input: CourtCaseSearchInput): Record<string, string | number> {
  const params: Record<string, string | number> = {}
  if (input.court) params.court = input.court
  if (input.bench) params.bench = input.bench
  if (input.caseType) params.case_type = input.caseType
  const number = input.number?.trim().replace(/^0+(?=\d)/, '')
  if (number) params.number = number
  const year = input.year?.trim()
  if (year && /^\d{4}$/.test(year)) params.year = Number(year)
  const cnr = input.cnr?.replace(/[\s-]/g, '').toUpperCase()
  if (cnr && cnr.length === 16) params.cnr = cnr
  const q = input.q?.trim()
  if (q) params.q = q
  return params
}

/** Lookup request body from the cascade selection (Phase C). */
export function courtLookupBody(input: CourtCaseSearchInput): Record<string, string | number> {
  return courtCaseSearchParams(input)
}

/** Banner text for a sync_state; needs_manual points at the
 *  official portal + manual import, never a captcha workaround. */
export function syncStateBanner(syncState: string, reason?: string): string {
  if (syncState === 'fresh') return 'Up to date.'
  if (syncState === 'needs_manual') {
    return reason
      ? `Needs a manual check: ${reason}. Open the official portal, then import what it shows below.`
      : 'Needs a manual check on the official portal, then import what it shows below.'
  }
  return 'May be stale — refresh or check the official portal.'
}

/** Alert line for a change event (Phase D dashboard list). */
export function courtAlertLabel(a: {
  field: string; old_value: string | null; new_value: string | null; matter_title: string
}): string {
  const what = {
    status: 'Status', next_date: 'Next hearing', new_order: 'New order', disposal: 'Disposed',
  }[a.field] ?? a.field
  const change = a.old_value && a.new_value
    ? `${a.old_value} → ${a.new_value}`
    : (a.new_value ?? '')
  return `${a.matter_title}: ${what}${change ? ` — ${change}` : ''}`
}

/** Provenance label for a summary (Phase E): AI model named, or
 *  the extractive no-AI fallback said plainly. */
export function summaryMethodLabel(a: {
  method: string; model: string | null; generated_at: string | null; cached: boolean
}): string {
  const when = a.generated_at ? ` · generated ${a.generated_at.slice(0, 10)}` : ''
  const cache = a.cached ? ' · cached' : ''
  if (a.method === 'none') return 'Insufficient data — no order text on record yet'
  if (a.method === 'llm') return `AI summary (${a.model ?? 'configured model'})${when}${cache}`
  return `Extractive summary — no AI model used${when}${cache}`
}

/** Alias identifier lines for the detail panel (Phase F):
 *  "Acknowledgement number: 1234-5678", scheme label when known. */
export function aliasLines(
  aliases: Record<string, string>,
  schemes: { code: string; label: string }[],
): string[] {
  return Object.entries(aliases).map(([code, value]) =>
    `${schemes.find((s) => s.code === code)?.label ?? code}: ${value}`)
}

/** Linked-case relation line: "Appeal of NCLT:…:CP:1:2024". */
export function relationLabel(r: { relation: string; case_key: string }): string {
  const what = { appeal_of: 'Appeal of', ia_of: 'IA / application in' }[r.relation] ?? r.relation
  return `${what} ${r.case_key}`
}

/** Label for the official deep-link: a template-filled portal
 *  search has unverified parameters (say so); a portal home is
 *  just the portal. */
export function deepLinkLabel(kind: string | null | undefined): string {
  return kind === 'portal_search_unverified'
    ? 'Official portal search (parameters unverified — confirm on the portal)'
    : 'Official portal'
}

/** "CP 123/2024" style label; falls back to the canonical key. */
export function caseLabel(c: {
  canonical_key: string
  case_type: string | null
  case_number: string | null
  case_year: number | null
  cnr: string | null
}): string {
  if (c.case_type && c.case_number) {
    return c.case_year ? `${c.case_type} ${c.case_number}/${c.case_year}` : `${c.case_type} ${c.case_number}`
  }
  return c.cnr ?? c.canonical_key
}

/** Order badge: only final orders are public/corpus; interim,
 *  daily and unknown stay private to the linked workspace. */
export function orderTypeLabel(orderType: string | null | undefined): string {
  return orderType === 'final' ? 'Final' : 'Interim (private)'
}

/** Final-not-found notice; null when a final order is on record. */
export function finalOrderNotice(
  finalOrderFound: boolean | undefined,
  privateOrdersVisible: boolean | undefined,
): string | null {
  if (finalOrderFound) return null
  return privateOrdersVisible
    ? 'Final order not found — interim shown only to you'
    : 'Final order not found'
}
