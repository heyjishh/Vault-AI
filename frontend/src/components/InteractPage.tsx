import { useEffect, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import ReactMarkdown from 'react-markdown'
import remarkGfm from 'remark-gfm'
import { ArrowUp, Bot, Briefcase, CalendarClock, ChevronDown, Copy, FileSearch, FileText, FolderOpen, FolderPlus, ListTree, Lock, RotateCcw, ScanSearch, ShieldAlert, Sparkles, Upload, X } from 'lucide-react'
import { createApi, interactStream, mattersApi, privateVaultApi, vaultApi, type InteractDocumentResult, type InteractResponse, type InteractSource } from '../api/client'
import type { Citation } from '../api/types'
import { useSession } from '../stores/session'
import { RefineControls, useRefine } from './RefineControls'
import { ComposerLibraryButtons, promptInsert } from './PromptPicker'
import AssistantAvatar from './AssistantAvatar'
import { SourceModal, citeMarkdownComponents, linkifyCitations } from './SourceModal'
import { ResponseDownload, exportCitations } from './ResponseDownload'
import {
  UploadProgressList, UPLOAD_ACCEPT, UPLOAD_FORMATS_HINT, MAX_BATCH_FILES, MAX_BATCH_FOLDERS,
  applyBatchCaps, batchLabelFor, filesFromDataTransfer,
} from './UploadProgress'

/** The intake helpers live in the shared upload module (Piece 18) so
 *  Interact, the Brief page and the Vault page all apply the same
 *  batch caps; re-exported here for this module's previous surface. */
export {
  UPLOAD_ACCEPT, MAX_BATCH_FILES, MAX_BATCH_FOLDERS, topFolderOf,
  applyBatchCaps, batchLabelFor, filesFromDataTransfer,
} from './UploadProgress'

export interface UploadItem {
  key: number
  file: File
  relPath: string
  status: 'queued' | 'uploading' | 'indexing' | 'ready' | 'failed' | 'skipped'
  /** Bytes-sent fraction (0..1) during 'uploading'; null when the
   *  transport cannot measure it (indeterminate bar). */
  progress?: number | null
  error?: string
  docId?: string
  /** e.g. "selected" / "already selected" / "selection full". */
  note?: string
  /** When this item started processing (ms epoch) — elapsed readout. */
  startedAt?: number
}

const ACTIONS = [
  { id: 'summary', label: 'Summary', icon: FileSearch, hint: 'Parties, key terms, dates, outcomes' },
  { id: 'chronology', label: 'Chronology', icon: CalendarClock, hint: 'Dated timeline of events' },
  { id: 'clauses', label: 'Key clauses', icon: ListTree, hint: 'Operative provisions & who they favour' },
  { id: 'risks', label: 'Risk review', icon: ShieldAlert, hint: 'Onerous terms, gaps, deadlines' },
  { id: 'chat', label: 'Ask the documents', icon: ScanSearch, hint: 'Free-form question across the selection' },
] as const

/** The document actions (chat is the composer, not a button). */
const ACTION_BUTTONS = ACTIONS.filter((a) => a.id !== 'chat')

/** Piece 16: the only places Interact may read from — no Web, no
 *  system data, ever. Server-enforced via the request's source. */
const SOURCES: { id: InteractSource; label: string; hint: string }[] = [
  { id: 'vault', label: 'Vault', hint: "This workspace's documents only" },
  { id: 'private', label: 'Private Vault', hint: 'Only your Confidential Vault' },
  { id: 'both', label: 'Both', hint: 'Workspace documents + Private Vault, labelled by source' },
]

/** Mirrors the server cap (MAX_INTERACT_DOCS in routes/create.rs):
 *  the analysis budget is split across the selected documents. */
export const MAX_INTERACT_DOCS = 20

function treatmentDot(status: string) {
  if (status === 'overruled') return '#a02c2c'
  if (status === 'good_law' || status === 'followed' || status === 'applied') return '#16a34a'
  return '#b7791f'
}

/** One Interact run in the Ask-style thread (Piece 16). */
interface ITurn {
  id: number
  action: string
  question: string | null
  source: InteractSource
  docIds: string[]
  /** Piece 13 refinement terms captured at send time (chat only). */
  refineTerms?: string[]
  status: 'pending' | 'streaming' | 'done' | 'error'
  output: string
  citations: Citation[]
  documents: InteractDocumentResult[]
  documentTitle: string
  truncated: boolean
  error: string | null
  startedAt: number
  elapsedMs: number | null
}

let turnSeq = 0

export default function InteractPage({ matterId, go }: {
  matterId?: string
  go?: (view: string) => void
} = {}) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  // History restore: reopen the exact analysis on its document set.
  const restore = useSession((s) => s.restore)
  const consumeRestore = useSession((s) => s.consumeRestore)
  const [selectedIds, setSelectedIds] = useState<string[]>([])
  const [fileSearch, setFileSearch] = useState('')
  // Brief-wide working set (Piece 9): in brief scope the default
  // selection is every document filed in the brief, up to the cap.
  const [briefWide, setBriefWide] = useState(true)
  // Piece 16: which sources Interact reads from.
  const [source, setSource] = useState<InteractSource>('vault')
  const [sourceMenuOpen, setSourceMenuOpen] = useState(false)
  const [newFolderOpen, setNewFolderOpen] = useState(false)
  const [newFolderName, setNewFolderName] = useState('')
  const [creatingFolder, setCreatingFolder] = useState(false)
  const [turns, setTurns] = useState<ITurn[]>([])
  const [sourceModal, setSourceModal] = useState<Citation | null>(null)
  const { data: vaultStatus } = useQuery({ queryKey: ['private-vault-status'], queryFn: privateVaultApi.status })
  const privUnlocked = vaultStatus?.unlocked === true
  // Known-locked only: while the status is still loading the server
  // remains the authority (its 400 lands in the turn as an error).
  const privateLocked = source !== 'vault' && vaultStatus !== undefined && !privUnlocked

  useEffect(() => {
    if (!restore || restore.kind !== 'interact') return
    const p = consumeRestore('interact')
    if (!p) return
    const ids = Array.isArray(p.document_ids) && p.document_ids.length > 0
      ? p.document_ids.map(String)
      : [String(p.document_id ?? '')].filter(Boolean)
    setBriefWide(false)
    setSelectedIds(ids)
    setTurns([{
      id: ++turnSeq,
      action: String(p.action ?? 'summary'),
      question: null,
      source: 'vault',
      docIds: ids,
      status: 'done',
      output: String(p.output ?? ''),
      citations: [],
      documents: [],
      documentTitle: String(p.document_title ?? ''),
      truncated: Boolean(p.truncated),
      error: null,
      startedAt: Date.now(),
      elapsedMs: null,
    }])
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [restore])

  // Brief-only vault: the document universe is exactly the active
  // brief — there is no full-vault scope or toggle. AppShell passes
  // the resolved active brief (the stored pick, or the default
  // brief when none is chosen); a brief page's Interact tab passes
  // its own brief.
  const effectiveMatterId = matterId
  const docs = useQuery({
    queryKey: ['vault-docs', effectiveMatterId ?? 'none'],
    queryFn: () => vaultApi.listInMatter(effectiveMatterId!),
    enabled: !!effectiveMatterId,
  })
  const matterDetail = useQuery({
    queryKey: ['matter', effectiveMatterId],
    queryFn: () => mattersApi.get(effectiveMatterId!),
    enabled: !!effectiveMatterId,
  })

  // Brief-wide derivation: whenever the shown brief (or its document
  // list) changes, the working set re-derives to the brief's first
  // MAX_INTERACT_DOCS documents. Any manual checkbox change leaves
  // brief-wide mode; the "All documents in this brief" row re-enters
  // it. Over-cap briefs are covered partially and the UI says so —
  // the derivation never silently truncates.
  const appliedWideKey = useRef<string | null>(null)
  useEffect(() => {
    // Entering a (new) brief scope resets to the brief-wide default.
    setBriefWide(false)
    appliedWideKey.current = null
  }, [effectiveMatterId])
  const briefWideKey = effectiveMatterId && docs.data
    ? `${effectiveMatterId}|${docs.data.map((d) => d.id).join(',')}`
    : null
  useEffect(() => {
    if (!briefWide || !briefWideKey || !docs.data) return
    if (appliedWideKey.current === briefWideKey) return
    appliedWideKey.current = briefWideKey
    setSelectedIds(docs.data.slice(0, MAX_INTERACT_DOCS).map((d) => d.id))
  }, [briefWide, briefWideKey, docs.data])

  useEffect(() => {
    // Arriving from document search? Select that document directly.
    const fromSearch = sessionStorage.getItem('jurisvault.interactDoc')
    if (!fromSearch) return
    sessionStorage.removeItem('jurisvault.interactDoc')
    setBriefWide(false)
    setSelectedIds([fromSearch])
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])
  const [question, setQuestion] = useState('')
  // Prompt refinement (Piece 13) for the chat question.
  const refineCtl = useRefine({ value: question, setValue: setQuestion, surface: 'interact' })

  // Piece 81: turns run over the streaming endpoint; if the stream
  // never gets going (transport failure), the turn falls back to
  // the blocking call instead of failing.
  const [busy, setBusy] = useState(false)
  const applyResult = (turnId: number, r: InteractResponse) =>
    setTurns((ts) => ts.map((t) => (t.id === turnId ? {
      ...t,
      status: 'done' as const,
      output: r.output,
      citations: r.citations ?? [],
      documents: r.documents ?? [],
      documentTitle: r.document_title,
      truncated: r.truncated,
      elapsedMs: Date.now() - t.startedAt,
    } : t)))
  const applyError = (turnId: number, message: string) =>
    setTurns((ts) => ts.map((t) => (t.id === turnId ? {
      ...t,
      status: 'error' as const,
      error: message,
      elapsedMs: Date.now() - t.startedAt,
    } : t)))

  const executeTurn = async (turn: ITurn) => {
    setBusy(true)
    let streamed = false
    let doneReceived = false
    let serverError: string | null = null
    try {
      await interactStream(
        {
          document_ids: turn.source === 'private' ? [] : turn.docIds,
          action: turn.action,
          question: turn.action === 'chat' ? turn.question ?? undefined : undefined,
          refine_terms: turn.action === 'chat' ? turn.refineTerms : undefined,
          source: turn.source,
        },
        {
          onSources: (citations) =>
            setTurns((ts) => ts.map((t) => (t.id === turn.id ? { ...t, citations } : t))),
          onDelta: (text) => {
            streamed = true
            setTurns((ts) => ts.map((t) => (t.id === turn.id
              ? { ...t, status: 'streaming' as const, output: t.output + text }
              : t)))
          },
          onDone: (r) => { doneReceived = true; applyResult(turn.id, r) },
          onError: (message) => { serverError = message },
        },
      )
    } catch {
      // Transport failure — handled by the fallback logic below.
    }
    if (!doneReceived) {
      if (serverError) {
        applyError(turn.id, serverError)
      } else if (!streamed) {
        try {
          const r = await createApi.interact(
            turn.source === 'private' ? [] : turn.docIds,
            turn.action,
            turn.action === 'chat' ? turn.question ?? undefined : undefined,
            turn.action === 'chat' ? turn.refineTerms : undefined,
            turn.source,
          )
          applyResult(turn.id, r)
        } catch (e) {
          applyError(turn.id, (e as Error).message)
        }
      } else {
        applyError(turn.id, 'The stream ended unexpectedly — press Retry.')
      }
    }
    setBusy(false)
  }

  const startTurn = (action: string, q: string | null, src: InteractSource, docIds: string[], refineTerms?: string[]) => {
    if (busy) return
    const turn: ITurn = {
      id: ++turnSeq,
      action,
      question: q,
      source: src,
      docIds,
      refineTerms,
      status: 'pending',
      output: '',
      citations: [],
      documents: [],
      documentTitle: '',
      truncated: false,
      error: null,
      startedAt: Date.now(),
      elapsedMs: null,
    }
    setTurns((ts) => [...ts, turn])
    void executeTurn(turn)
  }

  const sendChat = () => {
    const q = question.trim()
    if (!q) return
    // Piece 13: the terms captured by Refine ride along and fold
    // into the instruction server-side as a focus line.
    const terms = refineCtl.consumeTerms()
    startTurn('chat', q, source, [...selectedIds], terms.length ? terms : undefined)
    setQuestion('')
  }

  const toggleDoc = (id: string) => {
    // A manual pick narrows the brief-wide default into a manual set.
    setBriefWide(false)
    setSelectedIds((prev) => {
      if (prev.includes(id)) return prev.filter((x) => x !== id)
      if (prev.length >= MAX_INTERACT_DOCS) {
        toast('error', `Intelligence covers at most ${MAX_INTERACT_DOCS} documents at once — the analysis budget is split across the selection.`)
        return prev
      }
      return [...prev, id]
    })
  }

  const hasSelection = selectedIds.length > 0
  const chatBlocked = busy
    || !question.trim()
    || (source !== 'private' && !hasSelection)
    || privateLocked

  // ---- Upload (Piece 7): files/folders land in the vault through
  // the normal ingest route and are auto-selected on success. The
  // queue processes sequentially (the box is small and ingest is
  // LLM-backed); each file carries its own status, and one failure
  // never blocks the rest.
  const [uploads, setUploadsState] = useState<UploadItem[]>([])
  const [batchLabel, setBatchLabel] = useState<string | null>(null)
  const [dragging, setDragging] = useState(false)
  const uploadsRef = useRef<UploadItem[]>([])
  const selectedRef = useRef<string[]>([])
  const matterRef = useRef<string | undefined>(undefined)
  const keyRef = useRef(0)
  const processingRef = useRef(false)
  selectedRef.current = selectedIds
  matterRef.current = effectiveMatterId
  const fileInputRef = useRef<HTMLInputElement>(null)

  const setUploads = (next: UploadItem[]) => {
    uploadsRef.current = next
    setUploadsState(next)
  }
  const patchUpload = (key: number, patch: Partial<UploadItem>) =>
    setUploads(uploadsRef.current.map((u) => (u.key === key ? { ...u, ...patch } : u)))

  const processQueue = async () => {
    if (processingRef.current) return
    processingRef.current = true
    try {
      for (;;) {
        const item = uploadsRef.current.find((u) => u.status === 'queued')
        if (!item) break
        patchUpload(item.key, { status: 'uploading', progress: 0, startedAt: Date.now() })
        try {
          const title = item.file.name.replace(/\.[^.]+$/, '')
          // Uploading = bytes in flight (progress events). Once the
          // bytes are sent, the stage flips to Indexing and stays
          // there until the server's ingest response lands — Ready
          // means the document is indexed, not just received.
          const report = await vaultApi.uploadFile(title, item.file, matterRef.current, (fraction) => {
            if (fraction !== null && fraction >= 1) {
              patchUpload(item.key, { status: 'indexing', progress: 1 })
            } else {
              patchUpload(item.key, { status: 'uploading', progress: fraction })
            }
          })
          const docId = report.doc_id ?? undefined
          let note: string | undefined
          if (docId) {
            if (selectedRef.current.includes(docId)) {
              note = 'already selected'
            } else if (selectedRef.current.length >= MAX_INTERACT_DOCS) {
              note = `selection full (max ${MAX_INTERACT_DOCS}) — uploaded, not auto-selected`
            } else {
              selectedRef.current = [...selectedRef.current, docId]
              setSelectedIds(selectedRef.current)
              note = 'selected'
            }
          }
          patchUpload(item.key, { status: 'ready', docId, note, progress: 1 })
          qc.invalidateQueries({ queryKey: ['vault-docs'] })
        } catch (e) {
          patchUpload(item.key, { status: 'failed', error: (e as Error).message })
        }
      }
    } finally {
      processingRef.current = false
    }
  }

  const addFiles = (files: { file: File; relPath: string }[]) => {
    if (files.length === 0) return
    const items: UploadItem[] = applyBatchCaps(files).map(({ file, relPath, skipReason }) => ({
      key: ++keyRef.current,
      file,
      relPath,
      status: skipReason ? ('skipped' as const) : ('queued' as const),
      error: skipReason,
    }))
    setBatchLabel(batchLabelFor(items))
    setUploads([...uploadsRef.current, ...items])
    void processQueue()
  }

  const onDrop = async (e: React.DragEvent) => {
    e.preventDefault()
    setDragging(false)
    addFiles(await filesFromDataTransfer(e.dataTransfer))
  }

  const createMatterFolder = async (e: React.FormEvent) => {
    e.preventDefault()
    const name = newFolderName.trim()
    if (!effectiveMatterId || !name || creatingFolder) return
    setCreatingFolder(true)
    try {
      await mattersApi.createFolder(effectiveMatterId, name)
      await qc.invalidateQueries({ queryKey: ['matter', effectiveMatterId] })
      await qc.invalidateQueries({ queryKey: ['matters'] })
      setNewFolderName('')
      setNewFolderOpen(false)
      toast('success', `Folder “${name}” created`)
    } catch (e) {
      toast('error', (e as Error).message)
    } finally {
      setCreatingFolder(false)
    }
  }

  return (
    <div
      className={`w-full min-h-full px-4 py-5 ${dragging ? 'outline-dashed outline-2 outline-[#2ad06f] outline-offset-[-8px]' : ''}`}
      onDragOver={(e) => { e.preventDefault(); setDragging(true) }}
      onDragLeave={() => setDragging(false)}
      onDrop={onDrop}
    >
      <header className="mb-5">
        <h1 className="font-display text-[2rem] tracking-tight flex items-center gap-2">
          <Sparkles size={25} className="text-[#21c063]" />
          Intelligence
        </h1>
        <p className="text-stone-500 dark:text-stone-400 mt-1 text-[14px]">
          Ask questions and get insights from the documents you choose — workspace, Confidential Vault, or both.
        </p>
      </header>

      <div className="grid grid-cols-1 xl:grid-cols-[390px_minmax(0,1fr)] gap-3 min-h-[620px]">
        <section className="min-w-0 min-h-[520px] rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-4 flex flex-col">
          <div className="flex items-center justify-between gap-3">
            <h2 className="flex items-center gap-2 text-[16px] font-semibold">
              <FolderOpen size={20} className="text-amber-500" />
              Browse Files
            </h2>
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => { setNewFolderName(''); setNewFolderOpen(true) }}
                disabled={!effectiveMatterId}
                className="inline-flex items-center gap-1.5 rounded-lex border border-stone-300 dark:border-white/10 px-2.5 py-1.5 text-[12px] font-medium hover:bg-stone-100 dark:hover:bg-white/10 disabled:opacity-40"
              >
                <FolderPlus size={13} /> New Folder
              </button>
              <button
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
              onChange={(e) => setFileSearch(e.target.value)}
              placeholder="Search files and folders..."
              className="w-full rounded-lex border border-stone-200 dark:border-white/10 bg-stone-50 dark:bg-white/5 pl-9 pr-3 py-2.5 text-[13px] outline-none focus:border-[#21c063]"
            />
          </div>

          {effectiveMatterId && docs.data && (
            <div className="mt-3 rounded-lex border border-stone-200 dark:border-white/10 bg-stone-50 dark:bg-white/5 px-3 py-2.5">
              <label className="flex items-start gap-2.5 cursor-pointer">
                <input
                  type="checkbox"
                  checked={briefWide}
                  onChange={(e) => {
                    const checked = e.target.checked
                    setBriefWide(checked)

                    if (checked) {
                  appliedWideKey.current = null
                    } else {
                  appliedWideKey.current = briefWideKey
                    setSelectedIds([])
                   }
             }}
                  className="accent-[#21c063] mt-0.5"
                />
                <span className="min-w-0">
                  <span className="text-[13px] font-medium">All documents in this workspace ({docs.data.length})</span>
                  {docs.data.length > MAX_INTERACT_DOCS && (
                    <span className="block text-[11px] text-amber-700 dark:text-amber-300 mt-0.5">
                      Only the first {MAX_INTERACT_DOCS} of {docs.data.length} can be analysed at once.
                    </span>
                  )}
                  <span className="block text-[11px] text-stone-400 dark:text-stone-500 mt-0.5">
                    {briefWide ? 'Untick a file below to narrow the selection.' : 'Select to include the whole workspace.'}
                  </span>
                </span>
              </label>
            </div>
          )}

          <div className="mt-4 flex items-center justify-between text-[12px]">
            <span className="flex items-center gap-2 font-medium text-stone-600 dark:text-stone-300">
              <FileText size={15} /> My Documents ({docs.data?.length ?? 0})
            </span>
            <span className="text-stone-400 dark:text-stone-500">{selectedIds.length}/{MAX_INTERACT_DOCS} selected</span>
          </div>

          <div className="mt-2 flex-1 min-h-[150px] overflow-y-auto border-y border-stone-200 dark:border-white/10 divide-y divide-stone-100 dark:divide-white/10">
            {matterDetail.data && (
              <div className="px-2.5 py-2.5">
                <p className="flex items-center gap-2 text-[12px] font-medium text-stone-600 dark:text-stone-300">
                  <FolderOpen size={14} /> Folders ({matterDetail.data.folders?.length ?? 0})
                </p>
                {matterDetail.data.folders
                  ?.filter((folder) => folder.name.toLowerCase().includes(fileSearch.trim().toLowerCase()))
                  .map((folder) => (
                    <div key={folder.id} className="mt-1 flex items-center gap-2 rounded-lex px-2 py-2 text-[13px] text-stone-600 dark:text-stone-300">
                      <FolderOpen size={14} className="text-amber-500" />
                      <span className="truncate">{folder.name}</span>
                    </div>
                  ))}
              </div>
            )}
            {(docs.data ?? [])
              .filter((d) => d.title.toLowerCase().includes(fileSearch.trim().toLowerCase()))
              .map((d) => (
                <label key={d.id} className="flex items-center gap-3 px-2.5 py-3 cursor-pointer hover:bg-stone-50 dark:hover:bg-white/5">
                  <input
                    type="checkbox"
                    checked={selectedIds.includes(d.id)}
                    onChange={() => toggleDoc(d.id)}
                    className="accent-[#21c063]"
                  />
                  <FileText size={15} className="shrink-0 text-stone-400" />
                  <span className="text-[13px] flex-1 min-w-0 truncate">{d.title}</span>
                  <span className="text-[11px] text-stone-400 dark:text-stone-500 whitespace-nowrap">{d.chunks} chunks</span>
                </label>
              ))}
            {!effectiveMatterId && (
              <p className="px-3 py-3 text-[13px] text-stone-500 dark:text-stone-400">
                No workspace is active — choose one in the “Working in” switcher.
              </p>
            )}
            {effectiveMatterId && docs.isPending && (
              <p className="px-3 py-3 text-[13px] text-stone-400">Loading documents…</p>
            )}
            {docs.data && docs.data.length === 0 && (
              <p className="px-3 py-3 text-[13px] text-stone-500 dark:text-stone-400">
                No documents in this workspace yet. Upload files or add them from the workspace page.
              </p>
            )}
            {docs.data && docs.data.length > 0 && docs.data.filter((d) => d.title.toLowerCase().includes(fileSearch.trim().toLowerCase())).length === 0 && (
              <p className="px-3 py-3 text-[13px] text-stone-500 dark:text-stone-400">No matching files.</p>
            )}
          </div>

          <input
            ref={fileInputRef}
            type="file"
            multiple
            accept={UPLOAD_ACCEPT}
            className="hidden"
            onChange={(e) => {
              const files = Array.from(e.target.files ?? []).map((file) => ({ file, relPath: '' }))
              e.target.value = ''
              addFiles(files)
            }}
          />
          {uploads.length > 0 && (
            <div className="mt-3 max-h-40 overflow-y-auto">
              <UploadProgressList
                headerLabel={batchLabel ?? undefined}
                items={uploads.map((u) => ({
                  key: u.key,
                  name: u.relPath || u.file.name,
                  status: u.status,
                  progress: u.progress,
                  error: u.error,
                  note: u.note,
                  startedAt: u.startedAt,
                }))}
                onClear={() => { setUploads([]); setBatchLabel(null) }}
                onRetry={(key) => {
                  patchUpload(key, { status: 'queued', error: undefined, progress: null })
                  void processQueue()
                }}
                onDismiss={(key) => setUploads(uploadsRef.current.filter((u) => u.key !== key))}
              />
            </div>
          )}
          <p className="mt-3 text-[10.5px] leading-relaxed text-stone-400 dark:text-stone-500">
            Drop files or folders here to upload · up to {MAX_BATCH_FILES} files and {MAX_BATCH_FOLDERS} folders · {UPLOAD_FORMATS_HINT}
          </p>
        </section>

        <section className="min-w-0 min-h-[520px] rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-4 flex flex-col">
          <div className="flex items-center gap-3">
            <Bot size={28} className="text-[#21c063]" />
            <div>
              <h2 className="text-[16px] font-semibold">Intelligence</h2>
              <p className="text-[11px] text-stone-500 dark:text-stone-400">Ask questions, get insights, and work with your documents</p>
            </div>
          </div>
          {privateLocked && (
            <div className="mt-3 flex items-center gap-2 rounded-lex border border-amber-600/25 bg-[#fdf6e3] dark:bg-amber-950/30 px-3 py-2 text-[11px] text-[#7a5b12] dark:text-amber-200">
              <Lock size={13} className="shrink-0" />
              <span>Your Confidential Vault is locked — unlock it or switch the source to Vault.</span>
              {go && <button onClick={() => go('private')} className="ml-auto font-semibold underline whitespace-nowrap">Open Private Vault</button>}
            </div>
          )}

          <div className={`mt-3 ${turns.length > 0 ? 'flex-1 min-h-[180px] overflow-y-auto' : ''}`}>
            {turns.length === 0 ? (
              <div className="flex flex-col items-center text-center px-3 pt-1 pb-1">
                <div className="relative mb-3 flex items-center justify-center">
                  <div className="absolute h-20 w-52 rounded-full border border-[#21c063]/25 rotate-[-8deg]" />
                  <div className="absolute h-16 w-44 rounded-full border border-[#21c063]/30 rotate-[8deg]" />
                  <div className="relative flex items-center gap-0 text-[#6ee7a4]">
                    <FileText size={56} strokeWidth={1.4} className="drop-shadow-[0_0_16px_rgba(33,192,99,0.35)]" />
                    <span className="-ml-3 -mb-5 rounded-xl border border-[#21c063]/50 bg-[#0a1a12] p-2 text-[#2ad06f]">
                      <Bot size={27} strokeWidth={1.6} />
                    </span>
                  </div>
                  <Sparkles size={14} className="absolute -left-7 top-2 text-amber-400" />
                  <Sparkles size={12} className="absolute -right-7 bottom-1 text-[#21c063]" />
                </div>
                <h3 className="font-display text-[21px] leading-tight tracking-tight">
                  {source === 'private' ? 'What would you like to ask your Confidential Vault?' : 'What would you like to ask your documents?'}
                </h3>
                <p className="mt-2 max-w-md text-[13px] text-stone-500 dark:text-stone-400">
                  {source === 'private'
                    ? 'Only your private documents are read — nothing from this workspace.'
                    : hasSelection
                      ? `${selectedIds.length} document${selectedIds.length === 1 ? '' : 's'} selected and ready to explore.`
                      : 'Select documents on the left, or ask across your Confidential Vault.'}
                </p>
              </div>
            ) : (
              <div className="py-4">
                {turns.map((turn) => (
                  <TurnView
                    key={turn.id}
                    turn={turn}
                    onRetry={() => {
                      const fresh: ITurn = { ...turn, status: 'pending', error: null, output: '', startedAt: Date.now() }
                      setTurns((ts) => ts.map((t) => (t.id === turn.id ? fresh : t)))
                      void executeTurn(fresh)
                    }}
                    onCite={(c) => setSourceModal(c)}
                    retryDisabled={busy}
                  />
                ))}
              </div>
            )}
          </div>

          {source === 'private' && (
            <p className="mb-3 rounded-lex border border-stone-200 dark:border-white/10 bg-stone-50 dark:bg-white/5 px-3 py-2 text-[11px] text-stone-500 dark:text-stone-400">
              Private answers are never cached or saved to history.
            </p>
          )}

          <div className="relative running-border mt-2 rounded-lex-lg border border-stone-300 dark:border-white/10 bg-white dark:bg-[#0a1a12]">
            <textarea
              id="interact-input"
              value={question}
              onChange={(e) => {
                setQuestion(e.target.value)
                e.currentTarget.style.height = 'auto'
                e.currentTarget.style.height = `${e.currentTarget.scrollHeight}px`
              }}
              onKeyDown={(e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendChat() } }}
              placeholder={
                source === 'private'
                  ? 'Ask your Confidential Vault… e.g. What was the escrow amount?'
                  : 'Ask a question or describe a task across your documents…'
              }
              rows={5}
              style={{ minHeight: '156px', maxHeight: '600px', overflowY: 'auto' }}
              className="w-full resize-none px-4 pt-3 pb-2 text-[14px] outline-none placeholder:text-stone-400 bg-transparent rounded-t-lex-lg"
            />
            <div className="flex items-center justify-between gap-2 px-3 pb-3">
              <div className="flex items-center gap-2">
                <div className="relative">
                  <button
                    type="button"
                    onClick={() => setSourceMenuOpen((open) => !open)}
                    aria-expanded={sourceMenuOpen}
                    className="inline-flex items-center gap-1.5 rounded-full border border-stone-200 dark:border-white/10 px-2.5 py-1.5 text-[11px] text-stone-600 dark:text-stone-300 hover:border-stone-400"
                  >
                    {source === 'private' ? <Lock size={13} /> : source === 'both' ? <Briefcase size={13} /> : <FileSearch size={13} />}
                    {SOURCES.find((s) => s.id === source)?.label}
                    <ChevronDown size={12} />
                  </button>
                  {sourceMenuOpen && (
                    <div className="absolute bottom-full left-0 z-20 mb-2 w-64 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-1.5 shadow-lex-md">
                      {SOURCES.map((s) => (
                        <button
                          key={s.id}
                          type="button"
                          onClick={() => { setSource(s.id); setSourceMenuOpen(false) }}
                          className={`w-full rounded-lex px-2.5 py-2 text-left ${source === s.id ? 'bg-[#21c063]/10 text-ink dark:text-white' : 'hover:bg-stone-50 dark:hover:bg-white/5'}`}
                        >
                          <span className="flex items-center gap-2 text-[12px] font-medium">
                            {s.id === 'private' ? <Lock size={13} /> : s.id === 'both' ? <Briefcase size={13} /> : <FileSearch size={13} />}
                            {s.label}
                            {source === s.id && <span className="ml-auto text-[10px] text-[#168447]">Active</span>}
                          </span>
                          <span className="block pl-5 text-[10px] text-stone-400 dark:text-stone-500">{s.hint}</span>
                        </button>
                      ))}
                      {source === 'private' && (
                        <p className="px-2.5 py-2 text-[10px] leading-relaxed text-stone-500 dark:text-stone-400">
                          Workspace files are excluded, and private answers are not saved to history.
                        </p>
                      )}
                      {privateLocked && (
                        <div className="m-1 rounded-lex bg-[#fdf6e3] dark:bg-amber-950/30 px-2.5 py-2 text-[10px] text-[#7a5b12] dark:text-amber-200">
                          <span>Your Confidential Vault is locked.</span>
                          {go && <button onClick={() => go('private')} className="ml-1 font-semibold underline">Open Private Vault</button>}
                        </div>
                      )}
                    </div>
                  )}
                </div>
                <ComposerLibraryButtons withTemplates onPick={promptInsert(question, setQuestion, 'interact-input')} />
                <RefineControls ctl={refineCtl} disabled={!question.trim()} />
              </div>
              <button
                onClick={sendChat}
                disabled={chatBlocked}
                className="btn-brand inline-flex items-center gap-1.5 rounded-full px-4 py-2 text-[12px] disabled:opacity-40"
                title="Send (Enter)"
              >
                Interact <ArrowUp size={15} />
              </button>
            </div>
          </div>

          <div className="mt-5">
            {source === 'private' ? (
              <p className="text-[12px] text-stone-500 dark:text-stone-400">
                Actions need workspace documents — switch to Vault or Both to run a document review.
              </p>
            ) : (
              <>
                <div className="flex items-center gap-2 text-[11px] text-stone-500 dark:text-stone-400">
                  <span className="h-px flex-1 bg-stone-200 dark:bg-white/10" />
                  <span className="inline-flex items-center gap-1.5">Prompts <ChevronDown size={12} /></span>
                  <span className="h-px flex-1 bg-stone-200 dark:bg-white/10" />
                </div>
                <div className="mt-3 flex flex-wrap gap-1.5">
                  {ACTION_BUTTONS.map((a) => (
                    <button
                      key={a.id}
                      disabled={busy || !hasSelection}
                      onClick={() => startTurn(a.id, null, source, [...selectedIds])}
                      title={a.hint}
                      className="rounded-full border border-stone-200 dark:border-white/10 bg-stone-50 dark:bg-white/5 px-3 py-1.5 text-[11px] text-stone-600 dark:text-stone-300 hover:border-[#21c063] hover:text-[#168447] disabled:opacity-40"
                    >
                      {a.label}
                    </button>
                  ))}
                </div>
              </>
            )}
          </div>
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
            aria-labelledby="create-folder-title"
            onSubmit={createMatterFolder}
            onClick={(e) => e.stopPropagation()}
            className="w-full max-w-md rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-5 shadow-lex-md"
          >
            <div className="flex items-center gap-2">
              <FolderPlus size={18} className="text-[#21c063]" />
              <h2 id="create-folder-title" className="font-display text-lg">Create a new folder</h2>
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
              This folder will be created in {matterDetail.data?.title ?? 'the current workspace'}.
            </p>
            <label htmlFor="new-matter-folder-name" className="mt-4 block text-[12px] font-medium">
              Folder name
            </label>
            <input
              id="new-matter-folder-name"
              autoFocus
              value={newFolderName}
              onChange={(e) => setNewFolderName(e.target.value)}
              placeholder="e.g. Contracts"
              maxLength={100}
              className="mt-1.5 w-full rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-white/5 px-3 py-2.5 text-[13px] outline-none focus:border-[#21c063]"
            />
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
      {sourceModal && <SourceModal citation={sourceModal} onClose={() => setSourceModal(null)} go={go} />}
    </div>
  )
}

function TurnView({ turn, onRetry, onCite, retryDisabled }: {
  turn: ITurn
  onRetry: () => void
  onCite: (c: Citation) => void
  retryDisabled: boolean
}) {
  const toast = useSession((s) => s.toast)
  const [tick, setTick] = useState(0)
  useEffect(() => {
    if (turn.status !== 'pending' && turn.status !== 'streaming') return
    const h = setInterval(() => setTick((v) => v + 1), 500)
    return () => clearInterval(h)
  }, [turn.status])
  void tick
  const secs = (((turn.elapsedMs ?? Date.now() - turn.startedAt)) / 1000).toFixed(1)
  const actionLabel = ACTIONS.find((a) => a.id === turn.action)?.label ?? turn.action
  const heading = turn.action === 'chat'
    ? turn.question ?? ''
    : `${actionLabel} — ${turn.documentTitle || 'documents'}${turn.documents.length > 1 ? ` +${turn.documents.length - 1} more` : ''}`

  return (
    <div className="mb-10">
      <h2 className="font-display text-[1.6rem] leading-snug tracking-tight">{heading}</h2>

      {(turn.status === 'pending' || turn.status === 'streaming') && (
        <div className="mt-3 flex items-center gap-2.5 text-stone-500 dark:text-stone-400 text-[13px]">
          <AssistantAvatar size={22} playing float={false} />
          <span className="font-medium text-ink dark:text-[#f4f2ee]">Clause</span>
          {turn.status === 'streaming'
            ? 'Writing…'
            : turn.source === 'private' ? 'Reading your Confidential Vault…' : 'Reading the documents…'}
          <span className="text-stone-300">·</span>
          <span className="tabular-nums">{secs}s</span>
        </div>
      )}

      {turn.status === 'error' ? (
        <div className="mt-4 rounded-lex border border-brand-red/30 bg-[#feeaea] px-4 py-3 text-[13px] text-[#a02c2c] flex items-center justify-between">
          <span>{turn.error}</span>
          <button onClick={onRetry} disabled={retryDisabled} className="flex items-center gap-1.5 font-medium underline underline-offset-2 disabled:opacity-40">
            <RotateCcw size={13} /> Retry
          </button>
        </div>
      ) : (turn.status === 'done' || (turn.status === 'streaming' && turn.output.length > 0)) ? (
        <>
          {turn.documents.length > 0 && (
            <div className="flex gap-1.5 flex-wrap mt-3">
              {turn.documents.map((d) => (
                <span key={d.document_id} className="inline-flex items-center gap-1.5 rounded-lex bg-stone-100 dark:bg-[#122419] px-2.5 py-1 text-[12px] text-stone-600 dark:text-stone-300">
                  {d.document_title}
                  {d.truncated && <span className="text-stone-400 dark:text-stone-500">(partial)</span>}
                  {d.treatment && d.treatment.status !== 'unknown' && (
                    <span className="inline-flex items-center gap-1.5 text-[11px] text-stone-600 dark:text-stone-300" title={d.treatment.evidence_passage ?? undefined}>
                      <span className="w-1.5 h-1.5 rounded-full shrink-0" style={{ background: treatmentDot(d.treatment.status) }} />
                      {d.treatment.status.replace('_', ' ')}
                    </span>
                  )}
                </span>
              ))}
              {turn.truncated && <span className="text-[12px] text-stone-400 dark:text-stone-500 self-center">Long document set — analysed within the shared budget</span>}
            </div>
          )}
          <div className="prose-lex mt-3 text-[14.5px] leading-relaxed">
            <ReactMarkdown
              remarkPlugins={[remarkGfm]}
              components={turn.citations.length > 0 ? citeMarkdownComponents(turn.citations, onCite) : undefined}
            >
              {turn.citations.length > 0 ? linkifyCitations(turn.output, turn.citations) : turn.output}
            </ReactMarkdown>
          </div>

          {turn.citations.length > 0 && (
            <div className="mt-4 grid sm:grid-cols-2 gap-2.5">
              {turn.citations.map((c) => {
                const isPrivate = c.doc_id.startsWith('private:')
                return (
                  <button
                    key={c.chunk_id + c.doc_id}
                    onClick={() => onCite(c)}
                    title="View source"
                    className="text-left rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3 hover:border-stone-400 transition-colors"
                  >
                    <span className="flex items-center gap-2">
                      <span className="rounded bg-ink text-ivory px-1.5 py-0.5 text-[11px] font-mono font-semibold">{c.doc_id}</span>
                      {isPrivate && (
                        <span className="text-[11px] text-stone-500 dark:text-stone-400">Private</span>
                      )}
                      <span className="text-[13px] font-medium truncate">{c.doc_title ?? c.doc_id}</span>
                    </span>
                    <span className="block text-[12.5px] text-stone-500 dark:text-stone-400 leading-relaxed mt-1.5 line-clamp-3">{c.snippet}</span>
                  </button>
                )
              })}
            </div>
          )}

          <div className="mt-4 flex items-center gap-2">
            <button
              onClick={() => { navigator.clipboard.writeText(turn.output).catch(() => {}); toast('success', 'Answer copied') }}
              className="flex items-center gap-1.5 rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-1.5 text-[12px] font-medium text-stone-600 dark:text-stone-300 hover:text-ink hover:border-stone-300 transition-colors"
            >
              <Copy size={13} /> Copy
            </button>
            <ResponseDownload
              question={
                turn.action === 'chat'
                  ? turn.question ?? ''
                  : `${actionLabel} — ${turn.documents.length > 0 ? turn.documents.map((d) => d.document_title).join(', ') : turn.documentTitle || 'documents'}`
              }
              answerMarkdown={turn.output}
              citations={exportCitations(turn.citations)}
            />
            {turn.elapsedMs != null && (
              <span className="text-[12px] text-stone-400 dark:text-stone-500">answered in {(turn.elapsedMs / 1000).toFixed(1)}s</span>
            )}
          </div>
        </>
      ) : null}
    </div>
  )
}
