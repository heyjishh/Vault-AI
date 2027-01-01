import { useEffect, useState, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ChevronLeft, ChevronRight, Pencil, Plus, Trash2 } from 'lucide-react'
import { casesApi, clientsApi, courtCasesApi, courtRegistryApi, mattersApi, spaceActivityApi, spacesApi } from '../api/client'
import type { CaseCalendar, CaseReminder, Client, CourtCaseDetail, Space } from '../api/types'
import { FallbackPanel, PrefillTable } from './AddToWorkspace'
import {
  lookupReady, mergePrefill, parseCaseNumberInput, receiptLines,
} from '../lib/courtPrefill'
import { useAuth } from '../stores/auth'
import { useSession } from '../stores/session'
import { ConfirmDialog, EmptyState, Pager, Spinner, usePagination } from './ui'
import { canDeleteClients, canWriteClients, linkedCases, spaceRole } from '../lib/clients'
import { OutstandingTab } from './FeesTab'
import CourtSelector from './CourtSelector'
import { CourtCascade } from './CourtCascade'
import { emptyCascade, matterFieldsFromSelection, type CascadeCodes } from '../lib/courtRegistry'
import { normaliseCnr } from '../lib/cnr'
import { cardCls, iconBtn, inputCls, labelCls } from './CaseTabs'
import { formatPaise } from '../lib/fees'
import {
  addDaysKey, dueDayLabel, fmtIst, istDayEndIso, istDayKey, istDayStartIso,
  istToUtc, istTodayKey,
} from '../lib/caseDates'

const TABS = ['Cases', 'Calendar', 'Tasks', 'Clients', 'Workload', 'Outstanding', 'Reports', 'Court lookup'] as const
type Tab = (typeof TABS)[number]

export const TASK_KIND_LABEL: Record<string, string> = {
  task: 'Task', deadline: 'Deadline', limitation: 'Limitation',
}
/** The one priority vocabulary (server: low | normal | high). */
export const PRIORITY_LABEL: Record<string, string> = {
  low: 'Low', normal: 'Normal', high: 'High',
}
/** Limitation is always the red dot, everywhere it appears. */
export const taskKindDot = (kind: string) =>
  kind === 'limitation' ? '#a02c2c' : kind === 'deadline' ? '#b7791f' : '#8f8b85'

/** One hearing or open due task from the calendar endpoint, unified
 *  for the Calendar, Tasks and dashboard views. */
export interface CaseEvent {
  id: string
  label: string // Hearing | Task | Deadline | Limitation
  dot: string
  title: string
  matterId: string
  matterTitle: string
  at: string
  isTask: boolean
  taskKind?: string
}

export function calendarEvents(cal: CaseCalendar): CaseEvent[] {
  const events: CaseEvent[] = [
    ...cal.hearings.map((h) => ({
      id: `h-${h.id}`, label: 'Hearing', dot: '#b7791f',
      title: h.purpose || 'Hearing', matterId: h.matter_id,
      matterTitle: h.matter_title, at: h.hearing_at, isTask: false,
    })),
    ...cal.tasks
      .filter((t) => t.due_at)
      .map((t) => ({
        id: `t-${t.id}`, label: TASK_KIND_LABEL[t.kind] ?? 'Task',
        dot: taskKindDot(t.kind), title: t.title, matterId: t.matter_id,
        matterTitle: t.matter_title, at: t.due_at as string,
        isTask: true, taskKind: t.kind,
      })),
  ]
  return events.sort((a, b) => a.at.localeCompare(b.at))
}

const selectCls =
  'rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-1.5 text-[13px] outline-none focus:border-stone-400'
const navBtnCls =
  'rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-1.5 text-[13px] font-medium text-stone-600 dark:text-stone-300 hover:text-ink hover:border-stone-300 transition-colors inline-flex items-center gap-1'

export default function CaseManagementPage({ open }: { open: (id: string) => void }) {
  const [tab, setTab] = useState<Tab>('Cases')
  const [court, setCourt] = useState('')
  const [stage, setStage] = useState('')
  const [responsible, setResponsible] = useState('')
  const [dueOnOrBefore, setDueOnOrBefore] = useState('')
  const [includeClosed, setIncludeClosed] = useState(false)
  const [creating, setCreating] = useState(false)

  // Unfiltered list feeds the filter options; the filtered list is a
  // second query only while a filter is actually set.
  const all = useQuery({
    queryKey: ['cases', 'all', includeClosed],
    queryFn: () => casesApi.list({ include_closed: includeClosed || undefined }),
    enabled: tab === 'Cases',
  })
  const hasFilters = !!(court || stage || responsible || dueOnOrBefore)
  const filtered = useQuery({
    queryKey: ['cases', court, stage, responsible, dueOnOrBefore, includeClosed],
    queryFn: () => casesApi.list({
      include_closed: includeClosed || undefined,
      court: court || undefined,
      stage: stage || undefined,
      responsible: responsible || undefined,
      // "Due on or before <date>" in IST = due_before the next IST midnight.
      due_before: dueOnOrBefore
        ? new Date(new Date(`${dueOnOrBefore}T00:00:00+05:30`).getTime() + 86_400_000).toISOString()
        : undefined,
    }),
    enabled: tab === 'Cases' && hasFilters,
  })
  const reminders = useQuery({
    queryKey: ['case-reminders', includeClosed],
    queryFn: () => casesApi.reminders(includeClosed || undefined),
    enabled: tab === 'Cases',
  })
  const { data: spaces, isLoading: spacesLoading } = useQuery({
    queryKey: ['spaces'], queryFn: spacesApi.list,
  })

  const cases = hasFilters ? filtered.data : all.data
  const isLoading = hasFilters ? filtered.isLoading : all.isLoading
  const error = hasFilters ? filtered.error : all.error
  const paged = usePagination(cases ?? [], 10)
  const { setPage } = paged
  // A filter change starts again at page 1, never a stale page.
  useEffect(() => { setPage(1) }, [court, stage, responsible, dueOnOrBefore, includeClosed, setPage])

  const distinct = (pick: (c: NonNullable<typeof all.data>[number]) => string | null | undefined) =>
    [...new Set((all.data ?? []).map(pick).filter((v): v is string => !!v))].sort((a, b) => a.localeCompare(b))
  const courts = distinct((c) => c.court)
  const stages = distinct((c) => c.stage)
  // Responsible is a user id; Space memberships give it a face
  // (email). Only editors/owners can be responsible (viewers are
  // read-only; the server refuses them too), so the filter lists
  // only them.
  const memberEmail = new Map((spaces ?? []).flatMap((s) => s.members.map((m) => [m.user_id, m.email] as const)))
  const responsibleIds = [...new Map(
    (spaces ?? []).flatMap((s) => s.members)
      .filter((m) => m.role === 'editor' || m.role === 'owner')
      .map((m) => [m.user_id, m.email] as const),
  ).keys()].sort((a, b) => (memberEmail.get(a) ?? a).localeCompare(memberEmail.get(b) ?? b))
  const responsibleName = (id?: string | null) => (id ? memberEmail.get(id) ?? id : '—')

  const clearFilters = () => { setCourt(''); setStage(''); setResponsible(''); setDueOnOrBefore('') }

  return (
    <div className="w-full px-6 py-8">
      <div className="flex flex-wrap items-start gap-3">
        <h1 className="font-display text-[2rem] tracking-tight flex-1">Case Management</h1>
        <button
          onClick={() => setCreating((v) => !v)}
          className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium inline-flex items-center gap-1.5"
        >
          <Plus size={14} /> New case
        </button>
      </div>
      {creating && (
        <NewCaseForm spaces={spaces ?? []} open={open} close={() => setCreating(false)} />
      )}
      <p className="text-stone-500 dark:text-stone-400 mt-1.5 text-[15px] max-w-xl">
        Your practice at a glance — every case is its workspace, with its
        hearings, deadlines and documents already inside.
      </p>

      <div className="mt-6 flex gap-1 border-b border-stone-200 dark:border-white/10 overflow-x-auto">
        {TABS.map((t) => (
          <button
            key={t}
            onClick={() => setTab(t)}
            aria-pressed={tab === t}
            className={`px-3.5 py-2 text-[14px] whitespace-nowrap border-b-2 -mb-px transition-colors ${
              tab === t
                ? 'border-ink text-ink dark:text-[#f4f2ee] font-medium'
                : 'border-transparent text-stone-500 dark:text-stone-400 hover:text-ink'
            }`}
          >
            {t}
          </button>
        ))}
        {/* One Show-closed toggle governs Cases, Calendar, Tasks
            and reminders alike (I8 consistency); Clients has no
            closed state, Workload counts open work only and
            Outstanding is balances due, so it is not shown there. */}
        {tab !== 'Clients' && tab !== 'Workload' && tab !== 'Outstanding' && tab !== 'Reports' && tab !== 'Court lookup' && (
        <label className="ml-auto flex items-center gap-1.5 text-[13px] text-stone-500 dark:text-stone-400 pb-2">
          <input
            type="checkbox" checked={includeClosed}
            onChange={(e) => setIncludeClosed(e.target.checked)}
          />
          Show closed
        </label>
        )}
      </div>

      {tab === 'Calendar' && <CalendarTab open={open} includeClosed={includeClosed} />}
      {tab === 'Tasks' && <TasksTab open={open} includeClosed={includeClosed} />}
      {tab === 'Clients' && <ClientsTab spaces={spaces ?? []} open={open} />}
      {tab === 'Workload' && <WorkloadTab spaces={spaces ?? []} />}
      {tab === 'Outstanding' && <OutstandingTab spaces={spaces ?? []} spacesLoading={spacesLoading} open={open} />}
      {tab === 'Reports' && <ReportsTab spaces={spaces ?? []} />}
      {tab === 'Court lookup' && <div className="mt-6"><CourtSelector /></div>}

      {tab === 'Cases' && (
        <>
          <Reminders
            reminders={reminders.data} error={reminders.error}
            isLoading={reminders.isLoading} open={open}
          />

          <div className="mt-8 flex items-center gap-2 flex-wrap">
            <h2 className="font-display text-xl tracking-tight mr-2">Cases</h2>
            <select value={court} onChange={(e) => setCourt(e.target.value)} className={selectCls} aria-label="Filter by court">
              <option value="">All courts</option>
              {courts.map((c) => <option key={c} value={c}>{c}</option>)}
            </select>
            <select value={stage} onChange={(e) => setStage(e.target.value)} className={selectCls} aria-label="Filter by stage">
              <option value="">All stages</option>
              {stages.map((s) => <option key={s} value={s}>{s}</option>)}
            </select>
            <select value={responsible} onChange={(e) => setResponsible(e.target.value)} className={selectCls} aria-label="Filter by responsible person">
              <option value="">Anyone responsible</option>
              {responsibleIds.map((id) => <option key={id} value={id}>{responsibleName(id)}</option>)}
            </select>
            <label className="flex items-center gap-1.5 text-[13px] text-stone-500 dark:text-stone-400">
              Due on or before
              <input
                type="date" value={dueOnOrBefore} onChange={(e) => setDueOnOrBefore(e.target.value)}
                className={selectCls} aria-label="Due on or before"
              />
            </label>
            {hasFilters && (
              <button onClick={clearFilters} className="text-[12.5px] text-stone-500 dark:text-stone-400 hover:text-ink underline underline-offset-2">
                Clear filters
              </button>
            )}
          </div>

          <div className="mt-4">
            {isLoading ? (
              <Spinner label="Loading cases…" />
            ) : error ? (
              <EmptyState title="Cases unavailable" hint={(error as Error).message} />
            ) : !cases || cases.length === 0 ? (
              hasFilters ? (
                <EmptyState title="No cases match" hint="Try different filters, or clear them to see every case." />
              ) : (
                <EmptyState
                  title="No cases yet"
                  hint="A workspace in a space appears here once it carries case details, a hearing or a task."
                />
              )
            ) : (
              <>
                <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-x-auto">
                  <table className="w-full text-[13.5px]">
                    <thead>
                      <tr className="text-left text-meta text-stone-500 dark:text-stone-400 border-b border-stone-200 dark:border-white/10">
                        <th className="px-5 py-3 font-medium">Case</th>
                        <th className="px-5 py-3 font-medium">Court</th>
                        <th className="px-5 py-3 font-medium">Stage</th>
                        <th className="px-5 py-3 font-medium">Next hearing</th>
                        <th className="px-5 py-3 font-medium">Open tasks</th>
                        <th className="px-5 py-3 font-medium">Responsible</th>
                      </tr>
                    </thead>
                    <tbody>
                      {paged.pageItems.map((c) => (
                        <tr
                          key={c.id}
                          onClick={() => open(c.id)}
                          className="border-b border-stone-100 dark:border-white/10 last:border-0 cursor-pointer hover:bg-stone-50 dark:hover:bg-white/5 transition-colors"
                        >
                          <td className="px-5 py-3">
                            {/* Title cell is a real button so the row is
                                keyboard-operable, not mouse-only. */}
                            <button
                              onClick={(e) => { e.stopPropagation(); open(c.id) }}
                              className="text-left rounded-lex focus:outline-none focus-visible:ring-2 focus-visible:ring-stone-400"
                              aria-label={`Open case ${c.title}`}
                            >
                              <span className="block font-medium text-ink dark:text-[#f4f2ee]">{c.title}</span>
                              <span className="block text-[12px] text-stone-500 dark:text-stone-400">
                                {[c.case_number, c.cnr, c.client].filter(Boolean).join(' · ') || '—'}
                              </span>
                            </button>
                          </td>
                          <td className="px-5 py-3">
                            {c.court ?? '—'}
                            {c.bench && <p className="text-[12px] text-stone-500 dark:text-stone-400">{c.bench}</p>}
                          </td>
                          <td className="px-5 py-3">{c.stage ?? '—'}</td>
                          <td className="px-5 py-3 whitespace-nowrap">
                            {c.next_hearing_at ? fmtIst(c.next_hearing_at) : '—'}
                            {c.next_hearing?.purpose && (
                              <p className="text-[12px] text-stone-500 dark:text-stone-400">{c.next_hearing.purpose}</p>
                            )}
                          </td>
                          <td className="px-5 py-3 tabular-nums">{c.open_task_count}</td>
                          <td className="px-5 py-3">{responsibleName(c.responsible_user_id)}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
                <Pager page={paged.page} pages={paged.pages} from={paged.from} to={paged.to} total={paged.total} onPage={paged.setPage} />
              </>
            )}
          </div>
        </>
      )}
    </div>
  )
}


const emptyCase = {
  title: '', client: '', space_id: '', new_space: '',
  case_number: '', cnr: '', court: '', bench: '', case_type: '',
  stage: '', filing_date: '', responsible_user_id: '',
}

/** New case in one flow: Workspace (in a Space the caller can
 *  edit, or a new Space) + case fields, then open the case.
 *  Sequential existing APIs; if the case-field PATCH fails the
 *  workspace exists and is opened so nothing typed is lost. */
function NewCaseForm({ spaces, open, close }: {
  spaces: Space[]; open: (id: string) => void; close: () => void
}) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const myId = useAuth((s) => s.user?.id)
  const [form, setForm] = useState(emptyCase)
  // Court/bench/case type come from registry dropdowns, not
  // free text; manual entry only via the Other toggle (court
  // not in registry) or if the registry is unavailable.
  const [cascade, setCascade] = useState<CascadeCodes>(emptyCascade)
  const [manualCourt, setManualCourt] = useState(false)
  const onCnr = async (raw: string) => {
    setForm((f) => ({ ...f, cnr: raw }))
    const normalised = normaliseCnr(raw)
    if (!normalised || manualCourt) return
    const hit = await courtRegistryApi.detectCnr(normalised).catch(() => null)
    if (hit) {
      setCascade({ family: hit.family, court: hit.court, bench: hit.bench ?? '', caseType: '' })
    }
  }
  const set = (k: keyof typeof form) => (e: { target: { value: string } }) =>
    setForm((f) => ({ ...f, [k]: e.target.value }))
  // G4 auto-lookup: cascade + case number/year (or a CNR) looks
  // the case up and prefills everything found into empty fields;
  // typed text always wins, manual entry always remains. On
  // create, parties/proposal/sync-watch import via add-to-workspace.
  const [lookup, setLookup] = useState<CourtCaseDetail | null>(null)
  const [lookupMsg, setLookupMsg] = useState('')
  const [lookingUp, setLookingUp] = useState(false)
  const [duplicate, setDuplicate] = useState<{ matter_id: string; title: string } | null>(null)
  useEffect(() => {
    if (manualCourt || !lookupReady(cascade, form.case_number, form.cnr)) return
    const { number, year, caseType: typedType } = parseCaseNumberInput(form.case_number)
    const cnr = normaliseCnr(form.cnr) ?? undefined
    const sig = [cascade.court, cascade.bench, cascade.caseType, number, year, cnr].join('|')
    const t = setTimeout(async () => {
      setLookingUp(true)
      try {
        const detail = await courtCasesApi.lookup({
          court: cascade.court || undefined,
          bench: cascade.bench || undefined,
          case_type: cascade.caseType || typedType || undefined,
          number: number || undefined, year, cnr,
        })
        setLookup(detail)
        const { fields, applied } = mergePrefill(form, detail.prefill)
        if (!fields.title.trim() && detail.prefill.case_number) {
          fields.title = detail.prefill.case_number
        }
        setForm((f) => ({ ...f, ...fields }))
        if (detail.prefill.family) {
          setCascade({
            family: detail.prefill.family,
            court: detail.prefill.court_code,
            bench: detail.prefill.bench_code ?? '',
            caseType: detail.prefill.case_type ?? cascade.caseType,
          })
        }
        setLookupMsg(detail.prefill.stub
          ? 'Not found yet — creating this case makes a tracked stub with sync watch + alerts. Manual entry below always works.'
          : `Found (${detail.prefill.provenance_label})${applied.length ? ` — prefilled ${applied.join(', ')}` : ''}.`)
        void sig
      } catch (e) {
        setLookup(null)
        setLookupMsg(`Lookup: ${(e as Error).message} Manual entry below always works.`)
      } finally { setLookingUp(false) }
    }, 700)
    return () => clearTimeout(t)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [cascade, form.case_number, form.cnr, manualCourt])
  useEffect(() => {
    setDuplicate(null)
    if (!lookup || !form.space_id) return
    let live = true
    courtCasesApi.workspaceCheck(lookup.case.canonical_key, form.space_id)
      .then((c) => { if (live) setDuplicate(c.duplicate) })
      .catch(() => {})
    return () => { live = false }
  }, [lookup, form.space_id])
  const writable = spaces.filter((s) =>
    s.members.some((m) => m.user_id === myId && (m.role === 'owner' || m.role === 'editor')))
  const chosen = writable.find((s) => s.id === form.space_id)
  const responsibleOptions = (chosen?.members ?? [])
    .filter((m) => m.role === 'editor' || m.role === 'owner')
  const field = (label: string, k: keyof typeof form, placeholder = '', type = 'text') => (
    <label className="block">
      <span className={labelCls}>{label}</span>
      <input type={type} value={form[k]} onChange={set(k)} placeholder={placeholder} className={inputCls} />
    </label>
  )

  const create = useMutation({
    mutationFn: async () => {
      const space = form.new_space.trim()
        ? await spacesApi.create(form.new_space.trim())
        : chosen
      if (!space) throw new Error('Choose a space (or name a new one) first')
      const matter = await mattersApi.create(
        form.title.trim(), form.client.trim(), form.case_type.trim() || 'Case', '', space.id,
      )
      try {
        await mattersApi.update(matter.id, {
          expected_updated_at: matter.updated_at,
          case_number: form.case_number.trim() || null,
          cnr: form.cnr.trim() || null,
          court: form.court.trim() || null,
          bench: form.bench.trim() || null,
          case_type: form.case_type.trim() || null,
          stage: form.stage.trim() || null,
          filing_date: form.filing_date ? istToUtc(form.filing_date) : null,
          responsible_user_id: form.responsible_user_id || null,
        })
      } catch (e) {
        // Workspace exists; open it and say what did not save.
        qc.invalidateQueries({ queryKey: ['spaces'] })
        qc.invalidateQueries({ queryKey: ['matters'] })
        toast('error', `Workspace created, but case details did not save: ${(e as Error).message}`)
        open(matter.id)
        return null
      }
      if (lookup) {
        try {
          const receipt = await courtCasesApi.addToWorkspace(
            lookup.case.canonical_key, { matter_id: matter.id })
          toast('success', receiptLines(receipt).join(' '))
        } catch (e) {
          toast('error', `Case created, but court import did not finish: ${(e as Error).message}`)
        }
      }
      return matter
    },
    onSuccess: (matter) => {
      if (!matter) return
      qc.invalidateQueries({ queryKey: ['spaces'] })
      qc.invalidateQueries({ queryKey: ['matters'] })
      qc.invalidateQueries({ queryKey: ['cases'] })
      toast('success', 'Case created')
      close()
      open(matter.id)
    },
    onError: (e) => toast('error', (e as Error).message),
  })

  return (
    <div className="mt-6 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-5 py-4">
      <p className={labelCls}>New case — workspace + case details in one flow</p>
      <div className="grid sm:grid-cols-2 gap-4 mt-3">
        {field('Case title *', 'title', 'e.g. Verma v. State of UP')}
        {field('Client', 'client', 'Client name')}
        <label className="block">
          <span className={labelCls}>Space *</span>
          <select
            value={form.space_id}
            onChange={(e) => setForm((f) => ({ ...f, space_id: e.target.value, new_space: '', responsible_user_id: '' }))}
            className={inputCls}
          >
            <option value="">Choose a space…</option>
            {writable.map((s) => <option key={s.id} value={s.id}>{s.name}</option>)}
          </select>
        </label>
        <label className="block">
          <span className={labelCls}>…or a new space</span>
          <input
            value={form.new_space}
            onChange={(e) => setForm((f) => ({ ...f, new_space: e.target.value, space_id: '', responsible_user_id: '' }))}
            placeholder="e.g. Verma litigation team" className={inputCls}
          />
        </label>
        {field('Case number', 'case_number', 'e.g. CS/123/2026')}
        <label className="block">
          <span className={labelCls}>CNR</span>
          <input
            value={form.cnr}
            onChange={(e) => void onCnr(e.target.value)}
            placeholder="16-character CNR — court auto-detected"
            className={`${inputCls} font-mono`}
          />
        </label>
        {!manualCourt && (
          <div className="sm:col-span-2">
            <CourtCascade
              value={cascade}
              onChange={setCascade}
              onResolve={(names) => {
                if (!cascade.court) return
                setForm((f) => ({ ...f, ...matterFieldsFromSelection(names) }))
              }}
            />
            <button
              type="button"
              onClick={() => setManualCourt(true)}
              className="mt-2 text-[13px] text-stone-500 dark:text-stone-400 underline underline-offset-2"
            >
              Court not listed? Enter manually
            </button>
          </div>
        )}
        {manualCourt && (
          <>
            {field('Court', 'court', 'e.g. Delhi High Court')}
            {field('Bench', 'bench', 'e.g. Court 12, Justice …')}
            {field('Case type', 'case_type', 'e.g. Writ petition')}
            <div className="flex items-end">
              <button
                type="button"
                onClick={() => setManualCourt(false)}
                className="text-[13px] text-stone-500 dark:text-stone-400 underline underline-offset-2"
              >
                Use court dropdowns instead
              </button>
            </div>
          </>
        )}
        {field('Stage', 'stage', 'e.g. Arguments, Evidence, Admission')}
        {field('Filing date', 'filing_date', '', 'date')}
        <label className="block">
          <span className={labelCls}>Responsible</span>
          <select value={form.responsible_user_id} onChange={set('responsible_user_id')} className={inputCls}>
            <option value="">No one assigned</option>
            {responsibleOptions.map((m) => (
              <option key={m.user_id} value={m.user_id}>{m.email}</option>
            ))}
          </select>
        </label>
      </div>
      {(lookingUp || lookupMsg) && (
        <p className="mt-3 rounded-lex bg-stone-50 px-3 py-2 text-[13px] dark:bg-white/5">
          {lookingUp ? 'Looking up the case…' : lookupMsg}
        </p>
      )}
      {duplicate && (
        <p className="mt-2 rounded-lex bg-amber-50 px-3 py-2 text-[13px] dark:bg-amber-950/30">
          Already in this Space: <strong>{duplicate.title}</strong>.{' '}
          <button type="button" className="underline underline-offset-2"
            onClick={() => open(duplicate.matter_id)}>
            Open it instead
          </button>{' '}
          or choose another Space.
        </p>
      )}
      {lookup && (
        <details className="mt-3" open={lookup.prefill.stub}>
          <summary className="cursor-pointer text-[13.5px] font-semibold">
            What we found — per-field source / missing, and fallback options
          </summary>
          <PrefillTable prefill={lookup.prefill} />
          <div className="mt-3">
            <FallbackPanel steps={lookup.fallback} />
          </div>
        </details>
      )}
      <div className="flex gap-2 mt-4">
        <button
          onClick={() => create.mutate()}
          disabled={create.isPending || !!duplicate || !form.title.trim() || (!form.space_id && !form.new_space.trim())}
          className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40"
        >
          {create.isPending ? 'Creating…' : 'Create case'}
        </button>
        <button onClick={close} className={navBtnCls}>Cancel</button>
      </div>
    </div>
  )
}

/** One event row, shared by the Calendar list and the Tasks tab. */
function EventRow({ e, open, tag }: { e: CaseEvent; open: (id: string) => void; tag?: string }) {
  return (
    <button
      onClick={() => open(e.matterId)}
      className="w-full flex items-center gap-3 px-5 py-3 text-left border-b border-stone-100 dark:border-white/10 last:border-0 hover:bg-stone-50 dark:hover:bg-white/5 transition-colors"
    >
      <span className="w-1.5 h-1.5 rounded-full shrink-0" style={{ background: e.dot }} />
      <span className="min-w-0 flex-1">
        <span className={`text-[13.5px] font-medium ${e.taskKind === 'limitation' ? 'text-[#a02c2c]' : 'text-ink dark:text-[#f4f2ee]'}`}>
          {e.label} — {e.title}
        </span>
        <span className="block text-[12px] text-stone-500 dark:text-stone-400 truncate">{e.matterTitle}</span>
      </span>
      <span className="text-right shrink-0">
        {tag && <span className="block text-[13px] font-medium text-[#a02c2c]">{tag}</span>}
        <span className="block text-[12px] text-stone-500 dark:text-stone-400">{fmtIst(e.at)} IST</span>
      </span>
    </button>
  )
}

/** Month grid (Mon–Sun, IST days) over hearings + open due tasks,
 *  with the month's events as a list below; clicking a day narrows
 *  the list to that day. */
function CalendarTab({ open, includeClosed }: { open: (id: string) => void; includeClosed: boolean }) {
  const today = istTodayKey()
  const [month, setMonth] = useState(() => today.slice(0, 7)) // YYYY-MM, IST
  const [selectedDay, setSelectedDay] = useState<string | null>(null)

  const firstKey = `${month}-01`
  // Monday on or before the 1st; 42 cells cover every month shape.
  const lead = (new Date(`${firstKey}T00:00:00Z`).getUTCDay() + 6) % 7
  const gridStart = addDaysKey(firstKey, -lead)
  const days = Array.from({ length: 42 }, (_, i) => addDaysKey(gridStart, i))
  const from = istDayStartIso(gridStart)
  const to = istDayEndIso(days[41])
  const cal = useQuery({
    queryKey: ['cases', 'calendar', from, to, includeClosed],
    queryFn: () => casesApi.calendar(from, to, { include_closed: includeClosed || undefined }),
  })
  const events = cal.data ? calendarEvents(cal.data) : []
  const byDay = new Map<string, CaseEvent[]>()
  for (const e of events) {
    const k = istDayKey(e.at)
    byDay.set(k, [...(byDay.get(k) ?? []), e])
  }
  const listed = selectedDay
    ? events.filter((e) => istDayKey(e.at) === selectedDay)
    : events.filter((e) => istDayKey(e.at).startsWith(month))
  const monthLabel = new Date(`${firstKey}T00:00:00Z`).toLocaleDateString('en-IN', {
    timeZone: 'UTC', month: 'long', year: 'numeric',
  })
  const moveMonth = (delta: number) => {
    const d = new Date(`${firstKey}T00:00:00Z`)
    d.setUTCMonth(d.getUTCMonth() + delta)
    setMonth(d.toISOString().slice(0, 7))
    setSelectedDay(null)
  }

  return (
    <div className="mt-6">
      <div className="flex items-center gap-2 flex-wrap">
        <h2 className="font-display text-xl tracking-tight mr-2">{monthLabel}</h2>
        <button onClick={() => moveMonth(-1)} className={navBtnCls} aria-label="Previous month">
          <ChevronLeft size={13} /> Prev
        </button>
        <button
          onClick={() => { setMonth(today.slice(0, 7)); setSelectedDay(null) }}
          className={navBtnCls}
        >
          Today
        </button>
        <button onClick={() => moveMonth(1)} className={navBtnCls} aria-label="Next month">
          Next <ChevronRight size={13} />
        </button>
        <span className="text-[12.5px] text-stone-400 dark:text-stone-500 ml-1">
          Hearings and open due tasks, IST. Click a day to narrow the list.
        </span>
      </div>

      {cal.isLoading ? (
        <Spinner label="Loading calendar…" />
      ) : cal.error ? (
        <EmptyState title="Calendar unavailable" hint={(cal.error as Error).message} />
      ) : (
        <>
          <div className="mt-4 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-hidden">
            <div className="grid grid-cols-7 border-b border-stone-200 dark:border-white/10">
              {['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun'].map((d) => (
                <div key={d} className="px-2 py-2 text-[12px] font-medium text-stone-500 dark:text-stone-400 text-center">{d}</div>
              ))}
            </div>
            <div className="grid grid-cols-7">
              {days.map((day) => {
                const dayEvents = byDay.get(day) ?? []
                const inMonth = day.startsWith(month)
                return (
                  <div
                    key={day}
                    onClick={() => setSelectedDay(selectedDay === day ? null : day)}
                    className={`min-h-[92px] border-b border-r border-stone-100 dark:border-white/10 p-1.5 cursor-pointer ${
                      selectedDay === day ? 'bg-stone-100/80 dark:bg-white/10' : 'hover:bg-stone-50 dark:hover:bg-white/5'
                    } ${inMonth ? '' : 'opacity-40'}`}
                  >
                    <button
                      onClick={(e) => { e.stopPropagation(); setSelectedDay(selectedDay === day ? null : day) }}
                      aria-label={`Show ${day}`}
                      aria-pressed={selectedDay === day}
                      className={`text-[12.5px] tabular-nums rounded-full w-6 h-6 inline-flex items-center justify-center focus:outline-none focus-visible:ring-2 focus-visible:ring-stone-400 ${
                        day === today ? 'bg-ink text-ivory font-medium' : 'text-stone-600 dark:text-stone-300'
                      }`}
                    >
                      {Number(day.slice(8))}
                    </button>
                    <div className="mt-1 space-y-1">
                      {dayEvents.slice(0, 3).map((e) => (
                        <button
                          key={e.id}
                          onClick={(ev) => { ev.stopPropagation(); open(e.matterId) }}
                          title={`${e.label} — ${e.title} · ${e.matterTitle} · ${fmtIst(e.at)} IST`}
                          className="w-full flex items-center gap-1.5 rounded-lex bg-stone-100 dark:bg-white/10 px-1.5 py-0.5 text-left text-[11.5px] leading-tight hover:bg-stone-200 dark:hover:bg-white/15 transition-colors"
                        >
                          <span className="w-1.5 h-1.5 rounded-full shrink-0" style={{ background: e.dot }} />
                          <span className={`truncate ${e.taskKind === 'limitation' ? 'text-[#a02c2c] font-medium' : ''}`}>
                            {e.label}: {e.title}
                          </span>
                        </button>
                      ))}
                      {dayEvents.length > 3 && (
                        <p className="text-[11px] text-stone-400 dark:text-stone-500 px-1">+{dayEvents.length - 3} more</p>
                      )}
                    </div>
                  </div>
                )
              })}
            </div>
          </div>

          <div className="mt-6 flex items-center gap-2 flex-wrap">
            <h3 className="font-display text-lg tracking-tight">
              {selectedDay
                ? new Date(istDayStartIso(selectedDay)).toLocaleDateString('en-IN', {
                    timeZone: 'Asia/Kolkata', weekday: 'long', day: 'numeric', month: 'long', year: 'numeric',
                  })
                : `In ${monthLabel}`}
            </h3>
            {selectedDay && (
              <button
                onClick={() => setSelectedDay(null)}
                className="text-[12.5px] text-stone-500 dark:text-stone-400 hover:text-ink underline underline-offset-2"
              >
                Show whole month
              </button>
            )}
          </div>
          {listed.length === 0 ? (
            <EmptyState
              title={selectedDay ? 'Nothing on this day' : `Nothing scheduled in ${monthLabel}`}
              hint="Hearings and open tasks with a due date appear here."
            />
          ) : (
            <div className="mt-3 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-hidden">
              {listed.map((e) => <EventRow key={e.id} e={e} open={open} />)}
            </div>
          )}
        </>
      )}
    </div>
  )
}

/** Every open due task across cases, overdue first. This list
 *  (and the dashboard's) has no window: overdue tasks stay until
 *  done, past the reminders' 7-day catch-up. */
function TasksTab({ open, includeClosed }: { open: (id: string) => void; includeClosed: boolean }) {
  const today = istTodayKey()
  // tasks_only: open due tasks over all time, no hearings shipped.
  // Undated open tasks stay in their case's Tasks tab only.
  const from = istDayStartIso('1970-01-01')
  const to = istDayEndIso('2100-12-31')
  const cal = useQuery({
    queryKey: ['cases', 'tasks', from, to, includeClosed],
    queryFn: () => casesApi.calendar(from, to, {
      tasks_only: true, include_closed: includeClosed || undefined,
    }),
  })
  const tasks = (cal.data ? calendarEvents(cal.data) : []).filter((e) => e.isTask)
  const overdue = tasks.filter((e) => istDayKey(e.at) < today)
  const upcoming = tasks.filter((e) => istDayKey(e.at) >= today)

  const section = (title: string, rows: CaseEvent[], empty: string) => (
    <div className="mt-6">
      <h3 className="font-display text-lg tracking-tight">
        {title} <span className="text-stone-400 dark:text-stone-500 text-[14px] tabular-nums">{rows.length}</span>
      </h3>
      {rows.length === 0 ? (
        <p className="mt-2 text-[13px] text-stone-400 dark:text-stone-500">{empty}</p>
      ) : (
        <div className="mt-3 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-hidden">
          {rows.map((e) => (
            <EventRow key={e.id} e={e} open={open} tag={title === 'Overdue' ? 'Overdue' : undefined} />
          ))}
        </div>
      )}
    </div>
  )

  return (
    <div className="mt-6">
      <h2 className="font-display text-xl tracking-tight">Tasks</h2>
      <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1">
        Open tasks with a due date across every case, overdue first.
      </p>
      {cal.isLoading ? (
        <Spinner label="Loading tasks…" />
      ) : cal.error ? (
        <EmptyState title="Tasks unavailable" hint={(cal.error as Error).message} />
      ) : tasks.length === 0 ? (
        <EmptyState
          title="No open tasks with a due date."
          hint="Add a task, a deadline or a limitation date inside a case and it will appear here."
        />
      ) : (
        <>
          {section('Overdue', overdue, 'Nothing overdue.')}
          {section('Upcoming', upcoming, 'Nothing upcoming.')}
        </>
      )}
    </div>
  )
}

/** Due reminders as a plain list — today first, no inbox, nothing to mark read. */
function Reminders({ reminders, error, isLoading, open }: {
  reminders?: CaseReminder[]
  error: unknown
  isLoading: boolean
  open: (id: string) => void
}) {
  if (error) {
    return <p className="mt-6 text-[13px] text-[#a02c2c]">Reminders unavailable — {(error as Error).message}</p>
  }
  if (isLoading || !reminders) {
    return (
      <div className="mt-6">
        <h2 className="font-display text-xl tracking-tight">Reminders</h2>
        <Spinner label="Loading reminders…" />
      </div>
    )
  }
  // Label from the actual IST day (catch-up window: a 7d reminder
  // can be 3 days out; overdue is past due, still unhandled).
  const ruleLabel = (r: CaseReminder) => dueDayLabel(istDayKey(r.at), istTodayKey())
  const kindLabel = (r: CaseReminder) =>
    r.kind === 'hearing' ? 'Hearing' : TASK_KIND_LABEL[r.task_kind ?? ''] ?? 'Task'
  return (
    <div className="mt-6">
      <h2 className="font-display text-xl tracking-tight">Reminders</h2>
      {reminders.length === 0 ? (
        <p className="mt-2 text-[13px] text-stone-400 dark:text-stone-500">
          No reminders due. Reminders are in-app only — no email is sent.
        </p>
      ) : (
        <div className="mt-3 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-hidden">
          {reminders.map((r) => (
            <button
              key={r.id}
              onClick={() => open(r.matter_id)}
              className="w-full flex items-center gap-3 px-5 py-3 text-left border-b border-stone-100 dark:border-white/10 last:border-0 hover:bg-stone-50 dark:hover:bg-white/5 transition-colors"
            >
              <span
                className="w-1.5 h-1.5 rounded-full shrink-0"
                style={{ background: r.kind === 'hearing' ? '#b7791f' : taskKindDot(r.task_kind ?? 'task') }}
              />
              <span className="min-w-0 flex-1">
                <span className={`text-[13.5px] font-medium ${r.task_kind === 'limitation' ? 'text-[#a02c2c]' : 'text-ink dark:text-[#f4f2ee]'}`}>
                  {kindLabel(r)} — {r.title}
                </span>
                <span className="block text-[12px] text-stone-500 dark:text-stone-400 truncate">{r.matter_title}</span>
              </span>
              <span className="text-right shrink-0">
                <span className="block text-[13px] font-medium">{ruleLabel(r)}</span>
                <span className="block text-[12px] text-stone-500 dark:text-stone-400">{fmtIst(r.at)}</span>
              </span>
            </button>
          ))}
        </div>
      )}
    </div>
  )
}

const emptyClient = {
  space_id: '', name: '', kind: 'individual',
  email: '', phone: '', address: '', notes: '',
}

/** Clients across the caller's Spaces (Phase 2): list with linked
 *  cases, create/edit for editors and owners, delete for the Space
 *  owner only — viewers read. The API gate is the authority;
 *  hiding a button here is only courtesy. A client lives in one
 *  Space and cannot move; link cases from each case's Overview. */
function ClientsTab({ spaces, open }: { spaces: Space[]; open: (id: string) => void }) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const myId = useAuth((s) => s.user?.id)
  const clients = useQuery({ queryKey: ['clients'], queryFn: () => clientsApi.list() })
  const matters = useQuery({ queryKey: ['matters'], queryFn: mattersApi.list })
  const audit = useQuery({
    queryKey: ['space-activity', spaces.map((s) => s.id).join(',')],
    queryFn: async () => {
      const all = await Promise.all(spaces.map((s) => spaceActivityApi.list(s.id)))
      return all.flat().sort((a, b) => b.created_at.localeCompare(a.created_at)).slice(0, 20)
    },
    enabled: spaces.length > 0,
  })
  const [form, setForm] = useState(emptyClient)
  const [editing, setEditing] = useState<Client | null>(null)
  const [adding, setAdding] = useState(false)
  const [pendingDelete, setPendingDelete] = useState<Client | null>(null)
  const set = (k: keyof typeof form) => (e: { target: { value: string } }) =>
    setForm((f) => ({ ...f, [k]: e.target.value }))
  const closeForm = () => { setForm(emptyClient); setEditing(null); setAdding(false) }

  const roleIn = (spaceId: string) => spaceRole(spaces, spaceId, myId)
  const writable = spaces.filter((s) => canWriteClients(roleIn(s.id)))
  const spaceName = (id: string) => spaces.find((s) => s.id === id)?.name ?? id
  const invalidate = () => {
    for (const key of [['clients'], ['matters'], ['matter'], ['cases'], ['space-activity']]) {
      qc.invalidateQueries({ queryKey: key })
    }
  }

  const save = useMutation({
    mutationFn: () => {
      const body = {
        name: form.name.trim(), kind: form.kind,
        email: form.email.trim() || null,
        phone: form.phone.trim() || null,
        address: form.address.trim() || null,
        notes: form.notes.trim() || null,
      }
      return editing
        ? clientsApi.update(editing.id, { ...body, expected_updated_at: editing.updated_at })
        : clientsApi.create({ ...body, space_id: form.space_id })
    },
    onSuccess: () => {
      invalidate()
      toast('success', editing ? 'Client saved' : 'Client added')
      closeForm()
    },
    // 409: keep the typed form, refresh the editing snapshot so an
    // informed retry can land; the server's reason is shown plainly.
    onError: async (e) => {
      invalidate()
      if (editing) {
        try {
          const fresh = (await clientsApi.list()).find((c) => c.id === editing.id)
          if (fresh) setEditing(fresh)
        } catch { /* keep snapshot */ }
      }
      toast('error', (e as Error).message)
    },
  })
  const remove = useMutation({
    mutationFn: (c: Client) => clientsApi.remove(c.id, c.updated_at),
    onSuccess: () => {
      invalidate(); setPendingDelete(null); toast('success', 'Client deleted')
    },
    onError: async (e) => {
      invalidate()
      if (pendingDelete) {
        try {
          const fresh = (await clientsApi.list()).find((c) => c.id === pendingDelete.id)
          if (fresh) setPendingDelete(fresh)
        } catch { /* keep */ }
      }
      toast('error', (e as Error).message)
    },
  })

  const field = (label: string, node: ReactNode) => (
    <label className="block">
      <span className={labelCls}>{label}</span>
      {node}
    </label>
  )

  const clientForm = (
    <div className={cardCls}>
      <p className={labelCls}>{editing ? 'Edit client' : 'Add client'}</p>
      <div className="grid sm:grid-cols-2 gap-4 mt-3">
        {field('Name *', (
          <input value={form.name} onChange={set('name')} className={inputCls} placeholder="Client name" />
        ))}
        {field('Kind', (
          <select value={form.kind} onChange={set('kind')} className={inputCls}>
            <option value="individual">Individual</option>
            <option value="company">Company</option>
          </select>
        ))}
        {editing
          ? field('Space', (
            <input value={spaceName(editing.space_id)} disabled className={inputCls} />
          ))
          : field('Space *', (
            <select value={form.space_id} onChange={set('space_id')} className={inputCls}>
              <option value="">Choose a space…</option>
              {writable.map((s) => <option key={s.id} value={s.id}>{s.name}</option>)}
            </select>
          ))}
        {field('Email', (
          <input type="email" value={form.email} onChange={set('email')} className={inputCls} placeholder="client@example.in" />
        ))}
        {field('Phone', (
          <input value={form.phone} onChange={set('phone')} className={inputCls} placeholder="+91 …" />
        ))}
        {field('Address', (
          <input value={form.address} onChange={set('address')} className={inputCls} />
        ))}
        <label className="block sm:col-span-2">
          <span className={labelCls}>Notes</span>
          <textarea value={form.notes} onChange={set('notes')} rows={2} className={inputCls} />
        </label>
      </div>
      {editing && (
        <p className="mt-3 text-[12px] text-stone-500 dark:text-stone-400">
          A client cannot move to another Space.
        </p>
      )}
      <div className="flex gap-2 mt-4">
        <button
          onClick={() => save.mutate()}
          disabled={save.isPending || !form.name.trim() || (!editing && !form.space_id)}
          className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40"
        >
          {save.isPending ? 'Saving…' : 'Save client'}
        </button>
        <button onClick={closeForm} className={navBtnCls}>Cancel</button>
      </div>
    </div>
  )

  const rows = [...(clients.data ?? [])].sort((a, b) => a.name.localeCompare(b.name))
  const pendingLinked = pendingDelete
    ? linkedCases(pendingDelete.id, matters.data ?? []).length
    : 0

  return (
    <div className="mt-6">
      <div className="flex items-center gap-2 flex-wrap">
        <h2 className="font-display text-xl tracking-tight mr-2">Clients</h2>
        {writable.length > 0 && !adding && !editing && (
          <button
            onClick={() => {
              setAdding(true)
              setForm({ ...emptyClient, space_id: writable[0].id })
            }}
            className={`${navBtnCls} flex items-center gap-1.5`}
          >
            <Plus size={13} /> Add client
          </button>
        )}
      </div>
      <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1">
        One client, many cases. Link a case to its client from the case's Overview tab.
      </p>
      {writable.length === 0 && (
        <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-2">
          {spaces.length > 0
            ? 'You have view-only access in your Spaces — an editor or the Space owner can add and edit clients, and only the owner can delete one.'
            : 'Clients live in a Space. Create a case first (that creates its Space), then add clients here.'}
        </p>
      )}
      {matters.error && (
        <p className="mt-2 text-[13px] text-[#a02c2c]">
          Linked cases unavailable — {(matters.error as Error).message}
        </p>
      )}

      {adding && <div className="mt-4">{clientForm}</div>}

      <div className="mt-4">
        {clients.isLoading ? (
          <Spinner label="Loading clients…" />
        ) : clients.error ? (
          <EmptyState title="Clients unavailable" hint={(clients.error as Error).message} />
        ) : rows.length === 0 ? (
          <EmptyState
            title="No clients yet"
            hint={writable.length > 0
              ? 'Add a client, then link cases to it from each case’s Overview.'
              : 'Clients added by an editor or the Space owner will appear here.'}
          />
        ) : (
          <div className="space-y-2">
            {rows.map((c) => {
              if (editing?.id === c.id) return <div key={c.id}>{clientForm}</div>
              const linked = linkedCases(c.id, matters.data ?? [])
              const role = roleIn(c.space_id)
              return (
                <div key={c.id} className={`${cardCls} flex gap-3`}>
                  <div className="min-w-0 flex-1">
                    <p className="text-[14px] font-medium">
                      {c.name}
                      <span className="ml-2 text-[11px] font-medium text-stone-400 dark:text-stone-500">
                        {c.kind === 'company' ? 'Company' : 'Individual'} · {spaceName(c.space_id)}
                      </span>
                    </p>
                    {(c.email || c.phone) && (
                      <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-0.5">
                        {[c.email, c.phone].filter(Boolean).join(' · ')}
                      </p>
                    )}
                    {c.address && (
                      <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-0.5">{c.address}</p>
                    )}
                    {c.notes && <p className="text-[13px] mt-1">{c.notes}</p>}
                    <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1.5">
                      {linked.length === 0
                        ? 'No linked cases'
                        : <>Linked cases:{' '}
                            {linked.map((m, i) => (
                              <span key={m.id}>
                                {i > 0 && ', '}
                                <button
                                  onClick={() => open(m.id)}
                                  className="underline underline-offset-2 hover:text-ink"
                                >
                                  {m.title}
                                </button>
                              </span>
                            ))}
                          </>}
                    </p>
                  </div>
                  {(canWriteClients(role) || canDeleteClients(role)) && (
                    <span className="flex items-start gap-1 shrink-0">
                      {canWriteClients(role) && (
                        <button
                          title="Edit client" className={iconBtn}
                          onClick={() => {
                            setEditing(c); setAdding(false)
                            setForm({
                              space_id: c.space_id, name: c.name, kind: c.kind,
                              email: c.email ?? '', phone: c.phone ?? '',
                              address: c.address ?? '', notes: c.notes ?? '',
                            })
                          }}
                        >
                          <Pencil size={14} />
                        </button>
                      )}
                      {canDeleteClients(role) && (
                        <button
                          title="Delete client" className={`${iconBtn} hover:text-[#a02c2c]`}
                          onClick={() => setPendingDelete(c)}
                        >
                          <Trash2 size={14} />
                        </button>
                      )}
                    </span>
                  )}
                </div>
              )
            })}
          </div>
        )}
      </div>

      {(audit.data?.length ?? 0) > 0 && (
        <div className="mt-8">
          <h3 className="font-display text-lg tracking-tight">Client &amp; Space activity</h3>
          <div className="space-y-1.5 mt-3">
            {audit.data!.map((e) => (
              <p key={e.id} className="text-[13px] text-stone-500 dark:text-stone-400">
                <span className="text-ink dark:text-[#f4f2ee] font-medium">{e.title}</span>
                {e.detail ? ` — ${e.detail}` : ''} · {e.user_email} · {fmtIst(e.created_at)}
              </p>
            ))}
          </div>
        </div>
      )}

      {pendingDelete && (
        <ConfirmDialog
          title="Delete this client permanently?"
          body={pendingLinked > 0
            ? `${pendingDelete.name} is linked to ${pendingLinked} workspace(s). The delete will be refused until they are unlinked (case Overview → Client → No client).`
            : `${pendingDelete.name} will be removed for good.`}
          busy={remove.isPending}
          onConfirm={() => remove.mutate(pendingDelete)}
          onCancel={() => setPendingDelete(null)}
        />
      )}
    </div>
  )
}

/** Per-member workload (Phase 2): open cases responsible for,
 *  hearings this IST week (Mon–Sun, Asia/Kolkata), overdue
 *  assigned tasks — per Space the caller belongs to. Assignment
 *  is editor/owner only, so viewers have no row; work with no
 *  valid assignee/responsible shows as Unassigned. */
function WorkloadTab({ spaces }: { spaces: Space[] }) {
  const [spaceId, setSpaceId] = useState('')
  const workload = useQuery({
    queryKey: ['case-workload', spaceId],
    queryFn: () => casesApi.workload(spaceId || undefined),
  })
  const rows = workload.data?.rows ?? []
  const weekLabel = workload.data
    ? `${fmtIst(workload.data.week_start)} – ${fmtIst(new Date(Date.parse(workload.data.week_end) - 86_400_000).toISOString())} (IST week, Mon–Sun)`
    : ''
  return (
    <div className="mt-6">
      <div className="flex items-center gap-2 flex-wrap">
        <h2 className="font-display text-xl tracking-tight mr-2">Workload</h2>
        {spaces.length > 1 && (
          <select value={spaceId} onChange={(e) => setSpaceId(e.target.value)}
            className={selectCls} aria-label="Filter workload by Space">
            <option value="">All my Spaces</option>
            {spaces.map((sp) => <option key={sp.id} value={sp.id}>{sp.name}</option>)}
          </select>
        )}
      </div>
      <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1">
        Open cases each member is responsible for, their hearings this
        week, and overdue tasks assigned to them.{weekLabel ? ` ${weekLabel}.` : ''}
      </p>
      <div className="mt-4">
        {workload.isLoading ? (
          <Spinner label="Loading workload…" />
        ) : workload.error ? (
          <EmptyState title="Workload unavailable" hint={(workload.error as Error).message} />
        ) : rows.length === 0 ? (
          <EmptyState
            title="No workload to show"
            hint="Workload covers Spaces you belong to. Create a case first (that creates its Space), then assign a responsible person and tasks."
          />
        ) : (
          <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-x-auto">
            <table className="w-full text-[13.5px]">
              <thead>
                <tr className="text-left text-meta text-stone-500 dark:text-stone-400 border-b border-stone-200 dark:border-white/10">
                  <th className="px-5 py-3 font-medium">Member</th>
                  <th className="px-5 py-3 font-medium">Space</th>
                  <th className="px-5 py-3 font-medium">Open cases</th>
                  <th className="px-5 py-3 font-medium">Hearings this week</th>
                  <th className="px-5 py-3 font-medium">Overdue tasks</th>
                </tr>
              </thead>
              <tbody>
                {rows.map((r) => (
                  <tr key={`${r.space_id}-${r.user_id ?? 'unassigned'}`}
                    className="border-b border-stone-100 dark:border-white/10 last:border-0">
                    <td className="px-5 py-3">
                      <span className="font-medium text-ink dark:text-[#f4f2ee]">
                        {r.email ?? 'Unassigned'}
                      </span>
                      {r.role && (
                        <span className="block text-[12px] text-stone-500 dark:text-stone-400 capitalize">
                          {r.role}
                        </span>
                      )}
                    </td>
                    <td className="px-5 py-3">{r.space_name}</td>
                    <td className="px-5 py-3 tabular-nums">{r.open_cases}</td>
                    <td className="px-5 py-3 tabular-nums">{r.hearings_this_week}</td>
                    <td className={`px-5 py-3 tabular-nums${r.overdue_tasks > 0 ? ' text-[#a02c2c] font-medium' : ''}`}>
                      {r.overdue_tasks}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </div>
  )
}

/** Reports (Phase 4 Task 17): cases by stage/court, hearings
 *  by IST month, fees billed vs collected — own Spaces only;
 *  money is null (hidden) without fee access. */
function ReportsTab({ spaces }: { spaces: Space[] }) {
  const [spaceId, setSpaceId] = useState('')
  const reports = useQuery({
    queryKey: ['case-reports', spaceId],
    queryFn: () => casesApi.reports(spaceId || undefined),
  })
  const data = reports.data
  const table = (title: string, rows: { label: string; count: number }[]) => (
    <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-hidden">
      <p className="px-5 py-3 text-[13px] font-medium border-b border-stone-200 dark:border-white/10">{title}</p>
      {rows.length === 0 ? (
        <p className="px-5 py-3 text-[13px] text-stone-500 dark:text-stone-400">Nothing yet.</p>
      ) : (
        <table className="w-full text-[13.5px]">
          <tbody>
            {rows.map((r) => (
              <tr key={r.label} className="border-b border-stone-100 dark:border-white/10 last:border-0">
                <td className="px-5 py-2.5">{r.label}</td>
                <td className="px-5 py-2.5 text-right tabular-nums">{r.count}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  )
  const monthLabel = (month: string) =>
    new Date(`${month}-01T00:00:00+05:30`).toLocaleDateString('en-IN', {
      timeZone: 'Asia/Kolkata', month: 'short', year: 'numeric',
    })
  return (
    <div className="mt-6">
      <div className="flex items-center gap-2 flex-wrap">
        <h2 className="font-display text-xl tracking-tight mr-2">Reports</h2>
        {spaces.length > 1 && (
          <select value={spaceId} onChange={(e) => setSpaceId(e.target.value)}
            className={selectCls} aria-label="Filter reports by Space">
            <option value="">All my Spaces</option>
            {spaces.map((sp) => <option key={sp.id} value={sp.id}>{sp.name}</option>)}
          </select>
        )}
      </div>
      <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1">
        Your practice in your Spaces only — closed cases included.
        {data ? ` ${data.total_cases} case${data.total_cases === 1 ? '' : 's'} in all.` : ''}
      </p>
      <div className="mt-4">
        {reports.isLoading ? (
          <Spinner label="Loading reports…" />
        ) : reports.error ? (
          <EmptyState title="Reports unavailable" hint={(reports.error as Error).message} />
        ) : !data || data.total_cases === 0 ? (
          <EmptyState title="No cases to report on" hint="Reports cover cases in Spaces you belong to." />
        ) : (
          <>
            <div className="grid sm:grid-cols-3 gap-4">
              {table('Cases by stage',
                data.by_stage.map((r) => ({ label: r.label ?? 'Stage not set', count: r.count })))}
              {table('Cases by court',
                data.by_court.map((r) => ({ label: r.label ?? 'Court not set', count: r.count })))}
              {table('Hearings by month (IST)',
                data.hearings_by_month.map((r) => ({ label: monthLabel(r.month), count: r.count })))}
            </div>
            <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] mt-4 px-5 py-4">
              <p className="text-[13px] font-medium">Fees billed vs collected</p>
              {data.fees ? (
                <div className="flex flex-wrap gap-x-8 gap-y-2 mt-2 text-[14px]">
                  <span>Billed <strong className="tabular-nums">{formatPaise(data.fees.billed_paise)}</strong></span>
                  <span>Collected <strong className="tabular-nums">{formatPaise(data.fees.collected_paise)}</strong></span>
                  <span>Outstanding <strong className="tabular-nums">{formatPaise(data.fees.outstanding_paise)}</strong></span>
                </div>
              ) : (
                <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1">
                  Fee figures need fee access (Space owner, or an editor granted it) — counts above are yours to see.
                </p>
              )}
            </div>
          </>
        )}
      </div>
    </div>
  )
}
