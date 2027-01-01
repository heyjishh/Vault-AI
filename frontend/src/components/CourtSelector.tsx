import { useEffect, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { courtRegistryApi } from '../api/client'
import { filterOptions, selectionSummary, type RegistryOption } from '../lib/courtRegistry'
import { normaliseCnr } from '../lib/cnr'
import { EmptyState, Spinner } from './ui'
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

/** Court lookup (Phase A): court type → court → bench → case
 *  type cascade from the server registry, or paste a CNR to
 *  prefill. Selection only — case fetch/sync lands in later
 *  phases; the official portal deep-link is shown when known. */
export default function CourtSelector() {
  const [family, setFamily] = useState('')
  const [court, setCourt] = useState('')
  const [bench, setBench] = useState('')
  const [caseType, setCaseType] = useState('')
  const [cnr, setCnr] = useState('')
  const [detectMsg, setDetectMsg] = useState('')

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
  const caseTypes = useQuery({
    queryKey: ['court-registry', 'case-types', court, bench],
    queryFn: () => courtRegistryApi.caseTypes({ court, bench: bench || undefined, limit: 500 }),
    enabled: !!court && !!bench,
  })

  const pickFamily = (v: string) => { setFamily(v); setCourt(''); setBench(''); setCaseType('') }
  const pickCourt = (v: string) => { setCourt(v); setBench(''); setCaseType('') }
  const pickBench = (v: string) => { setBench(v); setCaseType('') }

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
    setFamily(hit.family)
    setCourt(hit.court)
    setBench(hit.bench ?? '')
    setCaseType('')
    setDetectMsg('Court detected from CNR prefix.')
  }

  const courtRow = courts.data?.find((c) => c.code === court)
  const summary = selectionSummary({
    family: families.data?.find((f) => f.code === family)?.name,
    court: courtRow?.name,
    bench: benches.data?.find((b) => b.code === bench)?.name,
    caseType: caseTypes.data?.find((t) => t.code === caseType)?.label,
  })

  if (families.isLoading) return <Spinner label="Loading court registry…" />
  if (families.error) {
    return <EmptyState title="Court registry unavailable" hint={(families.error as Error).message} />
  }

  return (
    <div className={cardCls}>
      <h2 className="font-display text-xl tracking-tight">Court lookup</h2>
      <p className="text-stone-500 dark:text-stone-400 mt-1 text-[14px]">
        Select the court type, court, bench and case type — or paste a CNR.
      </p>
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
      <div className="mt-4 flex flex-wrap gap-3">
        <SearchableSelect
          label="Court type" placeholder="Supreme Court / High Court / Tribunal"
          options={(families.data ?? []).map((f) => ({ code: f.code, label: f.name }))}
          value={family} onChange={pickFamily}
        />
        <SearchableSelect
          label="Court" placeholder="Select court"
          options={(courts.data ?? []).map((c) => ({ code: c.code, label: c.name }))}
          value={court} onChange={pickCourt} disabled={!family} loading={courts.isLoading}
        />
        <SearchableSelect
          label="Bench" placeholder="Select bench"
          options={(benches.data ?? []).map((b) => ({
            code: b.code,
            label: b.live_status === 'live' ? b.name : `${b.name} (${b.live_status.replace('_', ' ')})`,
          }))}
          value={bench} onChange={pickBench} disabled={!court} loading={benches.isLoading}
        />
        <SearchableSelect
          label="Case type" placeholder="Select case type"
          options={(caseTypes.data ?? []).map((t) => ({ code: t.code, label: t.label }))}
          value={caseType} onChange={setCaseType} disabled={!bench} loading={caseTypes.isLoading}
        />
      </div>
      {summary && <p className="mt-4 text-[14px] font-medium">{summary}</p>}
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
