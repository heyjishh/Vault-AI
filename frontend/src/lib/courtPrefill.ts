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

/** Case-number input normalisation, mirrored server-side
 *  (court_cases::parse_case_number_input): trim, collapse
 *  whitespace, spaces around - / . ignored, "No." dropped,
 *  leading zeros stripped, an identical duplicated number
 *  segment collapsed. "C.A. No.-001926-001926 - 2010",
 *  "CA 1926/2010" and "C.A. No. 1926 of 2010" all parse to
 *  { number: '1926', year: 2010, caseType: 'CA' }.
 *  A differing range (1926-1927/2010) is not one case: empty. */
export function parseCaseNumberInput(raw: string):
  { number: string; year?: number; caseType?: string } {
  const tokens = (raw.toUpperCase().match(/[A-Z]+\d*|\d+[A-Z]*/g) ?? [])
    .flatMap((t) => {
      const m = t.match(/^([A-Z]+)(\d.*)$/)
      return m ? [m[1], m[2]] : [t]
    })
    .filter((t) => t !== 'NO' && t !== 'NUMBER' && t !== 'OF')
  const nums = tokens.filter((t) => /^\d/.test(t))
  const type = tokens.filter((t) => /^[A-Z]/.test(t)).join('')
  let year: number | undefined
  if (nums.length > 1 && /^\d{4}$/.test(nums[nums.length - 1])) {
    const y = Number(nums[nums.length - 1])
    if (y >= 1900 && y <= 2100) { year = y; nums.pop() }
  }
  const norm = [...new Set(nums.map((n) => n.replace(/^0+(?=\d)/, '')))]
  if (norm.length !== 1) return { number: '', year: undefined, caseType: undefined }
  return { number: norm[0], year, caseType: type || undefined }
}

/** Auto-lookup fires on a valid CNR, or cascade court+case type
 *  plus number/year. Anything less stays manual entry. */
export function lookupReady(
  cascade: { family: string; court: string; bench: string; caseType: string },
  caseNumber: string, cnr: string,
): boolean {
  if (/^[A-Za-z]{4}\d{12}$/.test(cnr.replace(/[\s-]/g, ''))) return true
  const { number, year, caseType } = parseCaseNumberInput(caseNumber)
  return !!(cascade.court && (cascade.caseType || caseType) && number && year)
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
