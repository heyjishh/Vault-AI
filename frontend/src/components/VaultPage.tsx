import { useRef, useState, type ReactNode } from 'react'
import { motion } from 'framer-motion'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  CalendarDays, Clock3, Database, ExternalLink, FileText, FolderUp,
  Cloud,
  Grid2X2, List, Loader2, Search, Scale, ScanText, ShieldCheck, SlidersHorizontal,
  Trash2, UploadCloud, X,
} from 'lucide-react'
import { connectorsApi, mattersApi, openOriginalDocument, vaultApi } from '../api/client'
import type { DocumentInfo, IngestReport } from '../api/types'
import { demoMode } from '../api/demo'
import { useSession } from '../stores/session'
import { useMatter } from '../stores/matter'
import { ConfirmDialog, EmptyState, Pager, Spinner, usePagination } from './ui'
import {
  UploadProgressList, formatElapsed, isPendingStatus, useNow,
  applyBatchCaps, batchLabelFor, filesFromDataTransfer, UPLOAD_ACCEPT,
  UPLOAD_FORMATS_HINT, MAX_BATCH_FILES, MAX_BATCH_FOLDERS,
  type ProgressItemView,
} from './UploadProgress'
import CloudFileBrowser from './CloudFileBrowser'

export default function VaultPage({ go }: { go?: (view: string) => void } = {}) {
  const qc = useQueryClient()
  const storeMatterId = useMatter((s) => s.currentMatterId)
  const { data: matterList } = useQuery({ queryKey: ['matters'], queryFn: mattersApi.list })
  // Brief-only vault: the Vault shows ONLY the active brief's
  // documents — there is no full-vault view. The active brief is
  // the stored pick when it still exists, otherwise the default
  // brief (the fallback AppShell also resolves into the store).
  const matterId =
    (storeMatterId && matterList?.some((m) => m.id === storeMatterId)
      ? storeMatterId
      : undefined) ??
    matterList?.find((m) => m.is_default)?.id ??
    matterList?.[0]?.id ??
    storeMatterId ??
    undefined
  const validMatterId = matterList?.some((matter) => matter.id === matterId) ? matterId : undefined
  const scopeTitle = matterList?.find((m) => m.id === matterId)?.title
  const { data: docs, isPending } = useQuery({
    queryKey: ['docs', matterId ?? 'pending'],
    queryFn: () => vaultApi.listInMatter(matterId!),
    enabled: !!matterId,
  })
  const isLoading = !matterId || isPending
  const [title, setTitle] = useState('')
  const [paste, setPaste] = useState('')
  const [prefix, setPrefix] = useState('')
  const [dragging, setDragging] = useState(false)
  const [docQuery, setDocQuery] = useState('')
  const [typeFilter, setTypeFilter] = useState('all')
  const [dateFilter, setDateFilter] = useState('all')
  const [viewMode, setViewMode] = useState<'list' | 'grid'>('list')
  const [selectedDocs, setSelectedDocs] = useState<string[]>([])
  const [pendingBulkDelete, setPendingBulkDelete] = useState(false)
  const [showPaste, setShowPaste] = useState(false)
  const [showAdvanced, setShowAdvanced] = useState(false)
  const filteredDocs = (docs ?? []).filter((d) => {
    const matchesText = d.title.toLowerCase().includes(docQuery.trim().toLowerCase())
    const extension = d.title.includes('.') ? d.title.split('.').pop()?.toLowerCase() : ''
    const matchesType = typeFilter === 'all' || (extension || 'unknown') === typeFilter
    const ageDays = (Date.now() - Date.parse(d.ingested_at)) / 86_400_000
    const matchesDate = dateFilter === 'all' || (dateFilter === '7' && ageDays <= 7) || (dateFilter === '30' && ageDays <= 30)
    return matchesText && matchesType && matchesDate
  })
  const pagedDocs = usePagination(filteredDocs, 8)
  const fileRef = useRef<HTMLInputElement>(null)
  const folderRef = useRef<HTMLInputElement>(null)
  const pasteSectionRef = useRef<HTMLDivElement>(null)
  const cloudSectionRef = useRef<HTMLDivElement>(null)
  const toast = useSession((s) => s.toast)

  function afterChange(r: IngestReport, what: string) {
    qc.invalidateQueries({ queryKey: ['docs'] })
    qc.invalidateQueries({ queryKey: ['stats'] })
    qc.invalidateQueries({ queryKey: ['graph'] })
    toast('success', demoMode
      ? `${what} simulated. Sample data is temporary; the file was not processed or saved.`
      : `${what} indexed — ${r.chunks} chunks, ${r.entities} entities` +
        (r.modal_processed > 0 ? `, ${r.modal_processed} multimodal items` : ''))
  }

  // File uploads (Piece 18): a per-file staged queue — the picker
  // takes multiple files and a drop takes every dropped file (and
  // traverses dropped folders), all under the shared batch caps.
  // Piece 19 adds the missing folder PICKER (webkitdirectory)
  // beside the dropzone, feeding the same queue via enqueuePicked,
  // rendered by the shared UploadProgressList. This replaces the
  // single-upload mutation and its Piece 17 failure row: every file
  // gets its own row with stage, byte progress ('uploading' tracks
  // real bytes sent; once sent, 'indexing' until the server's ingest
  // response lands — Ready = indexed, confirmed by the response),
  // elapsed, and inline Retry/Dismiss on failure. Items process
  // sequentially (ingest is LLM-backed); one failure never blocks
  // the rest.
  interface FileItem extends ProgressItemView { file: File; fileTitle: string }
  const [fileItems, setFileItemsState] = useState<FileItem[]>([])
  const fileItemsRef = useRef<FileItem[]>([])
  const fileKeyRef = useRef(0)
  const fileProcessingRef = useRef(false)
  const [fileBatchLabel, setFileBatchLabel] = useState<string | null>(null)
  const matterRef = useRef(matterId)
  matterRef.current = matterId
  const setFileItems = (next: FileItem[]) => {
    fileItemsRef.current = next
    setFileItemsState(next)
  }
  const patchFileItem = (key: number, patch: Partial<FileItem>) =>
    setFileItems(fileItemsRef.current.map((i) => (i.key === key ? { ...i, ...patch } : i)))
  const processFileQueue = async () => {
    if (fileProcessingRef.current) return
    fileProcessingRef.current = true
    try {
      for (;;) {
        const item = fileItemsRef.current.find((i) => i.status === 'queued')
        if (!item) break
        patchFileItem(item.key, { status: 'uploading', progress: 0, startedAt: Date.now() })
        try {
          const r = await vaultApi.uploadFile(item.fileTitle, item.file, matterRef.current, (fraction) => {
            if (fraction !== null && fraction >= 1) {
              patchFileItem(item.key, { status: 'indexing', progress: 1 })
            } else {
              patchFileItem(item.key, { status: 'uploading', progress: fraction })
            }
          })
          patchFileItem(item.key, { status: 'ready', progress: 1, note: `${r.chunks} chunks indexed` })
          afterChange(r, 'Document')
        } catch (e) {
          patchFileItem(item.key, { status: 'failed', error: (e as Error).message })
          toast('error', (e as Error).message)
        }
      }
    } finally {
      fileProcessingRef.current = false
    }
  }
  const enqueueFiles = (files: { file: File; relPath: string }[], titleOverride?: string) => {
    if (files.length === 0) return
    const items: FileItem[] = applyBatchCaps(files).map(({ file, relPath, skipReason }) => ({
      key: ++fileKeyRef.current,
      name: relPath || file.name,
      status: skipReason ? ('skipped' as const) : ('queued' as const),
      error: skipReason,
      file,
      fileTitle: titleOverride ?? file.name.replace(/\.[^.]+$/, ''),
    }))
    setFileBatchLabel(batchLabelFor(files))
    setFileItems([...fileItemsRef.current, ...items])
    void processFileQueue()
  }
  // A lone file picked/dropped while the Title field is filled keeps
  // the long-standing behavior of using that title (the field is
  // shared with the Paste card); with several files, each is titled
  // by its own name — one title cannot name many documents.
  const enqueuePicked = (files: { file: File; relPath: string }[]) => {
    if (files.length === 1 && title.trim()) {
      enqueueFiles(files, title.trim())
      setTitle('')
    } else {
      enqueueFiles(files)
    }
  }
  const filesBusy = fileItems.some((i) => isPendingStatus(i.status))
  const activeFileItem = fileItems.find((i) => i.status === 'uploading' || i.status === 'indexing')
  const fileNow = useNow(filesBusy)
  // Piece 17: pasted text gets the same staged progress as every
  // other ingest surface (shared UploadProgressList) instead of a
  // bare "Indexing…" button label. A text post has no measurable
  // byte progress, so the wait is the Indexing stage; Ready is set
  // only when the server's ingest response lands.
  const [pasteItem, setPasteItem] = useState<(ProgressItemView & { title: string; text: string }) | null>(null)
  const pasteKeyRef = useRef(0)
  const pasteBusy = pasteItem != null && isPendingStatus(pasteItem.status)
  const runPaste = async (itemTitle: string, text: string) => {
    const key = ++pasteKeyRef.current
    setPasteItem({
      key, name: itemTitle, status: 'indexing', progress: null,
      startedAt: Date.now(), title: itemTitle, text,
    })
    try {
      const r = await vaultApi.uploadText(itemTitle, 'pasted.txt', text, matterId)
      setPasteItem((cur) => (cur && cur.key === key
        ? { ...cur, status: 'ready', progress: 1, note: `${r.chunks} chunks indexed` }
        : cur))
      afterChange(r, 'Pasted text')
      setPaste('')
      setTitle('')
    } catch (e) {
      setPasteItem((cur) => (cur && cur.key === key
        ? { ...cur, status: 'failed', error: (e as Error).message }
        : cur))
    }
  }
  const ingestStartRef = useRef(0)
  const ingest = useMutation({
    mutationFn: () => {
      ingestStartRef.current = Date.now()
      return vaultApi.ingestS3(prefix || undefined)
    },
    onSuccess: (r) => afterChange(r, 'Bucket ingest'),
    onError: (e) => toast('error', (e as Error).message),
  })
  const ingestNow = useNow(ingest.isPending)
  const [metaDoc, setMetaDoc] = useState<DocumentInfo | null>(null)
  const [indexDocId, setIndexDocId] = useState<string | null>(null)
  const { data: indexChunks, isLoading: indexLoading } = useQuery({
    queryKey: ['doc-chunks', indexDocId],
    queryFn: () => vaultApi.chunks(indexDocId!),
    enabled: !!indexDocId,
  })
  const saveMeta = useMutation({
    mutationFn: (v: { id: string; meta: Parameters<typeof vaultApi.updateMeta>[1] }) =>
      vaultApi.updateMeta(v.id, v.meta),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ['docs'] })
      setMetaDoc(null)
      toast('success', 'Validity metadata saved')
    },
    onError: (e) => toast('error', (e as Error).message),
  })
  const remove = useMutation({
    mutationFn: (id: string) => vaultApi.remove(id),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ['docs'] })
      qc.invalidateQueries({ queryKey: ['stats'] })
      setPendingDelete(null)
      toast('info', 'Document deleted permanently')
    },
    onError: (e) => toast('error', (e as Error).message),
  })
  const removeSelected = useMutation({
    mutationFn: async (ids: string[]) => {
      const failures: { id: string; message: string }[] = []
      for (const id of ids) {
        try {
          await vaultApi.remove(id)
        } catch (error) {
          failures.push({ id, message: error instanceof Error ? error.message : 'Delete failed.' })
        }
      }
      return { deleted: ids.length - failures.length, failures }
    },
    onSuccess: async ({ deleted, failures }) => {
      await Promise.all([
        qc.invalidateQueries({ queryKey: ['docs'] }),
        qc.invalidateQueries({ queryKey: ['stats'] }),
      ])
      setSelectedDocs(failures.map((failure) => failure.id))
      setPendingBulkDelete(false)
      if (failures.length > 0) {
        toast('error', `${deleted} deleted, ${failures.length} could not be deleted. ${failures[0].message}`)
      } else {
        toast('success', `${deleted} document${deleted === 1 ? '' : 's'} deleted permanently.`)
      }
    },
    onError: (error) => toast('error', error instanceof Error ? error.message : 'Could not delete selected documents.'),
  })
  // Piece 33 consent: document removal is permanent (document, its
  // chunks and its retained original all go) — it goes through the
  // shared consent dialog, never a bare click or native confirm().
  const [pendingDelete, setPendingDelete] = useState<DocumentInfo | null>(null)

  async function handleDrop(e: React.DragEvent) {
    e.preventDefault()
    setDragging(false)
    enqueuePicked(await filesFromDataTransfer(e.dataTransfer))
  }

  const busy = filesBusy || pasteBusy || ingest.isPending
  const indexedCount = (docs ?? []).filter((document) => document.chunks > 0).length
  const latestDocument = (docs ?? []).reduce<DocumentInfo | null>((latest, document) => (
    !latest || Date.parse(document.ingested_at) > Date.parse(latest.ingested_at) ? document : latest
  ), null)
  const documentTypes = Array.from(new Set((docs ?? []).map((document) => (
    document.title.includes('.') ? document.title.split('.').pop()?.toLowerCase() ?? 'unknown' : 'unknown'
  )))).sort()
  const allFilteredSelected = filteredDocs.length > 0 && filteredDocs.every((document) => selectedDocs.includes(document.id))

  async function openOriginal(document: DocumentInfo) {
    const result = await openOriginalDocument(document.id)
    if (result === 'not-retained') {
      toast('info', "The original file wasn't retained for this document — it was uploaded before originals were kept. Its extracted text is what exists.")
    } else if (result === 'error') {
      toast('error', 'Could not open the original document')
    }
  }

  function toggleSelected(id: string, checked: boolean) {
    setSelectedDocs((current) => checked
      ? current.includes(id) ? current : [...current, id]
      : current.filter((selectedId) => selectedId !== id))
  }

  const indexDetails = (document: DocumentInfo) => (
    <div className="border-t border-stone-100 bg-stone-50/70 px-4 py-3 dark:border-white/10 dark:bg-white/5">
      <p className="text-[11px] font-medium text-stone-500 dark:text-stone-400">Indexing details · {document.chunks} chunks</p>
      {indexLoading ? (
        <p className="mt-2 text-[12px] text-stone-400">Loading chunks…</p>
      ) : (indexChunks ?? []).length === 0 ? (
        <p className="mt-2 text-[12px] text-stone-400">No chunks found for this document.</p>
      ) : (
        <div className="mt-2 grid gap-2 lg:grid-cols-2">
          {(indexChunks ?? []).map((chunk) => (
            <div key={chunk.id} className="rounded-lex border border-stone-200 bg-white px-3 py-2 dark:border-white/10 dark:bg-[#0a1a12]">
              <p className="text-[12px] leading-relaxed text-stone-600 dark:text-stone-300">{chunk.text_preview}…</p>
              {chunk.aug_keywords && <p className="mt-1 text-[11px] text-stone-500"><span className="font-medium">Keywords:</span> {chunk.aug_keywords}</p>}
              {chunk.aug_questions && <p className="mt-1 text-[11px] text-stone-500"><span className="font-medium">Questions:</span> {chunk.aug_questions}</p>}
            </div>
          ))}
        </div>
      )}
    </div>
  )

  return (
    <div className="mx-auto w-full max-w-[1500px] px-4 py-6 sm:px-6 sm:py-8">
      <header className="flex flex-col gap-4 md:flex-row md:items-center md:justify-between">
        <div className="flex items-start gap-3">
          <span className="mt-1 flex h-10 w-10 shrink-0 items-center justify-center rounded-lex-lg bg-emerald-100 text-emerald-800 dark:bg-emerald-950/60 dark:text-emerald-300">
            <FileText size={21} />
          </span>
          <div>
            <h1 className="font-display text-[2rem] tracking-tight">Vault</h1>
            <p className="mt-1 text-[14px] text-stone-500 dark:text-stone-400">
              Upload, import and manage your documents. Search, organize and find exactly what you need.
            </p>
            {matterId && (
              <p className="mt-1.5 text-[12px] font-medium text-emerald-800 dark:text-emerald-300">
                Working in {scopeTitle ?? 'the active workspace'} · documents stay in this workspace
              </p>
            )}
          </div>
        </div>
        <button
          type="button"
          onClick={() => go?.('search')}
          className="flex min-h-10 w-full items-center gap-2 rounded-full border border-stone-200 bg-white px-4 text-left text-[13px] text-stone-400 shadow-sm hover:border-emerald-400 dark:border-white/10 dark:bg-[#0a1a12] md:max-w-[360px]"
        >
          <Search size={15} />
          Search documents, clauses, or ask anything…
          <span className="ml-auto hidden rounded border border-stone-200 px-1.5 py-0.5 text-[10px] text-stone-400 dark:border-white/10 sm:inline">Search</span>
        </button>
      </header>

      <section aria-label="Vault statistics" className="mt-6 grid grid-cols-1 gap-3 sm:grid-cols-2 xl:grid-cols-4">
        <VaultMetric icon={<FileText size={18} />} label="Total Documents" value={isLoading ? '…' : String(docs?.length ?? 0)} hint="In this workspace" tone="blue" />
        <VaultMetric icon={<ShieldCheck size={18} />} label="Indexed Files" value={isLoading ? '…' : String(indexedCount)} hint="Completed indexed documents" tone="green" />
        <VaultMetric icon={<Database size={18} />} label="Storage Used" value="Unavailable" hint="File sizes are not provided by the API" tone="teal" />
        <VaultMetric
          icon={<Clock3 size={18} />}
          label="Last Updated"
          value={latestDocument ? new Date(latestDocument.ingested_at).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' }) : isLoading ? '…' : '—'}
          hint={latestDocument ? latestDocument.title : 'No document timestamp available'}
          tone="amber"
        />
      </section>

      <section aria-label="Upload documents" className="mt-5 grid gap-3 rounded-lex-lg border border-emerald-200/80 bg-white/80 p-3 shadow-sm dark:border-emerald-900/50 dark:bg-[#0a1a12] lg:grid-cols-[minmax(0,1fr)_230px]">
        <motion.div
          onDragOver={(e) => { e.preventDefault(); setDragging(true) }}
          onDragLeave={() => setDragging(false)}
          onDrop={handleDrop}
          animate={dragging ? { scale: 1.005 } : { scale: 1 }}
          className={`flex min-h-[190px] flex-col items-center justify-center rounded-lex-lg border-2 border-dashed p-6 text-center transition-colors cursor-pointer ${
            dragging ? 'border-emerald-600 bg-emerald-50 dark:bg-emerald-950/20' : 'border-emerald-200 bg-emerald-50/30 hover:border-emerald-400 dark:border-emerald-900/60 dark:bg-emerald-950/10'
          }`}
          onClick={() => fileRef.current?.click()}
        >
          {filesBusy ? (
            <Loader2 size={29} className="animate-spin text-emerald-700 dark:text-emerald-300" />
          ) : (
            <UploadCloud size={31} className="text-emerald-700 dark:text-emerald-300" />
          )}
          <p className="mt-3 font-display text-[16px] font-semibold">
            {filesBusy && activeFileItem
              ? `${activeFileItem.status === 'indexing' ? 'Indexing' : 'Uploading'} — ${activeFileItem.name}`
                + (activeFileItem.status === 'uploading' && activeFileItem.progress != null
                    ? ` ${Math.round(activeFileItem.progress * 100)}%` : '')
                + (activeFileItem.startedAt != null ? ` · ${formatElapsed(fileNow - activeFileItem.startedAt)}` : '')
                + (fileItems.filter((i) => isPendingStatus(i.status)).length > 1
                    ? ` · ${fileItems.filter((i) => isPendingStatus(i.status)).length} in queue` : '')
              : filesBusy
                ? 'Adding documents…'
                : 'Drag & drop files here, or click to browse'}
          </p>
          {filesBusy && activeFileItem && (
            <div className="mt-3 h-1.5 w-full max-w-sm overflow-hidden rounded-full bg-stone-200 dark:bg-white/10">
              <div
                className={`h-full transition-all duration-300 ${activeFileItem.status === 'indexing' ? 'animate-pulse bg-emerald-500' : 'bg-emerald-700'} ${activeFileItem.status === 'uploading' && activeFileItem.progress == null ? 'animate-pulse' : ''}`}
                style={{ width: activeFileItem.status === 'uploading' && activeFileItem.progress != null ? `${Math.round(activeFileItem.progress * 100)}%` : '100%' }}
              />
            </div>
          )}
          <p className="mt-2 max-w-3xl text-[12px] text-stone-500 dark:text-stone-400">
            Supports {UPLOAD_FORMATS_HINT}
          </p>
          <p className="mt-1 flex items-center gap-1.5 text-[11px] text-stone-400">
            <ScanText size={12} /> Scanned pages and photos are OCR processed
          </p>
          <input
            ref={fileRef} type="file" multiple className="hidden"
            onClick={(event) => event.stopPropagation()}
            accept={UPLOAD_ACCEPT}
            onChange={(e) => {
              const files = Array.from(e.target.files ?? []).map((file) => ({ file, relPath: '' }))
              e.target.value = ''
              enqueuePicked(files)
            }}
          />
        </motion.div>
        <div className="flex flex-col gap-2 rounded-lex-lg bg-stone-50 p-3 dark:bg-white/5">
          <p className="mb-1 text-[12px] font-semibold uppercase tracking-wide text-stone-500 dark:text-stone-400">Quick Actions</p>
          <button type="button" onClick={() => folderRef.current?.click()} className="inline-flex min-h-10 items-center gap-2 rounded-lex border border-stone-200 bg-white px-3 text-[12px] font-medium hover:border-emerald-400 dark:border-white/10 dark:bg-[#0a1a12]">
            <FolderUp size={14} /> Upload a folder
          </button>
          <button type="button" onClick={() => { setShowPaste(true); setTimeout(() => pasteSectionRef.current?.scrollIntoView({ behavior: 'smooth', block: 'center' }), 0) }} className="inline-flex min-h-10 items-center gap-2 rounded-lex border border-stone-200 bg-white px-3 text-[12px] font-medium hover:border-emerald-400 dark:border-white/10 dark:bg-[#0a1a12]">
            <FileText size={14} /> Paste text
          </button>
          <button type="button" onClick={() => cloudSectionRef.current?.scrollIntoView({ behavior: 'smooth', block: 'center' })} className="inline-flex min-h-10 items-center gap-2 rounded-lex border border-stone-200 bg-white px-3 text-[12px] font-medium hover:border-emerald-400 dark:border-white/10 dark:bg-[#0a1a12]">
            <Cloud size={14} /> Import from Cloud
            <span className="ml-auto rounded-full bg-emerald-100 px-1.5 py-0.5 text-[9px] font-semibold text-emerald-800 dark:bg-emerald-950 dark:text-emerald-300">NEW</span>
          </button>
          <p className="mt-auto text-[10px] text-stone-400">Up to {MAX_BATCH_FILES} files and {MAX_BATCH_FOLDERS} folders per batch.</p>
        </div>
        <input
          ref={folderRef} type="file" className="hidden" accept={UPLOAD_ACCEPT}
          {...({ webkitdirectory: '' } as Record<string, string>)}
          onChange={(e) => {
            const files = Array.from(e.target.files ?? []).map((file) => ({ file, relPath: file.webkitRelativePath || '' }))
            e.target.value = ''
            enqueuePicked(files)
          }}
        />
      </section>

      {fileItems.length > 0 && (
        <UploadProgressList
          className="mt-4"
          items={fileItems}
          headerLabel={fileBatchLabel ?? undefined}
          onClear={() => { setFileItems([]); setFileBatchLabel(null) }}
          onRetry={(key) => {
            patchFileItem(key, { status: 'queued', error: undefined, progress: null })
            void processFileQueue()
          }}
          onDismiss={(key) => setFileItems(fileItemsRef.current.filter((i) => i.key !== key))}
        />
      )}

      <div ref={cloudSectionRef} className="mt-4 scroll-mt-6">
        <CloudFileBrowser
          destination={scopeTitle ? `Workspace: ${scopeTitle}` : 'Active workspace'}
          importLabel="Downloading and indexing file…"
          disabledReason={
            !matterList
              ? 'Checking the active workspace…'
              : validMatterId
                ? undefined
                : 'No valid workspace is selected. Choose a workspace before importing cloud files.'
          }
          onOpenConnectors={() => go?.('connectors')}
          onImport={async (provider, file) => {
            if (!validMatterId) throw new Error('No valid workspace is selected. Choose a workspace before importing cloud files.')
            const result = await connectorsApi.importFile(provider, file, validMatterId)
            await Promise.all([
              qc.invalidateQueries({ queryKey: ['docs'] }),
              qc.invalidateQueries({ queryKey: ['vault-docs'] }),
              qc.invalidateQueries({ queryKey: ['dashboard'] }),
              qc.invalidateQueries({ queryKey: ['stats'] }),
              qc.invalidateQueries({ queryKey: ['graph'] }),
              qc.invalidateQueries({ queryKey: ['matters'] }),
              qc.invalidateQueries({ queryKey: ['matter', validMatterId] }),
              qc.invalidateQueries({ queryKey: ['matter-memory', validMatterId] }),
              qc.invalidateQueries({ queryKey: ['matter-timeline', validMatterId] }),
            ])
            return demoMode
              ? `Demo import simulated for “${file.name}”; no external file was accessed or saved.`
              : `Imported “${file.name}” into ${scopeTitle ?? 'the active workspace'} (${result.chunks} chunks indexed).`
          }}
        />
      </div>

      {showPaste && <div ref={pasteSectionRef} className="mt-4 scroll-mt-6">
        <div className="card-hover rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-5">
          <div className="flex items-center justify-between gap-3">
            <h3 className="font-display text-[16px]">Paste text</h3>
            <button type="button" onClick={() => setShowPaste(false)} aria-label="Close paste text" className="rounded-lex p-1 text-stone-400 hover:bg-stone-100 dark:hover:bg-white/10"><X size={15} /></button>
          </div>
          <input
            value={title} onChange={(e) => setTitle(e.target.value)}
            placeholder="Title (optional)"
            className="mt-3 w-full rounded-lex border border-stone-300 dark:border-white/10 px-3 py-2 text-[13px] outline-none focus:border-ink placeholder:text-stone-400 bg-white dark:bg-[#0a1a12]"
          />
          <div className="running-border mt-3 rounded-lex-lg border border-stone-300 dark:border-white/10 bg-white dark:bg-[#0a1a12]">
            <textarea
              value={paste} onChange={(e) => setPaste(e.target.value)} rows={5}
              placeholder="Paste statutes, clauses, notes…"
              className="w-full resize-none px-4 pt-4 pb-2 text-[15px] outline-none placeholder:text-stone-400 bg-transparent"
            />
            <div className="flex items-center justify-end px-3 pb-3 pt-1">
              <button
                onClick={() => void runPaste(title || 'Pasted document', paste)} disabled={busy || !paste.trim()}
                className="btn-brand rounded-lex text-ivory px-4 py-2 text-meta2 font-medium disabled:opacity-40"
              >
                Index pasted text
              </button>
            </div>
          </div>
          {pasteItem && (
            <UploadProgressList
              items={[pasteItem]}
              onRetry={() => void runPaste(pasteItem.title, pasteItem.text)}
              onDismiss={() => setPasteItem(null)}
            />
          )}
        </div>
      </div>}

      <section className="mt-7">
        <div className="flex flex-wrap items-end justify-between gap-3">
          <div>
            <h2 className="font-display text-xl tracking-tight">Documents</h2>
            <p className="mt-1 text-[12px] text-stone-500 dark:text-stone-400">
              Showing {filteredDocs.length} of {docs?.length ?? 0} documents in this workspace.
            </p>
          </div>
          {selectedDocs.length > 0 && (
            <button
              type="button"
              onClick={() => setPendingBulkDelete(true)}
              className="inline-flex items-center gap-1.5 rounded-lex border border-red-200 bg-red-50 px-3 py-2 text-[12px] font-semibold text-red-700 hover:bg-red-100 disabled:opacity-50 dark:border-red-900/50 dark:bg-red-950/20 dark:text-red-300"
            >
              <Trash2 size={13} /> Delete selected ({selectedDocs.length})
            </button>
          )}
        </div>

        <div className="mt-3 flex flex-wrap items-center gap-2 rounded-lex-lg border border-stone-200 bg-white p-3 dark:border-white/10 dark:bg-[#0a1a12]">
          <label className="relative min-w-[190px] flex-1">
            <Search size={14} className="absolute left-3 top-1/2 -translate-y-1/2 text-stone-400" />
            <input
              value={docQuery}
              onChange={(event) => { setDocQuery(event.target.value); setSelectedDocs([]) }}
              placeholder="Search documents…"
              aria-label="Search documents"
              className="h-9 w-full rounded-lex border border-stone-200 bg-white pl-9 pr-3 text-[12px] outline-none focus:border-emerald-500 dark:border-white/10 dark:bg-[#0a1a12]"
            />
          </label>
          <label className="inline-flex h-9 items-center gap-1.5 rounded-lex border border-stone-200 px-2.5 text-[11px] dark:border-white/10">
            <SlidersHorizontal size={13} className="text-stone-400" />
            <select
              value={typeFilter}
              onChange={(event) => { setTypeFilter(event.target.value); setSelectedDocs([]) }}
              aria-label="Filter by file type"
              className="max-w-28 bg-transparent outline-none"
            >
              <option value="all">All types</option>
              {documentTypes.map((type) => <option key={type} value={type}>{type === 'unknown' ? 'Unknown type' : type.toUpperCase()}</option>)}
            </select>
          </label>
          <label className="inline-flex h-9 items-center gap-1.5 rounded-lex border border-stone-200 px-2.5 text-[11px] dark:border-white/10">
            <CalendarDays size={13} className="text-stone-400" />
            <select
              value={dateFilter}
              onChange={(event) => { setDateFilter(event.target.value); setSelectedDocs([]) }}
              aria-label="Filter by date"
              className="bg-transparent outline-none"
            >
              <option value="all">Any date</option>
              <option value="7">Last 7 days</option>
              <option value="30">Last 30 days</option>
            </select>
          </label>
          <div className="ml-auto flex items-center gap-1 rounded-lex border border-stone-200 p-1 dark:border-white/10">
            <button type="button" onClick={() => setViewMode('list')} aria-pressed={viewMode === 'list'} aria-label="List view" className={`rounded px-2 py-1 ${viewMode === 'list' ? 'bg-emerald-800 text-white dark:bg-emerald-700' : 'text-stone-500'}`}><List size={15} /></button>
            <button type="button" onClick={() => setViewMode('grid')} aria-pressed={viewMode === 'grid'} aria-label="Grid view" className={`rounded px-2 py-1 ${viewMode === 'grid' ? 'bg-emerald-800 text-white dark:bg-emerald-700' : 'text-stone-500'}`}><Grid2X2 size={15} /></button>
          </div>
        </div>

        {isLoading ? (
          <Spinner label="Loading vault…" />
        ) : !docs || docs.length === 0 ? (
          <EmptyState title="No documents in this workspace yet" hint="Upload a file above to add the first document. Documents stay within the active workspace." />
        ) : filteredDocs.length === 0 ? (
          <EmptyState title="No documents match" hint="Try changing the search term or filters." />
        ) : (
          <>
            <div className="mt-3 rounded-lex-lg border border-stone-200 bg-white dark:border-white/10 dark:bg-[#0a1a12]">
              <div className="flex flex-wrap items-center gap-2 border-b border-stone-100 px-4 py-2.5 text-[11px] dark:border-white/10">
                <label className="inline-flex items-center gap-2 font-medium text-stone-600 dark:text-stone-300">
                  <input
                    type="checkbox"
                    checked={allFilteredSelected}
                    onChange={(event) => {
                      const visibleIds = filteredDocs.map((document) => document.id)
                      setSelectedDocs((current) => event.target.checked
                        ? Array.from(new Set([...current, ...visibleIds]))
                        : current.filter((id) => !visibleIds.includes(id)))
                    }}
                    aria-label="Select all matching documents"
                    className="h-4 w-4 accent-emerald-700"
                  />
                  Select all {filteredDocs.length} matching
                </label>
                <span className="ml-auto text-stone-400">Processing state is shown in the upload queue; this list contains completed documents.</span>
              </div>
              {viewMode === 'list' ? (
                <div className="overflow-x-auto">
                  <div className="min-w-[900px]">
                    <div className="grid grid-cols-[36px_minmax(250px,1fr)_90px_100px_150px_100px_132px] gap-3 border-b border-stone-100 bg-stone-50/70 px-4 py-2 text-[10px] font-semibold uppercase tracking-wide text-stone-500 dark:border-white/10 dark:bg-white/5">
                      <span></span><span>Name</span><span>Type</span><span>Size</span><span>Modified</span><span>Status</span><span className="text-right">Actions</span>
                    </div>
                    {pagedDocs.pageItems.map((document) => {
                      const extension = document.title.includes('.') ? document.title.split('.').pop()?.toUpperCase() : null
                      return (
                        <div key={document.id} className="border-b border-stone-100 last:border-0 dark:border-white/5">
                          <div className="grid min-h-[58px] grid-cols-[36px_minmax(250px,1fr)_90px_100px_150px_100px_132px] items-center gap-3 px-4 py-2.5">
                            <input type="checkbox" checked={selectedDocs.includes(document.id)} onChange={(event) => toggleSelected(document.id, event.target.checked)} aria-label={`Select ${document.title}`} className="h-4 w-4 accent-emerald-700" />
                            <div className="flex min-w-0 items-center gap-2.5">
                              <FileText size={17} className="shrink-0 text-emerald-700 dark:text-emerald-300" />
                              <div className="min-w-0">
                                <p className="truncate text-[12px] font-semibold" title={document.title}>{document.title}</p>
                                <p className="text-[10px] text-stone-400">{document.chunks} chunks · {document.chars.toLocaleString()} characters</p>
                              </div>
                            </div>
                            <span className="w-fit rounded-full bg-rose-50 px-2 py-0.5 text-[10px] font-semibold text-rose-700 dark:bg-rose-950/30 dark:text-rose-300">{extension ?? '—'}</span>
                            <span className="text-[11px] text-stone-400">Unavailable</span>
                            <span className="text-[11px] text-stone-600 dark:text-stone-300">{new Date(document.ingested_at).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' })}</span>
                            <span className="inline-flex items-center gap-1 text-[11px] font-medium text-emerald-700 dark:text-emerald-300"><span className="h-1.5 w-1.5 rounded-full bg-emerald-600" />Indexed</span>
                            <DocumentActions
                              document={document}
                              activeIndex={indexDocId === document.id}
                              onOpen={() => void openOriginal(document)}
                              onIndex={() => setIndexDocId(indexDocId === document.id ? null : document.id)}
                              onEdit={() => setMetaDoc(document)}
                              onDelete={() => setPendingDelete(document)}
                            />
                          </div>
                          {indexDocId === document.id && indexDetails(document)}
                        </div>
                      )
                    })}
                  </div>
                </div>
              ) : (
                <div className="grid gap-3 p-3 sm:grid-cols-2 xl:grid-cols-3">
                  {pagedDocs.pageItems.map((document) => {
                    const extension = document.title.includes('.') ? document.title.split('.').pop()?.toUpperCase() : null
                    return (
                      <article key={document.id} className="rounded-lex-lg border border-stone-200 p-3 dark:border-white/10">
                        <div className="flex items-start gap-2">
                          <input type="checkbox" checked={selectedDocs.includes(document.id)} onChange={(event) => toggleSelected(document.id, event.target.checked)} aria-label={`Select ${document.title}`} className="mt-1 h-4 w-4 accent-emerald-700" />
                          <FileText size={17} className="mt-0.5 shrink-0 text-emerald-700 dark:text-emerald-300" />
                          <div className="min-w-0 flex-1">
                            <p className="break-words text-[12px] font-semibold">{document.title}</p>
                            <p className="mt-1 text-[10px] text-stone-500">{extension ?? 'Type unavailable'} · Size unavailable</p>
                          </div>
                        </div>
                        <div className="mt-3 flex items-center justify-between gap-2 text-[10px] text-stone-500">
                          <span>{new Date(document.ingested_at).toLocaleDateString()}</span>
                          <span className="text-emerald-700 dark:text-emerald-300">{document.chunks} chunks indexed</span>
                        </div>
                        <DocumentActions
                          document={document}
                          activeIndex={indexDocId === document.id}
                          onOpen={() => void openOriginal(document)}
                          onIndex={() => setIndexDocId(indexDocId === document.id ? null : document.id)}
                          onEdit={() => setMetaDoc(document)}
                          onDelete={() => setPendingDelete(document)}
                        />
                        {indexDocId === document.id && indexDetails(document)}
                      </article>
                    )
                  })}
                </div>
              )}
            </div>
            <Pager page={pagedDocs.page} pages={pagedDocs.pages} from={pagedDocs.from} to={pagedDocs.to} total={pagedDocs.total} onPage={pagedDocs.setPage} />
          </>
        )}
      </section>

      <section className="mt-5">
        <button type="button" onClick={() => setShowAdvanced((open) => !open)} aria-expanded={showAdvanced} className="flex w-full items-center gap-2 rounded-lex-lg border border-stone-200 bg-white px-4 py-3 text-left dark:border-white/10 dark:bg-[#0a1a12]">
          <Database size={16} className="text-emerald-800 dark:text-emerald-300" />
          <span className="text-[13px] font-semibold">Advanced Import Sources</span>
          <span className="text-[11px] text-stone-400">S3 / R2 bucket ingestion</span>
          <span className="ml-auto text-stone-400">{showAdvanced ? '−' : '+'}</span>
        </button>
        {showAdvanced && (
          <div className="mt-2 rounded-lex-lg border border-stone-200 bg-white p-4 dark:border-white/10 dark:bg-[#0a1a12]">
            <h3 className="text-[13px] font-semibold">Ingest from S3 / R2</h3>
            <p className="mt-1 text-[12px] text-stone-500 dark:text-stone-400">
              Pulls supported files from the bucket configured on the server. This existing bulk source files documents into the default workspace.
            </p>
            <div className="mt-3 flex flex-col gap-2 sm:flex-row">
              <input
                value={prefix} onChange={(event) => setPrefix(event.target.value)}
                placeholder="Prefix (e.g. acts/income-tax/)"
                className="min-h-9 flex-1 rounded-lex border border-stone-200 bg-white px-3 text-[12px] outline-none focus:border-emerald-500 dark:border-white/10 dark:bg-[#0a1a12]"
              />
              <button
                onClick={() => ingest.mutate()} disabled={busy || ingest.isPending}
                className="inline-flex min-h-9 items-center justify-center rounded-lex bg-emerald-800 px-3.5 text-[12px] font-semibold text-white hover:bg-emerald-700 disabled:opacity-50 dark:bg-emerald-700"
              >
                {ingest.isPending ? `Ingesting… ${formatElapsed(ingestNow - ingestStartRef.current)}` : 'Start ingest'}
              </button>
            </div>
          </div>
        )}
      </section>

      {metaDoc && (
        <MetaEditor
          doc={metaDoc}
          saving={saveMeta.isPending}
          onClose={() => setMetaDoc(null)}
          onSave={(meta) => saveMeta.mutate({ id: metaDoc.id, meta })}
        />
      )}
      {pendingDelete && (
        <ConfirmDialog
          title={demoMode ? 'Remove this sample document?' : 'Delete this document permanently?'}
          body={demoMode
            ? `"${pendingDelete.title}" will be removed from temporary demo data. The original file was never processed or saved.`
            : `"${pendingDelete.title}" will be deleted for good — the document, all its indexed chunks and the retained original file. This cannot be undone.`}
          busy={remove.isPending}
          onConfirm={() => remove.mutate(pendingDelete.id)}
          onCancel={() => setPendingDelete(null)}
        />
      )}
      {pendingBulkDelete && (
        <ConfirmDialog
          title={demoMode ? 'Remove selected sample documents?' : 'Delete selected documents permanently?'}
          body={demoMode
            ? `${selectedDocs.length} selected sample document${selectedDocs.length === 1 ? '' : 's'} will be removed from temporary demo data.`
            : `${selectedDocs.length} selected document${selectedDocs.length === 1 ? '' : 's'} and their retained originals will be permanently deleted.`}
          confirmLabel={demoMode ? 'Remove selected' : 'Delete selected'}
          busy={removeSelected.isPending}
          onConfirm={() => removeSelected.mutate(selectedDocs)}
          onCancel={() => !removeSelected.isPending && setPendingBulkDelete(false)}
        />
      )}
    </div>
  )
}

function VaultMetric({
  icon,
  label,
  value,
  hint,
  tone,
}: {
  icon: ReactNode
  label: string
  value: string
  hint: string
  tone: 'blue' | 'green' | 'teal' | 'amber'
}) {
  const tones = {
    blue: 'bg-blue-50 text-blue-700 dark:bg-blue-950/40 dark:text-blue-300',
    green: 'bg-emerald-50 text-emerald-700 dark:bg-emerald-950/40 dark:text-emerald-300',
    teal: 'bg-teal-50 text-teal-700 dark:bg-teal-950/40 dark:text-teal-300',
    amber: 'bg-amber-50 text-amber-700 dark:bg-amber-950/40 dark:text-amber-300',
  }
  return (
    <article className="flex min-h-[92px] items-center gap-3 rounded-lex-lg border border-stone-200 bg-white p-4 shadow-sm dark:border-white/10 dark:bg-[#0a1a12]">
      <span className={`flex h-10 w-10 shrink-0 items-center justify-center rounded-full ${tones[tone]}`}>{icon}</span>
      <div className="min-w-0">
        <p className="text-[11px] text-stone-500 dark:text-stone-400">{label}</p>
        <p className="truncate text-[19px] font-semibold leading-tight" title={value}>{value}</p>
        <p className="mt-1 truncate text-[10px] text-stone-400 dark:text-stone-500" title={hint}>{hint}</p>
      </div>
    </article>
  )
}

function DocumentActions({
  document,
  activeIndex,
  onOpen,
  onIndex,
  onEdit,
  onDelete,
}: {
  document: DocumentInfo
  activeIndex: boolean
  onOpen: () => void
  onIndex: () => void
  onEdit: () => void
  onDelete: () => void
}) {
  return (
    <div className="mt-2 flex items-center justify-end gap-1">
      <button type="button" onClick={onOpen} aria-label={`Open original for ${document.title}`} title="Open original" className="rounded-lex p-1.5 text-stone-400 hover:bg-stone-100 hover:text-emerald-800 dark:hover:bg-white/10 dark:hover:text-emerald-300"><ExternalLink size={14} /></button>
      <button type="button" onClick={onIndex} aria-label={`Toggle indexing details for ${document.title}`} title="Indexing details" className={`rounded-lex p-1.5 hover:bg-stone-100 dark:hover:bg-white/10 ${activeIndex ? 'text-emerald-800 dark:text-emerald-300' : 'text-stone-400'}`}><ScanText size={14} /></button>
      <button type="button" onClick={onEdit} aria-label={`Edit validity for ${document.title}`} title="Edit validity metadata" className="rounded-lex p-1.5 text-stone-400 hover:bg-stone-100 hover:text-emerald-800 dark:hover:bg-white/10 dark:hover:text-emerald-300"><Scale size={14} /></button>
      <button type="button" onClick={onDelete} aria-label={`Delete ${document.title}`} title="Delete document" className="rounded-lex p-1.5 text-stone-400 hover:bg-red-50 hover:text-red-700 dark:hover:bg-red-950/30 dark:hover:text-red-300"><Trash2 size={14} /></button>
    </div>
  )
}

function MetaEditor(props: {
  doc: DocumentInfo
  saving: boolean
  onClose: () => void
  onSave: (meta: { jurisdiction?: string; effective_from?: string; effective_to?: string; superseded_by?: string }) => void
}) {
  const { doc, saving, onClose, onSave } = props
  const [jurisdiction, setJurisdiction] = useState(doc.meta?.jurisdiction ?? '')
  const [from, setFrom] = useState(doc.meta?.effective_from ?? '')
  const [to, setTo] = useState(doc.meta?.effective_to ?? '')
  const [supersededBy, setSupersededBy] = useState(doc.meta?.superseded_by ?? '')
  const field = 'w-full rounded-lex border border-stone-200 dark:border-white/10 px-2.5 py-1.5 text-[13px] outline-none focus:border-stone-400 placeholder:text-stone-400 bg-white dark:bg-[#0a1a12]'
  const label = 'block text-[12px] font-medium text-stone-500 dark:text-stone-400 mb-1'
  return (
    <div className="fixed inset-0 z-40 flex items-center justify-center bg-ink/30 p-4" onClick={onClose}>
      <div
        className="dialog-pop w-full max-w-md rounded-lex-lg border border-stone-200 dark:border-white/10 bg-[#fafaf9] dark:bg-[#0a1a12] shadow-lex-md p-5"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-start justify-between">
          <div>
            <p className="text-[15px] font-semibold text-ink dark:text-[#f4f2ee]">Validity — {doc.title}</p>
            <p className="text-[12.5px] text-stone-500 dark:text-stone-400 mt-0.5">
              Knowledge cites a document only when it is in force on the requested date and matches the jurisdiction.
              Leave everything empty to clear.
            </p>
          </div>
          <button onClick={onClose} className="p-1.5 rounded-lex text-stone-400 dark:text-stone-500 hover:text-ink" title="Close">
            <X size={16} />
          </button>
        </div>
        <div className="mt-4 space-y-3">
          <div>
            <span className={label}>Jurisdiction</span>
            <input value={jurisdiction} onChange={(e) => setJurisdiction(e.target.value)} placeholder="e.g. IN, IN-DL, US-CA" className={field} />
          </div>
          <div className="grid grid-cols-2 gap-3">
            <div>
              <span className={label}>In force from</span>
              <input type="date" value={from} onChange={(e) => setFrom(e.target.value)} className={field} />
            </div>
            <div>
              <span className={label}>No longer in force from</span>
              <input type="date" value={to} onChange={(e) => setTo(e.target.value)} className={field} />
            </div>
          </div>
          <div>
            <span className={label}>Superseded by</span>
            <input value={supersededBy} onChange={(e) => setSupersededBy(e.target.value)} placeholder="e.g. the Finance Act 2023" className={field} />
          </div>
        </div>
        <div className="mt-5 flex justify-end gap-2">
          <button onClick={onClose} className="rounded-lex border border-stone-300 dark:border-white/10 px-3.5 py-1.5 text-[13px] text-stone-600 dark:text-stone-300 hover:text-ink">
            Cancel
          </button>
          <button
            disabled={saving}
            onClick={() => onSave({
              jurisdiction: jurisdiction.trim() || undefined,
              effective_from: from || undefined,
              effective_to: to || undefined,
              superseded_by: supersededBy.trim() || undefined,
            })}
            className="btn-brand rounded-lex text-ivory px-4 py-1.5 text-[13px] font-medium disabled:opacity-50"
          >
            {saving ? 'Saving…' : 'Save validity'}
          </button>
        </div>
      </div>
    </div>
  )
}
