/** Research workspace (G3) pure helpers: identifier detection,
 *  facet selection -> search params, exact-first ordering,
 *  provenance/freshness labels, two-lane timeline, preserved
 *  state. No fetching here — the component owns that. */
import type { CourtCaseHearing, CourtCaseOrder } from '../api/types'
import { parseCaseNumberInput } from './courtPrefill.ts'

export const FACET_KEYS = [
  'court_type', 'court', 'bench', 'case_type', 'status', 'year',
  'judge', 'advocate', 'document_type', 'summary_available',
  // G5 inferred facets (stored with confidence + provenance).
  'practice_area', 'precedent',
] as const
export type FacetKey = (typeof FACET_KEYS)[number]
export type FacetSelection = Partial<Record<FacetKey, string>>

const FACET_LABELS: Record<FacetKey, string> = {
  court_type: 'Court type',
  court: 'Court',
  bench: 'Bench',
  case_type: 'Case type',
  status: 'Status',
  year: 'Year',
  judge: 'Judge',
  advocate: 'Advocate',
  document_type: 'Document type',
  summary_available: 'Summary',
  practice_area: 'Practice area (inferred)',
  precedent: 'Precedent value (inferred)',
}
export const facetLabel = (key: FacetKey): string => FACET_LABELS[key]

/** G5: practice area / precedent are inferred facets now; the
 *  server names one unavailable only when no case carries it.
 *  Honest note for that case, never invented counts. */
export function unavailableFacetNote(key: string): string {
  return key === 'practice_area'
    ? 'Unavailable — practice area not inferred for any case yet.'
    : 'Unavailable — precedent value not inferred for any case yet.'
}

export interface InferredFacet {
  value: string
  confidence: number
  provenance: string
  evidence: string[]
}

/** "Practice area: tax (inferred, 82% confidence)" or null. */
export function inferredFacetLabel(
  label: string, facet: InferredFacet | null | undefined,
): string | null {
  if (!facet) return null
  return `${label}: ${facet.value.replace(/_/g, ' ')} (inferred, ${Math.round(facet.confidence * 100)}% confidence)`
}

/** Citation line for an order used by an analysis. */
export function citationLabel(c: {
  doc_id: string | null; order_date: string | null; title: string | null
}): string {
  const parts = [
    c.order_date,
    c.doc_id ? `doc ${c.doc_id}` : null,
    c.title,
  ].filter(Boolean)
  return parts.length ? parts.join(' · ') : 'Undated order'
}

export interface CoverageTotals {
  cases: number; orders: number; documents: number
  documents_unavailable: number; summary_available: number
  analysis_available: number; needs_manual: number; stale: number
  not_synced: number; open_data_sourced: number; cause_list_sourced: number
  last_synced_at: string | null; latest_order_date: string | null
}

/** Coverage dashboard headline lines (honest labels). */
export function coverageHeadline(c: CoverageTotals): string[] {
  return [
    `${c.cases} cases · ${c.orders} orders · ${c.documents} documents with text · ${c.documents_unavailable} orders without text`,
    `Summary available: ${c.summary_available} · whole-case analysis: ${c.analysis_available}`,
    `Needs manual check: ${c.needs_manual} · stale: ${c.stale} · not synced: ${c.not_synced}`,
    `Open-data sourced: ${c.open_data_sourced} · cause-list sourced: ${c.cause_list_sourced}`,
    `Last synced: ${c.last_synced_at ? c.last_synced_at.slice(0, 10) : 'never'} · latest order: ${c.latest_order_date ?? 'none on record'}`,
  ]
}

export type IdentifierKind = 'cnr' | 'diary' | 'case_number' | 'text'

/** Classify the search box text so the UI can say what it will
 *  match exactly. The server does the actual exact-first rank. */
export function parseIdentifierQuery(raw: string): { kind: IdentifierKind; value: string } {
  const q = raw.trim()
  const alnum = q.replace(/[^a-z0-9]/gi, '').toUpperCase()
  if (/^[A-Z]{4}\d{12}$/.test(alnum)) return { kind: 'cnr', value: alnum }
  const diary = q.match(/^(?:diary|filing)(?:\s*no\.?)?\s+(.+)$/i)
  if (diary) return { kind: 'diary', value: diary[1].trim() }
  const parsed = parseCaseNumberInput(q)
  if (parsed.number && parsed.year &&
      (parsed.caseType || /[\/-]|\bof\b/i.test(q))) {
    return {
      kind: 'case_number',
      value: `${parsed.caseType ? `${parsed.caseType} ` : ''}${parsed.number}/${parsed.year}`,
    }
  }
  return { kind: 'text', value: q }
}

/** Single-select per dimension: picking another value replaces,
 *  picking the same value clears. */
export function toggleFacet(sel: FacetSelection, key: FacetKey, value: string): FacetSelection {
  const next = { ...sel }
  if (next[key] === value) delete next[key]
  else next[key] = value
  return next
}

export function researchSearchParams(
  q: string,
  facets: FacetSelection,
  limit = 50,
): Record<string, string | number | boolean> {
  const params: Record<string, string | number | boolean> = { limit }
  if (q.trim()) params.q = q.trim()
  for (const key of FACET_KEYS) {
    const v = facets[key]
    if (!v) continue
    if (key === 'year') params.year = Number(v)
    else if (key === 'summary_available') params.summary_available = v === 'available'
    else params[key] = v
  }
  return params
}

/** Stable partition: exact identifier hits first, server order
 *  kept inside each group (defensive; server already ranks). */
export function sortExactFirst<T extends { exact: boolean }>(rows: T[]): T[] {
  return [...rows.filter((r) => r.exact), ...rows.filter((r) => !r.exact)]
}

export function provenanceLabel(source: string): string {
  if (source === 'corpus') return 'Corpus records'
  if (source.startsWith('aws-open-data')) return 'Open data (AWS / Dattam Labs)'
  if (source.startsWith('cause-list')) return 'Cause list'
  if (source === 'official-manual') return 'Official portal (manual import)'
  if (source === 'public-orders') return 'Official public orders'
  if (source === 'user-lookup') return 'User lookup'
  return source
}

export function freshnessLabel(c: {
  freshness: string
  last_synced_at: string | null
  last_order_date: string | null
}): string {
  if (c.freshness === 'not_synced' || !c.last_synced_at) {
    return c.last_order_date
      ? `Not synced · last order ${c.last_order_date}`
      : 'Not synced'
  }
  const when = c.last_synced_at.slice(0, 10)
  return c.freshness === 'fresh' ? `Fresh · synced ${when}` : `Stale · synced ${when}`
}

export const matchReasonLabel = (reason: string): string => ({
  exact_cnr: 'Exact CNR match',
  exact_diary: 'Exact diary / filing match',
  exact_case_number: 'Exact case number match',
  exact_alias: 'Exact identifier match',
  title: 'Title match',
  party: 'Party match',
  judge: 'Judge match',
  advocate: 'Advocate match',
  identifier_text: 'Identifier match',
  filter: 'Filter match',
}[reason] ?? reason)

/** Two lanes, newest first, undated last — hearings never merge
 *  into orders. */
export function timelineLanes(hearings: CourtCaseHearing[], orders: CourtCaseOrder[]) {
  const byDateDesc = (a: string | null, b: string | null) =>
    a === b ? 0 : a === null ? 1 : b === null ? -1 : b.localeCompare(a)
  return {
    hearings: [...hearings].sort((a, b) =>
      byDateDesc(a.hearing_date ?? a.business_date, b.hearing_date ?? b.business_date)),
    orders: [...orders].sort((a, b) => byDateDesc(a.order_date, b.order_date)),
  }
}

export interface ResearchState {
  q: string
  facets: FacetSelection
  selectedKey: string | null
}

export const emptyResearchState: ResearchState = { q: '', facets: {}, selectedKey: null }

export function serializeResearchState(state: ResearchState): string {
  return JSON.stringify(state)
}

/** Restore preserved state; anything malformed falls back empty. */
export function parseResearchState(raw: string | null): ResearchState {
  try {
    const v = JSON.parse(raw ?? '') as Partial<ResearchState>
    const facets: FacetSelection = {}
    if (v.facets && typeof v.facets === 'object') {
      for (const key of FACET_KEYS) {
        const val = (v.facets as Record<string, unknown>)[key]
        if (typeof val === 'string' && val) facets[key] = val
      }
    }
    return {
      q: typeof v.q === 'string' ? v.q : '',
      facets,
      selectedKey: typeof v.selectedKey === 'string' ? v.selectedKey : null,
    }
  } catch {
    return { ...emptyResearchState }
  }
}

/** Arrow-key movement through results, clamped (no wrap). */
export function nextSelectionIndex(current: number, delta: number, length: number): number {
  if (length <= 0) return -1
  if (current < 0) return 0
  return Math.min(length - 1, Math.max(0, current + delta))
}
