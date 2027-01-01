import { useEffect, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { ExternalLink } from 'lucide-react'
import { courtCasesApi, mattersApi, spacesApi } from '../api/client'
import type { CourtCaseDetail, CourtWorkspaceCheck } from '../api/types'
import {
  fallbackStatusLabel, receiptLines,
  type CourtAddReceipt, type CourtFallbackStep, type CourtPrefill,
} from '../lib/courtPrefill'
import { useAuth } from '../stores/auth'
import { inputCls, labelCls } from './caseStyles'

const chipCls =
  'inline-flex items-center rounded-full border border-stone-200 dark:border-white/10 px-2 py-0.5 text-[11.5px] text-stone-600 dark:text-stone-300'

/** Per-field prefill with source/missing labels — a missing field
 *  is said plainly, never a silent blank. */
export function PrefillTable({ prefill }: { prefill: CourtPrefill }) {
  return (
    <dl className="mt-2 grid grid-cols-2 gap-x-4 gap-y-1.5 text-[13px]">
      {prefill.field_sources.map((f) => (
        <div key={f.field}>
          <dt className={labelCls}>{f.label}</dt>
          <dd>
            {f.missing
              ? <span className="text-stone-400">Missing — enter manually</span>
              : <>{f.value} <span className="text-[11.5px] text-stone-400">({f.source})</span></>}
          </dd>
        </div>
      ))}
    </dl>
  )
}

/** G4b fallback chain: each step found/missing/your-move with
 *  link-outs and near-match suggestions. Never a blank dead-end:
 *  manual import and a tracked stub always remain. */
export function FallbackPanel({ steps, onNearMatch }: {
  steps: CourtFallbackStep[]
  onNearMatch?: (canonicalKey: string) => void
}) {
  return (
    <div aria-label="Fallback options">
      <h4 className="text-[13.5px] font-semibold">If something is missing</h4>
      <ol className="mt-2 space-y-2">
        {steps.map((s) => (
          <li key={s.key} className="rounded-lex bg-stone-50 px-3 py-2 dark:bg-white/5">
            <p className="flex flex-wrap items-center gap-2 text-[13px]">
              <span className="font-medium">{s.step}. {s.label}</span>
              <span className={chipCls}>{fallbackStatusLabel(s.status)}</span>
            </p>
            <p className="mt-0.5 text-[12.5px] text-stone-500 dark:text-stone-400">{s.detail}</p>
            {s.links.length > 0 && (
              <p className="mt-1 flex flex-wrap gap-x-3 gap-y-1 text-[12.5px]">
                {s.links.map((l) => (
                  <a key={l.url} href={l.url} target="_blank" rel="noreferrer"
                    className="inline-flex items-center gap-1 underline underline-offset-2">
                    {l.label} <ExternalLink size={11} />
                  </a>
                ))}
              </p>
            )}
            {s.near_matches.length > 0 && (
              <p className="mt-1 text-[12.5px] text-stone-500 dark:text-stone-400">
                Similar in our records:{' '}
                {s.near_matches.map((m) => (
                  <button key={m.canonical_key} type="button"
                    disabled={!onNearMatch}
                    onClick={() => onNearMatch?.(m.canonical_key)}
                    className="mr-2 underline underline-offset-2 disabled:no-underline">
                    {m.label}{m.title ? ` — ${m.title}` : ''}
                  </button>
                ))}
              </p>
            )}
          </li>
        ))}
      </ol>
    </div>
  )
}

/** G4 Add to Workspace from a research/lookup preview: choose a
 *  Space (or new Space) or an existing matter, duplicate canonical
 *  check in that Space, prefill everything found, sync watch on,
 *  import receipt (imported/skipped/needs-confirm). A shell case
 *  becomes a tracked stub. */
export function AddToWorkspace({ detail, onOpenMatter }: {
  detail: CourtCaseDetail
  onOpenMatter?: (matterId: string) => void
}) {
  const qc = useQueryClient()
  const myId = useAuth((s) => s.user?.id)
  const prefill = detail.prefill
  const [open, setOpen] = useState(false)
  const [mode, setMode] = useState<'create' | 'existing'>('create')
  const [spaceId, setSpaceId] = useState('')
  const [newSpace, setNewSpace] = useState('')
  const [matterId, setMatterId] = useState('')
  const [title, setTitle] = useState(prefill.title ?? prefill.case_number ?? '')
  const [client, setClient] = useState('')
  const [check, setCheck] = useState<CourtWorkspaceCheck | null>(null)
  const [receipt, setReceipt] = useState<CourtAddReceipt | null>(null)
  const [msg, setMsg] = useState('')
  const [busy, setBusy] = useState(false)

  const spaces = useQuery({ queryKey: ['spaces'], queryFn: spacesApi.list, enabled: open })
  const writable = (spaces.data ?? []).filter((s) =>
    s.members.some((m) => m.user_id === myId && (m.role === 'owner' || m.role === 'editor')))
  const matters = useQuery({ queryKey: ['matters'], queryFn: mattersApi.list, enabled: open })
  const spaceMatters = (matters.data ?? []).filter((m) => m.space_id === spaceId)

  useEffect(() => { setTitle(prefill.title ?? prefill.case_number ?? '') },
    [prefill.canonical_key]) // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    setCheck(null)
    if (!open || !spaceId) return
    let live = true
    courtCasesApi.workspaceCheck(prefill.canonical_key, spaceId)
      .then((c) => { if (live) setCheck(c) })
      .catch((e) => { if (live) setMsg((e as Error).message) })
    return () => { live = false }
  }, [open, spaceId, prefill.canonical_key])

  const submit = async () => {
    setBusy(true); setMsg('')
    try {
      const body = mode === 'existing'
        ? { matter_id: matterId }
        : newSpace.trim()
          ? { new_space_name: newSpace.trim(), title: title.trim() || undefined, client: client.trim() || undefined }
          : { space_id: spaceId, title: title.trim() || undefined, client: client.trim() || undefined }
      const r = await courtCasesApi.addToWorkspace(prefill.canonical_key, body)
      setReceipt(r)
      qc.invalidateQueries({ queryKey: ['spaces'] })
      qc.invalidateQueries({ queryKey: ['matters'] })
      qc.invalidateQueries({ queryKey: ['cases'] })
    } catch (e) { setMsg((e as Error).message) } finally { setBusy(false) }
  }
  const canSubmit = mode === 'existing' ? !!matterId : !!(spaceId || newSpace.trim())

  if (!open) {
    return (
      <button type="button" onClick={() => setOpen(true)}
        className="btn-brand rounded-lex px-4 py-2 text-[13.5px] font-medium text-ivory">
        {prefill.stub ? 'Create tracked stub in Workspace' : 'Add to Workspace'}
      </button>
    )
  }
  return (
    <div className="rounded-lex border border-stone-200 p-3 dark:border-white/10"
      aria-label="Add to Workspace">
      <p className="text-[13.5px] font-semibold">
        {prefill.stub ? 'Create tracked stub' : 'Add to Workspace'}
        {prefill.stub && (
          <span className="ml-2 font-normal text-stone-500 dark:text-stone-400">
            Only the identity is known — sync watch + alerts will fill it in.
          </span>
        )}
      </p>
      <PrefillTable prefill={prefill} />
      <div className="mt-3 flex gap-2" role="tablist" aria-label="Destination">
        {(['create', 'existing'] as const).map((m) => (
          <button key={m} type="button" role="tab" aria-selected={mode === m}
            onClick={() => setMode(m)}
            className={`rounded-lex border px-3 py-1.5 text-[13px] font-medium ${
              mode === m ? 'border-emerald-600' : 'border-stone-300 dark:border-white/15'}`}>
            {m === 'create' ? 'New workspace' : 'Existing workspace'}
          </button>
        ))}
      </div>
      <div className="mt-2 grid gap-2 sm:grid-cols-2">
        <label className="block">
          <span className={labelCls}>Space</span>
          <select value={spaceId} aria-label="Space" className={inputCls}
            onChange={(e) => { setSpaceId(e.target.value); setNewSpace(''); setMatterId('') }}>
            <option value="">Choose a Space…</option>
            {writable.map((s) => <option key={s.id} value={s.id}>{s.name}</option>)}
          </select>
        </label>
        {mode === 'create' ? (
          <label className="block">
            <span className={labelCls}>…or a new Space</span>
            <input value={newSpace} aria-label="New Space" className={inputCls}
              onChange={(e) => { setNewSpace(e.target.value); setSpaceId('') }}
              placeholder="e.g. Verma litigation team" />
          </label>
        ) : (
          <label className="block">
            <span className={labelCls}>Existing workspace</span>
            <select value={matterId} aria-label="Existing workspace" className={inputCls}
              disabled={!spaceId} onChange={(e) => setMatterId(e.target.value)}>
              <option value="">{spaceId ? 'Choose a workspace…' : 'Choose a Space first'}</option>
              {spaceMatters.map((m) => <option key={m.id} value={m.id}>{m.title}</option>)}
            </select>
          </label>
        )}
        {mode === 'create' && (
          <>
            <label className="block">
              <span className={labelCls}>Case title</span>
              <input value={title} aria-label="Case title" className={inputCls}
                onChange={(e) => setTitle(e.target.value)} />
            </label>
            <label className="block">
              <span className={labelCls}>Client</span>
              <input value={client} aria-label="Client" className={inputCls}
                onChange={(e) => setClient(e.target.value)} />
            </label>
          </>
        )}
      </div>
      {check?.duplicate && mode === 'create' && (
        <p className="mt-2 rounded-lex bg-amber-50 px-3 py-2 text-[13px] dark:bg-amber-950/30">
          Already in this Space: <strong>{check.duplicate.title}</strong>{' '}
          ({check.duplicate.match_reason === 'cnr' ? 'same CNR' : 'same case'}).{' '}
          <button type="button" className="underline underline-offset-2"
            onClick={() => { setMode('existing'); setMatterId(check.duplicate!.matter_id) }}>
            Import into it instead
          </button>
        </p>
      )}
      <div className="mt-3 flex items-center gap-2">
        <button type="button" onClick={() => void submit()} disabled={busy || !canSubmit}
          className="btn-brand rounded-lex px-4 py-2 text-[13.5px] font-medium text-ivory disabled:opacity-40">
          {busy ? 'Adding…' : prefill.stub ? 'Create tracked stub' : 'Add to Workspace'}
        </button>
        <button type="button" onClick={() => setOpen(false)}
          className="rounded-lex border border-stone-300 px-3 py-2 text-[13px] dark:border-white/15">
          Cancel
        </button>
        {msg && <span className="text-[13px] text-stone-500">{msg}</span>}
      </div>
      {receipt && (
        <div className="mt-3 rounded-lex bg-stone-50 px-3 py-2 text-[13px] dark:bg-white/5"
          aria-label="Import receipt">
          {receiptLines(receipt).map((line) => <p key={line}>{line}</p>)}
          {onOpenMatter && receipt.status !== 'duplicate' && (
            <button type="button" onClick={() => onOpenMatter(receipt.matter_id)}
              className="mt-1 underline underline-offset-2">
              Open workspace
            </button>
          )}
        </div>
      )}
    </div>
  )
}
