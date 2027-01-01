import { useEffect, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { courtCasesApi, courtRegistryApi, mattersApi } from '../api/client'
import type { Court, CourtCaseAnalysis, CourtCaseDetail, CourtCaseSummary } from '../api/types'
import { aliasLines, caseLabel, courtAlertLabel, courtCaseSearchParams, courtLookupBody, deepLinkLabel, relationLabel, summaryMethodLabel, syncStateBanner } from '../lib/courtCases'
import { cascadeNext, emptyCascade, filterOptions, selectionSummary, type CascadeCodes, type CourtSelection, type RegistryOption } from '../lib/courtRegistry'
import { normaliseCnr } from '../lib/cnr'
import { cardCls, inputCls, labelCls } from './CaseTabs'

/** One searchable dropdown: type to filter, click (or arrow keys
 *  + Enter via the list buttons) to select. The user selects,
 *  never types a court/bench/case-type name freehand. */
function SearchableSelect({
  label, placeholder, options, value, onChange, disabled, loading,
}: {
  label: string
  placeholder: string
  options: RegistryOption[]
  value: string
  onChange: (code: string) => void
  disabled?: boolean
  loading?: boolean
}) {
  const [open, setOpen] = useState(false)
  const [q, setQ] = useState('')
  const ref = useRef<HTMLDivElement>(null)
  const selected = options.find((o) => o.code === value)
  const shown = filterOptions(options, q).slice(0, 500)

  useEffect(() => {
    const close = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false)
    }
    document.addEventListener('mousedown', close)
    return () => document.removeEventListener('mousedown', close)
  }, [])

  return (
    <div ref={ref} className="relative flex-1 min-w-[180px]">
      <label className={labelCls}>{label}</label>
      <input
        value={open ? q : (selected?.label ?? '')}
        placeholder={loading ? 'Loading…' : placeholder}
        disabled={disabled || loading}
        onFocus={() => { setQ(''); setOpen(true) }}
        onChange={(e) => { setQ(e.target.value); setOpen(true) }}
        className={inputCls}
        aria-label={label}
        role="combobox"
        aria-expanded={open}
      />
      {open && !disabled && (
        <ul className="absolute z-20 mt-1 max-h-64 w-full overflow-auto rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] shadow-lg py-1">
          {shown.length === 0 && (
            <li className="px-3 py-2 text-[13px] text-stone-400">No match</li>
          )}
          {shown.map((o) => (
            <li key={o.code}>
              <button
                type="button"
                onClick={() => { onChange(o.code); setOpen(false); setQ('') }}
                className={`block w-full text-left px-3 py-2 text-[13.5px] hover:bg-stone-50 dark:hover:bg-white/5 ${
                  o.code === value ? 'font-medium' : ''
                }`}
              >
                {o.label}
              </button>
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}

/** Registry cascade: court type → court → bench → case type,
 *  searchable selects only — the user selects, never types a
 *  court/bench/case-type name. Shared by Court lookup and the
 *  New Case form. onResolve reports the selected display names
 *  (and court row) once registry data lands, e.g. after a CNR
 *  detect prefilled the codes. */
export function CourtCascade({ value, onChange, onResolve }: {
  value: CascadeCodes
  onChange: (next: CascadeCodes) => void
  onResolve?: (names: CourtSelection, courtRow: Court | null) => void
}) {
  const { family, court, bench, caseType } = value
  const families = useQuery({ queryKey: ['court-registry', 'families'], queryFn: courtRegistryApi.families })
  const courts = useQuery({
    queryKey: ['court-registry', 'courts', family],
    queryFn: () => courtRegistryApi.courts(family),
    enabled: !!family,
  })
  const benches = useQuery({
    queryKey: ['court-registry', 'benches', court],
    queryFn: () => courtRegistryApi.benches(court),
    enabled: !!court,
  })
  // Bench step only when numbers repeat across benches: courts
  // with 0 benches (IPAB legacy) or 1 bench enable case types
  // directly.
  const benchRequired = (benches.data?.length ?? 0) > 1
  const caseTypes = useQuery({
    queryKey: ['court-registry', 'case-types', court, bench],
    queryFn: () => courtRegistryApi.caseTypes({ court, bench: bench || undefined, limit: 500 }),
    enabled: !!court && benches.isSuccess && (!benchRequired || !!bench),
  })

  const courtRow = courts.data?.find((c) => c.code === court) ?? null
  const names: CourtSelection = {
    family: families.data?.find((f) => f.code === family)?.name,
    court: courtRow?.name,
    bench: benches.data?.find((b) => b.code === bench)?.name,
    caseType: caseTypes.data?.find((t) => t.code === caseType)?.label,
  }
  const resolved = useRef('')
  useEffect(() => {
    const key = JSON.stringify([names, courtRow?.code ?? null])
    if (key === resolved.current) return
    resolved.current = key
    onResolve?.(names, courtRow)
  })

  if (families.isLoading) return <p className="text-[13px] text-stone-500">Loading court registry…</p>
  if (families.error) {
    return (
      <p className="text-[13px] text-stone-500">
        Court registry unavailable: {(families.error as Error).message}
      </p>
    )
  }
  const summary = selectionSummary(names)
  return (
    <div>
      <div className="flex flex-wrap gap-3">
        <SearchableSelect
          label="Court type" placeholder="Supreme Court / High Court / Tribunal"
          options={(families.data ?? []).map((f) => ({ code: f.code, label: f.name }))}
          value={family} onChange={(v) => onChange(cascadeNext(value, 'family', v))}
        />
        <SearchableSelect
          label="Court" placeholder="Select court"
          options={(courts.data ?? []).map((c) => ({ code: c.code, label: c.name }))}
          value={court} onChange={(v) => onChange(cascadeNext(value, 'court', v))}
          disabled={!family} loading={courts.isLoading}
        />
        <SearchableSelect
          label="Bench" placeholder="Select bench"
          options={(benches.data ?? []).map((b) => ({
            code: b.code,
            label: b.live_status === 'live' ? b.name : `${b.name} (${b.live_status.replace('_', ' ')})`,
          }))}
          value={bench} onChange={(v) => onChange(cascadeNext(value, 'bench', v))}
          disabled={!court} loading={benches.isLoading}
        />
        <SearchableSelect
          label="Case type" placeholder="Select case type"
          options={(caseTypes.data ?? []).map((t) => ({ code: t.code, label: t.label }))}
          value={caseType} onChange={(v) => onChange(cascadeNext(value, 'caseType', v))}
          disabled={benchRequired && !bench} loading={caseTypes.isLoading}
        />
      </div>
      {summary && <p className="mt-3 text-[14px] font-medium">{summary}</p>}
    </div>
  )
}

/** Court lookup (Phase A): court type → court → bench → case
 *  type cascade from the server registry, or paste a CNR to
 *  prefill, then search corpus-grouped cases by number/year
 *  (Phase B) and open the detail panel. Live fetch/sync lands in
 *  later phases; the official portal deep-link is shown when known. */
export default function CourtSelector() {
  const [cascade, setCascade] = useState<CascadeCodes>(emptyCascade)
  const { court, bench, caseType } = cascade
  const [courtRow, setCourtRow] = useState<Court | null>(null)
  const [cnr, setCnr] = useState('')
  const [detectMsg, setDetectMsg] = useState('')
  const [number, setNumber] = useState('')
  const [year, setYear] = useState('')
  const [results, setResults] = useState<CourtCaseSummary[] | null>(null)
  const [detail, setDetail] = useState<CourtCaseDetail | null>(null)
  const [searching, setSearching] = useState(false)
  const [searchMsg, setSearchMsg] = useState('')

  const onSearch = async () => {
    setSearching(true); setSearchMsg(''); setDetail(null)
    try {
      const hits = await courtCasesApi.search(courtCaseSearchParams({
        court: court || undefined, bench: bench || undefined,
        caseType: caseType || undefined, number, year, cnr,
      }))
      setResults(hits)
      if (hits.length === 0) setSearchMsg('No case found in our records for this selection.')
    } catch (e) {
      setSearchMsg((e as Error).message)
    } finally { setSearching(false) }
  }

  const onOpen = async (key: string) => {
    setSearchMsg('')
    try { setDetail(await courtCasesApi.detail(key)) }
    catch (e) { setSearchMsg((e as Error).message) }
  }

  // Phase C: DB-first lookup (public delta attempt server-side;
  // needs_manual shows the official deep-link + import form).
  // Phase F: optional alias identifier (ack/GSTIN/ARN/OIO/old no).
  const [aliasScheme, setAliasScheme] = useState('')
  const [aliasValue, setAliasValue] = useState('')
  const [lookingUp, setLookingUp] = useState(false)
  const onLookup = async () => {
    setLookingUp(true); setSearchMsg('')
    try {
      setDetail(await courtCasesApi.lookup({
        ...courtLookupBody({
          court: court || undefined, bench: bench || undefined,
          caseType: caseType || undefined, number, year, cnr,
        }),
        ...(aliasScheme && aliasValue.trim()
          ? { aliases: { [aliasScheme]: aliasValue.trim() } } : {}),
      }))
    } catch (e) {
      setSearchMsg((e as Error).message)
    } finally { setLookingUp(false) }
  }

  // Manual import form state (user checked the official portal).
  const [impUrl, setImpUrl] = useState('')
  const [impStatus, setImpStatus] = useState('')
  const [impNext, setImpNext] = useState('')
  const [impHearing, setImpHearing] = useState('')
  const [impPurpose, setImpPurpose] = useState('')
  const [impAliasScheme, setImpAliasScheme] = useState('')
  const [impAliasValue, setImpAliasValue] = useState('')
  const [impRelation, setImpRelation] = useState('')
  const [impRelationKey, setImpRelationKey] = useState('')
  const [impMsg, setImpMsg] = useState('')
  const onImport = async () => {
    if (!detail) return
    setImpMsg('')
    try {
      setDetail(await courtCasesApi.importManual(detail.case.canonical_key, {
        source_url: impUrl.trim(),
        status: impStatus.trim() || undefined,
        next_hearing_date: impNext || undefined,
        hearings: impHearing ? [{ hearing_date: impHearing, purpose: impPurpose.trim() || undefined }] : [],
        orders: [],
        ...(impAliasScheme && impAliasValue.trim()
          ? { aliases: { [impAliasScheme]: impAliasValue.trim() } } : {}),
        ...(impRelation && impRelationKey.trim()
          ? { relations: [{ relation: impRelation, case_key: impRelationKey.trim() }] } : {}),
      }))
      setImpMsg('Imported.')
    } catch (e) { setImpMsg((e as Error).message) }
  }

  // Link-to-matter picker (Space editor/owner enforced server-side).
  const matters = useQuery({ queryKey: ['matters'], queryFn: mattersApi.list, enabled: !!detail })
  const [linkMatter, setLinkMatter] = useState('')
  const [linkMsg, setLinkMsg] = useState('')
  const onLink = async () => {
    if (!detail || !linkMatter) return
    setLinkMsg('')
    try {
      await courtCasesApi.linkMatter(linkMatter, detail.case.canonical_key)
      setDetail(await courtCasesApi.detail(detail.case.canonical_key))
      setLinkMsg('Linked.')
    } catch (e) { setLinkMsg((e as Error).message) }
  }

  const onUnlink = async (matterId: string) => {
    if (!detail) return
    setLinkMsg('')
    try {
      await courtCasesApi.unlinkMatter(matterId, detail.case.canonical_key)
      setDetail(await courtCasesApi.detail(detail.case.canonical_key))
      setLinkMsg('Unlinked.')
    } catch (e) { setLinkMsg((e as Error).message) }
  }

  // Phase D: change alerts for linked cases + hearing proposals.
  const alerts = useQuery({ queryKey: ['court-cases', 'alerts'], queryFn: courtCasesApi.alerts })
  const proposals = useQuery({
    queryKey: ['court-cases', 'proposals', detail?.case.canonical_key],
    queryFn: () => courtCasesApi.proposals(detail!.case.canonical_key),
    enabled: !!detail,
  })
  const [refreshMsg, setRefreshMsg] = useState('')
  const onRefresh = async () => {
    if (!detail) return
    setRefreshMsg('')
    try { setDetail(await courtCasesApi.refresh(detail.case.canonical_key)) }
    catch (e) { setRefreshMsg((e as Error).message) }
  }
  const onDecide = async (id: string, action: 'confirm' | 'discard') => {
    try {
      await courtCasesApi.decideProposal(id, action)
      await proposals.refetch()
    } catch (e) { setRefreshMsg((e as Error).message) }
  }

  // Phase E: summary/headnote, cached server-side by latest-order
  // hash; extractive fallback is labelled, never presented as AI.
  const [analysis, setAnalysis] = useState<CourtCaseAnalysis | null>(null)
  const [summaryMsg, setSummaryMsg] = useState('')
  const [generating, setGenerating] = useState(false)
  useEffect(() => {
    setAnalysis(null); setSummaryMsg('')
    if (!detail) return
    let live = true
    courtCasesApi.getSummary(detail.case.canonical_key)
      .then((a) => { if (live) setAnalysis(a) })
      .catch(() => {})
    return () => { live = false }
  }, [detail?.case.canonical_key])
  const onGenerateSummary = async () => {
    if (!detail) return
    setGenerating(true); setSummaryMsg('')
    try {
      setAnalysis(await courtCasesApi.generateSummary(
        detail.case.canonical_key, !!analysis))
    } catch (e) { setSummaryMsg((e as Error).message) }
    finally { setGenerating(false) }
  }

  const onCnr = async (raw: string) => {
    setCnr(raw)
    setDetectMsg('')
    const normalised = normaliseCnr(raw)
    if (!normalised) return
    const hit = await courtRegistryApi.detectCnr(normalised).catch(() => null)
    if (!hit) {
      setDetectMsg('CNR prefix not recognised — select the court below.')
      return
    }
    setCascade({ family: hit.family, court: hit.court, bench: hit.bench ?? '', caseType: '' })
    setDetectMsg('Court detected from CNR prefix.')
  }

  return (
    <div className={cardCls}>
      <h2 className="font-display text-xl tracking-tight">Court lookup</h2>
      <p className="text-stone-500 dark:text-stone-400 mt-1 text-[14px]">
        Select the court type, court, bench and case type — or paste a CNR.
        We check our records first, then the official public route; where the
        portal needs a captcha or login, open the official link and import
        what it shows. Tribunal numbers repeat across benches, so the bench
        matters. Alias identifiers (filing/ack number, GSTIN, ARN, OIO/OIA,
        old consumer number) can be added and searched.
      </p>
      {(alerts.data?.count ?? 0) > 0 && (
        <div className="mt-3 rounded-lex bg-stone-50 dark:bg-white/5 px-3 py-2">
          <p className="text-[13px] font-medium">
            {alerts.data!.count} court update{alerts.data!.count === 1 ? '' : 's'} on linked cases
          </p>
          <ul className="mt-1 space-y-0.5">
            {alerts.data!.alerts.slice(0, 5).map((a) => (
              <li key={a.id} className="text-[13px] text-stone-600 dark:text-stone-300">
                {courtAlertLabel(a)}
              </li>
            ))}
          </ul>
        </div>
      )}
      <div className="mt-4 max-w-sm">
        <label className={labelCls}>CNR (optional)</label>
        <input
          value={cnr}
          onChange={(e) => void onCnr(e.target.value)}
          placeholder="e.g. DLHC010012342027"
          className={`${inputCls} font-mono`}
          aria-label="CNR"
        />
        {detectMsg && <p className="mt-1 text-[12.5px] text-stone-500 dark:text-stone-400">{detectMsg}</p>}
      </div>
      <div className="mt-4">
        <CourtCascade
          value={cascade}
          onChange={setCascade}
          onResolve={(_names, row) => setCourtRow(row)}
        />
      </div>
      <div className="mt-4 flex flex-wrap items-end gap-3">
        <div className="w-36">
          <label className={labelCls}>Case number</label>
          <input value={number} onChange={(e) => setNumber(e.target.value)}
            placeholder="e.g. 123" className={inputCls} aria-label="Case number" inputMode="numeric" />
        </div>
        <div className="w-28">
          <label className={labelCls}>Year</label>
          <input value={year} onChange={(e) => setYear(e.target.value)}
            placeholder="e.g. 2024" className={inputCls} aria-label="Case year" inputMode="numeric" />
        </div>
        <button type="button" onClick={() => void onSearch()} disabled={searching || (!court && !cnr)}
          className="rounded-lex border border-stone-300 dark:border-white/15 px-4 py-2 text-[13.5px] font-medium hover:border-stone-400 disabled:opacity-50">
          {searching ? 'Searching…' : 'Search cases'}
        </button>
        <button type="button" onClick={() => void onLookup()} disabled={lookingUp || (!court && !cnr)}
          className="rounded-lex border border-stone-300 dark:border-white/15 px-4 py-2 text-[13.5px] font-medium hover:border-stone-400 disabled:opacity-50">
          {lookingUp ? 'Looking up…' : 'Look up case'}
        </button>
      </div>
      {(courtRow?.identifier_schemes ?? []).some((s) => s.alias) && (
        <div className="mt-3 flex flex-wrap items-end gap-3">
          <div className="min-w-[220px]">
            <label className={labelCls}>Alias identifier (optional)</label>
            <select value={aliasScheme} onChange={(e) => setAliasScheme(e.target.value)}
              className={inputCls} aria-label="Alias identifier type">
              <option value="">Select identifier…</option>
              {(courtRow?.identifier_schemes ?? []).filter((s) => s.alias).map((s) => (
                <option key={s.code} value={s.code}>{s.label}</option>
              ))}
            </select>
          </div>
          <div className="w-52">
            <label className={labelCls}>Identifier value</label>
            <input value={aliasValue} onChange={(e) => setAliasValue(e.target.value)}
              className={inputCls} aria-label="Alias identifier value" />
          </div>
        </div>
      )}
      {courtRow?.adapter_note && (
        <p className="mt-2 text-[12.5px] text-stone-500 dark:text-stone-400">{courtRow.adapter_note}</p>
      )}
      {searchMsg && <p className="mt-2 text-[13px] text-stone-500 dark:text-stone-400">{searchMsg}</p>}
      {results && results.length > 0 && (
        <ul className="mt-4 divide-y divide-stone-100 dark:divide-white/5">
          {results.map((r) => (
            <li key={r.canonical_key}>
              <button type="button" onClick={() => void onOpen(r.canonical_key)}
                className="block w-full text-left py-2.5 hover:bg-stone-50 dark:hover:bg-white/5 px-2 -mx-2 rounded-lex">
                <span className="font-medium text-[14px]">{caseLabel(r)}</span>
                {r.title && <span className="text-[13.5px] text-stone-600 dark:text-stone-300"> — {r.title}</span>}
                <span className="block text-[12.5px] text-stone-400">
                  {r.court_code}{r.bench_code ? ` · ${r.bench_code}` : ''} · {r.orders_count} order(s)
                  {r.last_order_date ? ` · last order ${r.last_order_date}` : ''}
                  {r.status ? ` · ${r.status}` : ''}
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
      {detail && (
        <div className="mt-4 rounded-lex border border-stone-200 dark:border-white/10 p-4">
          <h3 className="font-medium text-[15px]">{caseLabel(detail.case)}{detail.case.title ? ` — ${detail.case.title}` : ''}</h3>
          <p className="mt-1 text-[13px] text-stone-500 dark:text-stone-400">
            Status: {detail.case.status ?? '—'}
            {detail.case.next_hearing_date ? ` · Next hearing: ${detail.case.next_hearing_date}` : ''}
            {detail.last_synced_at ? ` · Last synced: ${detail.last_synced_at}` : ' · From corpus records'}
          </p>
          {detail.case.petitioners.length > 0 && (
            <p className="mt-1 text-[13px]">Petitioners: {detail.case.petitioners.join(', ')}</p>
          )}
          {detail.case.respondents.length > 0 && (
            <p className="text-[13px]">Respondents: {detail.case.respondents.join(', ')}</p>
          )}
          {aliasLines(detail.case.aliases ?? {}, detail.identifier_schemes ?? []).map((line) => (
            <p key={line} className="text-[13px]">{line}</p>
          ))}
          {(detail.case.relations ?? []).map((r) => (
            <p key={`${r.relation}-${r.case_key}`} className="text-[13px]">{relationLabel(r)}</p>
          ))}
          {detail.adapter_note && (
            <p className="mt-1 text-[12.5px] text-stone-500 dark:text-stone-400">{detail.adapter_note}</p>
          )}
          <h4 className="mt-3 text-[13px] font-medium">Orders</h4>
          {detail.orders.length === 0
            ? <p className="text-[13px] text-stone-400">No orders on record.</p>
            : (
              <ol className="mt-1 space-y-1">
                {detail.orders.map((o, i) => (
                  <li key={`${o.content_hash}-${i}`} className="text-[13px]">
                    {o.order_date ?? 'Undated'} — {o.title ?? 'Order'}
                  </li>
                ))}
              </ol>
            )}
          <h4 className="mt-3 text-[13px] font-medium">Hearing history</h4>
          {detail.hearingHistory.length === 0
            ? <p className="text-[13px] text-stone-400">No hearings on record yet.</p>
            : (
              <ol className="mt-1 space-y-1">
                {detail.hearingHistory.map((h, i) => (
                  <li key={i} className="text-[13px]">
                    {h.hearing_date ?? h.business_date ?? '—'}{h.purpose ? ` — ${h.purpose}` : ''}
                    {h.judge ? ` (${h.judge})` : ''}
                  </li>
                ))}
              </ol>
            )}
          <h4 className="mt-4 text-[13px] font-medium">Summary &amp; headnote</h4>
          <p className="text-[12.5px] text-stone-500 dark:text-stone-400">
            Generated from the latest orders on record and cached until a newer
            order arrives. Verify against the orders before relying on it.
          </p>
          {analysis ? (
            <div className="mt-2">
              {analysis.headnote && (
                <p className="text-[13.5px] font-medium whitespace-pre-wrap">{analysis.headnote}</p>
              )}
              <p className="mt-1 text-[13.5px] whitespace-pre-wrap">{analysis.summary}</p>
              {analysis.key_facts.length > 0 && (
                <ul className="mt-2 list-disc pl-5 space-y-0.5">
                  {analysis.key_facts.map((f, i) => (
                    <li key={i} className="text-[13px]">{f}</li>
                  ))}
                </ul>
              )}
              {analysis.citations.length > 0 && (
                <p className="mt-2 text-[12.5px] text-stone-500 dark:text-stone-400">
                  Sources: {analysis.citations.map((c) =>
                    `order ${c.order_date ?? 'undated'}${c.title ? ` (${c.title})` : ''}`).join(' · ')}
                </p>
              )}
              <p className="mt-1 text-[12.5px] text-stone-400">{summaryMethodLabel(analysis)}</p>
            </div>
          ) : (
            <p className="mt-1 text-[13px] text-stone-400">No summary generated yet.</p>
          )}
          <div className="mt-2 flex items-center gap-2">
            <button type="button" onClick={() => void onGenerateSummary()} disabled={generating}
              className="rounded-lex border border-stone-300 dark:border-white/15 px-3 py-1.5 text-[13px] font-medium disabled:opacity-50">
              {generating ? 'Generating…' : analysis ? 'Regenerate summary' : 'Generate summary'}
            </button>
            {summaryMsg && <span className="text-[13px] text-stone-500">{summaryMsg}</span>}
          </div>
          <p className="mt-3 rounded-lex bg-stone-50 dark:bg-white/5 px-3 py-2 text-[13px]">
            {syncStateBanner(detail.sync_state, detail.sync_reason)}
          </p>
          <div className="mt-2 flex items-center gap-2">
            <button type="button" onClick={() => void onRefresh()}
              className="rounded-lex border border-stone-300 dark:border-white/15 px-3 py-1.5 text-[13px] font-medium">
              Refresh
            </button>
            {refreshMsg && <span className="text-[13px] text-stone-500">{refreshMsg}</span>}
          </div>
          {(proposals.data ?? []).filter((p) => p.status === 'pending').map((p) => (
            <div key={p.id} className="mt-2 flex flex-wrap items-center gap-2 rounded-lex border border-stone-200 dark:border-white/10 px-3 py-2">
              <span className="text-[13px]">
                Synced next date <strong>{p.proposed_date}</strong> — add as hearing?
              </span>
              <button type="button" onClick={() => void onDecide(p.id, 'confirm')}
                className="rounded-lex border border-stone-300 dark:border-white/15 px-2.5 py-1 text-[13px] font-medium">
                Confirm
              </button>
              <button type="button" onClick={() => void onDecide(p.id, 'discard')}
                className="rounded-lex border border-stone-300 dark:border-white/15 px-2.5 py-1 text-[13px]">
                Discard
              </button>
            </div>
          ))}
          {detail.official_deep_link && (
            <p className="mt-3 text-[13px] text-stone-500 dark:text-stone-400">
              {deepLinkLabel(detail.official_deep_link_kind)}:{' '}
              <a href={detail.official_deep_link} target="_blank" rel="noreferrer" className="underline underline-offset-2">
                {detail.official_deep_link}
              </a>
            </p>
          )}
          {detail.linked_matters.length > 0 && (
            <div className="mt-2 text-[13px]">
              Linked to:{' '}
              {detail.linked_matters.map((m) => (
                <span key={m.matter_id} className="mr-2">
                  {m.title}{' '}
                  <button type="button" onClick={() => void onUnlink(m.matter_id)}
                    className="underline underline-offset-2 text-stone-500">
                    Unlink
                  </button>
                </span>
              ))}
            </div>
          )}
          <div className="mt-3 flex flex-wrap items-end gap-2">
            <div className="min-w-[200px] flex-1">
              <label className={labelCls}>Link to workspace</label>
              <select value={linkMatter} onChange={(e) => setLinkMatter(e.target.value)}
                className={inputCls} aria-label="Link to workspace">
                <option value="">Select workspace…</option>
                {(matters.data ?? []).map((m) => (
                  <option key={m.id} value={m.id}>{m.title}</option>
                ))}
              </select>
            </div>
            <button type="button" onClick={() => void onLink()} disabled={!linkMatter}
              className="rounded-lex border border-stone-300 dark:border-white/15 px-3 py-2 text-[13px] font-medium disabled:opacity-50">
              Link
            </button>
            {linkMsg && <span className="text-[13px] text-stone-500">{linkMsg}</span>}
          </div>
          <h4 className="mt-4 text-[13px] font-medium">
            Import from official portal (you checked it yourself)
          </h4>
          <div className="mt-2 grid gap-2 sm:grid-cols-2">
            <div className="sm:col-span-2">
              <label className={labelCls}>Official source URL</label>
              <input value={impUrl} onChange={(e) => setImpUrl(e.target.value)}
                placeholder="https://…gov.in/…" className={inputCls} aria-label="Official source URL" />
            </div>
            <div>
              <label className={labelCls}>Status</label>
              <input value={impStatus} onChange={(e) => setImpStatus(e.target.value)}
                placeholder="e.g. Pending" className={inputCls} aria-label="Status" />
            </div>
            <div>
              <label className={labelCls}>Next hearing date</label>
              <input type="date" value={impNext} onChange={(e) => setImpNext(e.target.value)}
                className={inputCls} aria-label="Next hearing date" />
            </div>
            <div>
              <label className={labelCls}>Hearing date</label>
              <input type="date" value={impHearing} onChange={(e) => setImpHearing(e.target.value)}
                className={inputCls} aria-label="Hearing date" />
            </div>
            <div>
              <label className={labelCls}>Hearing purpose</label>
              <input value={impPurpose} onChange={(e) => setImpPurpose(e.target.value)}
                placeholder="e.g. Arguments" className={inputCls} aria-label="Hearing purpose" />
            </div>
          </div>
          <div className="mt-2 grid gap-2 sm:grid-cols-2">
            <div>
              <label className={labelCls}>Alias identifier (optional)</label>
              <select value={impAliasScheme} onChange={(e) => setImpAliasScheme(e.target.value)}
                className={inputCls} aria-label="Import alias identifier type">
                <option value="">Select identifier…</option>
                {(detail.identifier_schemes ?? []).filter((s) => s.alias).map((s) => (
                  <option key={s.code} value={s.code}>{s.label}</option>
                ))}
              </select>
            </div>
            <div>
              <label className={labelCls}>Identifier value</label>
              <input value={impAliasValue} onChange={(e) => setImpAliasValue(e.target.value)}
                className={inputCls} aria-label="Import alias identifier value" />
            </div>
            <div>
              <label className={labelCls}>Linked case relation (optional)</label>
              <select value={impRelation} onChange={(e) => setImpRelation(e.target.value)}
                className={inputCls} aria-label="Linked case relation">
                <option value="">None</option>
                <option value="appeal_of">Appeal of</option>
                <option value="ia_of">IA / application in</option>
              </select>
            </div>
            <div>
              <label className={labelCls}>Linked case key</label>
              <input value={impRelationKey} onChange={(e) => setImpRelationKey(e.target.value)}
                placeholder="e.g. NCLT:NCLT:NEW-DELHI-BENCH:CP:123:2024"
                className={inputCls} aria-label="Linked case key" />
            </div>
          </div>
          <div className="mt-2 flex items-center gap-2">
            <button type="button" onClick={() => void onImport()} disabled={!impUrl.trim()}
              className="rounded-lex border border-stone-300 dark:border-white/15 px-3 py-2 text-[13px] font-medium disabled:opacity-50">
              Import
            </button>
            {impMsg && <span className="text-[13px] text-stone-500">{impMsg}</span>}
          </div>
        </div>
      )}
      {courtRow?.deep_link && (
        <p className="mt-1 text-[13px] text-stone-500 dark:text-stone-400">
          Official portal:{' '}
          <a href={courtRow.deep_link} target="_blank" rel="noreferrer" className="underline underline-offset-2">
            {courtRow.deep_link}
          </a>
        </p>
      )}
    </div>
  )
}
