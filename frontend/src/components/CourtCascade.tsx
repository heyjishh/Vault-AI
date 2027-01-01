import { useEffect, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { courtRegistryApi } from '../api/client'
import type { Court } from '../api/types'
import { cascadeNext, filterOptions, selectionSummary, type CascadeCodes, type CourtSelection, type RegistryOption } from '../lib/courtRegistry'
import { inputCls, labelCls } from './caseStyles'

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
 *  New/Edit Case forms. onResolve reports the selected display names
 *  (and court row) once registry data lands, e.g. after a CNR
 *  detect prefilled the codes. */
export function CourtCascade({ value, onChange, onResolve, disabled }: {
  value: CascadeCodes
  onChange: (next: CascadeCodes) => void
  onResolve?: (names: CourtSelection, courtRow: Court | null) => void
  disabled?: boolean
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
          disabled={disabled}
        />
        <SearchableSelect
          label="Court" placeholder="Select court"
          options={(courts.data ?? []).map((c) => ({ code: c.code, label: c.name }))}
          value={court} onChange={(v) => onChange(cascadeNext(value, 'court', v))}
          disabled={disabled || !family} loading={courts.isLoading}
        />
        <SearchableSelect
          label="Bench" placeholder="Select bench"
          options={(benches.data ?? []).map((b) => ({
            code: b.code,
            label: b.live_status === 'live' ? b.name : `${b.name} (${b.live_status.replace('_', ' ')})`,
          }))}
          value={bench} onChange={(v) => onChange(cascadeNext(value, 'bench', v))}
          disabled={disabled || !court} loading={benches.isLoading}
        />
        <SearchableSelect
          label="Case type" placeholder="Select case type"
          options={(caseTypes.data ?? []).map((t) => ({ code: t.code, label: t.label }))}
          value={caseType} onChange={(v) => onChange(cascadeNext(value, 'caseType', v))}
          disabled={disabled || (benchRequired && !bench)} loading={caseTypes.isLoading}
        />
      </div>
      {summary && <p className="mt-3 text-[14px] font-medium">{summary}</p>}
    </div>
  )
}

