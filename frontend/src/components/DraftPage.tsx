import { useEffect, useRef, useState, type DragEvent, type FormEvent } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { demoMode } from '../api/demo'
import ReactMarkdown from 'react-markdown'
import remarkGfm from 'remark-gfm'
import {
  Briefcase, ClipboardList, Copy, Download, FilePenLine, FileText, FolderOpen, FolderPlus,
  Handshake, Lock, PenLine, Scale, ScanSearch, Sparkles, Upload, X,
} from 'lucide-react'
import { createApi, mattersApi, privateVaultApi, vaultApi, type DraftResponse } from '../api/client'
import type { Citation } from '../api/types'
import { RefineControls, useRefine } from './RefineControls'
import { ComposerLibraryButtons, promptInsert } from './PromptPicker'
import { CitationCard, Spinner } from './ui'
import { SourceModal, citeMarkdownComponents, linkifyCitations } from './SourceModal'
import { useSession } from '../stores/session'
import { useMatter } from '../stores/matter'
import {
  UploadProgressList, applyBatchCaps, batchLabelFor, filesFromDataTransfer,
  MAX_BATCH_FILES, MAX_BATCH_FOLDERS, UPLOAD_ACCEPT, UPLOAD_FORMATS_HINT,
} from './UploadProgress'

type DraftUploadItem = {
  key: number
  file: File
  relPath: string
  docId?: string
  status: 'queued' | 'uploading' | 'indexing' | 'ready' | 'failed' | 'skipped'
  progress?: number | null
  error?: string
  note?: string
  startedAt?: number
}

const MAX_SELECTED_DOCS = 20

const KINDS = [
  { id: 'legal_notice', label: 'Legal Notice', hint: 'Demand / reply notice in Indian practice', icon: FileText },
  { id: 'agreement', label: 'Agreement', hint: 'Parties, obligations, term, dispute resolution', icon: Handshake },
  { id: 'memo', label: 'Legal Memo (IRAC)', hint: 'Grounded in your vault’s sources', icon: Scale },
  { id: 'petition', label: 'Petition Outline', hint: 'Facts, grounds, interim relief, prayer', icon: ClipboardList },
  { id: 'letter', label: "Advocate's Letter", hint: 'Formal client-position letter', icon: FilePenLine },
] as const

const FILTERS = [
  { id: 'all', label: 'All' },
  { id: 'chronology', label: 'Chronology' },
  { id: 'summaries', label: 'Summaries' },
  { id: 'review', label: 'Review' },
  { id: 'drafting', label: 'Drafting' },
  { id: 'litigation', label: 'Litigation' },
  { id: 'compliance', label: 'Compliance' },
  { id: 'due_diligence', label: 'Due diligence' },
] as const

type DraftFilter = typeof FILTERS[number]['id']

const OUTPUT_CATEGORY_BY_KIND: Record<string, DraftFilter | undefined> = {
  legal_notice: 'drafting',
  agreement: 'drafting',
  memo: 'review',
  petition: 'drafting',
  letter: 'drafting',
}

const UNSUPPORTED_FILTERS: Partial<Record<DraftFilter, string>> = {
  chronology: 'Chronology',
  summaries: 'Summaries',
  litigation: 'Litigation',
  compliance: 'Compliance',
  due_diligence: 'Due diligence',
}

function OpenBookIllustration({ className = '', idPrefix = 'draft-book' }: { className?: string; idPrefix?: string }) {
  return (
    <svg viewBox="0 0 280 190" aria-hidden="true" focusable="false" className={className}>
      <defs>
        <linearGradient id={`${idPrefix}-left`} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0" stopColor="#f8fffc" />
          <stop offset="1" stopColor="#d9f4e8" />
        </linearGradient>
        <linearGradient id={`${idPrefix}-right`} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0" stopColor="#ffffff" />
          <stop offset="1" stopColor="#e9e4ff" />
        </linearGradient>
        <linearGradient id={`${idPrefix}-cover`} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0" stopColor="#17a673" />
          <stop offset="1" stopColor="#0d7669" />
        </linearGradient>
        <linearGradient id={`${idPrefix}-scale`} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0" stopColor="#21b981" />
          <stop offset="1" stopColor="#1689a2" />
        </linearGradient>
        <linearGradient id={`${idPrefix}-leaf`} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0" stopColor="#79dfb4" />
          <stop offset="1" stopColor="#4db9cf" />
        </linearGradient>
        <filter id={`${idPrefix}-shadow`} x="-20%" y="-20%" width="140%" height="150%">
          <feDropShadow dx="0" dy="7" stdDeviation="7" floodColor="#146c58" floodOpacity=".16" />
        </filter>
      </defs>
      <ellipse cx="140" cy="169" rx="104" ry="12" fill="#8ed9be" opacity=".22" />
      <path d="M46 135 C30 118 29 94 42 76 C56 94 59 113 46 135Z" fill={`url(#${idPrefix}-leaf)`} opacity=".55" />
      <path d="M50 145 C48 119 61 98 81 88 C78 112 67 132 50 145Z" fill="#86d8bc" opacity=".45" />
      <path d="M234 143 C248 121 248 97 234 78 C220 99 222 123 234 143Z" fill={`url(#${idPrefix}-leaf)`} opacity=".58" />
      <path d="M229 147 C228 121 215 101 196 91 C198 117 210 135 229 147Z" fill="#b7a8f3" opacity=".38" />
      <g filter={`url(#${idPrefix}-shadow)`}>
        <path d="M39 71 Q85 48 137 78 L137 151 Q84 123 40 146Z" fill={`url(#${idPrefix}-cover)`} />
        <path d="M140 78 Q192 48 241 71 L240 146 Q194 123 140 151Z" fill={`url(#${idPrefix}-cover)`} />
        <path d="M44 65 Q86 44 137 73 L137 142 Q87 116 44 137Z" fill={`url(#${idPrefix}-left)`} stroke="#bce8d4" strokeWidth="2" />
        <path d="M141 73 Q193 44 236 65 L236 137 Q193 116 141 142Z" fill={`url(#${idPrefix}-right)`} stroke="#c9c0f1" strokeWidth="2" />
        <path d="M140 75 L140 146" stroke="#52b994" strokeWidth="4" strokeLinecap="round" />
        <path d="M62 75 Q92 65 119 80 M61 88 Q91 79 119 93 M61 102 Q91 94 119 107" fill="none" stroke="#8acdb2" strokeWidth="3" strokeLinecap="round" opacity=".7" />
        <path d="M161 80 Q190 65 216 75 M161 94 Q190 80 216 89 M161 108 Q190 94 216 103" fill="none" stroke="#b1a2e3" strokeWidth="3" strokeLinecap="round" opacity=".62" />
      </g>
      <g fill="none" stroke={`url(#${idPrefix}-scale)`} strokeLinecap="round" strokeLinejoin="round">
        <path d="M140 34 V88 M119 47 H161 M140 43 L119 48 M140 43 L161 48" strokeWidth="5" />
        <path d="M119 49 L108 69 M119 49 L130 69 M161 49 L150 69 M161 49 L172 69" strokeWidth="2.5" />
        <path d="M103 69 Q119 81 135 69 M145 69 Q161 81 177 69" fill="#8edfc3" strokeWidth="3" />
        <path d="M129 91 H151 M133 87 H147 M136 84 H144" strokeWidth="4" />
        <circle cx="140" cy="31" r="5" fill="#b39cf0" stroke="none" />
      </g>
      <path d="M32 43 L35 50 L42 53 L35 56 L32 63 L29 56 L22 53 L29 50Z" fill="#8ad9bd" opacity=".8" />
      <path d="M247 43 L250 49 L256 52 L250 55 L247 61 L244 55 L238 52 L244 49Z" fill="#b7a8f3" opacity=".78" />
      <circle cx="65" cy="47" r="3" fill="#9addec" />
      <circle cx="219" cy="50" r="3" fill="#70d2a7" />
    </svg>
  )
}

function ScalesIllustration({ className = '' }: { className?: string }) {
  return (
    <svg viewBox="0 0 220 230" aria-hidden="true" focusable="false" className={className}>
      <defs>
        <linearGradient id="draft-watermark-scale" x1="0" y1="0" x2="1" y2="1">
          <stop offset="0" stopColor="#16a879" />
          <stop offset=".55" stopColor="#29a9ad" />
          <stop offset="1" stopColor="#8573da" />
        </linearGradient>
      </defs>
      <circle cx="110" cy="112" r="92" fill="#d8f6ea" opacity=".3" />
      <path d="M109 36 V171 M64 63 H154 M109 50 L64 65 M109 50 L154 65" fill="none" stroke="url(#draft-watermark-scale)" strokeWidth="9" strokeLinecap="round" strokeLinejoin="round" />
      <path d="M64 66 L43 109 M64 66 L85 109 M154 66 L133 109 M154 66 L175 109" fill="none" stroke="#398f91" strokeWidth="4" strokeLinecap="round" />
      <path d="M33 109 Q64 134 95 109 M123 109 Q154 134 185 109" fill="#85dcc0" stroke="#249b7e" strokeWidth="4" strokeLinejoin="round" />
      <path d="M77 177 H141 M86 167 H132 M95 157 H123" fill="none" stroke="url(#draft-watermark-scale)" strokeWidth="8" strokeLinecap="round" />
      <circle cx="109" cy="32" r="10" fill="#9a87e4" />
      <path d="M25 51 L30 62 L41 67 L30 72 L25 83 L20 72 L9 67 L20 62Z" fill="#74d2ac" opacity=".8" />
      <path d="M190 46 L194 55 L203 59 L194 63 L190 72 L186 63 L177 59 L186 55Z" fill="#a49ae8" opacity=".72" />
      <circle cx="36" cy="157" r="5" fill="#8ed9e4" />
      <circle cx="185" cy="153" r="4" fill="#8bd9ae" />
    </svg>
  )
}

export default function DraftPage({ matterId: fixedMatterId, go }: { matterId?: string; go?: (view: string) => void } = {}) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const storeMatterId = useMatter((s) => s.currentMatterId)
  const matterId = fixedMatterId ?? storeMatterId ?? undefined
  const [kind, setKind] = useState<string>('legal_notice')
  const [instructions, setInstructions] = useState('')
  const [activeFilter, setActiveFilter] = useState<DraftFilter>('all')
  const inputRef = useRef<HTMLTextAreaElement>(null)
  // Piece 68: "Use" on the Templates page seeds the Draft
  // instructions with the template, highlighted in the input.
  useEffect(() => {
    const seed = sessionStorage.getItem('jurisvault.templateSeed')
    if (!seed) return
    sessionStorage.removeItem('jurisvault.templateSeed')
    setInstructions(seed)
    window.setTimeout(() => {
      const el = document.getElementById('draft-input') as HTMLTextAreaElement | null
      if (el) {
        el.focus()
        try { el.setSelectionRange(0, seed.length) } catch { /* noop */ }
      }
    }, 80)
  }, [])
  const [useCorpus, setUseCorpus] = useState(true)
  // Piece 96: the vault controls Knowledge has had — Workspace vault
  // mode (ground only in the active workspace's documents) and the
  // Private Vault toggle (only offered while the vault is unlocked).
  const [briefVault, setBriefVault] = useState(false)
  const [priv, setPriv] = useState(false)
  const { data: matters } = useQuery({ queryKey: ['matters'], queryFn: mattersApi.list })
  const scopeMatter = matters?.find((m) => m.id === matterId)
  const matterDetail = useQuery({
    queryKey: ['matter', matterId],
    queryFn: () => mattersApi.get(matterId!),
    enabled: !!matterId,
  })
  const matterFolders = matterDetail.data?.folders ?? []
  const { data: vaultStatus } = useQuery({ queryKey: ['private-vault-status'], queryFn: privateVaultApi.status })
  const privAvailable = vaultStatus?.unlocked === true
  const [fileSearch, setFileSearch] = useState('')
  const [selectedIds, setSelectedIds] = useState<string[]>([])
  const [briefWide, setBriefWide] = useState(false)
  const [newFolderOpen, setNewFolderOpen] = useState(false)
  const [newFolderName, setNewFolderName] = useState('')
  const [creatingFolder, setCreatingFolder] = useState(false)
  const [uploads, setUploadsState] = useState<DraftUploadItem[]>([])
  const [batchLabel, setBatchLabel] = useState<string | null>(null)
  const [dragging, setDragging] = useState(false)
  const uploadsRef = useRef<DraftUploadItem[]>([])
  const selectedRef = useRef<string[]>([])
  const matterRef = useRef<string | undefined>(undefined)
  const uploadKeyRef = useRef(0)
  const processingRef = useRef(false)
  const fileInputRef = useRef<HTMLInputElement>(null)
  selectedRef.current = selectedIds
  matterRef.current = matterId
  const vaultDocs = useQuery({
    queryKey: ['vault-docs', matterId ?? 'none'],
    queryFn: () => vaultApi.listInMatter(matterId!),
    enabled: !!matterId,
  })
  const [result, setResult] = useState<DraftResponse | null>(null)
  const resultCitations = result?.citations ?? []
  const [modalCitation, setModalCitation] = useState<Citation | null>(null)
  // History restore: reopen the exact draft.
  const restore = useSession((s) => s.restore)
  const consumeRestore = useSession((s) => s.consumeRestore)
  useEffect(() => {
    if (!restore || restore.kind !== 'draft') return
    const p = consumeRestore('draft')
    if (!p) return
    setKind(String(p.kind ?? 'legal_notice'))
    setInstructions(String(p.instructions ?? ''))
    setResult({
      kind: String(p.kind ?? ''),
      draft: String(p.draft ?? ''),
      citations: (p.citations as DraftResponse['citations']) ?? [],
    })
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [restore])

  // Prompt refinement (Piece 13) for the draft instructions.
  const refineCtl = useRefine({ value: instructions, setValue: setInstructions, surface: 'draft' })
  useEffect(() => {
    const textarea = inputRef.current
    if (!textarea) return
    const maxHeight = 600
    textarea.style.height = 'auto'
    textarea.style.height = `${Math.min(textarea.scrollHeight, maxHeight)}px`
    textarea.style.overflowY = textarea.scrollHeight > maxHeight ? 'auto' : 'hidden'
  }, [instructions])

  useEffect(() => {
    selectedRef.current = []
    setSelectedIds([])
    setBriefWide(false)
  }, [matterId])

  const setUploads = (next: DraftUploadItem[]) => {
    uploadsRef.current = next
    setUploadsState(next)
  }
  const patchUpload = (key: number, patch: Partial<DraftUploadItem>) => {
    setUploads(uploadsRef.current.map((upload) => upload.key === key ? { ...upload, ...patch } : upload))
  }
  const processQueue = async () => {
    if (processingRef.current) return
    processingRef.current = true
    try {
      for (;;) {
        const item = uploadsRef.current.find((upload) => upload.status === 'queued')
        if (!item) break
        patchUpload(item.key, { status: 'uploading', progress: 0, startedAt: Date.now() })
        try {
          const title = item.file.name.replace(/\.[^.]+$/, '')
          const report = await vaultApi.uploadFile(title, item.file, matterRef.current, (fraction) => {
            patchUpload(item.key, fraction !== null && fraction >= 1
              ? { status: 'indexing', progress: 1 }
              : { status: 'uploading', progress: fraction })
          })
          const docId = report.doc_id ?? undefined
          let note: string | undefined
          if (docId) {
            if (selectedRef.current.includes(docId)) {
              note = 'already selected'
            } else if (selectedRef.current.length >= MAX_SELECTED_DOCS) {
              note = `selection full (max ${MAX_SELECTED_DOCS}) — uploaded, not auto-selected`
            } else {
              selectedRef.current = [...selectedRef.current, docId]
              setSelectedIds(selectedRef.current)
              setBriefVault(!!matterRef.current)
              setUseCorpus(true)
              note = 'selected'
            }
          }
          patchUpload(item.key, { status: 'ready', docId, note, progress: 1 })
          await qc.invalidateQueries({ queryKey: ['vault-docs'] })
          if (matterRef.current) await qc.invalidateQueries({ queryKey: ['matter', matterRef.current] })
        } catch (error) {
          patchUpload(item.key, { status: 'failed', error: (error as Error).message })
        }
      }
    } finally {
      processingRef.current = false
    }
  }
  const addFiles = (files: { file: File; relPath: string }[]) => {
    if (files.length === 0) return
    const items: DraftUploadItem[] = applyBatchCaps(files).map(({ file, relPath, skipReason }) => ({
      key: ++uploadKeyRef.current,
      file,
      relPath,
      status: skipReason ? 'skipped' : 'queued',
      error: skipReason,
    }))
    setBatchLabel(batchLabelFor(items))
    setUploads([...uploadsRef.current, ...items])
    void processQueue()
  }
  const onDrop = async (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault()
    setDragging(false)
    addFiles(await filesFromDataTransfer(event.dataTransfer))
  }
  const toggleDoc = (id: string) => {
    setBriefWide(false)
    if (selectedIds.includes(id)) {
      const next = selectedIds.filter((selectedId) => selectedId !== id)
      selectedRef.current = next
      setSelectedIds(next)
      setBriefVault(next.length > 0)
      return
    }
    if (selectedIds.length >= MAX_SELECTED_DOCS) {
      toast('error', `Draft file selection is limited to ${MAX_SELECTED_DOCS} documents.`)
      return
    }
    const next = [...selectedIds, id]
    selectedRef.current = next
    setSelectedIds(next)
    setBriefVault(true)
    setUseCorpus(true)
  }
  const selectWorkspaceDocs = (checked: boolean) => {
    setBriefWide(checked)
    const ids = checked ? (vaultDocs.data ?? []).slice(0, MAX_SELECTED_DOCS).map((document) => document.id) : []
    selectedRef.current = ids
    setSelectedIds(ids)
    setBriefVault(checked)
  }
  const createMatterFolder = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    const name = newFolderName.trim()
    if (!matterId || !name || creatingFolder) return
    setCreatingFolder(true)
    try {
      await mattersApi.createFolder(matterId, name)
      await Promise.all([
        qc.invalidateQueries({ queryKey: ['matter', matterId] }),
        qc.invalidateQueries({ queryKey: ['matters'] }),
      ])
      setNewFolderName('')
      setNewFolderOpen(false)
      toast('success', `Folder “${name}” created`)
    } catch (error) {
      toast('error', (error as Error).message)
    } finally {
      setCreatingFolder(false)
    }
  }

  const run = useMutation({
  mutationFn: () => createApi.draft(kind, instructions.trim(), useCorpus, matterId, refineCtl.consumeTerms(), priv && privAvailable ? true : undefined, briefVault && matterId ? true : undefined),
  onSuccess: (r) => { setResult(r); toast('success', demoMode ? 'Sample draft preview prepared; no AI inference was performed.' : 'Draft ready — review before use.') },
    onError: (e) => toast('error', (e as Error).message),
  })

  const download = () => {
    if (!result) return
    const blob = new Blob([result.draft], { type: 'text/markdown' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = `${kind.replace('_', '-')}-draft.md`
    a.click()
    URL.revokeObjectURL(url)
  }
  const resultMatchesFilter = !!result && (
    activeFilter === 'all' || OUTPUT_CATEGORY_BY_KIND[result.kind] === activeFilter
  )

  return (
    <div
      className={`w-full px-6 py-8 ${dragging ? 'outline-dashed outline-2 outline-[#2ad06f] outline-offset-[-8px]' : ''}`}
      onDragOver={(event) => { event.preventDefault(); setDragging(true) }}
      onDragLeave={() => setDragging(false)}
      onDrop={onDrop}
    >
      <header className="mb-6 flex items-center gap-4">
        <span className="flex h-16 w-16 shrink-0 items-center justify-center rounded-lex-lg border border-emerald-200 bg-white text-emerald-700 shadow-sm dark:border-emerald-900/60 dark:bg-[#0a1a12] dark:text-emerald-400">
          <FilePenLine size={34} strokeWidth={1.8} />
        </span>
        <div>
          <h1 className="font-display text-[2rem] tracking-tight">Draft</h1>
          <p className="text-stone-500 dark:text-stone-400 mt-1 text-[15px]">
            Create a structured first draft. Turn your instructions into carefully sourced legal documents.
          </p>
        </div>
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
                disabled={!matterId}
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

          {matterId && vaultDocs.data && (
            <div className="mt-3 rounded-lex border border-stone-200 dark:border-white/10 bg-stone-50 dark:bg-white/5 px-3 py-2.5">
              <label className="flex items-start gap-2.5 cursor-pointer">
                <input
                  type="checkbox"
                  checked={briefWide}
                  onChange={(event) => {
                    const checked = event.target.checked
                    setBriefWide(checked)
                    const ids = checked ? vaultDocs.data!.slice(0, MAX_SELECTED_DOCS).map((document) => document.id) : []
                    selectedRef.current = ids
                    setSelectedIds(ids)
                    setBriefVault(checked)
                    if (checked) setUseCorpus(true)
                  }}
                  className="accent-[#21c063] mt-0.5"
                />
                <span className="min-w-0">
                  <span className="text-[13px] font-medium">All documents in this workspace ({vaultDocs.data.length})</span>
                  {vaultDocs.data.length > MAX_SELECTED_DOCS && (
                    <span className="block text-[11px] text-amber-700 dark:text-amber-300 mt-0.5">
                      Only the first {MAX_SELECTED_DOCS} can be selected at once.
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
              <FileText size={15} /> My Documents ({vaultDocs.data?.length ?? 0})
            </span>
            <span className="text-stone-400 dark:text-stone-500">{selectedIds.length}/{MAX_SELECTED_DOCS} selected</span>
          </div>

          <div className="mt-2 flex-1 min-h-[150px] overflow-y-auto border-y border-stone-200 dark:border-white/10 divide-y divide-stone-100 dark:divide-white/10">
            {matterDetail.data && (
              <div className="px-2.5 py-2.5">
                <p className="flex items-center gap-2 text-[12px] font-medium text-stone-600 dark:text-stone-300">
                  <FolderOpen size={14} /> Folders ({matterFolders.length})
                </p>
                {matterFolders
                  .filter((folder) => folder.name.toLowerCase().includes(fileSearch.trim().toLowerCase()))
                  .map((folder) => (
                    <div key={folder.id} className="mt-1 flex items-center gap-2 rounded-lex px-2 py-2 text-[13px] text-stone-600 dark:text-stone-300">
                      <FolderOpen size={14} className="text-amber-500" />
                      <span className="truncate">{folder.name}</span>
                    </div>
                  ))}
              </div>
            )}
            {(vaultDocs.data ?? [])
              .filter((document) => document.title.toLowerCase().includes(fileSearch.trim().toLowerCase()))
              .map((document) => (
                <label key={document.id} className="flex items-center gap-3 px-2.5 py-3 cursor-pointer hover:bg-stone-50 dark:hover:bg-white/5">
                  <input
                    type="checkbox"
                    checked={selectedIds.includes(document.id)}
                    onChange={() => toggleDoc(document.id)}
                    className="accent-[#21c063]"
                  />
                  <FileText size={15} className="shrink-0 text-stone-400" />
                  <span className="text-[13px] flex-1 min-w-0 truncate">{document.title}</span>
                  <span className="text-[11px] text-stone-400 dark:text-stone-500 whitespace-nowrap">{document.chunks} chunks</span>
                </label>
              ))}
            {!matterId && (
              <p className="px-3 py-3 text-[13px] text-stone-500 dark:text-stone-400">
                No workspace is active — choose one in the “Working in” switcher.
              </p>
            )}
            {matterId && vaultDocs.isPending && <p className="px-3 py-3 text-[13px] text-stone-400">Loading documents…</p>}
            {vaultDocs.error && <p role="alert" className="px-3 py-3 text-[13px] text-red-700 dark:text-red-300">Could not load workspace documents: {vaultDocs.error.message}</p>}
            {vaultDocs.data && vaultDocs.data.length === 0 && (
              <p className="px-3 py-3 text-[13px] text-stone-500 dark:text-stone-400">
                No documents in this workspace yet. Upload files or add them from the workspace page.
              </p>
            )}
            {vaultDocs.data && vaultDocs.data.length > 0 && vaultDocs.data.filter((document) => document.title.toLowerCase().includes(fileSearch.trim().toLowerCase())).length === 0 && (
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
                  void processQueue()
                }}
                onDismiss={(key) => setUploads(uploadsRef.current.filter((upload) => upload.key !== key))}
              />
            </div>
          )}
          <p className="mt-3 text-[10.5px] leading-relaxed text-stone-400 dark:text-stone-500">
            Drop files or folders here to upload · up to {MAX_BATCH_FILES} files and {MAX_BATCH_FOLDERS} folders · {UPLOAD_FORMATS_HINT}
          </p>
          <p className="mt-2 text-[10.5px] leading-relaxed text-stone-400 dark:text-stone-500">
            Draft grounding supports workspace scope; the existing Draft API cannot restrict generation to individual document IDs.
          </p>
        </section>

        <div className="min-w-0">
      {briefVault && matterId && (
        <div className="mb-3 rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-3 text-[13.5px] text-stone-600 dark:text-stone-300">
          <span className="font-medium text-ink dark:text-[#f4f2ee]">Workspace vault is on</span>
          {' '}— this draft grounds only in <span className="font-medium text-ink dark:text-[#f4f2ee]">{scopeMatter?.title ?? 'this workspace'}</span>'s documents, with no full-vault fallback.
        </div>
      )}

      <div className={`rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-6 py-5 ${briefVault && matterId ? 'mt-4' : 'mt-6'}`}>
        <div className="running-border rounded-lex-lg border border-emerald-200 dark:border-emerald-900/50 bg-white dark:bg-[#0a1a12]">
          <div className="flex items-center gap-2 px-4 pt-4 pb-1">
            <Sparkles size={18} className="text-emerald-700 dark:text-emerald-400" />
            <label htmlFor="draft-input" className="font-display text-[16px] font-semibold">Describe what you need…</label>
          </div>
          <textarea
            id="draft-input"
            ref={inputRef}
            value={instructions}
            onChange={(e) => setInstructions(e.target.value)}
            rows={5}
            style={{ minHeight: '112px', maxHeight: '600px', overflowY: 'hidden' }}
            placeholder={'Describe what you need. E.g. "Notice to a tenant at 14 MG Road, Bengaluru for 3 months’ unpaid rent of ₹45,000/month, demanding payment within 15 days and vacation on default."'}
            className="w-full resize-none px-4 pt-4 pb-2 text-[15px] leading-relaxed outline-none placeholder:text-stone-400 bg-transparent"
          />
          <div className="flex items-center justify-between px-3 pb-3 pt-1 flex-wrap gap-3">
          <div className="flex items-center gap-3 flex-wrap">
            <ComposerLibraryButtons withTemplates onPick={promptInsert(instructions, setInstructions, 'draft-input')} />
            <label className="flex items-center gap-2 text-[13.5px] text-stone-600 dark:text-stone-300">
              <input type="checkbox" checked={useCorpus} onChange={(e) => setUseCorpus(e.target.checked)} className="accent-[#0f0e0d]" />
              Ground in the vault (search sources first, cite them in the draft)
            </label>
            {privAvailable && (
              <button
                onClick={() => setPriv(!priv)}
                title="Include your confidential vault documents (only you can see them)"
                className={`flex items-center gap-1.5 rounded-lex border px-2.5 py-1 text-[12px] transition-colors ${
                  priv ? 'bg-ink text-ivory border-ink' : 'border-stone-200 dark:border-white/10 text-stone-500 dark:text-stone-400 hover:text-ink hover:border-stone-300'
                }`}
              >
                <Lock size={13} /> Private
              </button>
            )}
            <button
              onClick={() => setBriefVault(!briefVault)}
              disabled={!matterId}
              title={matterId
                ? `Ground only in ${scopeMatter?.title ?? 'this workspace'}'s vault — if the workspace has no matching source, the draft proceeds without grounding instead of searching the full vault`
                : 'Open a workspace to ground drafts in its vault only'}
              className={`flex items-center gap-1.5 rounded-lex border px-2.5 py-1 text-[12px] transition-colors disabled:opacity-40 ${
                briefVault ? 'bg-ink text-ivory border-ink' : 'border-stone-200 dark:border-white/10 text-stone-500 dark:text-stone-400 hover:text-ink hover:border-stone-300'
              }`}
            >
              <Briefcase size={13} /> Workspace vault
            </button>
            <RefineControls ctl={refineCtl} disabled={!instructions.trim()} />
          </div>
          <button
            disabled={!instructions.trim() || run.isPending}
            onClick={() => run.mutate()}
            className="btn-brand rounded-lex text-ivory px-5 py-2.5 text-[13.5px] font-medium disabled:opacity-40 inline-flex items-center gap-2"
          >
            <PenLine size={14} /> {run.isPending ? 'Drafting…' : 'Generate draft'}
          </button>
          </div>
        </div>
        <div className="mt-4 flex flex-wrap gap-x-1.5 gap-y-2.5">
          {KINDS.map((k) => (
            <button
              type="button"
              key={k.id}
              onClick={() => setKind(k.id)}
              className={`inline-flex items-center gap-2 rounded-full px-4 py-2 text-[13px] font-medium border transition-colors ${kind === k.id ? 'bg-emerald-700 text-white border-emerald-700 dark:bg-emerald-600 dark:border-emerald-600' : 'border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] text-stone-600 dark:text-stone-300 hover:border-emerald-600'}`}
              title={k.hint}
              aria-pressed={kind === k.id}
            >
              <k.icon size={16} strokeWidth={1.9} className={kind === k.id ? 'text-white' : 'text-emerald-700 dark:text-emerald-400'} />
              {k.label}
            </button>
          ))}
        </div>
      </div>

      <section aria-label="Draft results" className="relative isolate mt-5 overflow-hidden rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-4 py-4 sm:px-5">
        {!run.isPending && !resultMatchesFilter && (
          <div aria-hidden="true" className="pointer-events-none absolute inset-0 overflow-hidden">
            <OpenBookIllustration idPrefix="draft-watermark-book" className="absolute -left-16 bottom-0 w-64 opacity-[0.08]" />
            <ScalesIllustration className="absolute -right-7 top-14 w-52 opacity-[0.1]" />
          </div>
        )}
        <div role="tablist" aria-label="Filter draft outputs" className="relative z-10 grid grid-cols-2 gap-2 border-b border-emerald-100 pb-3 dark:border-white/10 sm:grid-cols-4 lg:grid-cols-8">
          {FILTERS.map((filter) => (
            <button
              key={filter.id}
              type="button"
              role="tab"
              aria-selected={activeFilter === filter.id}
              onClick={() => setActiveFilter(filter.id)}
              className={`min-h-9 rounded-full border px-3 py-1.5 text-[12.5px] font-medium transition-colors ${
                activeFilter === filter.id
                  ? 'border-emerald-700 bg-emerald-700 text-white dark:border-emerald-600 dark:bg-emerald-600'
                  : 'border-stone-200 bg-white text-stone-600 hover:border-emerald-600 dark:border-white/10 dark:bg-[#0a1a12] dark:text-stone-300'
              }`}
            >
              {filter.label}
            </button>
          ))}
        </div>

        {run.isPending ? (
          <div className="relative z-10 py-10"><Spinner label="Drafting…" /></div>
        ) : resultMatchesFilter && result ? (
          <div className="relative z-10 pt-4">
            <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-6 py-5">
            <div className="flex items-center justify-between gap-3 flex-wrap">
              <h2 className="font-display text-xl">{KINDS.find((k) => k.id === result.kind)?.label} — draft</h2>
              <div className="flex gap-2">
                <button
                  onClick={() => { navigator.clipboard.writeText(result.draft); toast('success', 'Draft copied.') }}
                  className="rounded-lex border border-stone-300 dark:border-white/10 px-3 py-1.5 text-[12.5px] inline-flex items-center gap-1.5"
                >
                  <Copy size={13} /> Copy
                </button>
                <button
                  onClick={download}
                  className="rounded-lex border border-stone-300 dark:border-white/10 px-3 py-1.5 text-[12.5px] inline-flex items-center gap-1.5"
                >
                  <Download size={13} /> Download .md
                </button>
              </div>
            </div>
            <div className="prose-lex mt-3 text-[14.5px] leading-relaxed">
              <ReactMarkdown
                remarkPlugins={[remarkGfm]}
                components={citeMarkdownComponents(resultCitations, setModalCitation)}
              >
                {linkifyCitations(result.draft, resultCitations)}
              </ReactMarkdown>
            </div>
            </div>
            {resultCitations.length > 0 && (
              <div className="mt-4">
                <p className="text-[13px] text-stone-500 dark:text-stone-400 font-medium mb-2">Sources used</p>
                <div className="grid md:grid-cols-2 gap-2.5">
                  {resultCitations.map((c, i) => <CitationCard key={c.chunk_id + i} citation={c} go={go} />)}
                </div>
              </div>
            )}
            <p className="text-meta text-stone-400 dark:text-stone-500 mt-4">
              AI-generated first draft — a qualified advocate must review it before it is sent, filed, or relied on.
            </p>
          </div>
        ) : activeFilter !== 'all' && UNSUPPORTED_FILTERS[activeFilter] ? (
          <div className="relative z-10 flex min-h-56 flex-col items-center justify-center px-4 py-8 text-center">
            <span className="flex h-12 w-12 items-center justify-center rounded-full bg-emerald-50 text-emerald-700 dark:bg-emerald-900/30 dark:text-emerald-300">
              <FileText size={23} strokeWidth={1.8} />
            </span>
            <h2 className="font-display text-lg mt-3">{UNSUPPORTED_FILTERS[activeFilter]} filter unavailable</h2>
            <p className="text-meta2 text-stone-500 dark:text-stone-400 mt-1 max-w-lg">
              Draft outputs contain document type, text, and citations only. They are not tagged with {UNSUPPORTED_FILTERS[activeFilter]?.toLowerCase()} metadata, so this category cannot be filtered reliably.
            </p>
          </div>
        ) : (
          <div className="relative z-10 flex min-h-[360px] flex-col items-center justify-center px-4 py-8 text-center">
            <OpenBookIllustration idPrefix="draft-empty-book" className="w-64 max-w-full drop-shadow-sm" />
            <h2 className="font-display text-xl mt-1">
              {activeFilter === 'all' ? 'No draft yet' : `No ${FILTERS.find((filter) => filter.id === activeFilter)?.label} output yet`}
            </h2>
            <p className="text-[13.5px] leading-relaxed text-stone-500 dark:text-stone-400 mt-1 max-w-md">
              {activeFilter === 'all'
                ? 'Choose a document type, describe the facts, and generate.'
                : activeFilter === 'drafting'
                  ? 'Generate a legal notice, agreement, petition outline, or advocate’s letter to see it here.'
                  : 'Generate a Legal Memo (IRAC) to see it here.'}
            </p>
          </div>
        )}
      </section>
        </div>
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
            onClick={(event) => event.stopPropagation()}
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
              onChange={(event) => setNewFolderName(event.target.value)}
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
      {modalCitation && (
        <SourceModal citation={modalCitation} onClose={() => setModalCitation(null)} go={go} />
      )}
    </div>
  )
}
