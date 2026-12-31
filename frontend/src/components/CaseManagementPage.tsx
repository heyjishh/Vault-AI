import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { casesApi, spacesApi } from '../api/client'
import type { CaseReminder } from '../api/types'
import { EmptyState, Pager, Spinner, usePagination } from './ui'

const TABS = ['Cases'] as const

/** UTC instant → Asia/Kolkata with weekday, e.g. "Mon, 5 Jan 2027, 10:30 am". */
export function fmtIst(iso: string): string {
  return new Date(iso).toLocaleString('en-IN', {
    timeZone: 'Asia/Kolkata',
    weekday: 'short', day: 'numeric', month: 'short', year: 'numeric',
    hour: 'numeric', minute: '2-digit',
  })
}

const selectCls =
  'rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-1.5 text-[13px] outline-none focus:border-stone-400'

export default function CaseManagementPage({ open }: { open: (id: string) => void }) {
  const [court, setCourt] = useState('')
  const [stage, setStage] = useState('')
  const [responsible, setResponsible] = useState('')
  const [dueOnOrBefore, setDueOnOrBefore] = useState('')

  // Unfiltered list feeds the filter options; the filtered list is a
  // second query only while a filter is actually set.
  const all = useQuery({ queryKey: ['cases', 'all'], queryFn: () => casesApi.list() })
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
    enabled: hasFilters,
  })
  const reminders = useQuery({ queryKey: ['case-reminders'], queryFn: casesApi.reminders })
  const { data: spaces } = useQuery({ queryKey: ['spaces'], queryFn: spacesApi.list })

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
            className="px-3.5 py-2 text-[14px] whitespace-nowrap border-b-2 -mb-px transition-colors border-ink text-ink dark:text-[#f4f2ee] font-medium"
          >
            {t}
          </button>
        ))}
      </div>

      <Reminders reminders={reminders.data} error={reminders.error} open={open} />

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
                        <p className="font-medium text-ink dark:text-[#f4f2ee]">{c.title}</p>
                        <p className="text-[12px] text-stone-500 dark:text-stone-400">
                          {[c.case_number, c.cnr, c.client].filter(Boolean).join(' · ') || '—'}
                        </p>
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
    </div>
  )
}

/** Due reminders as a plain list — today first, no inbox, nothing to mark read. */
function Reminders({ reminders, error, open }: {
  reminders?: CaseReminder[]
  error: unknown
  open: (id: string) => void
}) {
  if (error) {
    return <p className="mt-6 text-[13px] text-[#a02c2c]">Reminders unavailable — {(error as Error).message}</p>
  }
  if (!reminders) return null
  const ruleLabel = (r: CaseReminder) =>
    r.rule === 'morning_of' ? 'Today' : r.rule === '1d' ? 'Tomorrow' : r.rule === '7d' ? 'In 7 days' : r.rule
  const kindLabel = (r: CaseReminder) =>
    r.kind === 'hearing' ? 'Hearing'
      : r.task_kind === 'limitation' ? 'Limitation'
      : r.task_kind === 'deadline' ? 'Deadline'
      : 'Task'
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
                style={{ background: r.task_kind === 'limitation' ? '#a02c2c' : r.kind === 'hearing' ? '#b7791f' : '#8f8b85' }}
              />
              <span className="min-w-0 flex-1">
                <span className="text-[13.5px] font-medium text-ink dark:text-[#f4f2ee]">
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
