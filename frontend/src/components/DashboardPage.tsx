import { useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import {
  ArrowRight, ArrowUp, Bot, Briefcase, Check, FileSearch, FlaskConical, ListChecks, Lock, MessageSquare, PenLine, Search, Sparkles, Trash2, Upload, X,
} from 'lucide-react'
import { casesApi, dashboardApi, mattersApi, type ActivityEvent } from '../api/client'
import { demoMode } from '../api/demo'
import {
  addDaysKey, calendarEvents, fmtIst, istDayEndIso, istDayKey, istDayStartIso, istTodayKey,
  type CaseEvent,
} from './CaseManagementPage'
import { useAuth } from '../stores/auth'
import { useSession } from '../stores/session'
import type { View } from './AppShell'
import { ConfirmDialog, DateChips, dateInRange, EmptyState, Pager, Spinner, usePagination, type DateRange } from './ui'

const KIND_META: Record<string, { label: string; icon: React.ElementType; view: View }> = {
  query: { label: 'Asked', icon: MessageSquare, view: 'assistant' },
  research: { label: 'Researched', icon: FlaskConical, view: 'research' },
  workflow: { label: 'Agent run', icon: Bot, view: 'agents' },
  interact: { label: 'Interacted', icon: FileSearch, view: 'interact' },
  draft: { label: 'Drafted', icon: PenLine, view: 'draft' },
  upload: { label: 'Uploaded', icon: Upload, view: 'vault' },
}

/** Noun labels for the history type-filter chips (KIND_META uses verbs). */
const KIND_FILTER_LABELS: Record<string, string> = {
  query: 'Knowledge',
  research: 'Research',
  workflow: 'Agents',
  interact: 'Intelligence',
  draft: 'Draft',
  upload: 'Uploads',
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

const ACTIONS: { view: View; icon: React.ElementType; title: string; hint: string }[] = [
  { view: 'assistant', icon: MessageSquare, title: 'Knowledge', hint: 'Cited answers from your vault' },
  { view: 'research', icon: FlaskConical, title: 'Research', hint: 'Hypotheses tested against evidence' },
  { view: 'agents', icon: Bot, title: 'Agents', hint: 'Contract review, due diligence, memos' },
  { view: 'interact', icon: FileSearch, title: 'Intelligence', hint: 'Summaries, chronologies, clause maps' },
  { view: 'draft', icon: PenLine, title: 'Draft', hint: 'Notices, agreements, petitions' },
  { view: 'private', icon: Lock, title: 'Private Vault', hint: 'Sealed documents only you can open' },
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
        <span className="text-[11px] text-stone-400 dark:text-stone-500 mt-0.5">used</span>
      </div>
    </div>
  )
}

/** Practice widget: today's hearings, overdue tasks, deadlines this
 *  week (Mon–Sun IST). Overdue tasks stop reminding after their due
 *  day, so this list is where they stay visible; limitation is red. */
function CaseWidget({ go, openMatter }: { go: (v: View) => void; openMatter?: (id: string) => void }) {
  const today = istTodayKey()
  const sunday = addDaysKey(today, 6 - ((new Date(`${today}T00:00:00Z`).getUTCDay() + 6) % 7))
  // shortcut: one calendar range from the epoch catches every overdue
  // task; past hearings in it are filtered out below. Split into a
  // tasks-only endpoint if a long practice history makes it heavy.
  const from = istDayStartIso('1970-01-01')
  const to = istDayEndIso(sunday)
  const cal = useQuery({
    queryKey: ['cases', 'dashboard', from, to],
    queryFn: () => casesApi.calendar(from, to),
  })
  const events = cal.data ? calendarEvents(cal.data) : []
  const sections: { title: string; rows: CaseEvent[]; empty: string; tag?: string }[] = [
    {
      title: "Today's hearings",
      rows: events.filter((e) => !e.isTask && istDayKey(e.at) === today),
      empty: 'No hearings today.',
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
          <div className="grid md:grid-cols-3 gap-6">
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
  const matters = useQuery({ queryKey: ['matters'], queryFn: mattersApi.list })
  const [heroQ, setHeroQ] = useState('')
  const [range, setRange] = useState<DateRange>('all')
  // History filters: type chips + free-text search over entry titles,
  // composing with the date-range chips above the list.
  const [kindFilter, setKindFilter] = useState<string>('all')
  const [histQuery, setHistQuery] = useState('')
  const kindCounts = new Map<string, number>()
  for (const e of dash.data?.recent_activity ?? []) {
    kindCounts.set(e.kind, (kindCounts.get(e.kind) ?? 0) + 1)
  }
  const presentKinds = Object.keys(KIND_META).filter((k) => kindCounts.has(k))
  const histQueryNorm = histQuery.trim().toLowerCase()
  const filteredActivity = (dash.data?.recent_activity ?? []).filter(
    (e) =>
      dateInRange(e.created_at, range) &&
      (kindFilter === 'all' || e.kind === kindFilter) &&
      (!histQueryNorm || e.title.toLowerCase().includes(histQueryNorm)),
  )
  const filtersActive = kindFilter !== 'all' || histQueryNorm !== ''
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

  if (dash.isLoading) return <Spinner label="Loading your dashboard…" />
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
        placeholder="Ask Clause anything…"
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
          <span className="text-[13px] text-stone-500 dark:text-stone-400 font-medium">Subscription</span>
          <span className="text-[12px] text-stone-500 dark:text-stone-400">{d.plan_name}</span>
        </p>
        <p className="text-[24px] font-medium tabular-nums leading-tight mt-1.5">
          {remaining.toLocaleString('en-IN')} <span className="text-[14px] font-normal text-stone-500 dark:text-stone-400">tokens left</span>
        </p>
        <p className="text-[12px] text-stone-500 dark:text-stone-400 mt-0.5">
          {d.tokens_used.toLocaleString('en-IN')} of {d.token_quota.toLocaleString('en-IN')} used · renews {fmtDate(d.period_end)}
        </p>
      </div>
    </div>

    <button
      onClick={() => go('plans')}
      className="btn-brand mt-3 inline-flex items-center gap-1.5 rounded-lex text-ivory px-4 py-2 text-[13px] font-medium transition-colors"
    >
      {isFree ? 'Upgrade your plan' : 'Manage subscription'} <ArrowRight size={13} />
    </button>

    <div className="grid grid-cols-4 gap-x-3 mt-5 pt-4">
  {[
    { n: d.counts.queries, first: 'questions', second: 'answered' },
    { n: d.counts.researches, first: 'research', second: 'reports' },
    { n: d.counts.drafts, first: 'drafts', second: 'created' },
    { n: d.counts.workflows, first: 'agent', second: 'runs' },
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
      <div className="grid sm:grid-cols-2 lg:grid-cols-3 gap-3">
        {ACTIONS.map((c) => (
          <button
            key={c.view}
            onClick={() => go(c.view)}
            className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-5 py-4 text-left hover:border-ink transition-colors group"
          >
            <span className="flex items-center justify-between">
              <c.icon size={18} className="text-stone-500 dark:text-stone-400 group-hover:text-ink transition-colors" />
              <ArrowRight size={14} className="text-stone-300 group-hover:text-ink group-hover:translate-x-0.5 transition-all" />
            </span>
            <p className="font-display text-lg mt-2.5">{c.title}</p>
            <p className="text-[13px] text-stone-500 dark:text-stone-400">{c.hint}</p>
          </button>
        ))}
      </div>

      {/* ——— Recent work + workspaces ——— */}
      <div className="grid lg:grid-cols-5 gap-6 mt-9">
        <div className="lg:col-span-3">
                <div className="flex items-center justify-between gap-3 mb-3 flex-wrap">
            <h2 className="font-display text-xl">Pick up where you left off</h2>
            <div className="flex items-center gap-2 flex-wrap">
              <DateChips value={range} onChange={(r) => { setRange(r); act.setPage(1) }} />
              {!selecting && filteredActivity.length > 0 && (
                <button
                  onClick={() => setSelecting(true)}
                  title="Select several history entries to delete them together"
                  className="flex items-center gap-1.5 rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-3 py-1.5 text-[12.5px] font-medium text-stone-500 dark:text-stone-400 hover:text-ink hover:border-stone-300 transition-colors"
                >
                  <ListChecks size={13} /> Select
                </button>
              )}
            </div>
          </div>
          <div className="flex items-center gap-2 flex-wrap mb-3">
            <div className="flex items-center gap-2 rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-3 py-1.5 min-w-[180px] max-w-xs flex-1">
              <Search size={13} className="text-stone-400 dark:text-stone-500 shrink-0" />
              <input
                value={histQuery}
                onChange={(e) => { setHistQuery(e.target.value); act.setPage(1) }}
                placeholder="Filter history…"
                className="flex-1 min-w-0 bg-transparent outline-none text-[13px] placeholder:text-stone-400"
              />
              {histQuery && (
                <button onClick={() => { setHistQuery(''); act.setPage(1) }} title="Clear search" className="text-stone-400 hover:text-ink shrink-0">
                  <X size={13} />
                </button>
              )}
            </div>
            <div className="flex items-center gap-1.5 flex-wrap">
              {[{ id: 'all', label: 'All' }, ...presentKinds.map((k) => ({ id: k, label: KIND_FILTER_LABELS[k] ?? k }))].map((chip) => (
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
          {selecting && (
            <div className="flex items-center gap-2 flex-wrap mb-3 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-2.5">
              <span className="text-[13px] font-medium">{selected.size} selected</span>
              <button
                onClick={() => setSelected((prev) => new Set([...prev, ...act.pageItems.map((e) => e.id)]))}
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
                  <Trash2 size={13} /> Delete selected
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
            <h2 className="font-display text-xl">Your workspaces</h2>
            <button onClick={() => go('matters')} className="text-[13px] text-stone-500 dark:text-stone-400 hover:text-ink inline-flex items-center gap-1">
              All workspaces <ArrowRight size={13} />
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
    </div>
  )
}
