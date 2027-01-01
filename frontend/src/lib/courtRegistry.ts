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

/** Cascade codes (registry), as held by dropdown state. */
export interface CascadeCodes {
  family: string
  court: string
  bench: string
  caseType: string
}

export const emptyCascade: CascadeCodes = { family: '', court: '', bench: '', caseType: '' }

/** Picking a level clears every level below it — a bench/case
 *  type from the previous court is never carried over. */
export function cascadeNext(
  sel: CascadeCodes, level: keyof CascadeCodes, code: string,
): CascadeCodes {
  if (level === 'family') return { family: code, court: '', bench: '', caseType: '' }
  if (level === 'court') return { ...sel, court: code, bench: '', caseType: '' }
  if (level === 'bench') return { ...sel, bench: code, caseType: '' }
  return { ...sel, caseType: code }
}

/** Selected names → matter fields (New Case auto-fill). The
 *  matter stores display names, not registry codes, so existing
 *  case lists/filters keep working unchanged. */
export function matterFieldsFromSelection(names: CourtSelection): {
  court: string; bench: string; case_type: string
} {
  return {
    court: names.court ?? '',
    bench: names.bench ?? '',
    case_type: names.caseType ?? '',
  }
}
