/** G4/G4b helpers: prefill merge (never overwrite typed text),
 *  New Case auto-lookup readiness, fallback/receipt labels.
 *  Structural types mirror the server prefill/fallback/receipt. */

export interface CourtFieldSource {
  field: string
  label: string
  value: string | null
  source: string | null
  missing: boolean
}

export interface CourtPrefill {
  canonical_key: string
  title: string | null
  family: string | null
  court_code: string
  court_label: string | null
  bench_code: string | null
  bench_label: string | null
  case_type: string | null
  case_number: string | null
  cnr: string | null
  status: string | null
  filing_date: string | null
  next_hearing_date: string | null
  last_order_date: string | null
  petitioners: string[]
  respondents: string[]
  advocates: string[]
  judges: string[]
  orders_count: number
  provenance_label: string
  stub: boolean
  field_sources: CourtFieldSource[]
}

export interface CourtFallbackStep {
  step: number
  key: string
  label: string
  status: string // found | missing | not_applicable | action
  detail: string
  links: { label: string; url: string; kind: string }[]
  near_matches: {
    canonical_key: string; title: string | null
    court_code: string; label: string
  }[]
  action: string | null
}

export interface CourtAddReceipt {
  status: string // created | updated | duplicate
  matter_id: string
  space_id: string
  title: string
  canonical_key: string
  sync_watch: boolean
  stub: boolean
  duplicate: {
    matter_id: string; title: string; space_id: string; match_reason: string
  } | null
  imported: string[]
  skipped: string[]
  needs_confirm: string[]
  prefill: CourtPrefill
}

export interface PrefillFormFields {
  title: string
  case_number: string
  cnr: string
  stage: string
  filing_date: string
}

/** Fill only empty form fields from a lookup prefill; typed text
 *  always wins (manual entry is never clobbered). */
export function mergePrefill(
  current: PrefillFormFields, prefill: CourtPrefill,
): { fields: PrefillFormFields; applied: string[]; skipped: string[] } {
  const fields = { ...current }
  const applied: string[] = []
  const skipped: string[] = []
  const rows: [keyof PrefillFormFields, string, string | null][] = [
    ['title', 'Case title', prefill.title],
    ['case_number', 'Case number', prefill.case_number],
    ['cnr', 'CNR', prefill.cnr],
    ['stage', 'Stage', prefill.status],
    ['filing_date', 'Filing date', prefill.filing_date],
  ]
  for (const [key, label, value] of rows) {
    if (!value) continue
    if (fields[key].trim()) skipped.push(label)
    else { fields[key] = value; applied.push(label) }
  }
  return { fields, applied, skipped }
}

/** "CP 123/2024" / "123/2024" / "123" → number + optional year
 *  for the auto-lookup (cascade supplies court/bench/type). */
export function parseCaseNumberInput(raw: string): { number: string; year?: number } {
  const m = raw.trim().match(/(\d+)\s*(?:\/\s*(\d{4}))?\s*$/)
  if (!m) return { number: '', year: undefined }
  return { number: m[1].replace(/^0+(?=\d)/, ''), year: m[2] ? Number(m[2]) : undefined }
}

/** Auto-lookup fires on a valid CNR, or cascade court+case type
 *  plus number/year. Anything less stays manual entry. */
export function lookupReady(
  cascade: { family: string; court: string; bench: string; caseType: string },
  caseNumber: string, cnr: string,
): boolean {
  if (/^[A-Za-z]{4}\d{12}$/.test(cnr.replace(/[\s-]/g, ''))) return true
  const { number, year } = parseCaseNumberInput(caseNumber)
  return !!(cascade.court && cascade.caseType && number && year)
}

export function fallbackStatusLabel(status: string): string {
  return {
    found: 'Found', missing: 'Not found',
    not_applicable: 'Not applicable', action: 'Your move',
  }[status] ?? status
}

/** Import receipt as plain lines: imported / skipped /
 *  needs-confirm, stub + sync-watch said out loud. */
export function receiptLines(r: {
  status: string; stub: boolean; sync_watch: boolean
  imported: string[]; skipped: string[]; needs_confirm: string[]
}): string[] {
  const head = r.status === 'duplicate'
    ? 'Already in this Space — nothing created.'
    : r.stub
      ? 'Created as a tracked stub — sync watch will fill it in as records appear.'
      : r.status === 'created' ? 'Workspace created.' : 'Workspace updated.'
  const lines = [head]
  if (r.imported.length) lines.push(`Imported: ${r.imported.join('; ')}`)
  if (r.skipped.length) lines.push(`Skipped: ${r.skipped.join('; ')}`)
  if (r.needs_confirm.length) {
    lines.push(`Needs your confirm: ${r.needs_confirm.join('; ')}`)
  }
  if (r.sync_watch) lines.push('Sync watch on — alerts on status/next-date/new orders.')
  return lines
}
