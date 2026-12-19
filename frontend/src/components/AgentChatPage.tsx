import { useEffect, useMemo, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import ReactMarkdown from 'react-markdown'
import remarkGfm from 'remark-gfm'
import { Bot, Check, Download, FileText, FolderOpen, FolderPlus, ScanSearch, Send, Square, Upload, X } from 'lucide-react'
import { agentChatStream, mattersApi, ragApi, vaultApi } from '../api/client'
import type { AgentApproval, AgentChatMessage, AgentChatThread, Citation, DocumentInfo, EditRecord, ExportInfo } from '../api/types'
import { CitationCard } from './ui'
import { SourceModal, citeMarkdownComponents, linkifyCitations } from './SourceModal'
import { DiffView, ToolTraceList } from './AgentShared'
import { ComposerLibraryButtons, promptInsert } from './PromptPicker'
import {
  UploadProgressList, UPLOAD_ACCEPT, UPLOAD_FORMATS_HINT, MAX_BATCH_FILES, MAX_BATCH_FOLDERS,
  applyBatchCaps, batchLabelFor, filesFromDataTransfer,
} from './UploadProgress'

/** A suggestion chip (Piece 89): a prompt, not a form — clicking it
 *  puts the prompt into the ONE composer for the user to complete
 *  and send. */
export interface AgentSuggestion {
  label: string
  prompt: string
}

/** One live stream event in the in-flight turn's activity feed. */
type LiveEvent =
  | { kind: 'call'; n: number; tool: string; digest: string }
  | { kind: 'result'; n: number; tool: string; status: string; summary: string }
  | { kind: 'sub'; n: number; phase: string; goal?: string; stopped?: string; steps?: number; tokens?: number }

interface LiveTurn {
  events: LiveEvent[]
  text: string
  citations: Citation[]
  approvals: AgentApproval[]
  /** Piece 94: files the in-flight turn has handed over so far. */
  exports: ExportInfo[]
  /** Piece 98: the in-flight turn's thinking traces so far. */
  thinking: string[]
  status: string
  error: string | null
}

interface AgentUploadItem {
  key: number
  file: File
  relPath: string
  status: 'queued' | 'uploading' | 'indexing' | 'ready' | 'failed' | 'skipped'
  progress?: number | null
  error?: string
  note?: string
  docId?: string
  startedAt?: number
}

const EMPTY_LIVE: LiveTurn = { events: [], text: '', citations: [], approvals: [], exports: [], thinking: [], status: '', error: null }

/** A proposal awaiting (or having received) the user's decision.
 *  Pending shows what will happen and the Approve / Reject
 *  buttons, wired to the Piece 85 decide endpoints (the same
 *  endpoints serve every kind); decided shows the receipt.
 *  Kinds (Piece 90): edit shows the diff; create shows the new
 *  document's content preview; delete shows the removal warning. */
function ApprovalCard({ approval, record, busy, onDecide }: {
  approval: AgentApproval
  record?: EditRecord
  busy: boolean
  onDecide: (id: string, approve: boolean, grant?: boolean) => void
}) {
  const [dlError, setDlError] = useState<string | null>(null)
  const status = record?.status ?? 'pending'
  const kind = record?.kind ?? approval.kind ?? 'edit'
  const chunks = record?.chunk_count ?? approval.chunk_count ?? 0
  // While a create is pending, the full content is held on the
  // record; the stream event carries only a preview.
  const preview = record?.edited_text || approval.content_preview || ''
  const autoApplied = approval.auto_applied ?? null
  const heading =
    kind === 'create'
      ? `Pending your approval — create new document “${approval.doc_title}”`
      : kind === 'delete'
        ? `Pending your approval — delete “${approval.doc_title}”`
        : `Pending your approval — edit to “${approval.doc_title}”`
  const approveLabel =
    kind === 'create' ? 'Approve & create document' : kind === 'delete' ? 'Approve & delete' : 'Approve & write back'
  const footnote =
    kind === 'create'
      ? 'Approval ingests this as a new document in your vault and makes it searchable.'
      : kind === 'delete'
        ? 'Approval removes the document, its chunks, and its Workspace filings.'
        : 'Approval files a new version; the original stays in the vault.'
  const statusLabel =
    status === 'approved' ? 'Approved' : status === 'superseded' ? 'Superseded' : status === 'rejected' ? 'Rejected' : status
  return (
    <div className="rounded-lex-lg border border-amber-300/60 dark:border-amber-200/20 bg-amber-50 dark:bg-[#221a08] p-4">
      <p className="text-meta font-semibold text-stone-700 dark:text-stone-200">{heading}</p>
      <p className="text-meta2 text-stone-500 dark:text-stone-400 mt-1">{approval.instruction}</p>
      {kind === 'edit' && (
        <div className="mt-3">
          <DiffView diff={approval.diff} />
        </div>
      )}
      {kind === 'create' && preview && (
        <pre className="mt-3 max-h-64 overflow-y-auto whitespace-pre-wrap rounded-lex border border-stone-200 dark:border-white/10 bg-white/70 dark:bg-black/20 p-3 text-meta2 text-stone-700 dark:text-stone-200">
          {preview}
        </pre>
      )}
      {kind === 'delete' && (
        <p className="mt-3 rounded-lex border border-brand-red/30 bg-[#feeaea] px-3 py-2 text-meta2 text-[#a02c2c]">
          This permanently removes “{approval.doc_title}” and its {chunks} chunk{chunks === 1 ? '' : 's'} from the
          vault and unfiles it from every Workspace. This cannot be undone.
        </p>
      )}
      {autoApplied && status === 'pending' ? (
        <p className="text-meta2 mt-3 text-stone-600 dark:text-stone-300">
          Auto-approved under this thread’s approval grant — {autoApplied}
        </p>
      ) : status === 'pending' ? (
        <>
          <div className="flex flex-wrap items-center gap-2 mt-3">
            <button
              onClick={() => onDecide(approval.edit_id, true)}
              disabled={busy}
              className="btn-brand flex items-center gap-1.5 rounded-lex text-ivory px-3.5 py-1.5 text-meta2 font-medium disabled:opacity-40"
            >
              <Check size={14} /> {approveLabel}
            </button>
            <button
              onClick={() => onDecide(approval.edit_id, true, true)}
              disabled={busy}
              title="Approve this one and stop asking for this kind of change in this thread. You can revoke the grant from the thread header at any time."
              className="flex items-center gap-1.5 rounded-lex border border-brand-green/50 px-3.5 py-1.5 text-meta2 font-medium text-stone-700 dark:text-stone-200 disabled:opacity-40"
            >
              <Check size={14} /> Approve &amp; don’t ask again in this thread
            </button>
            <button
              onClick={() => onDecide(approval.edit_id, false)}
              disabled={busy}
              className="flex items-center gap-1.5 rounded-lex border border-stone-300 dark:border-white/15 px-3.5 py-1.5 text-meta2 font-medium text-stone-600 dark:text-stone-300 disabled:opacity-40"
            >
              <X size={14} /> Reject
            </button>
            <span className="text-meta text-stone-400 dark:text-stone-500">{footnote}</span>
          </div>
          {kind !== 'delete' && (
            <div className="flex flex-wrap items-center gap-1.5 mt-2.5">
              <span className="text-meta text-stone-400 dark:text-stone-500 mr-1">Download the proposed document:</span>
              {(['original', 'docx', 'rtf', 'pdf'] as const).map((f) => (
                <button
                  key={f}
                  onClick={() => {
                    setDlError(null)
                    ragApi.downloadEditProposal(approval.edit_id, f).catch((e) => setDlError((e as Error).message))
                  }}
                  className="rounded-lex border border-stone-300 dark:border-white/15 px-2.5 py-1 text-meta font-medium text-stone-600 dark:text-stone-300"
                >
                  {f === 'original' ? 'Original' : f === 'docx' ? 'Word (.docx)' : f === 'rtf' ? 'RTF' : 'PDF'}
                </button>
              ))}
              {dlError && <span className="text-meta text-[#a02c2c]">{dlError}</span>}
            </div>
          )}
        </>
      ) : (
        <p className="text-meta2 mt-3 text-stone-600 dark:text-stone-300">
          {statusLabel}
          {record?.receipt ? ` — ${record.receipt}` : ''}
        </p>
      )}
    </div>
  )
}

/** Piece 93: when one message carries several pending proposals,
 *  decide them together instead of one card at a time. */
function BatchDecideBar({ count, busy, onAll }: {
  count: number
  busy: boolean
  onAll: (approve: boolean) => void
}) {
  if (count < 2) return null
  return (
    <div className="flex flex-wrap items-center gap-2 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-2.5">
      <span className="text-meta2 font-medium text-stone-600 dark:text-stone-300">{count} proposals are waiting in this message:</span>
      <button
        onClick={() => onAll(true)}
        disabled={busy}
        className="btn-brand flex items-center gap-1.5 rounded-lex text-ivory px-3 py-1.5 text-meta2 font-medium disabled:opacity-40"
      >
        <Check size={14} /> Approve all
      </button>
      <button
        onClick={() => onAll(false)}
        disabled={busy}
        className="flex items-center gap-1.5 rounded-lex border border-stone-300 dark:border-white/15 px-3 py-1.5 text-meta2 font-medium text-stone-600 dark:text-stone-300 disabled:opacity-40"
      >
        <X size={14} /> Reject all
      </button>
    </div>
  )
}

/** Piece 94: the download buttons for the files one turn handed
 *  over. The file is rendered by the server at click time (or the
 *  retained original served), so the chip carries only the
 *  export's id + its display name. */
function ExportChips({ exports }: { exports: ExportInfo[] }) {
  const [dlError, setDlError] = useState<string | null>(null)
  if (exports.length === 0) return null
  const label = (f: string) =>
    f === 'pdf' ? 'PDF' : f === 'docx' ? 'Word (.docx)' : f === 'rtf' ? 'RTF' : f === 'original' ? 'Original file' : f.toUpperCase()
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      <span className="text-meta text-stone-400 dark:text-stone-500 mr-1">Attached:</span>
      {exports.map((x) => (
        <button
          key={x.id}
          onClick={() => {
            setDlError(null)
            ragApi.downloadExport(x.id).catch((e) => setDlError((e as Error).message))
          }}
          title={`Download “${x.doc_title}” as ${label(x.format)}`}
          className="flex items-center gap-1.5 rounded-lex border border-stone-300 dark:border-white/15 bg-white dark:bg-[#0a1a12] px-2.5 py-1.5 text-meta font-medium text-stone-600 dark:text-stone-300"
        >
          <Download size={13} /> {x.filename}
          <span className="text-stone-400 dark:text-stone-500">{label(x.format)}</span>
        </button>
      ))}
      {dlError && <span className="text-meta text-[#a02c2c]">{dlError}</span>}
    </div>
  )
}

function LiveEventList({ events }: { events: LiveEvent[] }) {
  if (events.length === 0) return null
  return (
    <div className="space-y-1.5">
      {events.map((e, i) => {
        if (e.kind === 'call') {
          return (
            <p key={i} className="text-meta2 text-stone-600 dark:text-stone-300">
              <span className="font-medium">{e.n}. {e.tool.replace('_', ' ')}</span>
              {e.digest && <span className="text-stone-400 dark:text-stone-500"> — {e.digest}</span>}
            </p>
          )
        }
        if (e.kind === 'result') {
          return (
            <p key={i} className="text-meta2 pl-4 text-stone-500 dark:text-stone-400">
              → {e.summary} <span className="text-stone-400 dark:text-stone-500">({e.status})</span>
            </p>
          )
        }
        return (
          <p key={i} className="text-meta2 text-stone-600 dark:text-stone-300">
            <span className="font-medium">Sub-agent {e.phase}</span>
            {e.goal && <span> — “{e.goal}”</span>}
            {e.phase === 'completed' && (
              <span className="text-stone-400 dark:text-stone-500"> · stopped: {e.stopped} · {e.steps} steps · ~{(e.tokens ?? 0).toLocaleString()} tok</span>
            )}
          </p>
        )
      })}
    </div>
  )
}

/** The one-box agent chat panel (Piece 86), reused as the whole
 *  Agents page in Piece 89: the Agents page renders this panel
 *  with its heading and suggestion chips, plus run history below.
 *  There is exactly one composer — this one. */
export function AgentChatPanel({ go, heading = 'Clause', subheading, suggestions, onTurnDone }: {
  go?: (view: string) => void
  heading?: string
  subheading?: string
  suggestions?: AgentSuggestion[]
  onTurnDone?: () => void
} = {}) {
  const qc = useQueryClient()
  const matters = useQuery({ queryKey: ['matters'], queryFn: mattersApi.list })
  const vaultDocs = useQuery({ queryKey: ['vault-docs-for-chat'], queryFn: vaultApi.list })
  const [editTick, setEditTick] = useState(0)
  const edits = useQuery({ queryKey: ['agent-chat-edits', editTick], queryFn: () => ragApi.listEdits() })
  // Piece 94: export records resolve the same way as edit records
  // (the same tick refreshes both after a turn completes).
  const exportsQuery = useQuery({ queryKey: ['agent-chat-exports', editTick], queryFn: () => ragApi.listExports() })
  const [threadTick, setThreadTick] = useState(0)
  const threads = useQuery({ queryKey: ['agent-chat-threads', threadTick], queryFn: ragApi.agentChatThreads })

  const [thread, setThread] = useState<AgentChatThread | null>(null)
  const [input, setInput] = useState('')
  // Piece 97 — the Workspaces checked in the composer. Empty =
  // whole vault (today's default). The FIRST selected Workspace
  // is the filing Workspace for new/edited documents.
  const [matterIds, setMatterIds] = useState<string[]>([])
  const matterId = matterIds[0] ?? ''
  const [scopeOpen, setScopeOpen] = useState(false)
  // Piece 92: the thread's agent profile (full | research | drafting).
  const [profile, setProfile] = useState('full')
  // Piece 98 — the composer's per-run toggles. Web is off by
  // default; Thinking is off by default; neither is a thread
  // default, so a new run starts clean unless the user turns
  // one on again. webAvailable is null until the server answers
  // (unknown), false when the web sidecar is absent.
  const [webOn, setWebOn] = useState(false)
  const [thinkingOn, setThinkingOn] = useState(false)
  const [webAvailable, setWebAvailable] = useState<boolean | null>(null)
  useEffect(() => {
    ragApi.agentChatWebStatus().then((s) => setWebAvailable(s.available)).catch(() => setWebAvailable(false))
  }, [])
  const [refDocIds, setRefDocIds] = useState<string[]>([])
  const [fileSearch, setFileSearch] = useState('')
  const [newFolderOpen, setNewFolderOpen] = useState(false)
  const [newFolderName, setNewFolderName] = useState('')
  const [creatingFolder, setCreatingFolder] = useState(false)
  const [folderError, setFolderError] = useState<string | null>(null)
  const [uploads, setUploadsState] = useState<AgentUploadItem[]>([])
  const [batchLabel, setBatchLabel] = useState<string | null>(null)
  const [dragging, setDragging] = useState(false)
  const [live, setLive] = useState<LiveTurn | null>(null)
  const [sendError, setSendError] = useState<string | null>(null)
  const [modalCitation, setModalCitation] = useState<Citation | null>(null)
  const [decided, setDecided] = useState<Record<string, EditRecord>>({})
  const abortRef = useRef<AbortController | null>(null)
  const endRef = useRef<HTMLDivElement | null>(null)
  const fileInputRef = useRef<HTMLInputElement>(null)
  const uploadsRef = useRef<AgentUploadItem[]>([])
  const refDocIdsRef = useRef(refDocIds)
  const matterIdRef = useRef<string | undefined>(undefined)
  const uploadKeyRef = useRef(0)
  const processingUploadsRef = useRef(false)
  refDocIdsRef.current = refDocIds
  matterIdRef.current = matterId || undefined

  const editsById = useMemo(() => {
    const map = new Map<string, EditRecord>()
    for (const e of edits.data ?? []) map.set(e.id, e)
    for (const [id, rec] of Object.entries(decided)) map.set(id, rec)
    return map
  }, [edits.data, decided])

  const exportsById = useMemo(() => {
    const map = new Map<string, ExportInfo>()
    for (const x of exportsQuery.data ?? []) map.set(x.id, x)
    return map
  }, [exportsQuery.data])

  useEffect(() => {
    endRef.current?.scrollIntoView({ behavior: 'smooth', block: 'end' })
  }, [thread?.messages.length, live?.text, live?.events.length])

  async function openThread(id: string) {
    if (live) return
    const t = await ragApi.agentChatThread(id)
    setThread(t)
    // Piece 97: restore the thread's multi-Workspace selection;
    // a pre-97 thread restores its single Workspace instead.
    setMatterIds(t.matter_ids?.length ? [...t.matter_ids] : t.matter_id ? [t.matter_id] : [])
    setProfile(t.profile ?? 'full')
    setRefDocIds([])
    setSendError(null)
  }

  // Piece 92: fork the current thread after message `messageIndex`
  // into a new thread that inherits the history up to that point.
  async function forkFrom(messageIndex: number) {
    if (!thread?.id || live) return
    try {
      const t = await ragApi.agentChatFork(thread.id, messageIndex + 1)
      setThread(t)
      // Piece 97: the fork inherits the thread's Workspaces.
      setMatterIds(t.matter_ids?.length ? [...t.matter_ids] : t.matter_id ? [t.matter_id] : [])
      setProfile(t.profile ?? 'full')
      setRefDocIds([])
      setThreadTick((x) => x + 1)
      setSendError(null)
    } catch (e) {
      setSendError((e as Error).message)
    }
  }

  function newChat() {
    if (live) return
    setThread(null)
    setInput('')
    setMatterIds([])
    setRefDocIds([])
    setSendError(null)
  }

  const decide = useMutation({
    mutationFn: (args: { id: string; approve: boolean; grant?: boolean }) =>
      args.approve
        ? ragApi.approveEdit(args.id, { grant: args.grant ?? false, threadId: thread?.id || undefined })
        : ragApi.rejectEdit(args.id),
    onSuccess: (rec, args) => {
      setDecided((d) => ({ ...d, [rec.id]: rec }))
      setEditTick((t) => t + 1)
      // A fresh grant changes the thread header's grant chips —
      // reload the thread so they appear without a manual refresh.
      if (args.grant && thread?.id) {
        ragApi.agentChatThread(thread.id).then(setThread).catch(() => undefined)
      }
    },
    onError: (e) => setSendError((e as Error).message),
  })

  /** Piece 93: the thread's active approval grants, derived from
   *  its session event log (grant events minus revocations). */
  const activeGrants = useMemo(() => {
    const set = new Set<string>()
    for (const e of thread?.events ?? []) {
      if (e.type === 'approval_grant' && e.class) set.add(e.class)
      if (e.type === 'approval_grant_revoked' && e.class) set.delete(e.class)
    }
    return [...set]
  }, [thread])

  async function revokeGrant(cls: string) {
    if (!thread?.id) return
    try {
      const t = await ragApi.agentChatRevokeGrant(thread.id, cls)
      setThread(t)
    } catch (e) {
      setSendError((e as Error).message)
    }
  }

  /** Piece 93: decide every still-pending proposal of a list. */
  async function decideAll(approvals: AgentApproval[], approve: boolean) {
    for (const a of approvals) {
      const rec = editsById.get(a.edit_id)
      if (a.auto_applied || (rec && rec.status !== 'pending')) continue
      await decide.mutateAsync({ id: a.edit_id, approve }).catch(() => undefined)
    }
  }

  async function send() {
    const message = input.trim()
    if (!message || live) return
    setInput('')
    setSendError(null)
    // The user's message shows immediately; the persisted copy
    // replaces it when the turn completes.
    const optimistic: AgentChatMessage = {
      role: 'user',
      text: message,
      created_at: new Date().toISOString(),
      doc_ids: refDocIds,
    }
    setThread((t) =>
      t
        ? { ...t, messages: [...t.messages, optimistic] }
        : { id: '', title: message.slice(0, 80), matter_id: matterId || null, matter_ids: matterIds, messages: [optimistic], created_at: optimistic.created_at, updated_at: optimistic.created_at },
    )
    setLive({ ...EMPTY_LIVE, status: 'Clause is working on your message…' })
    const controller = new AbortController()
    abortRef.current = controller
    let doneThreadId = ''
    try {
      await agentChatStream(
        { message, thread_id: thread?.id || undefined, matter_id: matterId || undefined, matter_ids: matterIds.length ? matterIds : undefined, doc_ids: refDocIds, profile, web: webOn, thinking: thinkingOn },
        {
          onStatus: (m) => setLive((l) => (l ? { ...l, status: m } : l)),
          onToolCall: (n, tool, digest) =>
            setLive((l) => (l ? { ...l, events: [...l.events, { kind: 'call', n, tool, digest }] } : l)),
          onToolResult: (n, tool, status, summary) =>
            setLive((l) => (l ? { ...l, events: [...l.events, { kind: 'result', n, tool, status, summary }] } : l)),
          onSubAgent: (phase, n, goal, stopped, steps, tokens) =>
            setLive((l) => (l ? { ...l, events: [...l.events, { kind: 'sub', n, phase, goal, stopped, steps, tokens }] } : l)),
          onApprovalRequired: (approval) =>
            setLive((l) => (l ? { ...l, approvals: [...l.approvals, approval] } : l)),
          onExportCreated: (exp) =>
            setLive((l) => (l && exp ? { ...l, exports: [...l.exports.filter((x) => x.id !== exp.id), exp] } : l)),
          onSources: (citations) => setLive((l) => (l ? { ...l, citations } : l)),
          onThinking: (text) => setLive((l) => (l && text ? { ...l, thinking: [...l.thinking, text] } : l)),
          onDelta: (text) => setLive((l) => (l ? { ...l, text: l.text + text } : l)),
          onError: (m) => setLive((l) => (l ? { ...l, error: m } : l)),
          onDone: (d) => {
            doneThreadId = d.thread_id
            // The done event carries the turn's exports too — merge
            // any the live export_created events missed.
            if (d.exports?.length) {
              setLive((l) => {
                if (!l) return l
                const merged = [...l.exports]
                for (const x of d.exports) if (!merged.some((y) => y.id === x.id)) merged.push(x)
                return { ...l, exports: merged }
              })
            }
          },
        },
        controller.signal,
      )
    } catch (e) {
      if ((e as Error).name !== 'AbortError') setSendError((e as Error).message)
    } finally {
      abortRef.current = null
      setLive(null)
      setRefDocIds([])
      setEditTick((t) => t + 1)
      setThreadTick((t) => t + 1)
      // Reload the authoritative thread (persisted messages, run
      // links, edit ids) — for a brand-new thread the id only
      // exists server-side, so it comes from the done event.
      const reloadId = doneThreadId || thread?.id
      if (reloadId) {
        const t = await ragApi.agentChatThread(reloadId).catch(() => null)
        if (t) {
          setThread(t)
          setProfile(t.profile ?? 'full')
        }
      }
      onTurnDone?.()
    }
  }

  function renderMessage(m: AgentChatMessage, i: number) {
    if (m.role === 'user') {
      return (
        <div key={i} className="flex justify-end">
          <div className="max-w-[85%] rounded-lex-lg bg-ink text-ivory px-4 py-3">
            <p className="text-[15px] whitespace-pre-wrap">{m.text}</p>
            {!!m.doc_ids?.length && (
              <p className="text-meta mt-1.5 opacity-70">
                Referenced: {m.doc_ids.map((id) => (vaultDocs.data ?? []).find((d) => d.id === id)?.title ?? id).join(', ')}
              </p>
            )}
          </div>
        </div>
      )
    }
    const citations = m.citations ?? []
    const messageExports = (m.export_ids ?? [])
      .map((id) => exportsById.get(id))
      .filter((x): x is ExportInfo => !!x)
    const approvals = (m.edit_ids ?? [])
      .map((id) => editsById.get(id))
      .filter((r): r is EditRecord => !!r)
      .map((r) => ({
        edit_id: r.id,
        doc_id: r.doc_id,
        doc_title: r.doc_title,
        instruction: r.instruction,
        diff: r.diff,
        kind: r.kind ?? 'edit',
        chunk_count: r.chunk_count ?? 0,
        content_preview: r.edited_text ?? '',
        // History renders from the record: an auto-applied
        // proposal is already decided there, with its receipt.
        auto_applied: null,
      }))
    return (
      <div key={i} className="space-y-3">
        {!!m.trace?.length && (
          <details className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3">
            <summary className="cursor-pointer text-meta2 font-medium text-stone-600 dark:text-stone-300">
              Clause activity — {m.trace.filter((t) => t.tool !== 'finish' && t.tool !== 'model').length} tool calls
            </summary>
            <div className="mt-3">
              <ToolTraceList trace={m.trace} />
            </div>
          </details>
        )}
        {!!m.thinking?.length && (
          <details className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3">
            <summary className="cursor-pointer text-meta2 font-medium text-stone-600 dark:text-stone-300">
              Thinking — {m.thinking.length} {m.thinking.length === 1 ? 'trace' : 'traces'}
            </summary>
            <div className="mt-3 space-y-3">
              {m.thinking.map((t, j) => (
                <p key={j} className="text-[14px] leading-relaxed text-stone-500 dark:text-stone-400 whitespace-pre-wrap">{t}</p>
              ))}
            </div>
          </details>
        )}
        <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-ivory dark:bg-[#14120f] p-5">
          <div className="prose-lex">
            <ReactMarkdown remarkPlugins={[remarkGfm]} components={citeMarkdownComponents(citations, setModalCitation)}>
              {linkifyCitations(m.text, citations)}
            </ReactMarkdown>
          </div>
        </div>
        <BatchDecideBar
          count={approvals.filter((a) => !a.auto_applied && (editsById.get(a.edit_id)?.status ?? 'pending') === 'pending').length}
          busy={decide.isPending}
          onAll={(approve) => void decideAll(approvals, approve)}
        />
        {approvals.map((a) => (
          <ApprovalCard key={a.edit_id} approval={a} record={editsById.get(a.edit_id)} busy={decide.isPending} onDecide={(id, approve, grant) => decide.mutate({ id, approve, grant })} />
        ))}
        <ExportChips exports={messageExports} />
        {citations.length > 0 && (
          <div className="grid gap-2">
            {citations.map((c) => <CitationCard key={c.chunk_id} citation={c} go={go} />)}
          </div>
        )}
        <p className="text-meta text-stone-400 dark:text-stone-500">
          {m.stopped && m.stopped !== 'finished' ? `Stopped: ${m.stopped} · ` : ''}
          {(m.tokens ?? 0) > 0 ? `~${(m.tokens ?? 0).toLocaleString()} tokens billed` : ''}
          {m.run_id ? ` · run ${m.run_id.slice(0, 8)}` : ''}
          {thread?.id && (
            <>
              {' · '}
              <button
                onClick={() => void forkFrom(i)}
                className="underline underline-offset-2 hover:text-stone-600 dark:hover:text-stone-200"
                title="Fork a new thread inheriting the conversation up to this message"
              >
                Fork from here
              </button>
            </>
          )}
        </p>
      </div>
    )
  }

  // Piece 97 — the Reference picker shows ONLY the checked
  // Workspaces' documents (their union), never the whole vault
  // behind a Workspace selection. Whole vault = every document.
  // Workspace membership comes from the existing per-Workspace
  // listing (vaultApi.listInMatter) — no second source of truth.
  const scopeKey = [...matterIds].sort().join('|')
  const scopedDocs = useQuery({
    queryKey: ['vault-docs-in-matters', scopeKey],
    queryFn: async () => {
      const lists = await Promise.all(matterIds.map((id) => vaultApi.listInMatter(id)))
      const seen = new Set<string>()
      const out: DocumentInfo[] = []
      for (const list of lists) for (const d of list) if (!seen.has(d.id)) { seen.add(d.id); out.push(d) }
      return out
    },
    enabled: matterIds.length > 0,
  })
  const scopeReady = matterIds.length === 0 ? vaultDocs.isSuccess : scopedDocs.isSuccess
  const scopeError = matterIds.length === 0 ? vaultDocs.error : scopedDocs.error
  const docsInScope = matterIds.length === 0 ? (vaultDocs.data ?? []) : (scopedDocs.data ?? [])
  const folderDetails = useQuery({
    queryKey: ['agent-chat-browse-folders', scopeKey],
    queryFn: () => Promise.all(matterIds.map((id) => mattersApi.get(id))),
    enabled: matterIds.length > 0,
  })
  const foldersInScope = (folderDetails.data ?? []).flatMap((matter) =>
    matter.folders.map((folder) => ({ ...folder, matterId: matter.id, matterTitle: matter.title })),
  )
  const searchTerm = fileSearch.trim().toLowerCase()
  const visibleDocs = docsInScope.filter((document) => document.title.toLowerCase().includes(searchTerm))
  const visibleFolders = foldersInScope.filter((folder) => folder.name.toLowerCase().includes(searchTerm))
  const selectedInScopeCount = docsInScope.filter((document) => refDocIds.includes(document.id)).length
  const allScopeDocsSelected = docsInScope.length > 0 && selectedInScopeCount === docsInScope.length

  // Piece 97 — a reference picked in one Workspace drops when
  // the selection no longer includes it — but only once the new
  // scope's documents have loaded, never on a still-loading
  // empty list.
  useEffect(() => {
    if (!scopeReady) return
    const inScope = new Set(docsInScope.map((d) => d.id))
    setRefDocIds((r) => (r.some((id) => !inScope.has(id)) ? r.filter((id) => inScope.has(id)) : r))
  }, [scopeReady, docsInScope])

  const setUploads = (next: AgentUploadItem[]) => {
    uploadsRef.current = next
    setUploadsState(next)
  }
  const patchUpload = (key: number, patch: Partial<AgentUploadItem>) =>
    setUploads(uploadsRef.current.map((item) => (item.key === key ? { ...item, ...patch } : item)))

  const processUploadQueue = async () => {
    if (processingUploadsRef.current) return
    processingUploadsRef.current = true
    try {
      for (;;) {
        const item = uploadsRef.current.find((upload) => upload.status === 'queued')
        if (!item) break
        patchUpload(item.key, { status: 'uploading', progress: 0, startedAt: Date.now() })
        try {
          const title = item.file.name.replace(/\.[^.]+$/, '')
          const report = await vaultApi.uploadFile(title, item.file, matterIdRef.current, (fraction) => {
            patchUpload(item.key, fraction !== null && fraction >= 1
              ? { status: 'indexing', progress: 1 }
              : { status: 'uploading', progress: fraction })
          })
          await Promise.all([
            qc.invalidateQueries({ queryKey: ['vault-docs-for-chat'] }),
            qc.invalidateQueries({ queryKey: ['vault-docs-in-matters'] }),
            qc.invalidateQueries({ queryKey: ['agent-chat-browse-folders'] }),
            qc.invalidateQueries({ queryKey: ['matters'] }),
          ])
          const docId = report.doc_id ?? undefined
          let note: string | undefined
          if (docId) {
            if (refDocIdsRef.current.includes(docId)) {
              note = 'already selected'
            } else {
              const next = [...refDocIdsRef.current, docId]
              refDocIdsRef.current = next
              setRefDocIds(next)
              note = 'selected as Clause reference'
            }
          }
          patchUpload(item.key, { status: 'ready', docId, note, progress: 1 })
        } catch (error) {
          patchUpload(item.key, { status: 'failed', error: (error as Error).message })
        }
      }
    } finally {
      processingUploadsRef.current = false
    }
  }

  const addFiles = (files: { file: File; relPath: string }[]) => {
    if (files.length === 0) return
    const items: AgentUploadItem[] = applyBatchCaps(files).map(({ file, relPath, skipReason }) => ({
      key: ++uploadKeyRef.current,
      file,
      relPath,
      status: skipReason ? 'skipped' : 'queued',
      error: skipReason,
    }))
    setBatchLabel(batchLabelFor(items))
    setUploads([...uploadsRef.current, ...items])
    void processUploadQueue()
  }

  const onDrop = async (event: React.DragEvent) => {
    event.preventDefault()
    setDragging(false)
    addFiles(await filesFromDataTransfer(event.dataTransfer))
  }

  const createMatterFolder = async (event: React.FormEvent) => {
    event.preventDefault()
    const name = newFolderName.trim()
    if (!matterId || !name || creatingFolder) return
    setCreatingFolder(true)
    setFolderError(null)
    try {
      await mattersApi.createFolder(matterId, name)
      await qc.invalidateQueries({ queryKey: ['agent-chat-browse-folders'] })
      await qc.invalidateQueries({ queryKey: ['matters'] })
      setNewFolderName('')
      setNewFolderOpen(false)
    } catch (error) {
      setFolderError((error as Error).message)
    } finally {
      setCreatingFolder(false)
    }
  }
  return (
    <div className="w-full px-6 py-10">
      <h1 className="font-display text-[2rem] tracking-tight flex items-center gap-3">
        <Bot className="text-stone-500 dark:text-stone-400" /> {heading}
      </h1>
      <p className="text-stone-500 dark:text-stone-400 mt-1.5 text-[15px]">
        {subheading ?? 'One box: ask a question, commission research, or tell it to change a document — Clause picks its own tools. Document edits, creations, and deletions are always proposed first and happen only on your approval.'}
      </p>

      <div className="grid grid-cols-1 lg:grid-cols-[minmax(0,1fr)_minmax(0,1fr)] xl:grid-cols-[390px_minmax(0,1fr)] gap-3 mt-6 items-stretch">
        <section
          className={`min-w-0 min-h-[520px] rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-4 flex flex-col ${dragging ? 'outline-dashed outline-2 outline-[#2ad06f] outline-offset-[-8px]' : ''}`}
          onDragOver={(event) => { event.preventDefault(); setDragging(true) }}
          onDragLeave={() => setDragging(false)}
          onDrop={(event) => { void onDrop(event) }}
        >
          <div className="flex flex-wrap items-center justify-between gap-3">
            <h2 className="flex items-center gap-2 text-[16px] font-semibold">
              <FolderOpen size={20} className="text-amber-500" />
              Browse Files
            </h2>
            <div className="flex flex-wrap items-center gap-2">
              <button
                type="button"
                onClick={() => { setNewFolderName(''); setFolderError(null); setNewFolderOpen(true) }}
                disabled={!matterId || creatingFolder}
                className="inline-flex items-center gap-1.5 rounded-lex border border-stone-300 dark:border-white/10 px-2.5 py-1.5 text-[12px] font-medium hover:bg-stone-100 dark:hover:bg-white/10 disabled:opacity-40"
              >
                <FolderPlus size={13} /> New Folder
              </button>
              <button
                type="button"
                onClick={() => fileInputRef.current?.click()}
                className="btn-brand inline-flex items-center gap-1.5 rounded-lex px-2.5 py-1.5 text-[12px]"
              >
                <Upload size={13} /> Upload File
              </button>
            </div>
          </div>

          <div className="relative mt-4">
            <ScanSearch size={16} className="absolute left-3 top-1/2 -translate-y-1/2 text-stone-400" />
            <input
              type="text"
              value={fileSearch}
              onChange={(event) => setFileSearch(event.target.value)}
              placeholder="Search files and folders..."
              className="w-full rounded-lex border border-stone-200 dark:border-white/10 bg-stone-50 dark:bg-white/5 pl-9 pr-3 py-2.5 text-[13px] outline-none focus:border-[#21c063]"
            />
          </div>

          <div className="mt-3 rounded-lex border border-stone-200 dark:border-white/10 bg-stone-50 dark:bg-white/5 px-3 py-2.5">
            <label className="flex items-start gap-2.5 cursor-pointer">
              <input
                type="checkbox"
                checked={allScopeDocsSelected}
                disabled={!scopeReady || docsInScope.length === 0}
                onChange={(event) => {
                  const scopeIds = new Set(docsInScope.map((document) => document.id))
                  setRefDocIds((current) => event.target.checked
                    ? [...new Set([...current, ...scopeIds])]
                    : current.filter((id) => !scopeIds.has(id)))
                }}
                className="accent-[#21c063] mt-0.5"
              />
              <span className="min-w-0">
                <span className="text-[13px] font-medium">
                  {matterIds.length === 0
                    ? 'All documents in the vault'
                    : matterIds.length === 1
                      ? 'All documents in this workspace'
                      : 'All documents in selected workspaces'} ({docsInScope.length})
                </span>
                <span className="block text-[11px] text-stone-400 dark:text-stone-500 mt-0.5">
                  Select to include these documents as references for Clause.
                </span>
              </span>
            </label>
          </div>

          <div className="mt-4 flex items-center justify-between text-[12px]">
            <span className="flex items-center gap-2 font-medium text-stone-600 dark:text-stone-300">
              <FileText size={15} /> My Documents ({docsInScope.length})
            </span>
            <span className="text-stone-400 dark:text-stone-500">{selectedInScopeCount}/{docsInScope.length} selected</span>
          </div>

          <div className="mt-2 flex-1 min-h-[150px] overflow-y-auto border-y border-stone-200 dark:border-white/10 divide-y divide-stone-100 dark:divide-white/10">
            <div className="px-2.5 py-2.5">
              <p className="flex items-center gap-2 text-[12px] font-medium text-stone-600 dark:text-stone-300">
                <FolderOpen size={14} /> Folders ({foldersInScope.length})
              </p>
              {matterIds.length === 0 ? (
                <p className="mt-1 px-2 text-[12px] text-stone-400 dark:text-stone-500">Choose a Workspace in the chat controls to browse its folders.</p>
              ) : folderDetails.isPending ? (
                <p className="mt-1 px-2 text-[12px] text-stone-400 dark:text-stone-500">Loading folders…</p>
              ) : folderDetails.isError ? (
                <p role="alert" className="mt-1 px-2 text-[12px] text-[#a02c2c]">Could not load folders: {folderDetails.error.message}</p>
              ) : visibleFolders.length > 0 ? (
                visibleFolders.map((folder) => (
                  <div key={`${folder.matterId}:${folder.id}`} className="mt-1 flex items-center gap-2 rounded-lex px-2 py-2 text-[13px] text-stone-600 dark:text-stone-300">
                    <FolderOpen size={14} className="shrink-0 text-amber-500" />
                    <span className="min-w-0 flex-1 truncate">{folder.name}</span>
                    {matterIds.length > 1 && <span className="max-w-24 truncate text-[10px] text-stone-400">{folder.matterTitle}</span>}
                  </div>
                ))
              ) : (
                <p className="mt-1 px-2 text-[12px] text-stone-400 dark:text-stone-500">
                  {searchTerm && foldersInScope.length > 0 ? 'No matching folders.' : 'No folders in the selected workspace.'}
                </p>
              )}
            </div>
            {visibleDocs.map((document) => (
              <label key={document.id} className="flex items-center gap-3 px-2.5 py-3 cursor-pointer hover:bg-stone-50 dark:hover:bg-white/5">
                <input
                  type="checkbox"
                  checked={refDocIds.includes(document.id)}
                  onChange={(event) => setRefDocIds((current) => event.target.checked
                    ? [...current, document.id]
                    : current.filter((id) => id !== document.id))}
                  className="accent-[#21c063]"
                />
                <FileText size={15} className="shrink-0 text-stone-400" />
                <span className="text-[13px] flex-1 min-w-0 truncate">{document.title}</span>
                <span className="text-[11px] text-stone-400 dark:text-stone-500 whitespace-nowrap">{document.chunks} chunks</span>
              </label>
            ))}
            {!scopeReady && !scopeError && <p className="px-3 py-3 text-[13px] text-stone-400">Loading documents…</p>}
            {scopeError && <p role="alert" className="px-3 py-3 text-[13px] text-[#a02c2c]">Could not load documents: {scopeError.message}</p>}
            {scopeReady && docsInScope.length === 0 && (
              <p className="px-3 py-3 text-[13px] text-stone-500 dark:text-stone-400">No documents in the selected scope yet. Upload files to add documents.</p>
            )}
            {scopeReady && docsInScope.length > 0 && visibleDocs.length === 0 && (
              <p className="px-3 py-3 text-[13px] text-stone-500 dark:text-stone-400">No matching files.</p>
            )}
          </div>

          <input
            ref={fileInputRef}
            type="file"
            multiple
            accept={UPLOAD_ACCEPT}
            className="hidden"
            onChange={(event) => {
              const files = Array.from(event.target.files ?? []).map((file) => ({ file, relPath: '' }))
              event.target.value = ''
              addFiles(files)
            }}
          />
          {uploads.length > 0 && (
            <div className="mt-3 max-h-40 overflow-y-auto">
              <UploadProgressList
                headerLabel={batchLabel ?? undefined}
                items={uploads.map((upload) => ({
                  key: upload.key,
                  name: upload.relPath || upload.file.name,
                  status: upload.status,
                  progress: upload.progress,
                  error: upload.error,
                  note: upload.note,
                  startedAt: upload.startedAt,
                }))}
                onClear={() => { setUploads([]); setBatchLabel(null) }}
                onRetry={(key) => {
                  patchUpload(key, { status: 'queued', error: undefined, progress: null })
                  void processUploadQueue()
                }}
                onDismiss={(key) => setUploads(uploadsRef.current.filter((upload) => upload.key !== key))}
              />
            </div>
          )}
          <p className="mt-3 text-[10.5px] leading-relaxed text-stone-400 dark:text-stone-500">
            Drop files or folders here to upload · up to {MAX_BATCH_FILES} files and {MAX_BATCH_FOLDERS} folders · {UPLOAD_FORMATS_HINT}
          </p>
        </section>

        {/* Conversation */}
        <section className="min-w-0 min-h-[520px] w-full rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-4">
          <div className="mb-3 flex justify-end">
            <select
              aria-label="Clause conversation"
              value={thread?.id ?? ''}
              disabled={!!live}
              onChange={(event) => {
                if (event.target.value) void openThread(event.target.value)
                else newChat()
              }}
              className="max-w-full rounded-lex border border-stone-300 dark:border-white/10 px-2.5 py-1.5 text-meta2 bg-white dark:bg-[#0a1a12] text-stone-600 dark:text-stone-300"
            >
              <option value="">New conversation</option>
              {(threads.data ?? []).map((item) => (
                <option key={item.id} value={item.id}>{item.title} · {item.message_count} messages</option>
              ))}
            </select>
          </div>
          <div className="space-y-5">
            {(thread?.messages ?? []).map(renderMessage)}
            {live && (
              <div className="space-y-3">
                <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3">
                  <p className="text-meta2 font-medium text-stone-600 dark:text-stone-300">
                    {live.status || 'Working…'}
                  </p>
                  <div className="mt-2">
                    <LiveEventList events={live.events} />
                  </div>
                </div>
                {!!live.thinking.length && (
                  <details className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3" open>
                    <summary className="cursor-pointer text-meta2 font-medium text-stone-600 dark:text-stone-300">
                      Thinking — {live.thinking.length} {live.thinking.length === 1 ? 'trace' : 'traces'}
                    </summary>
                    <div className="mt-3 space-y-3">
                      {live.thinking.map((t, i) => (
                        <p key={i} className="text-[14px] leading-relaxed text-stone-500 dark:text-stone-400 whitespace-pre-wrap">{t}</p>
                      ))}
                    </div>
                  </details>
                )}
                <BatchDecideBar
                  count={live.approvals.filter((a) => !a.auto_applied && (editsById.get(a.edit_id)?.status ?? 'pending') === 'pending').length}
                  busy={decide.isPending}
                  onAll={(approve) => void decideAll(live.approvals, approve)}
                />
                {live.approvals.map((a) => (
                  <ApprovalCard key={a.edit_id} approval={a} record={editsById.get(a.edit_id)} busy={decide.isPending} onDecide={(id, approve, grant) => decide.mutate({ id, approve, grant })} />
                ))}
                {live.text && (
                  <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-ivory dark:bg-[#14120f] p-5">
                    <div className="prose-lex">
                      <ReactMarkdown remarkPlugins={[remarkGfm]} components={citeMarkdownComponents(live.citations, setModalCitation)}>
                        {linkifyCitations(live.text, live.citations)}
                      </ReactMarkdown>
                    </div>
                  </div>
                )}
                <ExportChips exports={live.exports} />
                {live.error && (
                  <div className="rounded-lex border border-brand-red/30 bg-[#feeaea] px-4 py-3 text-meta2 text-[#a02c2c]">{live.error}</div>
                )}
              </div>
            )}
            <div ref={endRef} />
          </div>

          {sendError && (
            <div className="mt-4 rounded-lex border border-brand-red/30 bg-[#feeaea] px-4 py-3 text-meta2 text-[#a02c2c]">{sendError}</div>
          )}

          {/* Composer */}
          <div className="mt-5 running-border rounded-lex-lg border border-stone-300 dark:border-white/10 bg-white dark:bg-[#0a1a12]">
            <textarea
              id="agent-chat-input"
              value={input}
              onChange={(e) => setInput(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !e.shiftKey) {
                  e.preventDefault()
                  void send()
                }
              }}
              rows={3}
              placeholder="Ask about your documents, send Clause to research, or name a document and the change you want — for example, “Change the notice period in the tenancy note to two months.”"
              className="w-full resize-none px-4 pt-4 pb-2 text-[15px] outline-none placeholder:text-stone-400 bg-transparent"
            />
            {refDocIds.length > 0 && (
              <div className="flex flex-wrap gap-1.5 px-3 pb-1">
                {refDocIds.map((id) => (
                  <span key={id} className="inline-flex items-center gap-1 rounded-full bg-stone-100 dark:bg-white/10 px-2.5 py-1 text-meta text-stone-600 dark:text-stone-300">
                    {docsInScope.find((d) => d.id === id)?.title ?? id}
                    <button onClick={() => setRefDocIds((r) => r.filter((x) => x !== id))} aria-label="Remove reference">
                      <X size={12} />
                    </button>
                  </span>
                ))}
              </div>
            )}
            {thread?.id && activeGrants.length > 0 && (
              <div className="flex flex-wrap items-center gap-1.5 px-3 pb-2">
                <span className="text-meta text-stone-400 dark:text-stone-500">Approvals in this thread — don’t ask again for:</span>
                {activeGrants.map((cls) => (
                  <span key={cls} className="inline-flex items-center gap-1.5 rounded-full bg-emerald-50 dark:bg-emerald-500/10 border border-emerald-200 dark:border-emerald-400/20 px-2.5 py-1 text-meta text-emerald-800 dark:text-emerald-200">
                    {cls === 'edit' ? 'Edits' : cls === 'create' ? 'Creates' : 'Deletes'}
                    <button onClick={() => void revokeGrant(cls)} className="font-semibold underline underline-offset-2" aria-label={`Revoke the ${cls} approval grant`}>
                      Revoke
                    </button>
                  </span>
                ))}
              </div>
            )}
            <div className="flex flex-wrap items-center justify-between gap-2 px-3 pb-3 pt-1">
              <div className="flex items-center gap-2">
                {/* Piece 97 — multi-Workspace selection: a
                    "Whole vault" checkbox plus one checkbox per
                    Workspace. Empty selection = whole vault. */}
                <button
                  onClick={() => setScopeOpen((o) => !o)}
                  className="rounded-lex border border-stone-300 dark:border-white/10 px-2 py-1.5 text-meta2 bg-white dark:bg-[#0a1a12] outline-none focus:border-ink max-w-[220px] truncate"
                  aria-label="Workspaces"
                  title="Choose which Workspaces this chat answers from — check several, or leave Whole vault checked for everything."
                >
                  {matterIds.length === 0
                    ? 'Whole vault'
                    : matterIds.length === 1
                      ? (matters.data ?? []).find((m) => m.id === matterIds[0])?.title ?? '1 Workspace'
                      : `${matterIds.length} Workspaces`}
                </button>
                <select
                  value={profile}
                  onChange={(e) => setProfile(e.target.value)}
                  className="rounded-lex border border-stone-300 dark:border-white/10 px-2 py-1.5 text-meta2 bg-white dark:bg-[#0a1a12] outline-none focus:border-ink max-w-[170px]"
                  aria-label="Clause profile"
                  title="Clause profile: Full (all tools), Research (read-only — no file changes), Drafting & files (drafting and file operations). A profile only ever narrows what Clause may do in this thread."
                >
                  <option value="full">Full</option>
                  <option value="research">Research</option>
                  <option value="drafting">Drafting &amp; files</option>
                </select>
                {/* Piece 98 — library pills (Prompts + Templates,
                    format-only on insert, same shared component as
                    Draft/Interact) and the per-run Web + Thinking
                    toggles. Web is disabled with an honest label
                    while the server says the sidecar is absent. */}
                <ComposerLibraryButtons withTemplates onPick={promptInsert(input, setInput, 'agent-chat-input')} />
                <button
                  type="button"
                  onClick={() => webAvailable === false ? undefined : setWebOn((v) => !v)}
                  disabled={webAvailable === false}
                  aria-pressed={webOn}
                  title={webAvailable === false ? 'Web search is unavailable on this server (the web sidecar is not installed) — answers come from the vault only.' : 'Web: when on, this run may use live web sources where the vault cannot answer; web results are cited as [web:N].'}
                  className={`rounded-lex border px-2.5 py-1.5 text-meta2 ${webOn ? 'border-ink bg-ink text-ivory' : 'border-stone-300 dark:border-white/10 text-stone-600 dark:text-stone-300'} disabled:opacity-40`}
                >
                  {webAvailable === false ? 'Web unavailable' : `Web ${webOn ? 'on' : 'off'}`}
                </button>
                <button
                  type="button"
                  onClick={() => setThinkingOn((v) => !v)}
                  aria-pressed={thinkingOn}
                  title="Thinking: when on, Clause reasons step by step in a Thinking trace shown above the answer. Off behaves as today."
                  className={`rounded-lex border px-2.5 py-1.5 text-meta2 ${thinkingOn ? 'border-ink bg-ink text-ivory' : 'border-stone-300 dark:border-white/10 text-stone-600 dark:text-stone-300'}`}
                >
                  {`Thinking ${thinkingOn ? 'on' : 'off'}`}
                </button>
              </div>
              {live ? (
                <button
                  onClick={() => {
                    // Piece 92: Stop cancels the run server-side
                    // (the loop halts between steps and the run is
                    // recorded as cancelled), not just the stream.
                    if (thread?.id) void ragApi.agentChatCancel(thread.id).catch(() => undefined)
                    abortRef.current?.abort()
                  }}
                  className="flex items-center gap-2 rounded-lex border border-stone-300 dark:border-white/10 px-4 py-2 text-meta2 font-medium text-stone-600 dark:text-stone-300"
                >
                  <Square size={13} /> Stop
                </button>
              ) : (
                <button
                  onClick={() => void send()}
                  disabled={!input.trim()}
                  className="btn-brand flex items-center gap-2 rounded-lex text-ivory px-4 py-2 text-meta2 font-medium disabled:opacity-40"
                >
                  <Send size={14} /> Send
                </button>
              )}
            </div>
            {scopeOpen && (
              <div className="border-t border-stone-200 dark:border-white/10 px-4 py-3 max-h-56 overflow-y-auto">
                <p className="text-meta text-stone-400 dark:text-stone-500 mb-2">Clause answers only from the checked Workspaces; Whole vault means every document. New documents file into the first checked Workspace.</p>
                <div className="space-y-1">
                  <label className="flex items-center gap-2 text-meta2 text-stone-600 dark:text-stone-300 cursor-pointer">
                    <input
                      type="checkbox"
                      checked={matterIds.length === 0}
                      onChange={() => setMatterIds([])}
                    />
                    Whole vault
                  </label>
                  {(matters.data ?? []).map((m) => (
                    <label key={m.id} className="flex items-center gap-2 text-meta2 text-stone-600 dark:text-stone-300 cursor-pointer">
                      <input
                        type="checkbox"
                        checked={matterIds.includes(m.id)}
                        onChange={(e) => setMatterIds((r) => (e.target.checked ? [...r, m.id] : r.filter((x) => x !== m.id)))}
                      />
                      {m.title}
                    </label>
                  ))}
                  {(matters.data ?? []).length === 0 && <p className="text-meta2 text-stone-400">No Workspaces yet — create one from the Workspace page.</p>}
                </div>
              </div>
            )}
          </div>
          {/* Suggestion chips (Piece 89): prompts for the one
              composer — the fixed workflows, deep research, a
              draft, and the research team are all reached by
              steering the agent, never by separate forms. */}
          {!!suggestions?.length && (
            <div className="flex flex-wrap gap-2 mt-5">
              {suggestions.map((s) => (
                <button
                  key={s.label}
                  onClick={() => {
                    setInput(s.prompt)
                    document.getElementById('agent-chat-input')?.focus()
                  }}
                  disabled={!!live}
                  className="rounded-full border border-stone-300 dark:border-white/15 px-3.5 py-1.5 text-meta2 font-medium text-stone-600 dark:text-stone-300 hover:border-stone-400 disabled:opacity-40"
                >
                  {s.label}
                </button>
              ))}
            </div>
          )}
        </section>
      </div>

      {newFolderOpen && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
          onClick={() => { if (!creatingFolder) setNewFolderOpen(false) }}
        >
          <form
            role="dialog"
            aria-modal="true"
            aria-labelledby="create-agent-folder-title"
            onSubmit={createMatterFolder}
            onClick={(event) => event.stopPropagation()}
            className="w-full max-w-md rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-5 shadow-lex-md"
          >
            <div className="flex items-center gap-2">
              <FolderPlus size={18} className="text-[#21c063]" />
              <h2 id="create-agent-folder-title" className="font-display text-lg">Create a new folder</h2>
              <button
                type="button"
                onClick={() => setNewFolderOpen(false)}
                disabled={creatingFolder}
                aria-label="Close dialog"
                className="ml-auto rounded-lex p-1 text-stone-500 hover:bg-stone-100 dark:hover:bg-white/10 disabled:opacity-40"
              >
                <X size={16} />
              </button>
            </div>
            <p className="mt-1 text-[12px] text-stone-500 dark:text-stone-400">
              This folder will be created in {folderDetails.data?.find((matter) => matter.id === matterId)?.title ?? 'the selected workspace'}.
            </p>
            <label htmlFor="agent-folder-name" className="mt-4 block text-[12px] font-medium">
              Folder name
            </label>
            <input
              id="agent-folder-name"
              autoFocus
              value={newFolderName}
              onChange={(event) => setNewFolderName(event.target.value)}
              placeholder="e.g. Contracts"
              maxLength={100}
              className="mt-1.5 w-full rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-white/5 px-3 py-2.5 text-[13px] outline-none focus:border-[#21c063]"
            />
            {folderError && <p role="alert" className="mt-2 text-[12px] text-[#a02c2c]">{folderError}</p>}
            <div className="mt-5 flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setNewFolderOpen(false)}
                disabled={creatingFolder}
                className="rounded-lex border border-stone-200 dark:border-white/10 px-3 py-2 text-[12px] font-medium hover:bg-stone-50 dark:hover:bg-white/5 disabled:opacity-40"
              >
                Cancel
              </button>
              <button
                type="submit"
                disabled={creatingFolder || !newFolderName.trim()}
                className="btn-brand rounded-lex px-3.5 py-2 text-[12px] disabled:opacity-40"
              >
                {creatingFolder ? 'Creating…' : 'Create Folder'}
              </button>
            </div>
          </form>
        </div>
      )}
      {modalCitation && <SourceModal citation={modalCitation} onClose={() => setModalCitation(null)} go={go} />}
    </div>
  )
}

export default AgentChatPanel
