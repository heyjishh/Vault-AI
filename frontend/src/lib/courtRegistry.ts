/** Court registry cascade helpers (Phase A). The registry itself
 *  lives server-side; this is only dropdown filtering + summary. */

export interface RegistryOption {
  code: string
  label: string
}

/** Case-insensitive substring match on label or code; blank
 *  query returns everything (order preserved). */
export function filterOptions<T extends RegistryOption>(options: T[], q: string): T[] {
  const needle = q.trim().toLowerCase()
  if (!needle) return options
  return options.filter(
    (o) => o.label.toLowerCase().includes(needle) || o.code.toLowerCase().includes(needle),
  )
}

export interface CourtSelection {
  family?: string
  court?: string
  bench?: string
  caseType?: string
}

/** "High Court → Bombay High Court → …" for the steps chosen. */
export function selectionSummary(sel: CourtSelection): string {
  return [sel.family, sel.court, sel.bench, sel.caseType].filter(Boolean).join(' → ')
}
