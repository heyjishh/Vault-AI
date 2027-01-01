import { useEffect, useMemo, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { ExternalLink, FileText, Search, X } from 'lucide-react'
import { courtCasesApi, openOriginalDocument, ragApi } from '../api/client'
import type { CourtCaseAnalysis, CourtCaseDetail, CourtCaseOrder, CourtCaseSummary, CourtCoverage, CourtWholeCaseAnalysis } from '../api/types'
import { caseLabel, deepLinkLabel, finalOrderNotice, orderTypeLabel, summaryMethodLabel, syncStateBanner } from '../lib/courtCases'
import {
  FACET_KEYS, citationLabel, coverageHeadline, facetLabel, freshnessLabel,
  inferredFacetLabel, matchReasonLabel, nextSelectionIndex, parseIdentifierQuery,
  parseResearchState, researchSearchParams, serializeResearchState, sortExactFirst,
  timelineLanes, toggleFacet, unavailableFacetNote,
  type FacetKey, type FacetSelection,
} from '../lib/courtResearch'
import { AddToWorkspace, FallbackPanel } from './AddToWorkspace'
import { EmptyState, Spinner } from './ui'
import { labelCls } from './caseStyles'

const STORAGE_KEY = 'jurisvault.courtResearch'
const chipCls =
  'inline-flex items-center gap-1 rounded-full border border-stone-200 dark:border-white/10 px-2 py-0.5 text-[11.5px] text-stone-600 dark:text-stone-300'
const paneCls =
  'rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12]'

/** Research workspace (G3): facets | results | preview over
 *  court cases. Exact identifier (CNR / diary / case number)
 *  hits rank first; every card carries provenance + freshness;
 *  preview shows a two-lane hearings/orders timeline and an
 *  orders rail opening the document viewer. State (query,
 *  facets, selection) is preserved for the session. */
export default function CourtResearchWorkspace() {
  const [initial] = useState(() =>
    parseResearchState(sessionStorage.getItem(STORAGE_KEY)))
  const [input, setInput] = useState(initial.q)
  const [q, setQ] = useState(initial.q)
  const [facets, setFacets] = useState<FacetSelection>(initial.facets)
  const [selectedKey, setSelectedKey] = useState<string | null>(initial.selectedKey)
  const [openOrder, setOpenOrder] = useState<CourtCaseOrder | null>(null)
  const searchRef = useRef<HTMLInputElement>(null)
  const resultsRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    const t = setTimeout(() => setQ(input.trim()), 350)
    return () => clearTimeout(t)
  }, [input])
  useEffect(() => {
    sessionStorage.setItem(STORAGE_KEY,
      serializeResearchState({ q: input, facets, selectedKey }))
  }, [input, facets, selectedKey])
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const el = e.target as HTMLElement
      if (e.key === '/' && !/INPUT|TEXTAREA|SELECT/.test(el.tagName)) {
        e.preventDefault()
        searchRef.current?.focus()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  const params = useMemo(() => researchSearchParams(q, facets), [q, facets])
  const search = useQuery({
    queryKey: ['court-research', params],
    queryFn: () => courtCasesApi.search(params),
  })
  const results = useMemo(
    () => sortExactFirst(search.data?.results ?? []), [search.data])
  const selected: CourtCaseSummary | null =
    results.find((r) => r.canonical_key === selectedKey) ?? results[0] ?? null

  const detail = useQuery({
    queryKey: ['court-research-detail', selected?.canonical_key],
    queryFn: () => courtCasesApi.detail(selected!.canonical_key),
    enabled: !!selected,
  })
  const summary = useQuery({
    queryKey: ['court-research-summary', selected?.canonical_key],
    queryFn: () => courtCasesApi.getSummary(selected!.canonical_key),
    enabled: !!selected,
  })
  const analysis = useQuery({
    queryKey: ['court-research-analysis', selected?.canonical_key],
    queryFn: () => courtCasesApi.getAnalysis(selected!.canonical_key),
    enabled: !!selected,
  })
  const [coverageOpen, setCoverageOpen] = useState(false)
  const coverage = useQuery({
    queryKey: ['court-coverage'],
    queryFn: () => courtCasesApi.coverage(),
    enabled: coverageOpen, // counts scan every case; fetch on open
  })
  const [generating, setGenerating] = useState(false)
  const [summaryMsg, setSummaryMsg] = useState('')
  const [generatingAnalysis, setGeneratingAnalysis] = useState(false)
  const [analysisMsg, setAnalysisMsg] = useState('')
  const generateAnalysis = async () => {
    if (!selected) return
    setGeneratingAnalysis(true); setAnalysisMsg('')
    try {
      await courtCasesApi.generateAnalysis(selected.canonical_key, !!analysis.data)
      await analysis.refetch()
    } catch (e) { setAnalysisMsg((e as Error).message) } finally { setGeneratingAnalysis(false) }
  }
  const generateSummary = async () => {
    if (!selected) return
    setGenerating(true); setSummaryMsg('')
    try {
      await courtCasesApi.generateSummary(selected.canonical_key, !!summary.data)
      await summary.refetch()
    } catch (e) { setSummaryMsg((e as Error).message) } finally { setGenerating(false) }
  }

  const identifier = parseIdentifierQuery(input)
  const activeFacets = FACET_KEYS.filter((k) => facets[k])

  const onResultsKey = (e: React.KeyboardEvent) => {
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return
    e.preventDefault()
    const current = results.findIndex((r) => r.canonical_key === selected?.canonical_key)
    const next = nextSelectionIndex(current, e.key === 'ArrowDown' ? 1 : -1, results.length)
    if (next < 0) return
    setSelectedKey(results[next].canonical_key)
    setOpenOrder(null)
    resultsRef.current
      ?.querySelectorAll<HTMLElement>('[data-result]')[next]?.focus()
  }

  return (
    <section aria-label="Case research workspace" className="mt-4">
      <div className="flex items-center gap-2.5 rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3">
        <Search size={17} className="shrink-0 text-stone-400" />
        <input
          ref={searchRef}
          value={input}
          onChange={(e) => setInput(e.target.value)}
          placeholder="CNR, diary number, CP 123/2024, party, judge, advocate…  ( / to focus )"
          className="min-w-0 flex-1 bg-transparent text-[15px] outline-none placeholder:text-stone-400"
          aria-label="Search court cases"
        />
        {input && (
          <span className={chipCls}>
            {identifier.kind === 'text'
              ? 'Text search'
              : `Exact ${identifier.kind.replace('_', ' ')} first`}
          </span>
        )}
        {search.isFetching && <span className="text-[12px] text-stone-400">Searching…</span>}
      </div>
      {activeFacets.length > 0 && (
        <div className="mt-2 flex flex-wrap items-center gap-1.5">
          {activeFacets.map((k) => (
            <button key={k} type="button" className={chipCls}
              onClick={() => setFacets((f) => toggleFacet(f, k, f[k]!))}
              aria-label={`Clear ${facetLabel(k)} filter`}>
              {facetLabel(k)}: {facets[k]} <X size={11} />
            </button>
          ))}
          <button type="button" className="text-[12px] underline underline-offset-2 text-stone-500"
            onClick={() => setFacets({})}>
            Clear all
          </button>
        </div>
      )}

      <CoveragePanel
        coverage={coverage.data ?? null}
        loading={coverage.isFetching}
        onToggle={setCoverageOpen}
      />

      <div className="mt-4 grid gap-4 lg:grid-cols-[230px_minmax(0,1fr)_minmax(0,1.15fr)]">
        {/* Facets */}
        <aside className={`${paneCls} h-fit p-4`} aria-label="Filters">
          {FACET_KEYS.map((key) => (
            <FacetGroup
              key={key}
              facetKey={key}
              counts={search.data?.facets[key] ?? []}
              selected={facets[key]}
              onToggle={(v) => setFacets((f) => toggleFacet(f, key, v))}
            />
          ))}
          {(search.data?.unavailable_facets ?? []).map((key) => (
            <div key={key} className="mt-4">
              <h3 className={labelCls}>{facetLabel(key as FacetKey)}</h3>
              <p className="mt-1 text-[12px] text-stone-400">{unavailableFacetNote(key)}</p>
            </div>
          ))}
        </aside>

        {/* Results */}
        <div ref={resultsRef} onKeyDown={onResultsKey} aria-label="Results">
          {search.isLoading ? (
            <Spinner label="Searching court cases…" />
          ) : search.isError ? (
            <EmptyState title="Search failed" hint={(search.error as Error).message} />
          ) : results.length === 0 ? (
            <EmptyState
              title="No cases match"
              hint="Try an exact CNR, diary number or case number/year, or clear a filter."
            />
          ) : (
            <>
              <p className="mb-2 text-[13px] text-stone-400">
                {search.data!.total} case{search.data!.total === 1 ? '' : 's'}
                {search.data!.total > results.length ? ` · showing ${results.length}` : ''}
                {' · ↑↓ to move'}
              </p>
              <div className="space-y-2.5">
                {results.map((r) => (
                  <ResultCard
                    key={r.canonical_key}
                    r={r}
                    active={r.canonical_key === selected?.canonical_key}
                    onOpen={() => { setSelectedKey(r.canonical_key); setOpenOrder(null) }}
                  />
                ))}
              </div>
            </>
          )}
        </div>

        {/* Preview */}
        <div className={`${paneCls} h-fit p-4`} aria-label="Case preview">
          {!selected ? (
            <p className="text-[13.5px] text-stone-400">Select a case to preview it here.</p>
          ) : detail.isLoading ? (
            <Spinner label="Loading case…" />
          ) : detail.isError ? (
            <p className="text-[13.5px] text-stone-500">{(detail.error as Error).message}</p>
          ) : detail.data && (
            <Preview
              r={selected}
              detail={detail.data}
              summary={summary.data ?? null}
              generating={generating}
              summaryMsg={summaryMsg}
              onGenerateSummary={() => void generateSummary()}
              analysis={analysis.data ?? null}
              generatingAnalysis={generatingAnalysis}
              analysisMsg={analysisMsg}
              onGenerateAnalysis={() => void generateAnalysis()}
              openOrder={openOrder}
              onOpenOrder={setOpenOrder}
            />
          )}
        </div>
      </div>
    </section>
  )
}

function FacetGroup({ facetKey, counts, selected, onToggle }: {
  facetKey: FacetKey
  counts: { value: string; label: string; count: number }[]
  selected?: string
  onToggle: (value: string) => void
}) {
  if (counts.length === 0 && !selected) return null
  const shown = counts.slice(0, 30)
  return (
    <div className="mt-4 first:mt-0">
      <h3 className={labelCls}>{facetLabel(facetKey)}</h3>
      <ul className="mt-1 max-h-44 space-y-0.5 overflow-auto pr-1">
        {shown.map((c) => (
          <li key={c.value}>
            <button
              type="button"
              aria-pressed={selected === c.value}
              onClick={() => onToggle(c.value)}
              className={`flex w-full items-center justify-between gap-2 rounded px-1.5 py-1 text-left text-[13px] hover:bg-stone-50 dark:hover:bg-white/5 ${
                selected === c.value ? 'bg-emerald-50 font-medium dark:bg-emerald-950/40' : ''
              }`}
            >
              <span className="min-w-0 truncate">{c.label}</span>
              <span className="shrink-0 text-[11.5px] text-stone-400">{c.count}</span>
            </button>
          </li>
        ))}
      </ul>
      {counts.length > shown.length && (
        <p className="mt-0.5 px-1.5 text-[11.5px] text-stone-400">
          +{counts.length - shown.length} more — narrow the search to see them
        </p>
      )}
    </div>
  )
}

function ResultCard({ r, active, onOpen }: {
  r: CourtCaseSummary
  active: boolean
  onOpen: () => void
}) {
  const registered = r.registration_date ?? r.filing_date
  return (
    <button
      type="button"
      data-result
      onClick={onOpen}
      aria-current={active || undefined}
      className={`${paneCls} block w-full p-4 text-left transition-colors hover:border-stone-300 dark:hover:border-white/20 ${
        active ? 'border-emerald-400 dark:border-emerald-700' : ''
      }`}
    >
      <span className="flex flex-wrap items-center gap-2">
        <span className="font-display text-[16px] leading-snug">
          {r.title ?? caseLabel(r)}
        </span>
        {r.exact && (
          <span className="rounded-full bg-emerald-800 px-2 py-0.5 text-[11px] font-semibold text-white">
            {matchReasonLabel(r.match_reason)}
          </span>
        )}
      </span>
      <span className="mt-1 block text-[13px] text-stone-600 dark:text-stone-300">
        {[r.court_label ?? r.court_code, r.bench_label ?? r.bench_code,
          caseLabel(r), r.cnr ? `CNR ${r.cnr}` : null]
          .filter(Boolean).join(' · ')}
      </span>
      <span className="mt-1 block text-[12.5px] text-stone-500 dark:text-stone-400">
        {[
          r.status ? `Status: ${r.status}` : null,
          r.next_hearing_date ? `Next hearing ${r.next_hearing_date}` : null,
          r.latest_order?.order_date ? `Latest order ${r.latest_order.order_date}` : null,
          registered ? `Registered ${registered}` : null,
          `${r.orders_count} order${r.orders_count === 1 ? '' : 's'}`,
          r.judges.length ? r.judges.join(', ') : null,
        ].filter(Boolean).join(' · ')}
      </span>
      <span className="mt-2 flex flex-wrap gap-1.5">
        <span className={chipCls}>{r.provenance_label}</span>
        <span className={chipCls}>{freshnessLabel(r)}</span>
        {!r.exact && <span className={chipCls}>{matchReasonLabel(r.match_reason)}</span>}
        {r.summary_available && <span className={chipCls}>Summary available</span>}
        {r.final_order_found === false && <span className={chipCls}>Final order not found</span>}
        {inferredFacetLabel('Practice area', r.practice_area) && (
          <span className={chipCls}>{inferredFacetLabel('Practice area', r.practice_area)}</span>
        )}
        {inferredFacetLabel('Precedent', r.precedent_value) && (
          <span className={chipCls}>{inferredFacetLabel('Precedent', r.precedent_value)}</span>
        )}
      </span>
    </button>
  )
}

function Preview({ r, detail, summary, generating, summaryMsg, onGenerateSummary, analysis, generatingAnalysis, analysisMsg, onGenerateAnalysis, openOrder, onOpenOrder }: {
  r: CourtCaseSummary
  detail: CourtCaseDetail
  summary: CourtCaseAnalysis | null
  generating: boolean
  summaryMsg: string
  onGenerateSummary: () => void
  analysis: CourtWholeCaseAnalysis | null
  generatingAnalysis: boolean
  analysisMsg: string
  onGenerateAnalysis: () => void
  openOrder: CourtCaseOrder | null
  onOpenOrder: (o: CourtCaseOrder | null) => void
}) {
  const d = detail
  const c = d.case
  const lanes = timelineLanes(d.hearingHistory, d.orders)
  const parties: [string, string[]][] = [
    ['Petitioners', c.petitioners], ['Respondents', c.respondents],
    ['Judges', c.judges], ['Advocates', c.advocates],
  ]
  return (
    <div>
      <h2 className="font-display text-[19px] leading-snug">{c.title ?? caseLabel(c)}</h2>
      <p className="mt-1 text-[13px] text-stone-500 dark:text-stone-400">
        {[r.court_label ?? c.court_code, r.bench_label ?? c.bench_code, caseLabel(c),
          c.cnr ? `CNR ${c.cnr}` : null].filter(Boolean).join(' · ')}
      </p>
      <div className="mt-2 flex flex-wrap gap-1.5">
        <span className={chipCls}>{r.provenance_label}</span>
        <span className={chipCls}>{freshnessLabel(r)}</span>
        <span className={chipCls}>{matchReasonLabel(r.match_reason)}</span>
      </div>
      <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-1.5 text-[13px]">
        <div><dt className={labelCls}>Status</dt><dd>{c.status ?? '—'}</dd></div>
        <div><dt className={labelCls}>Next hearing</dt><dd>{c.next_hearing_date ?? '—'}</dd></div>
        <div><dt className={labelCls}>Last synced</dt>
          <dd>{d.last_synced_at ? d.last_synced_at.slice(0, 10) : 'Not synced'}</dd></div>
        <div><dt className={labelCls}>Registered</dt>
          <dd>{c.registration_date ?? c.filing_date ?? '—'}</dd></div>
      </dl>
      <p className="mt-2 rounded-lex bg-stone-50 px-3 py-2 text-[12.5px] dark:bg-white/5">
        {syncStateBanner(d.sync_state, d.sync_reason)}
      </p>
      {finalOrderNotice(d.final_order_found, d.private_orders_visible) && (
        <p className="mt-2 rounded-lex bg-amber-50 px-3 py-2 text-[12.5px] text-amber-900 dark:bg-amber-950/40 dark:text-amber-200">
          {finalOrderNotice(d.final_order_found, d.private_orders_visible)}
        </p>
      )}
      {parties.filter(([, names]) => names.length > 0).map(([label, names]) => (
        <p key={label} className="mt-2 text-[13px]">
          <span className="font-medium">{label}:</span> {names.join(', ')}
        </p>
      ))}

      <h3 className="mt-4 text-[13.5px] font-semibold">Summary</h3>
      {summary ? (
        <>
          {summary.headnote && <p className="mt-1 text-[13.5px] font-medium">{summary.headnote}</p>}
          <p className="mt-1 whitespace-pre-wrap text-[13.5px]">{summary.summary}</p>
          {summary.key_facts.length > 0 && (
            <ul className="mt-1.5 list-disc space-y-0.5 pl-5 text-[13px]">
              {summary.key_facts.map((f, i) => <li key={i}>{f}</li>)}
            </ul>
          )}
          <p className="mt-1 text-[12px] text-stone-400">
            {summaryMethodLabel(summary)}
            {summary.includes_interim ? ' · includes interim orders (private)' : ''}
          </p>
        </>
      ) : c.summary ? (
        <p className="mt-1 whitespace-pre-wrap text-[13.5px]">{c.summary}</p>
      ) : (
        <p className="mt-1 text-[13px] text-stone-400">No summary generated yet.</p>
      )}
      <div className="mt-2 flex items-center gap-2">
        <button type="button" onClick={onGenerateSummary} disabled={generating}
          className="rounded-lex border border-stone-300 px-3 py-1.5 text-[13px] font-medium disabled:opacity-50 dark:border-white/15">
          {generating ? 'Generating…' : summary?.status === 'ready' ? 'Regenerate summary' : 'Generate summary'}
        </button>
        {summaryMsg && <span className="text-[12.5px] text-stone-500">{summaryMsg}</span>}
      </div>

      <h3 className="mt-5 text-[13.5px] font-semibold">Whole-case analysis</h3>
      {inferredFacetLabel('Practice area', c.practice_area) && (
        <p className="mt-1 text-[12.5px] text-stone-500" title={c.practice_area?.evidence.join(', ')}>
          {inferredFacetLabel('Practice area', c.practice_area)}
          {c.practice_area ? ` — ${c.practice_area.provenance}` : ''}
        </p>
      )}
      {inferredFacetLabel('Precedent value', c.precedent_value) && (
        <p className="mt-0.5 text-[12.5px] text-stone-500" title={c.precedent_value?.evidence.join(', ')}>
          {inferredFacetLabel('Precedent value', c.precedent_value)}
          {c.precedent_value ? ` — ${c.precedent_value.provenance}` : ''}
        </p>
      )}
      {analysis ? (
        <div className="mt-1 space-y-2 text-[13.5px]">
          <p className="text-[12px] text-stone-400">
            {analysis.method === 'llm'
              ? `AI analysis${analysis.model ? ` (${analysis.model})` : ''}`
              : 'Extractive analysis (no AI model)'}
            {analysis.cached ? ' · cached' : ''}
            {analysis.incremental ? ` · updated incrementally (${analysis.new_orders} new order${analysis.new_orders === 1 ? '' : 's'})` : ''}
            {` · ${analysis.order_count} order${analysis.order_count === 1 ? '' : 's'} on record`}
            {analysis.includes_interim ? ' · includes interim orders (private)' : ''}
          </p>
          <div>
            <h4 className={labelCls}>Procedural history</h4>
            <p className="whitespace-pre-wrap">{analysis.procedural_history}</p>
          </div>
          {([
            ['Issues', analysis.issues],
            ['Arguments', analysis.arguments],
            ['Orders', analysis.orders],
            ['Next steps', analysis.next_steps],
          ] as [string, string[]][]).map(([label, rows]) => rows.length > 0 && (
            <div key={label}>
              <h4 className={labelCls}>{label}</h4>
              <ul className="list-disc space-y-0.5 pl-5">
                {rows.map((row, i) => <li key={i}>{row}</li>)}
              </ul>
            </div>
          ))}
          <div>
            <h4 className={labelCls}>Status</h4>
            <p>{analysis.status}</p>
          </div>
          <div>
            <h4 className={labelCls}>Orders used (cited)</h4>
            {analysis.citations.length === 0
              ? <p className="text-stone-400">No order text used — metadata only.</p>
              : (
                <ul className="list-disc space-y-0.5 pl-5 text-[13px]">
                  {analysis.citations.map((cit, i) => <li key={i}>{citationLabel(cit)}</li>)}
                </ul>
              )}
          </div>
          {analysis.documents_unavailable.length > 0 && (
            <div>
              <h4 className={labelCls}>Documents not included</h4>
              <ul className="list-disc space-y-0.5 pl-5 text-[13px] text-stone-500">
                {analysis.documents_unavailable.map((d, i) => (
                  <li key={i}>{citationLabel(d)}{d.reason ? ` — ${d.reason}` : ''}</li>
                ))}
              </ul>
            </div>
          )}
        </div>
      ) : (
        <p className="mt-1 text-[13px] text-stone-400">
          No whole-case analysis generated yet — it covers procedural history,
          issues, arguments, orders, status and next steps, citing the orders used.
        </p>
      )}
      <div className="mt-2 flex items-center gap-2">
        <button type="button" onClick={onGenerateAnalysis} disabled={generatingAnalysis}
          className="rounded-lex border border-stone-300 px-3 py-1.5 text-[13px] font-medium disabled:opacity-50 dark:border-white/15">
          {generatingAnalysis ? 'Analysing…' : analysis ? 'Regenerate analysis' : 'Generate whole-case analysis'}
        </button>
        {analysisMsg && <span className="text-[12.5px] text-stone-500">{analysisMsg}</span>}
      </div>

      <h3 className="mt-5 text-[13.5px] font-semibold">Timeline</h3>
      <div className="mt-2 grid grid-cols-2 gap-3">
        <div>
          <h4 className={labelCls}>Hearings</h4>
          {lanes.hearings.length === 0
            ? <p className="mt-1 text-[12.5px] text-stone-400">No hearings on record.</p>
            : (
              <ol className="mt-1 space-y-1.5 border-l border-stone-200 pl-3 dark:border-white/10">
                {lanes.hearings.map((h, i) => (
                  <li key={i} className="text-[12.5px]">
                    <span className="font-medium">{h.hearing_date ?? h.business_date ?? 'Undated'}</span>
                    {h.purpose ? ` — ${h.purpose}` : ''}
                    {h.judge ? <span className="block text-stone-400">{h.judge}</span> : null}
                  </li>
                ))}
              </ol>
            )}
        </div>
        <div>
          <h4 className={labelCls}>Orders</h4>
          {lanes.orders.length === 0
            ? <p className="mt-1 text-[12.5px] text-stone-400">No orders on record.</p>
            : (
              <ol className="mt-1 space-y-1.5 border-l border-stone-200 pl-3 dark:border-white/10">
                {lanes.orders.map((o, i) => (
                  <li key={`${o.content_hash}-${i}`} className="text-[12.5px]">
                    <span className="font-medium">{o.order_date ?? 'Undated'}</span>
                    {o.title ? ` — ${o.title}` : ''}
                    <span className={chipCls}>{orderTypeLabel(o.order_type)}</span>
                  </li>
                ))}
              </ol>
            )}
        </div>
      </div>

      <h3 className="mt-5 text-[13.5px] font-semibold">Orders</h3>
      {lanes.orders.length === 0 ? (
        <p className="mt-1 text-[13px] text-stone-400">{d.final_order_found === false ? 'Final order not found — no final orders on record.' : 'No orders on record.'}</p>
      ) : (
        <ul className="mt-1.5 space-y-1">
          {lanes.orders.map((o, i) => (
            <li key={`${o.content_hash}-${i}`}>
              <button
                type="button"
                aria-pressed={openOrder?.content_hash === o.content_hash}
                onClick={() => onOpenOrder(
                  openOrder?.content_hash === o.content_hash ? null : o)}
                className={`flex w-full items-center gap-2 rounded-lex px-2.5 py-2 text-left text-[13px] hover:bg-stone-50 dark:hover:bg-white/5 ${
                  openOrder?.content_hash === o.content_hash
                    ? 'bg-emerald-50 dark:bg-emerald-950/40' : ''
                }`}
              >
                <FileText size={14} className="shrink-0 text-stone-400" />
                <span className="min-w-0 flex-1 truncate">
                  {o.order_date ?? 'Undated'} — {o.title ?? 'Order'}
                </span>
                <span className={chipCls}>{orderTypeLabel(o.order_type)}</span>
                <span className="shrink-0 text-[11px] uppercase text-stone-400">
                  {o.document_type}
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
      {openOrder && <OrderViewer order={openOrder} onClose={() => onOpenOrder(null)} />}

      <div className="mt-4">
        <AddToWorkspace detail={d} />
      </div>
      <details className="mt-4" open={d.sync_state === 'needs_manual' || d.prefill.stub}>
        <summary className="cursor-pointer text-[13.5px] font-semibold">
          Fallback options
        </summary>
        <div className="mt-2">
          <FallbackPanel steps={d.fallback} />
        </div>
      </details>
      {d.official_deep_link && (
        <p className="mt-4 text-[13px] text-stone-500 dark:text-stone-400">
          {deepLinkLabel(d.official_deep_link_kind)}:{' '}
          <a href={d.official_deep_link} target="_blank" rel="noreferrer"
            className="inline-flex items-center gap-1 underline underline-offset-2">
            Open <ExternalLink size={12} />
          </a>
        </p>
      )}
    </div>
  )
}

/** Viewer pane for one order: official https link embedded with
 *  an open-in-tab fallback, corpus document text + original PDF,
 *  or an honest no-viewer note. */
function OrderViewer({ order, onClose }: { order: CourtCaseOrder; onClose: () => void }) {
  const doc = useQuery({
    queryKey: ['court-order-doc', order.doc_id],
    queryFn: () => ragApi.sourceDocument({ doc_id: order.doc_id! }),
    enabled: !order.source_url && !!order.doc_id,
  })
  const [originalMsg, setOriginalMsg] = useState('')
  const openOriginal = async () => {
    if (!order.doc_id) return
    const res = await openOriginalDocument(order.doc_id)
    if (res === 'not-retained') setOriginalMsg('Original file not retained for this document.')
    else if (res === 'error') setOriginalMsg('Could not open the original document.')
  }
  return (
    <div className="mt-3 rounded-lex border border-stone-200 p-3 dark:border-white/10"
      aria-label="Order viewer">
      <div className="flex items-center gap-2">
        <p className="min-w-0 flex-1 truncate text-[13px] font-medium">
          {order.order_date ?? 'Undated'} — {order.title ?? 'Order'}
        </p>
        <button type="button" onClick={onClose} aria-label="Close order viewer"
          className="rounded p-1 text-stone-400 hover:text-ink">
          <X size={14} />
        </button>
      </div>
      {order.source_url ? (
        <>
          <iframe
            title={order.title ?? 'Order document'}
            src={order.source_url}
            sandbox="allow-scripts allow-same-origin"
            referrerPolicy="no-referrer"
            className="mt-2 h-[420px] w-full rounded-lex border border-stone-200 dark:border-white/10"
          />
          <p className="mt-1.5 text-[12.5px] text-stone-500">
            If the portal blocks embedding,{' '}
            <a href={order.source_url} target="_blank" rel="noreferrer"
              className="underline underline-offset-2">open it in a new tab</a>.
          </p>
        </>
      ) : order.doc_id ? (
        <>
          {doc.isLoading
            ? <Spinner label="Loading document…" />
            : doc.isError
              ? <p className="mt-2 text-[13px] text-stone-500">{(doc.error as Error).message}</p>
              : (
                <pre className="mt-2 max-h-[420px] overflow-auto whitespace-pre-wrap rounded-lex bg-stone-50 p-3 font-sans text-[13px] leading-relaxed dark:bg-white/5">
                  {doc.data?.text}
                </pre>
              )}
          <div className="mt-2 flex items-center gap-2">
            <button type="button" onClick={() => void openOriginal()}
              className="rounded-lex border border-stone-300 px-3 py-1.5 text-[13px] font-medium dark:border-white/15">
              Open original {order.document_type.toUpperCase()}
            </button>
            {originalMsg && <span className="text-[12.5px] text-stone-500">{originalMsg}</span>}
          </div>
        </>
      ) : (
        <p className="mt-2 text-[13px] text-stone-500">
          No document file or official link on record for this order — check the
          official portal link below.
        </p>
      )}
    </div>
  )
}

/** G5 coverage dashboard: counts over our records only, by
 *  family/court/bench, with honest scope notes. */
function CoveragePanel({ coverage, loading, onToggle }: {
  coverage: CourtCoverage | null
  loading: boolean
  onToggle: (open: boolean) => void
}) {
  const table = (title: string, rows: CourtCoverage['by_court']) => (
    <div className="min-w-0">
      <h4 className={labelCls}>{title}</h4>
      <table className="mt-1 w-full text-[12.5px]">
        <thead>
          <tr className="text-left text-stone-400">
            <th className="py-0.5 pr-2 font-medium">Name</th>
            <th className="py-0.5 pr-2 font-medium">Cases</th>
            <th className="py-0.5 pr-2 font-medium">Orders</th>
            <th className="py-0.5 pr-2 font-medium">Docs</th>
            <th className="py-0.5 pr-2 font-medium">Summary</th>
            <th className="py-0.5 pr-2 font-medium">Manual</th>
            <th className="py-0.5 font-medium">Latest order</th>
          </tr>
        </thead>
        <tbody>
          {rows.slice(0, 12).map((b) => (
            <tr key={b.key} className="border-t border-stone-100 dark:border-white/5">
              <td className="max-w-[180px] truncate py-0.5 pr-2" title={b.label}>{b.label}</td>
              <td className="py-0.5 pr-2">{b.cases}</td>
              <td className="py-0.5 pr-2">{b.orders}</td>
              <td className="py-0.5 pr-2">{b.documents}</td>
              <td className="py-0.5 pr-2">{b.summary_available}</td>
              <td className="py-0.5 pr-2">{b.needs_manual}</td>
              <td className="py-0.5">{b.latest_order_date ?? '—'}</td>
            </tr>
          ))}
        </tbody>
      </table>
      {rows.length > 12 && (
        <p className="mt-0.5 text-[11.5px] text-stone-400">+{rows.length - 12} more</p>
      )}
    </div>
  )
  return (
    <details
      className={`${paneCls} mt-4 p-4`}
      aria-label="Coverage dashboard"
      onToggle={(e) => onToggle((e.target as HTMLDetailsElement).open)}
    >
      <summary className="cursor-pointer text-[13.5px] font-semibold">
        Coverage dashboard{coverage ? ` — ${coverageHeadline(coverage)[0]}` : ''}
      </summary>
      {!coverage ? (
        <p className="mt-2 text-[13px] text-stone-400">
          {loading ? 'Counting cases in our records…' : 'Open to load coverage counts.'}
        </p>
      ) : (<>
      <ul className="mt-2 space-y-0.5 text-[13px] text-stone-600 dark:text-stone-300">
        {coverageHeadline(coverage).slice(1).map((line) => <li key={line}>{line}</li>)}
        <li>
          Practice area inferred: {coverage.practice_area_inferred} · precedent inferred:{' '}
          {coverage.precedent_inferred} · corpus sourced: {coverage.corpus_sourced} ·
          manual import: {coverage.manual_sourced}
        </li>
      </ul>
      <div className="mt-3 grid gap-4 md:grid-cols-2 xl:grid-cols-3">
        {table('By court type', coverage.by_family)}
        {table('By court', coverage.by_court)}
        {table('By bench', coverage.by_bench)}
      </div>
      <ul className="mt-3 space-y-0.5 text-[12px] text-stone-400">
        {coverage.notes.map((n) => <li key={n}>{n}</li>)}
      </ul>
      </>)}
    </details>
  )
}
