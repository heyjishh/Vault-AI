import { useEffect, useRef, useState, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query'
import { Pencil, Plus, Trash2 } from 'lucide-react'
import { casesApi, clientsApi, courtRegistryApi, mattersApi, spacesApi, type Party } from '../api/client'
import type { CaseTask, Hearing, HearingProposal, MatterDetail, SpaceMember } from '../api/types'
import { useAuth } from '../stores/auth'
import { useSession } from '../stores/session'
import { ConfirmDialog, EmptyState, Spinner } from './ui'
import { PRIORITY_LABEL, TASK_KIND_LABEL, taskKindDot } from './CaseManagementPage'
import { fmtIst, istDayKey, istTodayKey, istToUtc, utcToIstInput } from '../lib/caseDates'
import { clientLinkPatch } from '../lib/clients'
import { ECOURTS_SMS_NUMBER, ecourtsUrl, normaliseCnr, smsText } from '../lib/cnr'
import { clientUpdateDraft } from '../lib/clientUpdate'
import { proposalConfirmBody, proposalEditOutcome } from '../lib/proposal'
import { CourtCascade } from './CourtCascade'
import { emptyCascade, matchRegistryOption, matterFieldsFromSelection, type CascadeCodes } from '../lib/courtRegistry'

/** Case tabs inside the Workspace (Phase 1): Overview case fields,
 *  Hearings, Tasks, Parties. Space roles govern: viewer reads,
 *  editor/owner writes, a legacy matter with no Space gets the
 *  assign-a-Space prompt instead of forms. The API gate is the
 *  authority — hiding a form here is only courtesy. Dates are
 *  entered and shown in Asia/Kolkata with the weekday, stored UTC. */

export { cardCls, ghostBtn, iconBtn, inputCls, labelCls } from './caseStyles'
import { cardCls, ghostBtn, iconBtn, inputCls, labelCls } from './caseStyles'

/** Weekday check under a date input, so a wrong day is caught
 *  before save, not after. */
function DateHint({ value, dateOnly = false }: { value: string; dateOnly?: boolean }) {
  if (!value) return null
  const text = dateOnly
    ? new Date(istToUtc(value)).toLocaleDateString('en-IN', {
        timeZone: 'Asia/Kolkata', weekday: 'long', day: 'numeric', month: 'short', year: 'numeric',
      })
    : `${fmtIst(istToUtc(value))} IST`
  return <span className="block mt-1 text-[12px] text-stone-500 dark:text-stone-400">{text}</span>
}

export function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <label className="block">
      <span className={labelCls}>{label}</span>
      {children}
    </label>
  )
}

export function useCaseAccess(matter: MatterDetail) {
  const myId = useAuth((s) => s.user?.id)
  const { data: spaces, isLoading: spacesLoading } = useQuery({ queryKey: ['spaces'], queryFn: spacesApi.list })
  const space = (spaces ?? []).find((s) => s.id === matter.space_id)
  const role = space?.members.find((m) => m.user_id === myId)?.role
  return {
    spaces: spaces ?? [],
    spacesLoading,
    members: space?.members ?? [],
    role,
    // Closed cases are read-only until reopened (server refuses
    // writes plainly too); status itself stays changeable.
    closed: matter.status === 'Closed',
    canWrite: (role === 'owner' || role === 'editor') && matter.status !== 'Closed',
  }
}

function invalidateCase(qc: QueryClient, matterId: string) {
  for (const key of [
    ['matter', matterId], ['matters'], ['cases'], ['clients'], ['case-reminders'],
    ['case-parties', matterId], ['case-hearings', matterId], ['case-tasks', matterId],
    ['matter-timeline', matterId],
  ]) qc.invalidateQueries({ queryKey: key })
}

const memberName = (members: SpaceMember[], id?: string | null) =>
  id ? members.find((m) => m.user_id === id)?.email ?? id : null

/** Legacy matter with no Space: no case forms until it is filed
 *  into one (case data is never visible to every signed-in user). */
export function AssignSpacePrompt({ matter }: { matter: MatterDetail }) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const { spaces } = useCaseAccess(matter)
  const myId = useAuth((s) => s.user?.id)
  const writable = spaces.filter((s) =>
    s.members.some((m) => m.user_id === myId && (m.role === 'owner' || m.role === 'editor')))
  const [spaceId, setSpaceId] = useState('')
  const [newName, setNewName] = useState('')

  const assign = useMutation({
    // File into the Space first; case fields are set afterwards in
    // their own PATCH (one PATCH doing both is refused server-side).
    mutationFn: async () => {
      const target = newName.trim()
        ? await spacesApi.create(newName.trim())
        : writable.find((s) => s.id === spaceId)
      if (!target) throw new Error('Choose a space first')
      await mattersApi.update(matter.id, { space_id: target.id, expected_updated_at: matter.updated_at })
      return target.name
    },
    onSuccess: (name) => {
      qc.invalidateQueries({ queryKey: ['spaces'] })
      invalidateCase(qc, matter.id)
      toast('success', `Filed into ${name} — case features unlocked`)
    },
    onError: (e) => toast('error', (e as Error).message),
  })

  return (
    <div className={cardCls}>
      <p className="text-[15px] font-medium">Assign a Space to use case features</p>
      <p className="text-[13.5px] text-stone-500 dark:text-stone-400 mt-1.5 leading-relaxed">
        Case details, hearings, tasks and parties are governed by Space
        membership, so this workspace needs a Space before they unlock.
        Nothing changes until you assign one.
      </p>
      <div className="mt-4 flex flex-wrap items-end gap-3">
        {writable.length > 0 && (
          <Field label="Existing space">
            <select value={spaceId} onChange={(e) => { setSpaceId(e.target.value); setNewName('') }} className={inputCls}>
              <option value="">Choose a space…</option>
              {writable.map((s) => <option key={s.id} value={s.id}>{s.name}</option>)}
            </select>
          </Field>
        )}
        <Field label={writable.length > 0 ? '…or a new space' : 'New space'}>
          <input
            value={newName} onChange={(e) => setNewName(e.target.value)}
            placeholder="e.g. Verma litigation team" className={inputCls}
          />
        </Field>
        <button
          onClick={() => assign.mutate()}
          disabled={assign.isPending || (!spaceId && !newName.trim())}
          className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
        >
          {assign.isPending ? 'Assigning…' : 'Assign space'}
        </button>
      </div>
    </div>
  )
}

export function ClosedNote() {
  return (
    <p className="text-[13px] text-stone-500 dark:text-stone-400 mb-4">
      This case is Closed — reopen it (set its status to Active) before making changes.
    </p>
  )
}

function ViewerNote() {
  return (
    <p className="text-[13px] text-stone-500 dark:text-stone-400 mb-4">
      You have view-only access to this case — an editor or the Space owner can make changes.
    </p>
  )
}

// ------------------------------------------------------------- Overview ---

export function CaseOverview({ matter }: { matter: MatterDetail }) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const { members, role, canWrite, closed } = useCaseAccess(matter)
  // Clients in this matter's Space feed the picker (a linked
  // client must live in the same Space; the server refuses else).
  const clients = useQuery({
    queryKey: ['clients', matter.space_id],
    queryFn: () => clientsApi.list(matter.space_id as string),
    enabled: !!matter.space_id,
  })
  const serverForm = (m: MatterDetail) => ({
    client_id: m.client_id ?? '',
    case_number: m.case_number ?? '',
    cnr: m.cnr ?? '',
    cnr_court_level: m.cnr_court_level ?? '',
    court: m.court ?? '',
    bench: m.bench ?? '',
    case_type: m.case_type ?? '',
    stage: m.stage ?? '',
    filing_date: m.filing_date ? utcToIstInput(m.filing_date, true) : '',
    responsible_user_id: m.responsible_user_id ?? '',
  })
  const [form, setForm] = useState(() => serverForm(matter))
  const [expected, setExpected] = useState(matter.updated_at)
  const dirty = useRef(false)
  // Court/bench/case type: registry dropdowns like New Case.
  // Existing stored names are matched back to registry codes for
  // prefill; unmatched text stays untouched (manual mode when the
  // court itself is unknown to the registry) until the user picks
  // from the cascade — resolving names never blanks stored text.
  const [cascade, setCascade] = useState<CascadeCodes>(emptyCascade)
  const [manualCourt, setManualCourt] = useState(false)
  const cascadeTouched = useRef(false)
  const prefilledFor = useRef('')
  useEffect(() => {
    const key = `${matter.id}:${matter.updated_at}`
    if (dirty.current || prefilledFor.current === key) return
    prefilledFor.current = key
    cascadeTouched.current = false
    setCascade(emptyCascade)
    setManualCourt(false)
    if (!matter.court?.trim()) return
    let live = true
    void (async () => {
      try {
        const courts = await courtRegistryApi.courts()
        const court = matchRegistryOption(
          courts.map((c) => ({ code: c.code, label: c.name })), matter.court ?? '')
        if (!live) return
        if (!court) { setManualCourt(true); return }
        const row = courts.find((c) => c.code === court.code)
        const [benches, types] = await Promise.all([
          courtRegistryApi.benches(court.code),
          courtRegistryApi.caseTypes({ court: court.code, limit: 500 }),
        ])
        if (!live || cascadeTouched.current) return
        const bench = matchRegistryOption(
          benches.map((b) => ({ code: b.code, label: b.name })), matter.bench ?? '')
        // Case types can be per-bench; match against the matched
        // bench's types when known, else the court-wide list.
        const scoped = bench
          ? await courtRegistryApi.caseTypes({ court: court.code, bench: bench.code, limit: 500 })
          : types
        if (!live || cascadeTouched.current) return
        const type = matchRegistryOption(
          scoped.map((t) => ({ code: t.code, label: t.label })), matter.case_type ?? '')
        setCascade({
          family: row?.family ?? '', court: court.code,
          bench: bench?.code ?? '', caseType: type?.code ?? '',
        })
      } catch {
        // Registry unavailable: stored text must stay visible.
        if (live && !cascadeTouched.current) setManualCourt(true)
      }
    })()
    return () => { live = false }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [matter.id, matter.updated_at])
  const onCascade = (next: CascadeCodes) => {
    cascadeTouched.current = true
    dirty.current = true
    setCascade(next)
  }
  const onCnr = async (raw: string) => {
    dirty.current = true
    setForm((f) => ({ ...f, cnr: raw }))
    const normalised = normaliseCnr(raw)
    if (!normalised || manualCourt || !canWrite) return
    const hit = await courtRegistryApi.detectCnr(normalised).catch(() => null)
    if (hit) {
      cascadeTouched.current = true
      setCascade({ family: hit.family, court: hit.court, bench: hit.bench ?? '', caseType: '' })
    }
  }
  const set = (k: keyof typeof form) => (e: { target: { value: string } }) => {
    dirty.current = true
    setForm((f) => ({ ...f, [k]: e.target.value }))
  }
  // Refetch/remount must not wipe unsaved edits: only a clean form
  // follows the server version.
  useEffect(() => {
    if (!dirty.current) {
      setForm(serverForm(matter))
      setExpected(matter.updated_at)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [matter.updated_at])

  const save = useMutation({
    mutationFn: () => mattersApi.update(matter.id, {
      expected_updated_at: expected,
      case_number: form.case_number.trim() || null,
      cnr: form.cnr.trim() || null,
      cnr_court_level: form.cnr_court_level || null,
      court: form.court.trim() || null,
      bench: form.bench.trim() || null,
      case_type: form.case_type.trim() || null,
      stage: form.stage.trim() || null,
      filing_date: form.filing_date ? istToUtc(form.filing_date) : null,
      responsible_user_id: form.responsible_user_id || null,
      // Picker replaces free-text client only on an actual pick;
      // untouched, no client keys are sent and the old text stays.
      ...clientLinkPatch(matter, form.client_id, clients.data ?? []),
    }),
    onSuccess: (saved) => {
      dirty.current = false
      setExpected(saved.updated_at)
      invalidateCase(qc, matter.id)
      toast('success', form.filing_date
        ? `Case details saved — filed ${new Date(istToUtc(form.filing_date)).toLocaleDateString('en-IN', { timeZone: 'Asia/Kolkata', weekday: 'long', day: 'numeric', month: 'short', year: 'numeric' })}`
        : 'Case details saved')
    },
    // A 409 means someone else saved first: keep the typed form,
    // refresh only the expected-version snapshot so an informed
    // retry can land.
    onError: async (e) => {
      invalidateCase(qc, matter.id)
      try { setExpected((await mattersApi.get(matter.id)).updated_at) } catch { /* keep */ }
      toast('error', (e as Error).message)
    },
  })

  if (!matter.space_id) return <div className="mt-5"><AssignSpacePrompt matter={matter} /></div>

  return (
    <div className={`${cardCls} mt-5`}>
      <p className={labelCls}>Case details</p>
      {closed && <div className="mt-2"><ClosedNote /></div>}
      {role === 'viewer' && <div className="mt-2"><ViewerNote /></div>}
      <div className="grid sm:grid-cols-2 gap-4 mt-3">
        <Field label="Client">
          <select
            value={form.client_id} onChange={set('client_id')}
            disabled={!canWrite || clients.isLoading} className={inputCls}
          >
            <option value="">
              {matter.client_id
                ? 'No client (unlink)'
                : matter.client
                  ? `Not linked — “${matter.client}” (text)`
                  : 'No client'}
            </option>
            {[...(clients.data ?? [])]
              .sort((a, b) => a.name.localeCompare(b.name))
              .map((c) => (
                <option key={c.id} value={c.id}>
                  {c.name}{c.kind === 'company' ? ' (company)' : ''}
                </option>
              ))}
            {/* Linked client not in the loaded list (load failed):
                keep the current value selectable, never blank it. */}
            {form.client_id && !(clients.data ?? []).some((c) => c.id === form.client_id) && (
              <option value={form.client_id}>{matter.client || 'Linked client'}</option>
            )}
          </select>
          {clients.error ? (
            <span className="block mt-1 text-[12px] text-[#a02c2c]">
              Clients unavailable — {(clients.error as Error).message}. Other details can still save.
            </span>
          ) : !matter.client_id && matter.client ? (
            <span className="block mt-1 text-[12px] text-stone-500 dark:text-stone-400">
              “{matter.client}” is free text from before client records. Pick a
              client to replace it; saving other details leaves it as is.
            </span>
          ) : matter.client_id && !form.client_id ? (
            <span className="block mt-1 text-[12px] text-stone-500 dark:text-stone-400">
              Saving will unlink the client and clear the name shown on this workspace.
            </span>
          ) : canWrite && clients.data && clients.data.length === 0 ? (
            <span className="block mt-1 text-[12px] text-stone-500 dark:text-stone-400">
              No clients in this Space yet — add one in Case Management → Clients, then pick it here.
            </span>
          ) : null}
        </Field>
        <Field label="Case number">
          <input value={form.case_number} onChange={set('case_number')} disabled={!canWrite} className={inputCls} placeholder="e.g. CS/123/2026" />
        </Field>
        <Field label="CNR (district / High Court only)">
          <input value={form.cnr} onChange={(e) => void onCnr(e.target.value)} disabled={!canWrite} className={inputCls} placeholder="e.g. DLHC010012342027 — court auto-detected" />
          {form.cnr.trim() && !normaliseCnr(form.cnr) && (
            <span className="block mt-1 text-[12px] text-[#a02c2c]">
              CNR shape is 4 letters then 12 digits — check it before saving.
            </span>
          )}
        </Field>
        <Field label="CNR court level">
          <select value={form.cnr_court_level} onChange={set('cnr_court_level')} disabled={!canWrite} className={inputCls}>
            <option value="">Not set (district portal)</option>
            <option value="district">District / Taluka court</option>
            <option value="high_court">High Court</option>
          </select>
        </Field>
        {!manualCourt && (
          <div className="sm:col-span-2">
            <CourtCascade
              value={cascade}
              onChange={onCascade}
              disabled={!canWrite}
              onResolve={(names) => {
                // Prefill resolution must not rewrite stored text;
                // only an actual pick (or CNR detect) syncs fields.
                if (!cascadeTouched.current || !cascade.court) return
                setForm((f) => ({ ...f, ...matterFieldsFromSelection(names) }))
              }}
            />
            {((form.bench && !cascade.bench) || (form.case_type && !cascade.caseType)) && cascade.court && (
              <span className="block mt-1 text-[12px] text-stone-500 dark:text-stone-400">
                Stored bench/case type ({[form.bench, form.case_type].filter(Boolean).join(' · ')})
                is not in the registry list — kept as is unless you pick above.
              </span>
            )}
            {canWrite && (
              <button
                type="button"
                onClick={() => setManualCourt(true)}
                className="mt-2 text-[13px] text-stone-500 dark:text-stone-400 underline underline-offset-2"
              >
                Court not listed? Enter manually
              </button>
            )}
          </div>
        )}
        {manualCourt && (
          <>
            <Field label="Court">
              <input value={form.court} onChange={set('court')} disabled={!canWrite} className={inputCls} placeholder="e.g. Delhi High Court" />
            </Field>
            <Field label="Bench">
              <input value={form.bench} onChange={set('bench')} disabled={!canWrite} className={inputCls} placeholder="e.g. Court 12, Justice …" />
            </Field>
            <Field label="Case type">
              <input value={form.case_type} onChange={set('case_type')} disabled={!canWrite} className={inputCls} placeholder="e.g. Writ petition" />
            </Field>
            {canWrite && (
              <div className="flex items-end">
                <button
                  type="button"
                  onClick={() => { cascadeTouched.current = false; setManualCourt(false) }}
                  className="text-[13px] text-stone-500 dark:text-stone-400 underline underline-offset-2"
                >
                  Use court dropdowns instead
                </button>
              </div>
            )}
          </>
        )}
        <Field label="Stage">
          <input value={form.stage} onChange={set('stage')} disabled={!canWrite} className={inputCls} placeholder="e.g. Arguments, Evidence, Admission" />
        </Field>
        <Field label="Filing date">
          <input type="date" value={form.filing_date} onChange={set('filing_date')} disabled={!canWrite} className={inputCls} />
          <DateHint value={form.filing_date} dateOnly />
        </Field>
        <Field label="Responsible">
          <select value={form.responsible_user_id} onChange={set('responsible_user_id')} disabled={!canWrite} className={inputCls}>
            <option value="">No one assigned</option>
            {members
              .filter((m) => m.role === 'editor' || m.role === 'owner')
              .map((m) => (
                <option key={m.user_id} value={m.user_id}>{m.email}</option>
              ))}
            {form.responsible_user_id && !members.some((m) => m.user_id === form.responsible_user_id) && (
              <option value={form.responsible_user_id}>{form.responsible_user_id}</option>
            )}
          </select>
        </Field>
      </div>
      {canWrite && (
        <button
          onClick={() => save.mutate()} disabled={save.isPending}
          className="btn-brand mt-4 rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
        >
          {save.isPending ? 'Saving…' : 'Save case details'}
        </button>
      )}
      <CnrPanel matter={matter} canWrite={canWrite} />
    </div>
  )
}

/** CNR v1: deep-link to the official eCourts portal (the human
 *  solves the captcha there — we make no external call), copy
 *  helpers, SMS reference text, and manual status import
 *  stamped source/checked-at/by. Reference only, never proof. */
function CnrPanel({ matter, canWrite }: { matter: MatterDetail; canWrite: boolean }) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const [form, setForm] = useState({ stage: '', next_hearing_at: '', last_order_date: '' })
  const set = (k: keyof typeof form) => (e: { target: { value: string } }) =>
    setForm((f) => ({ ...f, [k]: e.target.value }))
  const copy = async (text: string, label: string) => {
    try {
      await navigator.clipboard.writeText(text)
      toast('success', `${label} copied`)
    } catch {
      toast('error', `Could not copy — ${label}: ${text}`)
    }
  }
  const importStatus = useMutation({
    mutationFn: () => casesApi.importCnrStatus(matter.id, {
      ...(form.stage.trim() ? { stage: form.stage.trim() } : {}),
      ...(form.next_hearing_at ? { next_hearing_at: istToUtc(form.next_hearing_at) } : {}),
      ...(form.last_order_date ? { last_order_date: istToUtc(form.last_order_date) } : {}),
      ...(matter.cnr_court_level ? { court_level: matter.cnr_court_level } : {}),
    }),
    onSuccess: () => {
      invalidateCase(qc, matter.id)
      setForm({ stage: '', next_hearing_at: '', last_order_date: '' })
      toast('success', 'Status saved — stamped as a manual eCourts check')
    },
    onError: (e) => toast('error', (e as Error).message),
  })
  const cnr = matter.cnr ? normaliseCnr(matter.cnr) : null
  return (
    <div className="mt-5 border-t border-stone-200 dark:border-white/10 pt-4">
      <p className={labelCls}>Check on eCourts (CNR)</p>
      <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1 leading-relaxed">
        Official eCourts portal — district/High Court cases only. Status there is
        for reference; verify with the court record. We never fetch it for you:
        open the portal, paste the CNR, solve the captcha there.
      </p>
      {cnr ? (
        <>
          <div className="flex flex-wrap items-center gap-2 mt-3">
            <span className="font-mono text-[14px]">{cnr}</span>
            <button onClick={() => copy(cnr, 'CNR')} className={ghostBtn}>Copy CNR</button>
            <a
              href={ecourtsUrl(matter.cnr_court_level)} target="_blank" rel="noreferrer"
              className={`${ghostBtn} inline-block`}
            >
              Check on eCourts ({matter.cnr_court_level === 'high_court' ? 'High Court' : 'District'})
            </a>
            <button onClick={() => copy(smsText(cnr), 'SMS text')} className={ghostBtn}>
              Copy SMS text
            </button>
          </div>
          <p className="text-[12.5px] text-stone-500 dark:text-stone-400 mt-2">
            Or SMS <span className="font-mono">{smsText(cnr)}</span> to {ECOURTS_SMS_NUMBER} (reference only).
          </p>
        </>
      ) : (
        <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-2">
          Save a CNR above to get the portal link and copy helpers.
        </p>
      )}
      {matter.status_checked_at && (
        <p className="text-[12.5px] text-stone-500 dark:text-stone-400 mt-2">
          Last manual check {fmtIst(matter.status_checked_at)} IST
          {matter.status_checked_by ? ` by ${matter.status_checked_by}` : ''}
          {matter.status_source ? ` · source: ${matter.status_source}` : ''}
          {matter.last_order_date ? ` · last order ${fmtIst(matter.last_order_date)} IST` : ''}
        </p>
      )}
      {canWrite && (
        <div className="mt-4">
          <p className={labelCls}>Record status from eCourts (manual import)</p>
          <div className="grid sm:grid-cols-3 gap-4 mt-2">
            <Field label="Stage">
              <input value={form.stage} onChange={set('stage')} className={inputCls} placeholder="As shown on eCourts" />
            </Field>
            <Field label="Next hearing">
              <input type="datetime-local" value={form.next_hearing_at} onChange={set('next_hearing_at')} className={inputCls} />
              <DateHint value={form.next_hearing_at} />
            </Field>
            <Field label="Last order date">
              <input type="date" value={form.last_order_date} onChange={set('last_order_date')} className={inputCls} />
              <DateHint value={form.last_order_date} dateOnly />
            </Field>
          </div>
          <button
            onClick={() => importStatus.mutate()}
            disabled={importStatus.isPending ||
              (!form.stage.trim() && !form.next_hearing_at && !form.last_order_date)}
            className={`${ghostBtn} mt-3 disabled:opacity-40`}
          >
            {importStatus.isPending ? 'Saving…' : 'Save status'}
          </button>
        </div>
      )}
    </div>
  )
}

// ------------------------------------------------------------- Hearings ---

const emptyHearing = { hearing_at: '', purpose: '', court: '', bench: '', outcome: '', next_date: '', order_document_id: '' }

export function HearingsTab({ matter }: { matter: MatterDetail }) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const { role, canWrite, closed } = useCaseAccess(matter)
  const list = useQuery({
    queryKey: ['case-hearings', matter.id],
    queryFn: () => casesApi.hearings(matter.id),
    enabled: !!matter.space_id,
  })
  const [form, setForm] = useState(emptyHearing)
  const [editing, setEditing] = useState<Hearing | null>(null)
  const [adding, setAdding] = useState(false)
  const [pendingDelete, setPendingDelete] = useState<Hearing | null>(null)
  const [orderDocId, setOrderDocId] = useState('')
  const [proposal, setProposal] = useState<HearingProposal | null>(null)
  const set = (k: keyof typeof form) => (e: { target: { value: string } }) =>
    setForm((f) => ({ ...f, [k]: e.target.value }))
  const closeForm = () => { setForm(emptyHearing); setEditing(null); setAdding(false) }

  const save = useMutation({
    // The server maintains the linked next hearing from next_date
    // (create/move/remove in one commit); the browser just saves.
    mutationFn: () => {
      const body = {
        hearing_at: istToUtc(form.hearing_at),
        purpose: form.purpose.trim(),
        court: form.court.trim() || null,
        bench: form.bench.trim() || null,
        outcome: form.outcome.trim() || null,
        next_date: form.next_date ? istToUtc(form.next_date) : null,
        // Only send when set: absent leaves any attached order as-is.
        ...(form.order_document_id ? { order_document_id: form.order_document_id } : {}),
        ...(editing ? { expected_updated_at: editing.updated_at } : {}),
      }
      return editing
        ? casesApi.updateHearing(editing.id, body)
        : casesApi.createHearing(matter.id, body)
    },
    onSuccess: (saved) => {
      invalidateCase(qc, matter.id)
      toast('success', saved.next_date
        ? `Hearing saved — next hearing ${fmtIst(saved.next_date)} IST`
        : `Hearing saved — ${fmtIst(saved.hearing_at)} IST`)
      closeForm()
    },
    // 409: keep the typed form, refresh the editing snapshot.
    onError: async (e) => {
      invalidateCase(qc, matter.id)
      if (editing) {
        try {
          const fresh = (await casesApi.hearings(matter.id)).find((h) => h.id === editing.id)
          if (fresh) setEditing(fresh)
        } catch { /* keep snapshot */ }
      }
      toast('error', (e as Error).message)
    },
  })
  const remove = useMutation({
    mutationFn: (h: Hearing) => casesApi.deleteHearing(h.id, h.updated_at),
    onSuccess: () => { invalidateCase(qc, matter.id); setPendingDelete(null); toast('success', 'Hearing deleted') },
    onError: async (e) => {
      invalidateCase(qc, matter.id)
      if (pendingDelete) {
        try {
          const fresh = (await casesApi.hearings(matter.id)).find((h) => h.id === pendingDelete.id)
          if (fresh) setPendingDelete(fresh)
        } catch { /* keep */ }
      }
      toast('error', (e as Error).message)
    },
  })

  // Phase 4: propose from an uploaded order. The proposal writes
  // nothing server-side; Confirm creates the hearing through the
  // same create path, Edit prefills that form, Discard drops it.
  const propose = useMutation({
    mutationFn: () => casesApi.proposeHearingFromOrder(matter.id, orderDocId),
    onSuccess: (p) => setProposal(p),
    onError: (e) => toast('error', (e as Error).message),
  })
  const confirmProposal = useMutation({
    // Outcome stays on the proposal only: putting it on the
    // future hearing hides it from next-hearing/calendar/reminders.
    mutationFn: (p: HearingProposal) =>
      casesApi.createHearing(matter.id, proposalConfirmBody(p)),
    onSuccess: (saved) => {
      invalidateCase(qc, matter.id)
      setProposal(null)
      toast('success', `Hearing saved — ${fmtIst(saved.hearing_at)} IST`)
    },
    onError: (e) => toast('error', (e as Error).message),
  })
  const editProposal = (p: HearingProposal) => {
    setEditing(null); setAdding(true); setProposal(null)
    setForm({
      ...emptyHearing,
      hearing_at: p.next_date ? utcToIstInput(p.next_date) : '',
      outcome: proposalEditOutcome(),
      order_document_id: p.source_document_id,
    })
  }

  if (!matter.space_id) return <AssignSpacePrompt matter={matter} />
  const hearings = list.data ?? []
  const showForm = canWrite && (adding || editing !== null)

  return (
    <div>
      {closed && <ClosedNote />}
      {role === 'viewer' && <ViewerNote />}
      {list.isLoading ? (
        <Spinner label="Loading hearings…" />
      ) : list.error ? (
        <EmptyState title="Hearings unavailable" hint={(list.error as Error).message} />
      ) : hearings.length === 0 ? (
        <EmptyState title="No hearings yet" hint="Add the next hearing date — it is entered by you, never guessed." />
      ) : (
        <div className="space-y-2">
          {hearings.map((h) => (
            <div key={h.id} className={`${cardCls} flex gap-3`}>
              <div className="min-w-0 flex-1">
                <p className="text-[14px] font-medium">
                  {fmtIst(h.hearing_at)} IST
                  {new Date(h.hearing_at) < new Date() && (
                    <span className="ml-2 text-[11px] font-medium text-stone-400 dark:text-stone-500">Past</span>
                  )}
                </p>
                <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-0.5">
                  {[h.purpose, h.court, h.bench].filter(Boolean).join(' · ') || '—'}
                </p>
                {h.outcome && <p className="text-[13px] mt-1">Outcome: {h.outcome}</p>}
                {h.outcome && (
                  <button
                    className={`${ghostBtn} mt-2`}
                    onClick={async () => {
                      try {
                        await navigator.clipboard.writeText(clientUpdateDraft(matter, h))
                        toast('success', 'Client update copied — paste it into WhatsApp or email and send it yourself')
                      } catch {
                        toast('error', 'Could not copy the client update')
                      }
                    }}
                  >
                    Copy client update
                  </button>
                )}
                {h.next_date && (
                  <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-0.5">
                    Next date: {fmtIst(h.next_date)} IST
                  </p>
                )}
              </div>
              {canWrite && (
                <span className="flex items-start gap-1 shrink-0">
                  <button
                    title="Edit hearing" className={iconBtn}
                    onClick={() => {
                      setEditing(h); setAdding(false)
                      setForm({
                        hearing_at: utcToIstInput(h.hearing_at),
                        purpose: h.purpose, court: h.court ?? '', bench: h.bench ?? '',
                        outcome: h.outcome ?? '',
                        next_date: h.next_date ? utcToIstInput(h.next_date) : '',
                        order_document_id: h.order_document_id ?? '',
                      })
                    }}
                  >
                    <Pencil size={14} />
                  </button>
                  <button title="Delete hearing" className={`${iconBtn} hover:text-[#a02c2c]`} onClick={() => setPendingDelete(h)}>
                    <Trash2 size={14} />
                  </button>
                </span>
              )}
            </div>
          ))}
        </div>
      )}

      {canWrite && !showForm && (
        <button onClick={() => { setAdding(true); setForm(emptyHearing) }} className={`${ghostBtn} mt-4 flex items-center gap-1.5`}>
          <Plus size={13} /> Add hearing
        </button>
      )}
      {canWrite && !showForm && matter.documents.length > 0 && (
        <div className={`${cardCls} mt-4`}>
          <p className={labelCls}>Propose next date from an order</p>
          <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1">
            Pick an uploaded order — nothing is saved until you confirm the proposal.
          </p>
          <div className="flex flex-wrap gap-2 mt-3">
            <select
              value={orderDocId} onChange={(e) => setOrderDocId(e.target.value)}
              className={`${inputCls} mt-0 w-auto min-w-56 flex-1`}
              aria-label="Order document"
            >
              <option value="">Select order document…</option>
              {matter.documents.map((d) => (
                <option key={d.id} value={d.id}>{d.title}</option>
              ))}
            </select>
            <button
              onClick={() => propose.mutate()} disabled={!orderDocId || propose.isPending}
              className={ghostBtn}
            >
              {propose.isPending ? 'Reading order…' : 'Propose'}
            </button>
          </div>
          {proposal && (
            <div className="mt-4 border-t border-stone-200 dark:border-white/10 pt-3">
              <p className="text-[14px] font-medium">
                {proposal.next_date
                  ? <>Next date: {fmtIst(proposal.next_date)} IST</>
                  : 'No next date found in this order'}
                <span className="ml-2 text-[12px] font-normal text-stone-400 dark:text-stone-500">
                  {Math.round(proposal.confidence * 100)}% confidence · {proposal.method}
                  {proposal.source_title ? ` · from ${proposal.source_title}` : ''}
                </span>
              </p>
              {proposal.outcome && (
                <p className="text-[13px] mt-1">Outcome: {proposal.outcome}</p>
              )}
              <div className="flex gap-2 mt-3">
                <button
                  onClick={() => confirmProposal.mutate(proposal)}
                  disabled={!proposal.next_date || confirmProposal.isPending}
                  className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
                >
                  {confirmProposal.isPending ? 'Saving…' : 'Confirm hearing'}
                </button>
                <button onClick={() => editProposal(proposal)} className={ghostBtn}>Edit</button>
                <button onClick={() => setProposal(null)} className={ghostBtn}>Discard</button>
              </div>
            </div>
          )}
        </div>
      )}
      {showForm && (
        <div className={`${cardCls} mt-4`}>
          <p className={labelCls}>{editing ? 'Edit hearing' : 'Add hearing'} — dates in IST</p>
          <div className="grid sm:grid-cols-2 gap-4 mt-3">
            <Field label="Hearing date & time">
              <input type="datetime-local" value={form.hearing_at} onChange={set('hearing_at')} className={inputCls} />
              <DateHint value={form.hearing_at} />
            </Field>
            <Field label="Purpose">
              <input value={form.purpose} onChange={set('purpose')} className={inputCls} placeholder="e.g. Arguments, Admission" />
            </Field>
            <Field label="Court (if different)">
              <input value={form.court} onChange={set('court')} className={inputCls} />
            </Field>
            <Field label="Bench (if different)">
              <input value={form.bench} onChange={set('bench')} className={inputCls} />
            </Field>
            <Field label="Outcome">
              <input value={form.outcome} onChange={set('outcome')} className={inputCls} placeholder="What happened, once heard" />
            </Field>
            <Field label="Next date given">
              <input type="datetime-local" value={form.next_date} onChange={set('next_date')} className={inputCls} />
              <DateHint value={form.next_date} />
            </Field>
          </div>
          <div className="flex gap-2 mt-4">
            <button
              onClick={() => save.mutate()} disabled={save.isPending || !form.hearing_at}
              className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
            >
              {save.isPending ? 'Saving…' : 'Save hearing'}
            </button>
            <button onClick={closeForm} className={ghostBtn}>Cancel</button>
          </div>
        </div>
      )}
      {pendingDelete && (
        <ConfirmDialog
          title="Delete this hearing permanently?"
          body={`The hearing on ${fmtIst(pendingDelete.hearing_at)} IST will be removed for good.`}
          busy={remove.isPending}
          onConfirm={() => remove.mutate(pendingDelete)}
          onCancel={() => setPendingDelete(null)}
        />
      )}
    </div>
  )
}

// ---------------------------------------------------------------- Tasks ---

const emptyTask = { title: '', kind: 'task', priority: 'normal', due_at: '', assignee_user_id: '' }

export function TasksTab({ matter }: { matter: MatterDetail }) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const { members, role, canWrite, closed } = useCaseAccess(matter)
  const list = useQuery({
    queryKey: ['case-tasks', matter.id],
    queryFn: () => casesApi.tasks(matter.id),
    enabled: !!matter.space_id,
  })
  const [form, setForm] = useState(emptyTask)
  const [editing, setEditing] = useState<CaseTask | null>(null)
  const [adding, setAdding] = useState(false)
  const [completing, setCompleting] = useState<CaseTask | null>(null)
  const [completionNote, setCompletionNote] = useState('')
  const [pendingDelete, setPendingDelete] = useState<CaseTask | null>(null)
  const [confirmLimitation, setConfirmLimitation] = useState(false)
  const set = (k: keyof typeof form) => (e: { target: { value: string } }) =>
    setForm((f) => ({ ...f, [k]: e.target.value }))
  const closeForm = () => { setForm(emptyTask); setEditing(null); setAdding(false) }

  const save = useMutation({
    mutationFn: () => {
      const body = {
        title: form.title.trim(),
        kind: form.kind,
        priority: form.priority,
        due_at: form.due_at ? istToUtc(form.due_at) : null,
        assignee_user_id: form.assignee_user_id || null,
      }
      return editing
        ? casesApi.updateTask(editing.id, { ...body, expected_updated_at: editing.updated_at })
        : casesApi.createTask(matter.id, body)
    },
    onSuccess: (t) => {
      invalidateCase(qc, matter.id)
      toast('success', t.due_at ? `Task saved — due ${fmtIst(t.due_at)} IST` : 'Task saved')
      closeForm()
    },
    onError: async (e) => {
      invalidateCase(qc, matter.id)
      if (editing) {
        try {
          const fresh = (await casesApi.tasks(matter.id)).find((t) => t.id === editing.id)
          if (fresh) setEditing(fresh)
        } catch { /* keep snapshot */ }
      }
      toast('error', (e as Error).message)
    },
  })
  const complete = useMutation({
    mutationFn: (t: CaseTask) => casesApi.updateTask(t.id, {
      status: 'done',
      completion_note: completionNote.trim() || null,
      expected_updated_at: t.updated_at,
    }),
    onSuccess: () => {
      invalidateCase(qc, matter.id)
      setCompleting(null); setCompletionNote('')
      toast('success', 'Task completed')
    },
    onError: (e) => { invalidateCase(qc, matter.id); toast('error', (e as Error).message) },
  })
  const reopen = useMutation({
    // Omit completion_note: the patch leaves it untouched, so the
    // limitation evidence survives a reopen.
    mutationFn: (t: CaseTask) => casesApi.updateTask(t.id, { status: 'open', expected_updated_at: t.updated_at }),
    onSuccess: () => { invalidateCase(qc, matter.id); toast('success', 'Task reopened') },
    onError: (e) => { invalidateCase(qc, matter.id); toast('error', (e as Error).message) },
  })
  const remove = useMutation({
    mutationFn: (t: CaseTask) => casesApi.deleteTask(t.id, t.updated_at),
    onSuccess: () => { invalidateCase(qc, matter.id); setPendingDelete(null); toast('success', 'Task deleted') },
    onError: async (e) => {
      invalidateCase(qc, matter.id)
      if (pendingDelete) {
        try {
          const fresh = (await casesApi.tasks(matter.id)).find((t) => t.id === pendingDelete.id)
          if (fresh) setPendingDelete(fresh)
        } catch { /* keep */ }
      }
      toast('error', (e as Error).message)
    },
  })

  if (!matter.space_id) return <AssignSpacePrompt matter={matter} />
  const tasks = list.data ?? []
  const showForm = canWrite && (adding || editing !== null)

  return (
    <div>
      {closed && <ClosedNote />}
      {role === 'viewer' && <ViewerNote />}
      {list.isLoading ? (
        <Spinner label="Loading tasks…" />
      ) : list.error ? (
        <EmptyState title="Tasks unavailable" hint={(list.error as Error).message} />
      ) : tasks.length === 0 ? (
        <EmptyState title="No tasks yet" hint="Add a task, a deadline, or a limitation date that must not be missed." />
      ) : (
        <div className="space-y-2">
          {tasks.map((t) => {
            // IST calendar day, matching practice Tasks/dashboard: due today is not overdue.
            const overdue = t.status === 'open' && t.due_at && istDayKey(t.due_at) < istTodayKey()
            return (
              <div key={t.id} className={cardCls}>
                <div className="flex gap-3">
                  <span className="w-1.5 h-1.5 rounded-full shrink-0 mt-2" style={{ background: taskKindDot(t.kind) }} />
                  <div className="min-w-0 flex-1">
                    <p className={`text-[14px] font-medium ${t.status === 'done' ? 'line-through text-stone-400 dark:text-stone-500' : ''}`}>
                      {t.title}
                      <span className={`ml-2 text-[11px] font-medium ${t.kind === 'limitation' ? 'text-[#a02c2c]' : 'text-stone-400 dark:text-stone-500'}`}>
                        {TASK_KIND_LABEL[t.kind] ?? t.kind}{t.priority !== 'normal' ? ` · ${PRIORITY_LABEL[t.priority] ?? t.priority} priority` : ''}
                      </span>
                    </p>
                    <p className={`text-[13px] mt-0.5 ${overdue ? 'text-[#a02c2c] font-medium' : 'text-stone-500 dark:text-stone-400'}`}>
                      {t.due_at ? `${overdue ? 'Overdue — due ' : 'Due '}${fmtIst(t.due_at)} IST` : 'No due date'}
                      {memberName(members, t.assignee_user_id) ? ` · ${memberName(members, t.assignee_user_id)}` : ''}
                    </p>
                    {(t.status === 'done' || t.completion_note) && (
                      <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-0.5">
                        {t.status === 'done' ? 'Completed' : 'Previously completed'}
                        {t.completed_at ? ` ${fmtIst(t.completed_at)} IST` : ''}
                        {t.completion_note ? ` — ${t.completion_note}` : ''}
                      </p>
                    )}
                    {t.kind === 'limitation' && t.status === 'open' && (
                      <p className="text-[12px] text-stone-400 dark:text-stone-500 mt-0.5">
                        Limitation tasks cannot be deleted — complete with a note.
                      </p>
                    )}
                  </div>
                  {canWrite && (
                    <span className="flex items-start gap-1.5 shrink-0">
                      {t.status === 'open' ? (
                        <button className={ghostBtn} onClick={() => { setCompleting(t); setCompletionNote('') }}>
                          Complete
                        </button>
                      ) : (
                        <button className={ghostBtn} disabled={reopen.isPending} onClick={() => reopen.mutate(t)}>
                          Reopen
                        </button>
                      )}
                      <button
                        title="Edit task" className={iconBtn}
                        onClick={() => {
                          setEditing(t); setAdding(false)
                          setForm({
                            title: t.title, kind: t.kind, priority: t.priority,
                            due_at: t.due_at ? utcToIstInput(t.due_at) : '',
                            assignee_user_id: t.assignee_user_id ?? '',
                          })
                        }}
                      >
                        <Pencil size={14} />
                      </button>
                      {t.kind !== 'limitation' && (
                        <button title="Delete task" className={`${iconBtn} hover:text-[#a02c2c]`} onClick={() => setPendingDelete(t)}>
                          <Trash2 size={14} />
                        </button>
                      )}
                    </span>
                  )}
                </div>
                {completing?.id === t.id && (
                  <div className="mt-3 flex flex-wrap items-end gap-2">
                    <div className="flex-1 min-w-[220px]">
                      <Field label={t.kind === 'limitation' ? 'Completion note (required for limitation)' : 'Completion note (optional)'}>
                        <input
                          value={completionNote} onChange={(e) => setCompletionNote(e.target.value)}
                          placeholder={t.kind === 'limitation' ? 'How was limitation met? e.g. Filed on …' : 'How was this done?'}
                          className={inputCls} autoFocus
                        />
                      </Field>
                    </div>
                    <button
                      disabled={complete.isPending}
                      onClick={() => {
                        if (t.kind === 'limitation' && !completionNote.trim()) {
                          toast('error', 'A limitation task can be completed only with a completion note')
                          return
                        }
                        complete.mutate(t)
                      }}
                      className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
                    >
                      {complete.isPending ? 'Completing…' : 'Mark done'}
                    </button>
                    <button onClick={() => setCompleting(null)} className={ghostBtn}>Cancel</button>
                  </div>
                )}
              </div>
            )
          })}
        </div>
      )}

      {canWrite && !showForm && (
        <button onClick={() => { setAdding(true); setForm(emptyTask) }} className={`${ghostBtn} mt-4 flex items-center gap-1.5`}>
          <Plus size={13} /> Add task
        </button>
      )}
      {showForm && (
        <div className={`${cardCls} mt-4`}>
          <p className={labelCls}>{editing ? 'Edit task' : 'Add task'} — dates in IST</p>
          <div className="grid sm:grid-cols-2 gap-4 mt-3">
            <Field label="Title">
              <input value={form.title} onChange={set('title')} className={inputCls} placeholder="e.g. File written statement" />
            </Field>
            <Field label="Kind">
              <select value={form.kind} onChange={set('kind')} disabled={editing?.kind === 'limitation'} className={inputCls}>
                {Object.entries(TASK_KIND_LABEL).map(([v, label]) => (
                  <option key={v} value={v}>{label}</option>
                ))}
              </select>
              {editing?.kind === 'limitation' && (
                <span className="block mt-1 text-[12px] text-stone-500 dark:text-stone-400">A limitation task cannot be reclassified.</span>
              )}
            </Field>
            <Field label="Due date & time">
              <input type="datetime-local" value={form.due_at} onChange={set('due_at')} className={inputCls} />
              <DateHint value={form.due_at} />
            </Field>
            <Field label="Priority">
              <select value={form.priority} onChange={set('priority')} className={inputCls}>
                {Object.entries(PRIORITY_LABEL).map(([v, label]) => (
                  <option key={v} value={v}>{label}</option>
                ))}
              </select>
            </Field>
            <Field label="Assignee">
              <select value={form.assignee_user_id} onChange={set('assignee_user_id')} className={inputCls}>
                <option value="">Unassigned</option>
                {members.map((m) => (
                  <option key={m.user_id} value={m.user_id} disabled={m.role === 'viewer'}>
                    {m.email}{m.role === 'viewer' ? ' (viewer — cannot be assigned)' : ''}
                  </option>
                ))}
              </select>
            </Field>
          </div>
          <div className="flex gap-2 mt-4">
            <button
              onClick={() => {
                // Becoming a limitation task is one-way (cannot be
                // deleted or reclassified): confirm first.
                if (form.kind === 'limitation' && editing?.kind !== 'limitation') {
                  setConfirmLimitation(true)
                } else save.mutate()
              }}
              disabled={save.isPending || !form.title.trim()}
              className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
            >
              {save.isPending ? 'Saving…' : 'Save task'}
            </button>
            <button onClick={closeForm} className={ghostBtn}>Cancel</button>
          </div>
        </div>
      )}
      {pendingDelete && (
        <ConfirmDialog
          title="Delete this task permanently?"
          body={`"${pendingDelete.title}" will be removed for good.`}
          busy={remove.isPending}
          onConfirm={() => remove.mutate(pendingDelete)}
          onCancel={() => setPendingDelete(null)}
        />
      )}
      {confirmLimitation && (
        <ConfirmDialog
          title="Make this a limitation task?"
          body="A limitation task cannot be deleted or reclassified afterwards — it can only be completed with a note saying how limitation was met."
          busy={save.isPending}
          onConfirm={() => { setConfirmLimitation(false); save.mutate() }}
          onCancel={() => setConfirmLimitation(false)}
        />
      )}
    </div>
  )
}

// -------------------------------------------------------------- Parties ---

const emptyParty = { name: '', role: 'petitioner', advocate: '', contact: '' }
const PARTY_ROLES = ['petitioner', 'respondent', 'accused', 'complainant', 'other']

export function PartiesTab({ matter }: { matter: MatterDetail }) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const { role, canWrite, closed } = useCaseAccess(matter)
  const list = useQuery({
    queryKey: ['case-parties', matter.id],
    queryFn: () => casesApi.parties(matter.id),
    enabled: !!matter.space_id,
  })
  const [form, setForm] = useState(emptyParty)
  const [editing, setEditing] = useState<Party | null>(null)
  const [adding, setAdding] = useState(false)
  const [pendingDelete, setPendingDelete] = useState<Party | null>(null)
  const set = (k: keyof typeof form) => (e: { target: { value: string } }) =>
    setForm((f) => ({ ...f, [k]: e.target.value }))
  const closeForm = () => { setForm(emptyParty); setEditing(null); setAdding(false) }

  const save = useMutation({
    mutationFn: () => {
      const body = {
        name: form.name.trim(), role: form.role,
        advocate: form.advocate.trim() || null,
        contact: form.contact.trim() || null,
      }
      return editing
        ? casesApi.updateParty(editing.id, { ...body, expected_updated_at: editing.updated_at })
        : casesApi.createParty(matter.id, body)
    },
    onSuccess: () => { invalidateCase(qc, matter.id); toast('success', 'Party saved'); closeForm() },
    onError: async (e) => {
      invalidateCase(qc, matter.id)
      if (editing) {
        try {
          const fresh = (await casesApi.parties(matter.id)).find((x) => x.id === editing.id)
          if (fresh) setEditing(fresh)
        } catch { /* keep snapshot */ }
      }
      toast('error', (e as Error).message)
    },
  })
  const remove = useMutation({
    mutationFn: (x: Party) => casesApi.deleteParty(x.id, x.updated_at),
    onSuccess: () => { invalidateCase(qc, matter.id); setPendingDelete(null); toast('success', 'Party deleted') },
    onError: async (e) => {
      invalidateCase(qc, matter.id)
      if (pendingDelete) {
        try {
          const fresh = (await casesApi.parties(matter.id)).find((x) => x.id === pendingDelete.id)
          if (fresh) setPendingDelete(fresh)
        } catch { /* keep */ }
      }
      toast('error', (e as Error).message)
    },
  })

  if (!matter.space_id) return <AssignSpacePrompt matter={matter} />
  const parties = list.data ?? []
  const showForm = canWrite && (adding || editing !== null)

  return (
    <div>
      {closed && <ClosedNote />}
      {role === 'viewer' && <ViewerNote />}
      {list.isLoading ? (
        <Spinner label="Loading parties…" />
      ) : list.error ? (
        <EmptyState title="Parties unavailable" hint={(list.error as Error).message} />
      ) : parties.length === 0 ? (
        <EmptyState title="No parties yet" hint="Add the petitioner, respondent and everyone else on record." />
      ) : (
        <div className="space-y-2">
          {parties.map((p) => (
            <div key={p.id} className={`${cardCls} flex gap-3`}>
              <div className="min-w-0 flex-1">
                <p className="text-[14px] font-medium">
                  {p.name}
                  <span className="ml-2 text-[11px] font-medium text-stone-400 dark:text-stone-500 capitalize">{p.role}</span>
                </p>
                {(p.advocate || p.contact) && (
                  <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-0.5">
                    {[p.advocate && `Adv. ${p.advocate}`, p.contact].filter(Boolean).join(' · ')}
                  </p>
                )}
              </div>
              {canWrite && (
                <span className="flex items-start gap-1 shrink-0">
                  <button
                    title="Edit party" className={iconBtn}
                    onClick={() => {
                      setEditing(p); setAdding(false)
                      setForm({ name: p.name, role: p.role, advocate: p.advocate ?? '', contact: p.contact ?? '' })
                    }}
                  >
                    <Pencil size={14} />
                  </button>
                  <button title="Delete party" className={`${iconBtn} hover:text-[#a02c2c]`} onClick={() => setPendingDelete(p)}>
                    <Trash2 size={14} />
                  </button>
                </span>
              )}
            </div>
          ))}
        </div>
      )}

      {canWrite && !showForm && (
        <button onClick={() => { setAdding(true); setForm(emptyParty) }} className={`${ghostBtn} mt-4 flex items-center gap-1.5`}>
          <Plus size={13} /> Add party
        </button>
      )}
      {showForm && (
        <div className={`${cardCls} mt-4`}>
          <p className={labelCls}>{editing ? 'Edit party' : 'Add party'}</p>
          <div className="grid sm:grid-cols-2 gap-4 mt-3">
            <Field label="Name">
              <input value={form.name} onChange={set('name')} className={inputCls} placeholder="Party name" />
            </Field>
            <Field label="Role">
              <select value={form.role} onChange={set('role')} className={inputCls}>
                {PARTY_ROLES.map((r) => <option key={r} value={r} className="capitalize">{r}</option>)}
              </select>
            </Field>
            <Field label="Advocate">
              <input value={form.advocate} onChange={set('advocate')} className={inputCls} placeholder="Counsel on record" />
            </Field>
            <Field label="Contact">
              <input value={form.contact} onChange={set('contact')} className={inputCls} placeholder="Phone or email" />
            </Field>
          </div>
          <div className="flex gap-2 mt-4">
            <button
              onClick={() => save.mutate()} disabled={save.isPending || !form.name.trim()}
              className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
            >
              {save.isPending ? 'Saving…' : 'Save party'}
            </button>
            <button onClick={closeForm} className={ghostBtn}>Cancel</button>
          </div>
        </div>
      )}
      {pendingDelete && (
        <ConfirmDialog
          title="Delete this party permanently?"
          body={`${pendingDelete.name} (${pendingDelete.role}) will be removed from this case for good.`}
          busy={remove.isPending}
          onConfirm={() => remove.mutate(pendingDelete)}
          onCancel={() => setPendingDelete(null)}
        />
      )}
    </div>
  )
}
