import { useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowLeft, BarChart3, Check, FileText, FolderUp, ListChecks, Paperclip, Scale, Search, Trash2, X } from 'lucide-react'
import { connectorsApi, dashboardApi, mattersApi, vaultApi } from '../api/client'
import { demoMode } from '../api/demo'
import { useSession } from '../stores/session'
import { useAuth } from '../stores/auth'
import { ConfirmDialog, DateChips, dateInRange, EmptyState, Pager, Spinner, StatCard, usePagination, type DateRange } from './ui'
import { StatusPill } from './MattersPage'
import AlertsPanel from './AlertsPanel'
import { CaseOverview, HearingsTab, PartiesTab, TasksTab, useCaseAccess } from './CaseTabs'
import { FeesTab } from './FeesTab'
import AssistantPage from './AssistantPage'
import InteractPage from './InteractPage'
import DraftPage from './DraftPage'
import ResearchPage from './ResearchPage'
import CloudFileBrowser from './CloudFileBrowser'
import {
  UploadProgressList, applyBatchCaps, batchLabelFor, UPLOAD_ACCEPT,
  UPLOAD_FORMATS_HINT, MAX_BATCH_FILES, MAX_BATCH_FOLDERS, type ProgressItemView,
} from './UploadProgress'

const ALL_TABS = ['Overview', 'Hearings', 'Tasks', 'Parties', 'Fees', 'Documents', 'Knowledge', 'Intelligence', 'Draft', 'Research', 'History', 'Alerts', 'Notes'] as const
// Demo has no case adapter: case tabs are hidden plainly.
const TABS = demoMode
  ? ALL_TABS.filter((t) => !['Hearings', 'Tasks', 'Parties', 'Fees'].includes(t))
  : ALL_TABS
type Tab = (typeof ALL_TABS)[number]

const KIND_LABEL: Record<string, string> = {
  query: 'Asked', research: 'Researched', workflow: 'Workflow', interact: 'Intelligence',
  draft: 'Draft', upload: 'Upload', document: 'Document filed', created: 'Created',
}

const HISTORY_CATEGORIES = [
  { id: 'all', label: 'All', icon: ListChecks },
  { id: 'research', label: 'Research', icon: Search },
  { id: 'draft', label: 'Draft', icon: FileText },
  { id: 'intelligence', label: 'Intelligence', icon: BarChart3 },
  { id: 'clause', label: 'Clause', icon: Scale },
] as const

type HistoryCategory = typeof HISTORY_CATEGORIES[number]['id']

function matchesHistoryCategory(item: import('../api/types').TimelineItem, category: HistoryCategory): boolean {
  if (category === 'all') return true
  const kind = item.kind.toLowerCase()
  if (category === 'research') return kind === 'research'
  if (category === 'draft') return kind === 'draft'
  if (category === 'intelligence') return kind === 'interact' || kind === 'intelligence'
  return kind === 'clause'
    || kind === 'clauses'
    || kind === 'autonomous_tools'
    || /\bclauses?\b/i.test(`${item.title} ${item.detail} ${item.excerpt}`)
}

export default function MatterPage({ matterId, back, go }: { matterId: string; back: () => void; go?: (view: string) => void }) {
  const [tab, setTab] = useState<Tab>('Overview')
  const detail = useQuery({ queryKey: ['matter', matterId], queryFn: () => mattersApi.get(matterId) })
  const m = detail.data

  return (
    <div className="w-full px-6 py-8">
      <button onClick={back} className="flex items-center gap-1.5 text-[13px] text-stone-500 dark:text-stone-400 hover:text-ink">
        <ArrowLeft size={14} /> All workspaces
      </button>

      {detail.isLoading || !m ? (
        <div className="mt-10"><Spinner label="Opening workspace…" /></div>
      ) : (
        <>
          <div className="mt-4 flex flex-wrap items-start gap-3">
            <div className="min-w-0 flex-1">
              <h1 className="font-display text-[2rem] leading-tight tracking-tight">{m.title}</h1>
              <p className="text-stone-500 dark:text-stone-400 mt-1 text-[14px]">
                {[m.client, m.kind].filter(Boolean).join(' · ')}
                {' · opened '}
                {new Date(m.created_at).toLocaleDateString('en-IN', { day: 'numeric', month: 'short', year: 'numeric' })}
              </p>
            </div>
            <StatusSelect matter={m} />
            <StatusPill status={m.status} />
          </div>

          <div className="mt-6 flex gap-1 border-b border-stone-200 dark:border-white/10 overflow-x-auto">
            {TABS.map((t) => (
              <button
                key={t}
                onClick={() => setTab(t)}
                className={`px-3.5 py-2 text-[14px] whitespace-nowrap border-b-2 -mb-px transition-colors ${
                  tab === t ? 'border-ink text-ink dark:text-[#f4f2ee] font-medium' : 'border-transparent text-stone-500 dark:text-stone-400 hover:text-ink'
                }`}
              >
                {t}
              </button>
            ))}
          </div>

          <div className="mt-6">
            {tab === 'Overview' && <Overview matter={m} />}
            {tab === 'Hearings' && <HearingsTab matter={m} />}
            {tab === 'Tasks' && <TasksTab matter={m} />}
            {tab === 'Parties' && <PartiesTab matter={m} />}
            {tab === 'Fees' && <FeesTab matter={m} />}
            {tab === 'Documents' && <Documents matterId={matterId} go={go} />}
            {tab === 'Knowledge' && <AssistantPage matterId={matterId} />}
            {tab === 'Intelligence' && <InteractPage matterId={matterId} go={go} />}
            {tab === 'Draft' && <DraftPage matterId={matterId} />}
            {tab === 'Research' && <ResearchPage matterId={matterId} go={go} />}
            {tab === 'History' && <History matterId={matterId} />}
            {tab === 'Alerts' && <AlertsPanel matterId={matterId} />}
            {tab === 'Notes' && <Notes matterId={matterId} initial={m.notes} initialUpdatedAt={m.updated_at} />}
          </div>
        </>
      )}
    </div>
  )
}

function StatusSelect({ matter }: { matter: import('../api/types').MatterDetail }) {
  const matterId = matter.id
  const status = matter.status
  const { role } = useCaseAccess(matter)
  const qc = useQueryClient()
  const toast = useSession((s) => s.toast)
  const update = useMutation({
    mutationFn: (s: string) =>
      mattersApi.update(matterId, { status: s, expected_updated_at: matter.updated_at }),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ['matter', matterId] })
      qc.invalidateQueries({ queryKey: ['matters'] })
      qc.invalidateQueries({ queryKey: ['cases'] })
      qc.invalidateQueries({ queryKey: ['case-reminders'] })
    },
    onError: (e) => {
      qc.invalidateQueries({ queryKey: ['matter', matterId] })
      toast('error', (e as Error).message)
    },
  })
  return (
    <select
      value={status}
      disabled={role === 'viewer' || update.isPending}
      onChange={(e) => update.mutate(e.target.value)}
      className="rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-1.5 text-[13px] outline-none focus:border-stone-400 disabled:opacity-60"
      title={role === 'viewer' ? 'View-only access — an editor or the Space owner can change status' : 'Workspace status'}
    >
      {['Active', 'On hold', 'Closed'].map((s) => <option key={s}>{s}</option>)}
    </select>
  )
}

function Overview({ matter }: { matter: import('../api/types').MatterDetail }) {
  const matterId = matter.id
  const notes = matter.notes
  const memory = useQuery({ queryKey: ['matter-memory', matterId], queryFn: () => mattersApi.memory(matterId) })
  const timeline = useQuery({ queryKey: ['matter-timeline', matterId], queryFn: () => mattersApi.timeline(matterId) })
  const d = memory.data
  return (
    <div>
      {/* Piece 34: the KPIs sit in ONE hairline-divided strip, not tiles. */}
      <div className="grid grid-cols-2 sm:grid-cols-4 sm:divide-x divide-stone-200 dark:divide-white/10 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] [&>*]:min-w-0">
        <StatCard label="Documents" value={d?.document_count ?? '—'} />
        <StatCard label="Chunks indexed" value={d?.chunk_count ?? '—'} />
        <StatCard label="Activities" value={d?.activity_count ?? '—'} />
        <StatCard
          label="Last activity"
          value={d?.last_activity_at ? new Date(d.last_activity_at).toLocaleDateString('en-IN', { day: 'numeric', month: 'short' }) : '—'}
        />
      </div>

      {!demoMode && <CaseOverview matter={matter} />}

      {notes && (
        <div className="mt-5 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-5 py-4">
          <p className="text-[12.5px] text-stone-400 dark:text-stone-500 font-medium">Notes</p>
          <p className="text-[14px] mt-1.5 whitespace-pre-wrap">{notes}</p>
        </div>
      )}

      <div className="mt-6">
        <p className="text-[12.5px] text-stone-400 dark:text-stone-500 font-medium">
          Workspace memory — who &amp; what this workspace is about
        </p>
        {memory.isLoading ? (
          <div className="mt-3"><Spinner /></div>
        ) : !d || d.entities.length === 0 ? (
          <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-2">No entities yet — file documents into this workspace and its memory builds itself.</p>
        ) : (
          <div className="mt-3 flex flex-wrap gap-2">
            {d.entities.map((e) => (
              <span key={e.name} className="rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-3 py-1.5 text-[13px]" title={`${e.kind} · mentioned in ${e.mentions} chunks`}>
                {e.name}
                <span className="text-stone-400 dark:text-stone-500 ml-1.5 text-[11px]">{e.kind} · {e.mentions}</span>
              </span>
            ))}
          </div>
        )}
      </div>

      <div className="mt-8">
        <p className="text-[12.5px] text-stone-400 dark:text-stone-500 font-medium">Recent history</p>
        <div className="mt-3">
          <TimelineList items={(timeline.data ?? []).slice(0, 6)} loading={timeline.isLoading} matterId={matterId} />
        </div>
      </div>
    </div>
  )
}

function TimelineList({ items, loading, matterId, full = false }: {
  items: import('../api/types').TimelineItem[]
  loading?: boolean
  matterId?: string
  /** Piece 69: the History tab gets the Dashboard treatment —
   *  date/kind filters, pagination and multi-select delete. The
   *  Overview's "Recent history" preview stays the simple list. */
  full?: boolean
}) {
  const myEmail = useAuth((s) => s.user?.email)
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  // Piece 33: delete on history entries — only the user's OWN
  // activity-backed entries carry an id and match their email;
  // system timeline items (document filed, brief created) and other
  // members' entries get no delete control. The trash opens the
  // shared consent dialog; deletion is permanent only on its
  // explicit confirm click.
  const [pending, setPending] = useState<import('../api/types').TimelineItem | null>(null)
  const [deleting, setDeleting] = useState(false)
  // Piece 69 state (used only in full mode).
  const [range, setRange] = useState<DateRange>('all')
  const [kindFilter, setKindFilter] = useState('all')
  const [categoryFilter, setCategoryFilter] = useState<HistoryCategory>('all')
  const [selecting, setSelecting] = useState(false)
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set())
  const [confirmingBulk, setConfirmingBulk] = useState(false)
  const [deletingBulk, setDeletingBulk] = useState(false)
  const kinds = [...new Set(items.map((t) => t.kind))]
  const filtered = full
    ? items.filter((t) =>
      matchesHistoryCategory(t, categoryFilter)
      && dateInRange(t.at, range)
      && (kindFilter === 'all' || t.kind === kindFilter))
    : items
  const pg = usePagination(filtered, 5)
  const shown = full ? pg.pageItems : items
  if (loading) return <Spinner />
  if (items.length === 0 && !full) return <EmptyState title="Nothing here yet" hint="Work done inside this workspace will appear in its history." />
  const deletable = (t: import('../api/types').TimelineItem) => !!t.id && !!myEmail && t.user_email === myEmail
  async function remove(id: string) {
    setDeleting(true)
    try {
      await dashboardApi.deleteActivity(id)
      await qc.invalidateQueries({ queryKey: ['matter-timeline', matterId] })
      await qc.invalidateQueries({ queryKey: ['dashboard'] })
      toast('success', 'History entry deleted')
    } catch (err) {
      toast('error', `Could not delete: ${(err as Error).message}`)
    } finally {
      setDeleting(false)
      setPending(null)
    }
  }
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
      await qc.invalidateQueries({ queryKey: ['matter-timeline', matterId] })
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
  return (
    <div className={full ? 'rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-4 sm:p-5' : ''}>
      {full && (
        <>
          <div className="border-b border-stone-200 dark:border-white/10 pb-3">
            <h2 className="font-display text-[18px] font-semibold">Matter History</h2>
            <div className="mt-3 flex items-center gap-2 flex-wrap">
              {HISTORY_CATEGORIES.map((category) => {
                const Icon = category.icon
                const active = categoryFilter === category.id
                return (
                  <button
                    key={category.id}
                    type="button"
                    aria-pressed={active}
                    onClick={() => { setCategoryFilter(category.id); pg.setPage(1) }}
                    className={`inline-flex items-center gap-1.5 rounded-full border px-3 py-1.5 text-[12.5px] font-medium transition-colors ${
                      active
                        ? 'border-[#21c063] bg-[#21c063] text-white'
                        : 'border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] text-stone-600 dark:text-stone-300 hover:border-[#21c063] hover:text-ink'
                    }`}
                  >
                    <Icon size={14} /> {category.label}
                  </button>
                )
              })}
            </div>
          </div>
          <div className="flex items-center gap-2 flex-wrap border-b border-stone-200 dark:border-white/10 py-3 mb-3">
            <DateChips value={range} onChange={(r) => { setRange(r); pg.setPage(1) }} />
            <select
              value={kindFilter}
              onChange={(e) => { setKindFilter(e.target.value); pg.setPage(1) }}
              className="rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-1.5 text-[12.5px] outline-none"
              title="Filter by type"
            >
              <option value="all">All types</option>
              {kinds.map((k) => <option key={k} value={k}>{KIND_LABEL[k] ?? k}</option>)}
            </select>
            {!selecting && filtered.some(deletable) && (
              <button
                onClick={() => setSelecting(true)}
                title="Select several history entries to delete them together"
                className="ml-auto flex items-center gap-1.5 rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-3 py-1.5 text-[12.5px] font-medium text-stone-500 dark:text-stone-400 hover:text-ink hover:border-stone-300 transition-colors"
              >
                <ListChecks size={13} /> Select
              </button>
            )}
          </div>
          {selecting && (
            <div className="flex items-center gap-2 flex-wrap mb-3 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-2.5">
              <span className="text-[13px] font-medium">{selected.size} selected</span>
              <button
                onClick={() => setSelected((prev) => new Set([...prev, ...pg.pageItems.filter(deletable).map((t) => t.id as string)]))}
                className="rounded-lex border border-stone-200 dark:border-white/10 px-2.5 py-1 text-[12px] text-stone-600 dark:text-stone-300 hover:text-ink hover:border-stone-300 transition-colors"
              >
                Select this page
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
        </>
      )}
      {full && filtered.length === 0 ? (
        <EmptyState
          title={items.length === 0 ? 'Nothing here yet' : `No ${HISTORY_CATEGORIES.find((category) => category.id === categoryFilter)?.label ?? 'matching'} history records`}
          hint={items.length === 0
            ? 'Work done inside this workspace will appear in its history.'
            : 'Try another category, date range, or type filter.'}
        />
      ) : (
    <div className="space-y-2">
      {shown.map((t, i) => {
        const mine = deletable(t)
        const checked = !!t.id && selected.has(t.id)
        return (
          <div key={t.id ?? i} className={`rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3 flex gap-3 ${checked ? 'bg-stone-100/70 dark:bg-white/5' : ''}`}>
            {selecting && mine && t.id && (
              <button onClick={() => toggleSelect(t.id as string)} title={checked ? 'Deselect this entry' : 'Select this entry'} className="shrink-0 self-start mt-0.5">
                <span className={`w-[18px] h-[18px] rounded-[5px] border flex items-center justify-center transition-colors ${checked ? 'bg-ink border-ink text-ivory' : 'border-stone-300 dark:border-white/25 text-transparent'}`}>
                  <Check size={12} strokeWidth={3} />
                </span>
              </button>
            )}
            <div className="min-w-0 flex-1">
              <p className="text-[14px] font-medium truncate">{t.title}</p>
              {t.excerpt && <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-0.5 line-clamp-2">{t.excerpt}</p>}
              <p className="text-[12px] text-stone-400 dark:text-stone-500 mt-1">
                {new Date(t.at).toLocaleString('en-IN', { day: 'numeric', month: 'short', hour: 'numeric', minute: '2-digit' })}
                {t.citations > 0 ? ` · ${t.citations} sources` : ''}
                {t.tokens > 0 ? ` · ${t.tokens.toLocaleString()} tokens` : ''}
                {t.user_email ? ` · ${t.user_email}` : ''}
              </p>
            </div>
            <span className="flex flex-col items-end gap-1.5 shrink-0">
              <span className="text-[11px] font-medium text-stone-500 dark:text-stone-400 h-fit whitespace-nowrap">
                {KIND_LABEL[t.kind] ?? t.kind}
              </span>
              {mine && t.id && !selecting && (
                <button
                  onClick={() => setPending(t)}
                  title="Delete this history entry"
                  className="p-1 rounded-lex text-stone-400 dark:text-stone-500 hover:text-[#a02c2c] hover:bg-[#feeaea] transition-colors"
                >
                  <Trash2 size={13} />
                </button>
              )}
            </span>
          </div>
        )
      })}
    </div>
      )}
      {full && filtered.length > 0 && (
        <Pager page={pg.page} pages={pg.pages} from={pg.from} to={pg.to} total={pg.total} onPage={pg.setPage} />
      )}
      {pending?.id && (
        <ConfirmDialog
          title="Delete this history entry permanently?"
          body={`"${pending.title}" will be removed from this workspace's history for good. Your token usage and billing records are not affected.`}
          busy={deleting}
          onConfirm={() => { void remove(pending.id as string) }}
          onCancel={() => setPending(null)}
        />
      )}
      {confirmingBulk && (
        <ConfirmDialog
          title={`Delete ${selected.size} history ${selected.size === 1 ? 'entry' : 'entries'} permanently?`}
          body="The selected entries will be removed from this workspace's history for good. Your token usage and billing records are not affected."
          busy={deletingBulk}
          onConfirm={() => { void deleteSelected() }}
          onCancel={() => setConfirmingBulk(false)}
        />
      )}
    </div>
  )
}

function History({ matterId }: { matterId: string }) {
  const timeline = useQuery({ queryKey: ['matter-timeline', matterId], queryFn: () => mattersApi.timeline(matterId) })
  return <TimelineList items={timeline.data ?? []} loading={timeline.isLoading} matterId={matterId} full />
}

function Documents({ matterId, go }: { matterId: string; go?: (view: string) => void }) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const detail = useQuery({ queryKey: ['matter', matterId], queryFn: () => mattersApi.get(matterId) })
  const allDocs = useQuery({ queryKey: ['vault-docs', 'all'], queryFn: vaultApi.list })
  const [paste, setPaste] = useState('')
  const [pasteTitle, setPasteTitle] = useState('')
  const [attachId, setAttachId] = useState('')

  const invalidate = () => {
    qc.invalidateQueries({ queryKey: ['matter', matterId] })
    qc.invalidateQueries({ queryKey: ['matter-memory', matterId] })
    qc.invalidateQueries({ queryKey: ['matters'] })
    qc.invalidateQueries({ queryKey: ['docs'] })
  }
  // ---- Add-documents progress (Piece 17): the same staged
  // Uploading → Indexing → Ready/Failed feedback Interact has,
  // rendered by the shared UploadProgressList — this panel used to
  // show a bare "Indexing…" button label for the whole ingest.
  // Items process sequentially (ingest is LLM-backed); Ready means
  // the server's ingest response landed, and a failure stays inline
  // with the server's error plus Retry/Dismiss.
  type AddPayload =
    | { kind: 'file'; file: File; title: string }
    | { kind: 'text'; title: string; text: string }
  interface AddItem extends ProgressItemView { payload: AddPayload }
  const [addItems, setAddItemsState] = useState<AddItem[]>([])
  const addItemsRef = useRef<AddItem[]>([])
  const addKeyRef = useRef(0)
  const addProcessingRef = useRef(false)
  const matterRef = useRef(matterId)
  matterRef.current = matterId
  const setAddItems = (next: AddItem[]) => {
    addItemsRef.current = next
    setAddItemsState(next)
  }
  const patchAddItem = (key: number, patch: Partial<AddItem>) =>
    setAddItems(addItemsRef.current.map((i) => (i.key === key ? { ...i, ...patch } : i)))
  const processAddQueue = async () => {
    if (addProcessingRef.current) return
    addProcessingRef.current = true
    try {
      for (;;) {
        const item = addItemsRef.current.find((i) => i.status === 'queued')
        if (!item) break
        const isFile = item.payload.kind === 'file'
        patchAddItem(item.key, {
          status: isFile ? 'uploading' : 'indexing',
          progress: isFile ? 0 : null,
          startedAt: Date.now(),
        })
        try {
          const p = item.payload
          const r = p.kind === 'file'
            ? await vaultApi.uploadFile(p.title, p.file, matterRef.current, (fraction) => {
                if (fraction !== null && fraction >= 1) {
                  patchAddItem(item.key, { status: 'indexing', progress: 1 })
                } else {
                  patchAddItem(item.key, { status: 'uploading', progress: fraction })
                }
              })
            : await vaultApi.uploadText(p.title, 'pasted.txt', p.text, matterRef.current)
          patchAddItem(item.key, { status: 'ready', progress: 1, note: `${r.chunks} chunks indexed` })
          invalidate()
          toast('success', demoMode
            ? 'Workspace upload simulated. Sample data is temporary; the file was not processed or saved.'
            : `Filed — ${r.chunks} chunks indexed`)
        } catch (e) {
          patchAddItem(item.key, { status: 'failed', error: (e as Error).message })
        }
      }
    } finally {
      addProcessingRef.current = false
    }
  }
  const enqueueAdd = (payload: AddPayload, name: string) => {
    const item: AddItem = { key: ++addKeyRef.current, name, status: 'queued', payload }
    setAddItems([...addItemsRef.current, item])
    void processAddQueue()
  }
  // ---- Multi-file intake (Piece 18): the file picker (multiple)
  // and the folder picker enqueue EVERY selected file into the same
  // staged queue, under the shared batch caps — overflow stays in
  // the list as 'skipped' with the reason, never silently dropped.
  // Each file's document title is its own name (the paste-title
  // field belongs to pasted text only).
  const [addBatchLabel, setAddBatchLabel] = useState<string | null>(null)
  const enqueueFiles = (files: { file: File; relPath: string }[]) => {
    if (files.length === 0) return
    const items: AddItem[] = applyBatchCaps(files).map(({ file, relPath, skipReason }) => ({
      key: ++addKeyRef.current,
      name: relPath || file.name,
      status: skipReason ? ('skipped' as const) : ('queued' as const),
      error: skipReason,
      payload: { kind: 'file', file, title: file.name.replace(/\.[^.]+$/, '') },
    }))
    setAddBatchLabel(batchLabelFor(files))
    setAddItems([...addItemsRef.current, ...items])
    void processAddQueue()
  }
  const attach = useMutation({
    mutationFn: () => mattersApi.attach(matterId, attachId),
    onSuccess: () => { invalidate(); setAttachId(''); toast('success', 'Document filed in this workspace') },
    onError: (e) => toast('error', (e as Error).message),
  })
  const detach = useMutation({
    mutationFn: (docId: string) => mattersApi.detach(matterId, docId),
    onSuccess: invalidate,
    onError: (e) => toast('error', (e as Error).message),
  })

  const docs = detail.data?.documents ?? []
  const filedIds = new Set(detail.data?.document_ids ?? [])
  const unfiled = (allDocs.data ?? []).filter((d) => !filedIds.has(d.id))

  return (
    <div>
      {detail.isLoading ? (
        <Spinner label="Loading documents…" />
      ) : docs.length === 0 ? (
        <EmptyState title="No documents in this workspace yet" hint="Upload a file, paste text, or file an existing Vault document below." />
      ) : (
        <div className="space-y-2">
          {docs.map((d) => (
            <div key={d.id} className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3 flex items-center gap-3">
              <FileText size={16} className="text-stone-400 dark:text-stone-500 flex-shrink-0" />
              <div className="min-w-0 flex-1">
                <p className="text-[14px] font-medium truncate">{d.title}</p>
                <p className="text-[12px] text-stone-400 dark:text-stone-500">
                  {d.chunks} chunks · {d.chars.toLocaleString()} chars ·{' '}
                  {new Date(d.ingested_at).toLocaleDateString('en-IN', { day: 'numeric', month: 'short', year: 'numeric' })}
                </p>
              </div>
              <button
                onClick={() => detach.mutate(d.id)}
                title="Remove from this workspace (document stays in the Vault)"
                className="text-stone-400 dark:text-stone-500 hover:text-ink p-1"
              >
                <X size={15} />
              </button>
            </div>
          ))}
        </div>
      )}

      <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-5 py-4 mt-5">
        <p className="text-[12.5px] text-stone-400 dark:text-stone-500 font-medium">Add documents</p>
        <div className="mt-3 flex flex-wrap items-center gap-3">
          <label className="btn-brand rounded-lex text-ivory px-3.5 py-2 text-[13px] font-medium cursor-pointer transition-colors">
            Upload files
            <input
              type="file" multiple className="hidden" accept={UPLOAD_ACCEPT}
              onChange={(e) => {
                const files = Array.from(e.target.files ?? []).map((file) => ({ file, relPath: '' }))
                e.target.value = ''
                enqueueFiles(files)
              }}
            />
          </label>
          <label className="rounded-lex border border-stone-300 dark:border-white/10 px-3.5 py-2 text-[13px] font-medium cursor-pointer hover:bg-stone-100 dark:hover:bg-white/10 transition-colors flex items-center gap-1.5">
            <FolderUp size={13} /> Upload folder
            <input
              type="file" className="hidden" accept={UPLOAD_ACCEPT}
              {...({ webkitdirectory: '' } as Record<string, string>)}
              onChange={(e) => {
                const files = Array.from(e.target.files ?? []).map((file) => ({
                  file,
                  relPath: file.webkitRelativePath || '',
                }))
                e.target.value = ''
                enqueueFiles(files)
              }}
            />
          </label>
          <CloudFileBrowser
            variant="dropdown"
            destination={detail.data?.title ? `Matter: ${detail.data.title}` : 'this Matter'}
            importLabel="Downloading and indexing file…"
            onOpenConnectors={() => go?.('connectors')}
            onImport={async (provider, file) => {
              const result = await connectorsApi.importFile(provider, file, matterId)
              await Promise.all([
                qc.invalidateQueries({ queryKey: ['docs'] }),
                qc.invalidateQueries({ queryKey: ['vault-docs'] }),
                qc.invalidateQueries({ queryKey: ['dashboard'] }),
                qc.invalidateQueries({ queryKey: ['stats'] }),
                qc.invalidateQueries({ queryKey: ['graph'] }),
                qc.invalidateQueries({ queryKey: ['matters'] }),
                qc.invalidateQueries({ queryKey: ['matter', matterId] }),
                qc.invalidateQueries({ queryKey: ['matter-memory', matterId] }),
                qc.invalidateQueries({ queryKey: ['matter-timeline', matterId] }),
              ])
              return demoMode
                ? `Demo import simulated for “${file.name}”; no external file was accessed or saved.`
                : `Imported “${file.name}” into ${detail.data?.title ?? 'this Matter'} (${result.chunks} chunks indexed).`
            }}
          />
        </div>
        <p className="mt-2 text-[12.5px] text-stone-400 dark:text-stone-500">
          Up to {MAX_BATCH_FILES} files and {MAX_BATCH_FOLDERS} folders per batch · {UPLOAD_FORMATS_HINT}
        </p>
        {unfiled.length > 0 && (
          <div className="mt-3 flex flex-wrap items-center gap-2">
            <select
              value={attachId} onChange={(e) => setAttachId(e.target.value)}
              className="rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-2 text-[13px] outline-none max-w-[240px]"
            >
              <option value="">File an existing Vault document…</option>
              {unfiled.map((d) => <option key={d.id} value={d.id}>{d.title}</option>)}
            </select>
            <button
              disabled={!attachId || attach.isPending}
              onClick={() => attach.mutate()}
              className="flex items-center gap-1.5 rounded-lex border border-stone-200 dark:border-white/10 px-3 py-2 text-[13px] font-medium disabled:opacity-40 hover:border-stone-300"
            >
              <Paperclip size={13} /> File it
            </button>
          </div>
        )}
        <input
          value={pasteTitle} onChange={(e) => setPasteTitle(e.target.value)}
          placeholder="Title for pasted text (optional)"
          className="mt-4 w-full rounded-lex border border-stone-200 dark:border-white/10 px-3 py-2 text-[13px] outline-none focus:border-stone-400 bg-white dark:bg-[#0a1a12]"
        />
        <textarea
          value={paste} onChange={(e) => setPaste(e.target.value)}
          placeholder="…or paste document text here"
          rows={4}
          className="mt-2 w-full rounded-lex border border-stone-200 dark:border-white/10 px-3 py-2 text-[13px] outline-none focus:border-stone-400 bg-white dark:bg-[#0a1a12]"
        />
        <button
          disabled={!paste.trim()}
          onClick={() => {
            enqueueAdd(
              { kind: 'text', title: pasteTitle || 'Pasted document', text: paste },
              pasteTitle || 'Pasted document',
            )
            setPaste('')
          }}
          className="mt-2 rounded-lex border border-stone-200 dark:border-white/10 px-3.5 py-2 text-[13px] font-medium disabled:opacity-40 hover:border-stone-300"
        >
          File pasted text
        </button>
        <UploadProgressList
          items={addItems}
          headerLabel={addBatchLabel ?? undefined}
          onClear={() => { setAddItems([]); setAddBatchLabel(null) }}
          onRetry={(key) => {
            patchAddItem(key, { status: 'queued', error: undefined, progress: null })
            void processAddQueue()
          }}
          onDismiss={(key) => setAddItems(addItemsRef.current.filter((i) => i.key !== key))}
        />
      </div>
    </div>
  )
}

function Notes({ matterId, initial, initialUpdatedAt }: {
  matterId: string; initial: string; initialUpdatedAt: string
}) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const [notes, setNotes] = useState(initial)
  const [expected, setExpected] = useState(initialUpdatedAt)
  const save = useMutation({
    mutationFn: () => mattersApi.update(matterId, { notes, expected_updated_at: expected }),
    onSuccess: (saved) => {
      setExpected(saved.updated_at)
      qc.invalidateQueries({ queryKey: ['matter', matterId] })
      qc.invalidateQueries({ queryKey: ['matters'] })
      toast('success', 'Notes saved to the workspace memory')
    },
    // 409: keep the typed notes, refresh the version snapshot.
    onError: async (e) => {
      qc.invalidateQueries({ queryKey: ['matter', matterId] })
      try { setExpected((await mattersApi.get(matterId)).updated_at) } catch { /* keep */ }
      toast('error', (e as Error).message)
    },
  })
  return (
    <div>
      <p className="text-[13px] text-stone-500 dark:text-stone-400">
        Workspace notes are part of its living memory — key facts, forum, next dates, strategy.
      </p>
      <textarea
        value={notes} onChange={(e) => setNotes(e.target.value)}
        rows={10}
        placeholder="What should anyone opening this workspace know?"
        className="mt-3 w-full rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3 text-[14px] outline-none focus:border-stone-400"
      />
      <button
        onClick={() => save.mutate()} disabled={save.isPending}
        className="btn-brand mt-3 rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
      >
        {save.isPending ? 'Saving…' : 'Save notes'}
      </button>
    </div>
  )
}
