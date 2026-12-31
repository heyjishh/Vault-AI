import { useEffect, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import {
  ArrowRight, ArrowUp, BookOpen, Bot, Brain, BrainCircuit, Briefcase, CalendarCheck, Check, Eye, FilePenLine,
  FileSearch, FileSearch2, FileSignature, FileText, FlaskConical, FolderLock, ListChecks,
  MessageSquare, PenLine, Presentation, Scale, Search, Sparkles, Table, TextCursorInput,
  Trash2, Upload, WalletCards, WandSparkles, X,
} from 'lucide-react'
import { billingApi, casesApi, dashboardApi, mattersApi, type ActivityEvent } from '../api/client'
import { demoMode } from '../api/demo'
import { calendarEvents, type CaseEvent } from './CaseManagementPage'
import {
  addDaysKey, fmtIst, istDayEndIso, istDayKey, istDayStartIso, istTodayKey,
} from '../lib/caseDates'
import { useAuth } from '../stores/auth'
import { useSession } from '../stores/session'
import type { View } from './AppShell'
import { APP_DEFINITIONS, AppInformationModal, type AppDefinition } from './AppsPage'
import { ConfirmDialog, DateChips, dateInRange, EmptyState, Pager, Spinner, usePagination, type DateRange } from './ui'

const KIND_META: Record<string, { label: string; icon: React.ElementType; view: View }> = {
  research: { label: 'Researched', icon: FlaskConical, view: 'research' },
  query: { label: 'Asked', icon: MessageSquare, view: 'assistant' },
  interact: { label: 'Interacted', icon: FileSearch, view: 'interact' },
  workflow: { label: 'Agent run', icon: Bot, view: 'agents' },
  draft: { label: 'Drafted', icon: PenLine, view: 'draft' },
  upload: { label: 'Uploaded', icon: Upload, view: 'vault' },
}

/** Noun labels for the history type-filter chips (KIND_META uses verbs). */
const KIND_FILTER_LABELS: Record<string, string> = {
  research: 'Research',
  query: 'Knowledge',
  interact: 'Intelligence',
  workflow: 'Clause',
  draft: 'Draft',
  upload: 'Upload',
}

function when(iso: string): string {
  const d = new Date(iso)
  const today = new Date()
  const sameDay = d.toDateString() === today.toDateString()
  return sameDay
    ? d.toLocaleTimeString('en-IN', { hour: 'numeric', minute: '2-digit' })
    : d.toLocaleDateString('en-IN', { day: 'numeric', month: 'short' })
}

function greeting(): string {
  const h = new Date().getHours()
  if (h < 12) return 'Good morning'
  if (h < 17) return 'Good afternoon'
  return 'Good evening'
}

function fmtDate(iso: string): string {
  return new Date(iso).toLocaleDateString('en-IN', { day: 'numeric', month: 'long', year: 'numeric' })
}

const SUGGESTIONS = [
  'What does Section 86 of the Income Tax Act cover?',
  'Summarise the key obligations in my latest document',
  'Draft a legal notice for a delayed payment',
]

function ClauseAppIcon({ className }: { className: string }) {
  return (
    <span className="relative inline-flex h-[21.6px] w-[21.6px] shrink-0">
      <FileText size={19.2} strokeWidth={1.7} className={className} />
      <Scale size={10.2} strokeWidth={1.7} className={`absolute -right-1 -bottom-0.5 ${className}`} />
    </span>
  )
}

const ACTIONS: { view: View; icon: React.ElementType; iconClass: string; iconBackgroundClass: string; title: string; hint: string }[] = [
  { view: 'research', icon: Search, iconClass: 'text-blue-600 dark:text-blue-400', iconBackgroundClass: 'bg-blue-100 dark:bg-blue-900/40', title: 'Research', hint: 'Investigate legal questions with evidence-backed reports.' },
  { view: 'assistant', icon: BookOpen, iconClass: 'text-violet-600 dark:text-violet-400', iconBackgroundClass: 'bg-violet-100 dark:bg-violet-900/40', title: 'Knowledge', hint: 'Get cited answers from your documents and vault.' },
  { view: 'interact', icon: Brain, iconClass: 'text-green-600 dark:text-green-400', iconBackgroundClass: 'bg-green-100 dark:bg-green-900/40', title: 'Intelligence', hint: 'Explore summaries, chronologies, and clause maps.' },
  { view: 'draft', icon: FilePenLine, iconClass: 'text-orange-600 dark:text-orange-400', iconBackgroundClass: 'bg-orange-100 dark:bg-orange-900/40', title: 'Draft', hint: 'Create legal notices, agreements, and petitions.' },
  { view: 'apps', icon: WandSparkles, iconClass: 'text-fuchsia-600 dark:text-fuchsia-400', iconBackgroundClass: 'bg-fuchsia-100 dark:bg-fuchsia-900/40', title: 'Transform', hint: 'Transform documents and legal content.' },
  { view: 'agents', icon: ClauseAppIcon, iconClass: 'text-emerald-700 dark:text-emerald-400', iconBackgroundClass: 'bg-emerald-100 dark:bg-emerald-900/40', title: 'Clause', hint: 'Review contracts and work with legal agents.' },
  { view: 'apps', icon: FileText, iconClass: 'text-sky-600 dark:text-sky-400', iconBackgroundClass: 'bg-sky-100 dark:bg-sky-900/40', title: 'ADD-INS', hint: 'Work with Vault-AI from Microsoft Word.' },
  { view: 'vault', icon: FolderLock, iconClass: 'text-emerald-700 dark:text-emerald-400', iconBackgroundClass: 'bg-teal-100 dark:bg-teal-900/40', title: 'Vault', hint: 'Browse and manage documents in your workspace.' },
  { view: 'apps', icon: Table, iconClass: 'text-green-600 dark:text-green-400', iconBackgroundClass: 'bg-green-100 dark:bg-green-900/40', title: 'Extract to Table', hint: 'Extract structured information into tables.' },
  { view: 'apps', icon: Presentation, iconClass: 'text-orange-600 dark:text-orange-400', iconBackgroundClass: 'bg-orange-100 dark:bg-orange-900/40', title: 'Briefing', hint: 'Prepare concise briefings from your materials.' },
  { view: 'apps', icon: TextCursorInput, iconClass: 'text-teal-600 dark:text-teal-400', iconBackgroundClass: 'bg-teal-100 dark:bg-teal-900/40', title: 'Fill in the Blanks', hint: 'Complete documents using your saved information.' },
  { view: 'apps', icon: WalletCards, iconClass: 'text-green-700 dark:text-green-400', iconBackgroundClass: 'bg-green-100 dark:bg-green-900/40', title: 'Case Management', hint: 'Coming Soon; specific functionality is not yet available.' },
  { view: 'apps', icon: FileSignature, iconClass: 'text-rose-600 dark:text-rose-400', iconBackgroundClass: 'bg-rose-100 dark:bg-rose-900/40', title: 'Contract', hint: 'Manage contract workflows and key details.' },
  { view: 'apps', icon: CalendarCheck, iconClass: 'text-blue-600 dark:text-blue-400', iconBackgroundClass: 'bg-blue-100 dark:bg-blue-900/40', title: 'Compliance Calendar', hint: 'Keep track of important compliance dates.' },
  { view: 'apps', icon: Scale, iconClass: 'text-red-600 dark:text-red-400', iconBackgroundClass: 'bg-red-100 dark:bg-red-900/40', title: "Devil's Advocate", hint: 'Test your position with a considered counterargument.' },
  { view: 'apps', icon: Eye, iconClass: 'text-cyan-700 dark:text-cyan-300', iconBackgroundClass: 'bg-cyan-100 dark:bg-cyan-900/40', title: 'Truth & Dare', hint: 'Explore questions and challenges for your matter.' },
  { view: 'apps', icon: ListChecks, iconClass: 'text-amber-700 dark:text-amber-300', iconBackgroundClass: 'bg-amber-100 dark:bg-amber-900/40', title: 'Task', hint: 'Organize and follow up on work to be done.' },
  { view: 'apps', icon: FileSearch2, iconClass: 'text-blue-700 dark:text-blue-300', iconBackgroundClass: 'bg-blue-100 dark:bg-blue-900/40', title: 'Due Diligence', hint: 'Review materials for a due diligence process.' },
  { view: 'apps', icon: BrainCircuit, iconClass: 'text-violet-600 dark:text-violet-400', iconBackgroundClass: 'bg-violet-100 dark:bg-violet-900/40', title: 'Memories', hint: 'Coming Soon; specific functionality is not yet available.' },
]

function ActivityRow({ e, go, selecting = false, checked = false, onToggle }: {
  e: ActivityEvent
  go: (v: View) => void
  /** Piece 64: multi-select mode — rows show a checkbox and a click
   *  toggles selection instead of opening the entry. */
  selecting?: boolean
  checked?: boolean
  onToggle?: (id: string) => void
}) {
  const meta = KIND_META[e.kind] ?? KIND_META.query
  const Icon = meta.icon
  const setRestore = useSession((s) => s.setRestore)
  const askBridge = useSession((s) => s.ask)
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  // Piece 33: per-entry delete — the trash opens the shared consent
  // dialog; the entry is deleted permanently only on its explicit
  // "Delete permanently" click. Only the history entry goes;
  // usage/billing records are separate stores and stay untouched.
  const [confirming, setConfirming] = useState(false)
  const [deleting, setDeleting] = useState(false)
  async function remove() {
    setDeleting(true)
    try {
      await dashboardApi.deleteActivity(e.id)
      await qc.invalidateQueries({ queryKey: ['dashboard'] })
      toast('success', 'History entry deleted')
    } catch (err) {
      toast('error', `Could not delete: ${(err as Error).message}`)
      setDeleting(false)
      setConfirming(false)
    }
  }
  // A history click reopens the work itself: full result restored into
  // its page when a payload was captured; older query rows (pre-payload)
  // fall back to re-asking the question.
  function open() {
    if (e.payload) {
      setRestore(e.kind, e.payload)
    } else if (e.kind === 'query') {
      askBridge(e.title)
    }
    go(meta.view)
  }
  return (
    <div className={`flex items-start border-b border-stone-100 dark:border-white/10 last:border-0 hover:bg-ivory transition-colors ${checked ? 'bg-stone-100/70 dark:bg-white/5' : ''}`}>
      {selecting && (
        <button
          onClick={() => onToggle?.(e.id)}
          title={checked ? 'Deselect this entry' : 'Select this entry'}
          className="ml-4 mt-[18px] shrink-0"
        >
          <span className={`w-[18px] h-[18px] rounded-[5px] border flex items-center justify-center transition-colors ${checked ? 'bg-ink border-ink text-ivory' : 'border-stone-300 dark:border-white/25 text-transparent'}`}>
            <Check size={12} strokeWidth={3} />
          </span>
        </button>
      )}
      <button
        onClick={() => (selecting ? onToggle?.(e.id) : open())}
        className="min-w-0 flex-1 text-left px-5 py-3.5 flex gap-3.5"
      >
        <span className="w-8 h-8 rounded-full bg-ivory dark:bg-[#14120f] border border-stone-200 dark:border-white/10 flex items-center justify-center shrink-0 mt-0.5">
          <Icon size={14} className="text-stone-500 dark:text-stone-400" />
        </span>
        <span className="min-w-0 flex-1">
          <span className="flex items-baseline gap-2">
            <span className="text-[12px] font-medium text-stone-400 dark:text-stone-500">{meta.label}</span>
            {e.detail && <span className="text-[12px] text-stone-400 dark:text-stone-500">· {e.detail}</span>}
            <span className="ml-auto text-[12px] text-stone-400 dark:text-stone-500 shrink-0">{when(e.created_at)}</span>
          </span>
          <span className="block text-[14px] font-medium truncate mt-0.5">{e.title}</span>
          {e.result_excerpt && (
            <span className="block text-[13px] text-stone-500 dark:text-stone-400 line-clamp-2 mt-0.5">{e.result_excerpt}</span>
          )}
          <span className="block text-meta text-stone-400 dark:text-stone-500 mt-1">
            {e.tokens.toLocaleString('en-IN')} tokens{e.citations > 0 ? ` · ${e.citations} sources` : ''}
          </span>
        </span>
      </button>
      {!selecting && (
        <button
          onClick={() => setConfirming(true)}
          title="Delete this history entry"
          className="mr-4 mt-3.5 shrink-0 p-1.5 rounded-lex text-stone-400 dark:text-stone-500 hover:text-[#a02c2c] hover:bg-stone-100 dark:hover:bg-white/10 transition-colors"
        >
          <Trash2 size={14} />
        </button>
      )}
      {confirming && (
        <ConfirmDialog
          title="Delete this history entry permanently?"
          body={`"${e.title}" will be removed from your history for good — it will no longer appear here or be restorable. Your token usage and billing records are not affected.`}
          busy={deleting}
          onConfirm={() => { void remove() }}
          onCancel={() => setConfirming(false)}
        />
      )}
    </div>
  )
}

function UsageRing({ pct }: { pct: number }) {
  const r = 34
  const c = 2 * Math.PI * r
  // Piece 34: the ring is a token-usage bar, so it takes the one data
  // colour; Piece 35: that colour is now the dual-tone gradient;
  // Piece 36: the stops read the --accent-a/--accent-b variables, so
  // the ring flips lighter in dark like the reference page's accents.
  // Red stays the ≥90% data signal.
  const over = pct >= 90
  return (
    <div className="relative w-[92px] h-[92px] shrink-0">
      <svg viewBox="0 0 84 84" className="w-full h-full -rotate-90">
        <defs>
          <linearGradient id="usage-ring-gradient" x1="0%" y1="0%" x2="100%" y2="100%">
            <stop offset="0%" style={{ stopColor: 'var(--accent-a)' }} />
            <stop offset="100%" style={{ stopColor: 'var(--accent-b)' }} />
          </linearGradient>
        </defs>
        <circle cx="42" cy="42" r={r} fill="none" stroke="#eeece7" strokeWidth="8" className="usage-ring-track" />
        <circle
          cx="42" cy="42" r={r} fill="none" stroke={over ? '#a02c2c' : 'url(#usage-ring-gradient)'} strokeWidth="8" strokeLinecap="round"
          strokeDasharray={c} strokeDashoffset={c - (c * Math.min(100, pct)) / 100}
        />
      </svg>
      <div className="absolute inset-0 flex flex-col items-center justify-center">
        <span className="text-[22px] font-medium tabular-nums leading-none">{pct}%</span>
        <span className="text-[11px] text-stone-400 dark:text-stone-500 mt-0.5">Uses</span>
      </div>
    </div>
  )
}

/** Practice widget: today's + tomorrow's hearings, overdue tasks,
 *  deadlines this week (Mon–Sun IST). Overdue tasks stay here with
 *  no window (reminders only cover the last 7 days); limitation
 *  is red. */
function CaseWidget({ go, openMatter }: { go: (v: View) => void; openMatter?: (id: string) => void }) {
  const today = istTodayKey()
  const tomorrow = addDaysKey(today, 1)
  const sunday = addDaysKey(today, 6 - ((new Date(`${today}T00:00:00Z`).getUTCDay() + 6) % 7))
  // This week (hearings + tasks) plus every overdue open task via
  // tasks_only — past hearings never leave the server.
  const weekFrom = istDayStartIso(today)
  // Tomorrow can fall past Sunday; fetch through whichever is later.
  const weekTo = istDayEndIso(sunday > tomorrow ? sunday : tomorrow)
  const cal = useQuery({
    queryKey: ['cases', 'dashboard', weekFrom, weekTo],
    queryFn: () => casesApi.calendar(weekFrom, weekTo),
  })
  const overdueTo = istDayEndIso(addDaysKey(today, -1))
  const overdueCal = useQuery({
    queryKey: ['cases', 'dashboard-overdue', overdueTo],
    queryFn: () => casesApi.calendar(istDayStartIso('1970-01-01'), overdueTo, { tasks_only: true }),
  })
  const events = [
    ...(cal.data ? calendarEvents(cal.data) : []),
    ...(overdueCal.data ? calendarEvents(overdueCal.data) : []),
  ]
  const sections: { title: string; rows: CaseEvent[]; empty: string; tag?: string }[] = [
    {
      title: "Today's hearings",
      rows: events.filter((e) => !e.isTask && istDayKey(e.at) === today),
      empty: 'No hearings today.',
    },
    {
      title: "Tomorrow's hearings",
      rows: events.filter((e) => !e.isTask && istDayKey(e.at) === tomorrow),
      empty: 'No hearings tomorrow.',
    },
    {
      title: 'Overdue tasks',
      rows: events.filter((e) => e.isTask && istDayKey(e.at) < today),
      empty: 'Nothing overdue.',
      tag: 'Overdue',
    },
    {
      title: 'Deadlines this week',
      rows: events.filter(
        (e) => e.isTask && e.taskKind !== 'task' && istDayKey(e.at) >= today && istDayKey(e.at) <= sunday,
      ),
      empty: 'No deadlines this week.',
    },
  ]
  const open = (id: string) => (openMatter ? openMatter(id) : go('cases'))
  return (
    <div className="mt-9">
      <div className="flex items-baseline justify-between mb-3">
        <h2 className="font-display text-xl">Today in your practice</h2>
        <button onClick={() => go('cases')} className="text-[13px] text-stone-500 dark:text-stone-400 hover:text-ink inline-flex items-center gap-1">
          Case Management <ArrowRight size={13} />
        </button>
      </div>
      <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-5 py-4">
        {cal.isLoading ? (
          <Spinner label="Loading your cases…" />
        ) : cal.error ? (
          <p className="text-[13px] text-[#a02c2c]">Cases unavailable — {(cal.error as Error).message}</p>
        ) : (
          <div className="grid sm:grid-cols-2 xl:grid-cols-4 gap-6">
            {sections.map((sec) => (
              <div key={sec.title} className="min-w-0">
                <h3 className="text-[13px] font-medium text-stone-500 dark:text-stone-400">
                  {sec.title}{' '}
                  <span className="tabular-nums text-stone-400 dark:text-stone-500">{sec.rows.length}</span>
                </h3>
                {sec.rows.length === 0 ? (
                  <p className="mt-2 text-[13px] text-stone-400 dark:text-stone-500">{sec.empty}</p>
                ) : (
                  <div className="mt-1">
                    {sec.rows.slice(0, 5).map((e) => (
                      <button
                        key={e.id}
                        onClick={() => open(e.matterId)}
                        className="w-full flex items-start gap-2.5 py-2 text-left border-b border-stone-100 dark:border-white/10 last:border-0 hover:bg-stone-50 dark:hover:bg-white/5 transition-colors rounded-lex px-1 -mx-1"
                      >
                        <span className="w-1.5 h-1.5 rounded-full shrink-0 mt-1.5" style={{ background: e.dot }} />
                        <span className="min-w-0 flex-1">
                          <span className={`block text-[13.5px] font-medium truncate ${e.taskKind === 'limitation' ? 'text-[#a02c2c]' : ''}`}>
                            {e.label} — {e.title}
                          </span>
                          <span className="block text-[12px] text-stone-500 dark:text-stone-400 truncate">{e.matterTitle}</span>
                          <span className="block text-[12px] text-stone-500 dark:text-stone-400">
                            {sec.tag && <span className="text-[#a02c2c] font-medium">Overdue — </span>}
                            {fmtIst(e.at)} IST
                          </span>
                        </span>
                      </button>
                    ))}
                    {sec.rows.length > 5 && (
                      <button
                        onClick={() => go('cases')}
                        className="mt-1.5 text-[12.5px] text-stone-500 dark:text-stone-400 hover:text-ink underline underline-offset-2"
                      >
                        +{sec.rows.length - 5} more in Case Management
                      </button>
                    )}
                  </div>
                )}
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  )
}

export default function DashboardPage({ go, openMatter }: { go: (v: View) => void; openMatter?: (id: string) => void }) {
  const user = useAuth((s) => s.user)
  const askBridge = useSession((s) => s.ask)
  const dash = useQuery({ queryKey: ['dashboard'], queryFn: dashboardApi.me })
  const [planDetailsOpen, setPlanDetailsOpen] = useState(false)
  const [selectedApp, setSelectedApp] = useState<AppDefinition | null>(null)
  const billing = useQuery({ queryKey: ['billing-me'], queryFn: billingApi.me })
  const matters = useQuery({ queryKey: ['matters'], queryFn: mattersApi.list })
  const [heroQ, setHeroQ] = useState('')
  const [range, setRange] = useState<DateRange>('all')
  // History filters: type chips + free-text search over entry titles,
  // composing with the date-range chips above the list.
  const [kindFilter, setKindFilter] = useState<string>('all')
  const [histQuery, setHistQuery] = useState('')
  const [selectMenuOpen, setSelectMenuOpen] = useState(false)
  const [showDatePicker, setShowDatePicker] = useState(false)
  const [dateToChoose, setDateToChoose] = useState('')
  const [specificDate, setSpecificDate] = useState('')
  useEffect(() => {
    if (!planDetailsOpen) return
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setPlanDetailsOpen(false)
    }
    window.addEventListener('keydown', closeOnEscape)
    return () => window.removeEventListener('keydown', closeOnEscape)
  }, [planDetailsOpen])
  const kindCounts = new Map<string, number>()
  for (const e of dash.data?.recent_activity ?? []) {
    kindCounts.set(e.kind, (kindCounts.get(e.kind) ?? 0) + 1)
  }
  const presentKinds = Object.keys(KIND_META).filter((k) => kindCounts.has(k))
  const histQueryNorm = histQuery.trim().toLowerCase()
  const filteredActivity = (dash.data?.recent_activity ?? []).filter(
    (e) =>
      (specificDate
        ? new Date(e.created_at).toDateString() === new Date(`${specificDate}T00:00:00`).toDateString()
        : dateInRange(e.created_at, range)) &&
      (kindFilter === 'all' || e.kind === kindFilter) &&
      (!histQueryNorm || e.title.toLowerCase().includes(histQueryNorm)),
  )
  const filtersActive = kindFilter !== 'all' || histQueryNorm !== '' || !!specificDate
  const act = usePagination(filteredActivity, 5)
  // Piece 64: multi-select delete for the history list.
  const qc = useQueryClient()
  const toast = useSession((s) => s.toast)
  const [selecting, setSelecting] = useState(false)
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set())
  const [confirmingBulk, setConfirmingBulk] = useState(false)
  const [deletingBulk, setDeletingBulk] = useState(false)
  function toggleSelect(id: string) {
    setSelected((prev) => {
      const next = new Set(prev)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }
  function exitSelecting() {
    setSelecting(false)
    setSelected(new Set())
  }
  async function deleteSelected() {
    setDeletingBulk(true)
    try {
      const n = await dashboardApi.deleteActivities([...selected])
      await qc.invalidateQueries({ queryKey: ['dashboard'] })
      toast('success', n === 1 ? '1 history entry deleted' : `${n} history entries deleted`)
      setConfirmingBulk(false)
      exitSelecting()
    } catch (err) {
      toast('error', `Could not delete: ${(err as Error).message}`)
    } finally {
      setDeletingBulk(false)
    }
  }

  if (dash.isLoading) return <Spinner label="Loading your dashboard..." />
  if (dash.isError || !dash.data) return <EmptyState title="Dashboard unavailable" hint="Please try again in a moment." />
  const d = dash.data
  const pct = Math.min(100, Math.round((d.tokens_used / Math.max(1, d.token_quota)) * 100))
  const remaining = Math.max(0, d.token_quota - d.tokens_used)
  // Sentence case for the greeting name (JISHAN, 1 Nov): the email
  // prefix arrives lowercase ("admin") — display "Admin".
  const rawName = (user?.email ?? 'there').split('@')[0]
  const firstName = rawName ? rawName.charAt(0).toUpperCase() + rawName.slice(1) : 'there'
  const isFree = d.plan_id === 'free'

  const askNow = (q: string) => {
    if (!q.trim()) return
    askBridge(q.trim())
    go('assistant')
  }

  return (
    <div className="w-full px-6 py-8">
      {selectedApp && (
        <AppInformationModal
          app={selectedApp}
          icon={ACTIONS.find((action) => action.title === selectedApp.name)?.icon}
          iconClass={ACTIONS.find((action) => action.title === selectedApp.name)?.iconClass}
          iconBackgroundClass={ACTIONS.find((action) => action.title === selectedApp.name)?.iconBackgroundClass}
          onClose={() => setSelectedApp(null)}
          onOpen={go}
        />
      )}
      {planDetailsOpen && (
        <div
          className="fixed inset-0 z-[80] flex items-center justify-center bg-ink/40 p-4"
          onClick={() => setPlanDetailsOpen(false)}
        >
          <section
            role="dialog"
            aria-modal="true"
            aria-labelledby="current-plan-title"
            className="w-full max-w-lg max-h-[85vh] overflow-y-auto rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-6 shadow-lex-lg"
            onClick={(event) => event.stopPropagation()}
          >
            <div className="flex items-start justify-between gap-4">
              <div>
                <p className="text-meta text-stone-500 dark:text-stone-400">Current subscription</p>
                <h2 id="current-plan-title" className="font-display text-2xl tracking-tight mt-1">
                  {billing.data?.plan.name ?? d.plan_name}
                </h2>
              </div>
              <button
                type="button"
                aria-label="Close plan details"
                onClick={() => setPlanDetailsOpen(false)}
                className="rounded-lex p-1.5 text-stone-400 hover:text-ink dark:hover:text-white"
              >
                <X size={18} />
              </button>
            </div>
            {billing.isLoading ? (
              <p className="text-meta2 text-stone-500 dark:text-stone-400 mt-5">Loading current plan details…</p>
            ) : billing.isError || !billing.data ? (
              <p role="alert" className="text-meta2 text-[#a02c2c] mt-5">Could not load plan details. Please try again later.</p>
            ) : (
              <>
                <div className="grid grid-cols-2 gap-3 mt-5">
                  <div className="rounded-lex border border-stone-200 dark:border-white/10 p-3">
                    <p className="text-meta text-stone-500 dark:text-stone-400">Monthly price</p>
                    <p className="text-[14px] font-medium mt-1">
                      {billing.data.plan.price_inr === 0 ? 'Free' : `₹${billing.data.plan.price_inr.toLocaleString('en-IN')} / month`}
                    </p>
                  </div>
                  <div className="rounded-lex border border-stone-200 dark:border-white/10 p-3">
                    <p className="text-meta text-stone-500 dark:text-stone-400">Plan token allowance</p>
                    <p className="text-[14px] font-medium mt-1">{billing.data.plan.monthly_tokens.toLocaleString('en-IN')}</p>
                  </div>
                  <div className="rounded-lex border border-stone-200 dark:border-white/10 p-3 col-span-2">
                    <p className="text-meta text-stone-500 dark:text-stone-400">Current account quota</p>
                    <p className="text-[14px] font-medium mt-1">{billing.data.token_quota.toLocaleString('en-IN')} tokens</p>
                  </div>
                </div>
                <h3 className="text-[14px] font-medium mt-5">Included features</h3>
                {billing.data.plan.features.length > 0 ? (
                  <ul className="mt-2 space-y-2">
                    {billing.data.plan.features.map((feature) => (
                      <li key={feature} className="flex items-start gap-2 text-[13px] text-stone-600 dark:text-stone-300">
                        <Check size={15} className="mt-0.5 shrink-0 text-emerald-700 dark:text-emerald-400" />
                        {feature}
                      </li>
                    ))}
                  </ul>
                ) : (
                  <p className="text-meta2 text-stone-500 dark:text-stone-400 mt-2">No feature details are available for this plan.</p>
                )}
              </>
            )}
            <button
              type="button"
              onClick={() => setPlanDetailsOpen(false)}
              className="btn-brand mt-6 rounded-lex px-4 py-2 text-[13px] font-medium text-ivory"
            >
              Close
            </button>
          </section>
        </div>
      )}
      {/* ——— Clause hero ——— */}
      <div className="relative overflow-hidden rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-6 py-6 sm:px-8">
        {/* Piece 36: no local glow here — AppShell's fixed layer glows
            behind the whole app, this card included. */}
        {/* Piece 44: the hero field — the auth scene's grid + green
            glow in the light register, masked to fade out downward
            behind the greeting (CSS in index.css). */}
        <div className="hero-field absolute inset-0 pointer-events-none" aria-hidden />
        {/* The avatar is centred against the text column — pinned
            to the top it left an odd empty well beneath it (JISHAN,
            1 Nov, Piece 67). */}
<div className="relative grid grid-cols-1 lg:grid-cols-[minmax(0,1fr)_360px] gap-6 items-start">
  {/* Left: Clause greeting */}
  <div className="min-w-0">
    <div className="h-[2px] w-[44px] bg-bronze mb-3" />
    <h1 className="font-display text-[30px] leading-tight tracking-tight">
      {greeting()}, {firstName}! 👋
    </h1>
    <p className="text-stone-500 dark:text-stone-400 mt-1 text-[14.5px] max-w-2xl">
      I'm <span className="font-semibold text-ink dark:text-[#f4f2ee]">Clause</span>, your intelligent legal research companion.
    </p>
    <p className="text-stone-500 dark:text-stone-400 mt-1.5 text-[14.5px] max-w-2xl">
      From case laws and legal precedents to workspaces, documents, and your research vault — I'm here to help you find answers, uncover insights, and navigate complex legal questions with ease.
    </p>
    <p className="text-ink dark:text-[#f4f2ee] mt-2 text-[14.5px] font-medium max-w-2xl">
      Every question deserves a well-researched answer. Every answer deserves a citation.
    </p>
    <form
      className="running-border mt-4 flex items-center gap-2 rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] pl-4 pr-1.5 py-1.5 transition-colors"
      onSubmit={(e) => { e.preventDefault(); askNow(heroQ) }}
    >
      <Sparkles size={15} className="text-stone-400 dark:text-stone-500 shrink-0" />
      <input
        value={heroQ}
        onChange={(e) => setHeroQ(e.target.value)}
        placeholder="Ask Clause Anything..."
        className="flex-1 min-w-0 bg-transparent outline-none text-[14.5px] placeholder:text-stone-400"
      />
      <button
        type="submit"
        disabled={!heroQ.trim()}
        className="btn-brand w-8 h-8 rounded-lex text-ivory flex items-center justify-center disabled:opacity-40 transition-colors shrink-0"
        title="Ask Clause"
      >
        <ArrowUp size={15} />
      </button>
    </form>
    <div className="mt-3 flex flex-wrap gap-1.5">
      {SUGGESTIONS.map((s) => (
        <button
          key={s}
          onClick={() => askNow(s)}
          className="rounded-lex border border-stone-200 dark:border-white/10 bg-white/70 dark:bg-white/10 px-3 py-1.5 text-[12px] text-stone-500 dark:text-stone-400 hover:text-ink hover:border-stone-300 transition-colors"
        >
          {s}
        </button>
      ))}
    </div>
  </div>

  {/* Right: Subscription and usage statistics */}
  <div className="px-2 py-2">
    <div className="flex items-center gap-5">
      <UsageRing pct={pct} />
      <div className="min-w-0">
        <p className="flex flex-wrap items-center gap-2">
          <span className="text-[13px] text-stone-500 dark:text-stone-400 font-medium">Plan -</span>
          <button
            type="button"
            onClick={() => setPlanDetailsOpen(true)}
            className="text-[12px] text-stone-500 dark:text-stone-400 underline decoration-stone-300 underline-offset-2 hover:text-ink dark:hover:text-white"
          >
            {billing.data?.plan.name ?? d.plan_name}
          </button>
          <button
            type="button"
            onClick={() => go('plans')}
            className="text-[12px] font-medium text-stone-500 dark:text-stone-400 hover:text-ink dark:hover:text-white"
          >
            All Plans
          </button>
        </p>
        <p className="text-[24px] font-medium tabular-nums leading-tight mt-1.5">
          {remaining.toLocaleString('en-IN')} <span className="whitespace-nowrap text-[14px] font-normal text-stone-500 dark:text-stone-400">Tokens Remaining</span>
        </p>
        <p className="text-[12px] text-stone-500 dark:text-stone-400 mt-0.5">
          {d.tokens_used.toLocaleString('en-IN')} of {d.token_quota.toLocaleString('en-IN')} Tokens Used · Renews on {fmtDate(d.period_end)}
        </p>
      </div>
    </div>

    <button
      onClick={() => go('plans')}
      className="btn-brand mt-3 inline-flex items-center gap-1.5 rounded-lex text-ivory px-4 py-2 text-[13px] font-medium transition-colors"
    >
      {isFree ? 'Upgrade your plan' : 'Manage Subscription'} <ArrowRight size={15} />
    </button>

    <div className="grid grid-cols-4 gap-x-3 mt-5 pt-4">
  {[
    { n: d.counts.queries, first: 'Questions', second: 'Answered' },
    { n: d.counts.researches, first: 'Legal Research', second: 'Reports' },
    { n: d.counts.drafts, first: 'Drafts', second: 'Created' },
    { n: d.counts.workflows, first: 'AI Agent', second: 'Runs' },
  ].map((s) => (
    <div key={s.first} className="min-w-0">
      <p className="text-[22px] font-medium tabular-nums leading-none">
        {s.n}
      </p>
      <p className="text-[12px] text-stone-400 mt-1 leading-4">
        <span className="block">{s.first}</span>
        <span className="block">{s.second}</span>
      </p>
    </div>
  ))}
</div>
  </div>
</div>
</div>
      {!demoMode && <CaseWidget go={go} openMatter={openMatter} />}

    {/* ——— What would you like to do? ——— */}
      <h2 className="font-display text-xl mt-9 mb-3">What would you like to do?</h2>
    <div className="grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 lg:grid-cols-6 gap-3">
        {ACTIONS.map(({ icon: Icon, iconClass, iconBackgroundClass, ...c }) => (
          <article
            key={c.title}
          className={`group relative min-h-[108px] rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white/80 dark:bg-[#0a1a12]/80 p-3 pb-11 transition-colors ${
              c.view === 'apps'
                ? 'cursor-default'
                : 'cursor-pointer hover:border-emerald-200 hover:shadow-sm'
            }`}
          >
            <button
              type="button"
              disabled={c.view === 'apps'}
              aria-label={`Open ${c.title}`}
              onClick={() => go(c.view)}
              className="absolute inset-0 z-0 rounded-lex-lg focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-emerald-500"
            />
            <button
              type="button"
              aria-label={`Read More about ${c.title}`}
              onClick={(event) => {
                event.stopPropagation()
                const app = APP_DEFINITIONS.find((item) => item.name === c.title)
                if (app) setSelectedApp(app)
              }}
              className="absolute bottom-3 right-3 z-20 inline-flex items-center rounded-md border border-emerald-200 bg-emerald-50 px-0.5 py-1 text-[10px] font-semibold text-emerald-700 transition-colors hover:bg-emerald-100 hover:text-emerald-800 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-emerald-500 dark:border-emerald-800/50 dark:bg-emerald-900/20 dark:text-emerald-300 dark:hover:bg-emerald-900/40 dark:hover:text-emerald-200"
            >
              Read More
            </button>
            <span className="pointer-events-none relative z-10 block">
              <span className="flex items-center gap-2.5">
                <span className={`flex h-[28.8px] w-[28.8px] shrink-0 items-center justify-center rounded-lg ${iconBackgroundClass}`}>
                  <Icon size={19.2} strokeWidth={1.7} className={iconClass} />
                </span>
                <span className="min-w-0 flex-1 font-display text-[15px] leading-tight">{c.title}</span>
              </span>
              <span className="mt-1 block text-[12px] leading-4 text-stone-500 dark:text-stone-400">{c.hint}</span>
            </span>
            {c.view === 'apps' && (
              <span className="pointer-events-none absolute bottom-3 left-3 z-10 whitespace-nowrap rounded-full border border-amber-200/80 bg-transparent px-0.5 py-0.5 text-[10px] font-medium leading-none text-blue-700 dark:border-amber-800/40 dark:bg-transparent dark:text-blue-300">
                Beta Version
              </span>
            )}
          </article>
        ))}
      </div>

      {/* ——— Recent work + workspaces ——— */}
      <div className="grid lg:grid-cols-5 gap-6 mt-9">
        <div className="lg:col-span-3">
        
          <div className="flex items-center justify-between gap-3 mb-3 flex-wrap">
            <h2 className="font-display text-xl shrink-0">Pick up where you left off</h2>
            <div className="flex items-center justify-end gap-1.5 flex-wrap ml-auto">
              {[{ id: 'all', label: 'All Activity' }, ...presentKinds.map((k) => ({ id: k, label: KIND_FILTER_LABELS[k] ?? k }))].map((chip) => (
                <button
                  key={chip.id}
                  onClick={() => { setKindFilter(chip.id); act.setPage(1) }}
                  className={`rounded-lex px-3 py-1.5 text-[12.5px] border transition-colors ${kindFilter === chip.id ? 'bg-ink text-ivory border-ink' : 'border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] text-stone-500 dark:text-stone-400 hover:text-ink hover:border-stone-300'}`}
                >
                  {chip.label}
                  {chip.id !== 'all' && <span className="ml-1 tabular-nums opacity-70">{kindCounts.get(chip.id)}</span>}
                </button>
              ))}
            </div>
          </div>

          <div className="flex items-center gap-2 flex-wrap mb-3">
            <div className="flex items-center gap-2 rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-3 py-1.5 min-w-[180px] max-w-xs flex-1">
              <Search size={13} className="text-stone-400 dark:text-stone-500 shrink-0" />
              <input
                value={histQuery}
                onChange={(e) => { setHistQuery(e.target.value); act.setPage(1) }}
                placeholder="Search Activity History..."
                className="flex-1 min-w-0 bg-transparent outline-none text-[13px] placeholder:text-stone-400"
              />
              {histQuery && (
                <button onClick={() => { setHistQuery(''); act.setPage(1) }} title="Clear search" className="text-stone-400 hover:text-ink shrink-0">
                  <X size={13} />
                </button>
              )}
            </div>

            <div className="flex items-center gap-2 flex-wrap ml-auto">
              <DateChips value={range} onChange={(r) => { setRange(r); setSpecificDate(''); act.setPage(1) }} />

              {!selecting && filteredActivity.length > 0 && (
                <div className="relative">
                  <button
                    onClick={() => setSelectMenuOpen((v) => !v)}
                    title="Select History Entries"
                    className="flex items-center gap-1.5 rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-3 py-1.5 text-[12.5px] font-medium text-stone-500 dark:text-stone-400 hover:text-ink hover:border-stone-300 transition-colors"
                  >
                    <ListChecks size={13} /> Select Date Range
                  </button>

                  {selectMenuOpen && (
                    <div className="absolute right-0 top-full mt-2 z-30 min-w-[170px] rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-1.5 shadow-xl">
                      <button
                        onClick={() => { setSelecting(true); setSelected(new Set()); setSelectMenuOpen(false) }}
                        className="w-full text-left rounded-md px-3 py-2 text-[13px] text-stone-600 dark:text-stone-300 hover:bg-stone-100 dark:hover:bg-white/10"
                      >
                        Select
                      </button>
                      <button
                        onClick={() => { setSelecting(true); setSelected(new Set(filteredActivity.map((e) => e.id))); setSelectMenuOpen(false) }}
                        className="w-full text-left rounded-md px-3 py-2 text-[13px] text-stone-600 dark:text-stone-300 hover:bg-stone-100 dark:hover:bg-white/10"
                      >
                        Select All
                      </button>
                      <button
                        onClick={() => { setShowDatePicker(true); setSelectMenuOpen(false) }}
                        className="w-full text-left rounded-md px-3 py-2 text-[13px] text-stone-600 dark:text-stone-300 hover:bg-stone-100 dark:hover:bg-white/10"
                      >
                        Choose Date
                      </button>
                    </div>
                  )}
                </div>
              )}
            </div>
          </div>

          {showDatePicker && (
            <div className="flex items-center gap-2 flex-wrap mb-3 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3">
              <label className="text-[13px] font-medium text-stone-600 dark:text-stone-300">Choose Date</label>
              <input
                type="date"
                value={dateToChoose}
                onChange={(e) => setDateToChoose(e.target.value)}
                className="rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-3 py-1.5 text-[13px] text-ink dark:text-stone-200"
              />
              <button
                disabled={!dateToChoose}
                onClick={() => {
                  const matching = (dash.data?.recent_activity ?? []).filter(
                    (e) => new Date(e.created_at).toDateString() === new Date(`${dateToChoose}T00:00:00`).toDateString()
                  )
                  setRange('all')
                  setKindFilter('all')
                  setHistQuery('')
                  setSpecificDate(dateToChoose)
                  setSelected(new Set(matching.map((e) => e.id)))
                  setSelecting(true)
                  setShowDatePicker(false)
                  act.setPage(1)
                }}
                className="rounded-lex bg-ink text-ivory px-3 py-1.5 text-[12.5px] font-medium disabled:opacity-40"
              >
                Select Entries
              </button>
              <button
                onClick={() => { setShowDatePicker(false); setDateToChoose('') }}
                className="rounded-lex border border-stone-200 dark:border-white/10 px-3 py-1.5 text-[12.5px] text-stone-500 dark:text-stone-300"
              >
                Cancel
              </button>
            </div>
          )}

          {selecting && (
            <div className="flex items-center gap-2 flex-wrap mb-3 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-2.5">
              <span className="text-[13px] font-medium">{selected.size} Selected</span>
              <button
                onClick={() => setSelected(new Set(filteredActivity.map((e) => e.id)))}
                className="rounded-lex border border-stone-200 dark:border-white/10 px-2.5 py-1 text-[12px] text-stone-600 dark:text-stone-300 hover:text-ink hover:border-stone-300 transition-colors"
              >
                Select All
              </button>
              <button
                onClick={() => setSelected(new Set())}
                disabled={selected.size === 0}
                className="rounded-lex border border-stone-200 dark:border-white/10 px-2.5 py-1 text-[12px] text-stone-600 dark:text-stone-300 hover:text-ink hover:border-stone-300 transition-colors disabled:opacity-40"
              >
                Clear
              </button>
              <span className="ml-auto flex items-center gap-2">
                <button
                  onClick={() => setConfirmingBulk(true)}
                  disabled={selected.size === 0}
                  className="flex items-center gap-1.5 rounded-lex bg-[#a02c2c] text-white px-3 py-1.5 text-[12.5px] font-medium hover:bg-[#8a2424] transition-colors disabled:opacity-40"
                >
                  <Trash2 size={13} /> Delete Selected
                </button>
                <button
                  onClick={exitSelecting}
                  className="rounded-lex border border-stone-200 dark:border-white/10 px-3 py-1.5 text-[12.5px] text-stone-600 dark:text-stone-300 hover:text-ink hover:border-stone-300 transition-colors"
                >
                  Done
                </button>
              </span>
            </div>
          )}
          {d.recent_activity.length === 0 ? (
            <EmptyState title="Nothing yet" hint="Ask Clause your first question and it will appear here." />
          ) : filteredActivity.length === 0 ? (
            filtersActive ? (
              <EmptyState title="No history matches your filters" hint="Try a different search, or clear the type filter — your work is still here." />
            ) : (
              <EmptyState title="Nothing in this period" hint="Try a wider date range — your older work is still here." />
            )
          ) : (
            <>
              <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-hidden">
                {act.pageItems.map((e) => (
                  <ActivityRow
                    key={e.id} e={e} go={go}
                    selecting={selecting} checked={selected.has(e.id)} onToggle={toggleSelect}
                  />
                ))}
              </div>
              <Pager page={act.page} pages={act.pages} from={act.from} to={act.to} total={act.total} onPage={act.setPage} />
              {confirmingBulk && (
                <ConfirmDialog
                  title={`Delete ${selected.size} history ${selected.size === 1 ? 'entry' : 'entries'} permanently?`}
                  body="The selected entries will be removed from your history for good — they will no longer appear here or be restorable. Your token usage and billing records are not affected."
                  busy={deletingBulk}
                  onConfirm={() => { void deleteSelected() }}
                  onCancel={() => setConfirmingBulk(false)}
                />
              )}
            </>
          )}
        </div>
        <div className="lg:col-span-2">
          <div className="flex items-baseline justify-between mb-3">
            <h2 className="font-display text-xl">Your Workspaces</h2>
            <button onClick={() => go('matters')} className="text-[13px] text-stone-500 dark:text-stone-400 hover:text-ink inline-flex items-center gap-1">
              All Workspaces <ArrowRight size={13} />
            </button>
          </div>
          {(matters.data ?? []).length === 0 ? (
            <EmptyState title="No workspaces yet" hint="Workspaces keep each matter's documents, memory, and history together." />
          ) : (
            <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-hidden">
              {[...(matters.data ?? [])]
               .sort((a, b) => a.title.localeCompare(b.title, undefined, { sensitivity: 'base' }))
               .slice(0, 3)
               .map((m) => (
                <button
                  key={m.id}
                  onClick={() => (openMatter ? openMatter(m.id) : go('matters'))}
                  className="w-full text-left px-5 py-3.5 flex items-center gap-3 hover:bg-ivory border-b border-stone-100 dark:border-white/10 last:border-0"
                >
                  <Briefcase size={16} className="text-stone-400 dark:text-stone-500 shrink-0" />
                  <span className="min-w-0">
                    <span className="block text-[14px] font-medium truncate">{m.title}</span>
                    <span className="block text-meta text-stone-400 dark:text-stone-500 capitalize">{m.status} · updated {when(m.updated_at)}</span>
                  </span>
                </button>
              ))}
            </div>
          )}
          {d.documents.length > 0 && (
            <>
              <p className="text-[13px] text-stone-400 dark:text-stone-500 font-medium mt-6 mb-2">Latest in your vault</p>
              <div className="space-y-1">
                {[...d.documents]
                  .sort((a, b) => a.title.localeCompare(b.title, undefined, { sensitivity: 'base' }))
                  .slice(0, 4)
                  .map((doc) => (
                  <button
                    key={doc.id}
                    onClick={() => go('interact')}
                    className="w-full text-left px-2 py-1.5 rounded-lex text-[13.5px] text-stone-600 dark:text-stone-300 hover:text-ink hover:bg-stone-100/70 dark:hover:bg-white/5 truncate transition-colors"
                  >
                    {doc.title}
                  </button>
                ))}
              </div>
            </>
          )}
        </div>
      </div>
      <footer className="mt-10 border-t border-stone-200/70 pt-5 pb-2 text-center dark:border-white/10">
        <p className="text-[12px] text-stone-500 dark:text-stone-400">
          Powered By Organic Vanaspati India Pvt. Ltd.
        </p>
      </footer>
    </div>
  )
}



