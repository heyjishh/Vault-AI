import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { ChevronLeft, ChevronRight } from 'lucide-react'
import { casesApi, spacesApi } from '../api/client'
import type { CaseCalendar, CaseReminder } from '../api/types'
import { EmptyState, Pager, Spinner, usePagination } from './ui'

const TABS = ['Cases', 'Calendar', 'Tasks'] as const
type Tab = (typeof TABS)[number]

/** UTC instant → Asia/Kolkata with weekday, e.g. "Mon, 5 Jan 2027, 10:30 am". */
export function fmtIst(iso: string): string {
  return new Date(iso).toLocaleString('en-IN', {
    timeZone: 'Asia/Kolkata',
    weekday: 'short', day: 'numeric', month: 'short', year: 'numeric',
    hour: 'numeric', minute: '2-digit',
  })
}

/* IST day helpers. Asia/Kolkata is a fixed +05:30 (no DST), so a day
 * key is just the UTC date of the instant shifted by 5½ hours. */
const IST_SHIFT_MS = 5.5 * 3_600_000

/** UTC instant → its Asia/Kolkata calendar day, "YYYY-MM-DD". */
export function istDayKey(iso: string): string {
  return new Date(new Date(iso).getTime() + IST_SHIFT_MS).toISOString().slice(0, 10)
}

export function istTodayKey(): string {
  return new Date(Date.now() + IST_SHIFT_MS).toISOString().slice(0, 10)
}

export function addDaysKey(dayKey: string, days: number): string {
  const d = new Date(`${dayKey}T00:00:00Z`)
  d.setUTCDate(d.getUTCDate() + days)
  return d.toISOString().slice(0, 10)
}

/** Start / end of an IST day as UTC instants (calendar range is inclusive). */
export const istDayStartIso = (dayKey: string) => new Date(`${dayKey}T00:00:00+05:30`).toISOString()
export const istDayEndIso = (dayKey: string) =>
  new Date(new Date(`${dayKey}T00:00:00+05:30`).getTime() + 86_400_000 - 1).toISOString()

export const TASK_KIND_LABEL: Record<string, string> = {
  task: 'Task', deadline: 'Deadline', limitation: 'Limitation',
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

  // Unfiltered list feeds the filter options; the filtered list is a
  // second query only while a filter is actually set.
  const all = useQuery({
    queryKey: ['cases', 'all'], queryFn: () => casesApi.list(), enabled: tab === 'Cases',
  })
  const hasFilters = !!(court || stage || responsible || dueOnOrBefore)
  const filtered = useQuery({
    queryKey: ['cases', court, stage, responsible, dueOnOrBefore],
    queryFn: () => casesApi.list({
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
    queryKey: ['case-reminders'], queryFn: casesApi.reminders, enabled: tab === 'Cases',
  })
  const { data: spaces } = useQuery({
    queryKey: ['spaces'], queryFn: spacesApi.list, enabled: tab === 'Cases',
  })

  const cases = hasFilters ? filtered.data : all.data
  const isLoading = hasFilters ? filtered.isLoading : all.isLoading
  const error = hasFilters ? filtered.error : all.error
  const paged = usePagination(cases ?? [], 10)

  const distinct = (pick: (c: NonNullable<typeof all.data>[number]) => string | null | undefined) =>
    [...new Set((all.data ?? []).map(pick).filter((v): v is string => !!v))].sort((a, b) => a.localeCompare(b))
  const courts = distinct((c) => c.court)
  const stages = distinct((c) => c.stage)
  // Responsible is a user id; Space memberships give it a face (email).
  const memberEmail = new Map((spaces ?? []).flatMap((s) => s.members.map((m) => [m.user_id, m.email] as const)))
  const responsibleIds = [...new Set([
    ...distinct((c) => c.responsible_user_id),
    ...memberEmail.keys(),
  ])].sort((a, b) => (memberEmail.get(a) ?? a).localeCompare(memberEmail.get(b) ?? b))
  const responsibleName = (id?: string | null) => (id ? memberEmail.get(id) ?? id : '—')

  const clearFilters = () => { setCourt(''); setStage(''); setResponsible(''); setDueOnOrBefore('') }

  return (
    <div className="w-full px-6 py-8">
      <h1 className="font-display text-[2rem] tracking-tight">Case Management</h1>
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
      </div>

      {tab === 'Calendar' && <CalendarTab open={open} />}
      {tab === 'Tasks' && <TasksTab open={open} />}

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
function CalendarTab({ open }: { open: (id: string) => void }) {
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
    queryKey: ['cases', 'calendar', from, to],
    queryFn: () => casesApi.calendar(from, to),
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

/** Every open due task across cases, overdue first. Overdue tasks
 *  stop reminding after their due day, so this list (and the
 *  dashboard's) is where they stay visible. */
function TasksTab({ open }: { open: (id: string) => void }) {
  const today = istTodayKey()
  // shortcut: the calendar endpoint is the cross-case task source, so
  // undated open tasks stay in their case's Tasks tab only.
  const from = istDayStartIso('1970-01-01')
  const to = istDayEndIso('2100-12-31')
  const cal = useQuery({
    queryKey: ['cases', 'tasks', from, to],
    queryFn: () => casesApi.calendar(from, to),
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
  const ruleLabel = (r: CaseReminder) =>
    r.rule === 'morning_of' ? 'Today' : r.rule === '1d' ? 'Tomorrow' : r.rule === '7d' ? 'In 7 days' : r.rule
  const kindLabel = (r: CaseReminder) =>
    r.kind === 'hearing' ? 'Hearing' : TASK_KIND_LABEL[r.task_kind ?? ''] ?? 'Task'
  return (
    <div className="mt-6">
      <h2 className="font-display text-xl tracking-tight">Reminders</h2>
      {reminders.length === 0 ? (
        <p className="mt-2 text-[13px] text-stone-400 dark:text-stone-500">No reminders due.</p>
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
