import { useEffect, useRef, useState, type DragEvent } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowRight, CheckCircle2, Download, FileText, Languages, Lock, Printer, RefreshCw, Trash2, Upload, Vault, XCircle } from 'lucide-react'
import { translateApi, type TranslateJob } from '../api/client'
import { Spinner } from './ui'

const LANGUAGES = [
  { code: 'en', label: 'English' },
  { code: 'hi', label: 'Hindi — हिन्दी' },
  { code: 'bn', label: 'Bengali — বাংলা' },
  { code: 'mr', label: 'Marathi — मराठी' },
  { code: 'te', label: 'Telugu — తెలుగు' },
  { code: 'ta', label: 'Tamil — தமிழ்' },
  { code: 'kn', label: 'Kannada — ಕನ್ನಡ' },
  { code: 'ml', label: 'Malayalam — മലയാളം' },
  { code: 'gu', label: 'Gujarati — ગુજરાતી' },
  { code: 'pa', label: 'Punjabi — ਪੰਜਾਬੀ' },
  { code: 'ur', label: 'Urdu — اردو' },
  { code: 'or', label: 'Odia — ଓଡ଼ିଆ' },
  { code: 'as', label: 'Assamese — অসমীয়া' },
] as const

const langLabel = (code: string) =>
  code === 'auto' ? 'Auto-detect' : (LANGUAGES.find((l) => l.code === code)?.label ?? code)

function progressPct(job: TranslateJob): number {
  if (job.status === 'done') return 100
  if (typeof job.progress_pct === 'number' && job.progress_pct > 0) return job.progress_pct
  if (job.total_pages > 0) return Math.round(((job.pages_done ?? 0) / job.total_pages) * 100)
  if (job.chunks_total > 0) return Math.round((job.chunks_done / job.chunks_total) * 100)
  return job.status === 'queued' ? 2 : 8
}

const STAGE_LABEL: Record<string, string> = {
  queued: 'Queued', splitting: 'Splitting into chunks', translating: 'Translating',
  rebuilding: 'Rebuilding exact format', merging: 'Merging', done: 'Done', failed: 'Failed',
}
function fmtElapsed(ms: number): string {
  const sec = Math.max(0, Math.floor(ms / 1000))
  return sec < 60 ? `${sec}s` : `${Math.floor(sec / 60)}m ${sec % 60}s`
}

export default function TranslatePage() {
  const queryClient = useQueryClient()
  const [file, setFile] = useState<File | null>(null)
  const [source, setSource] = useState('auto')
  const [target, setTarget] = useState('hi')
  const [uploadPct, setUploadPct] = useState<number | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [dragOver, setDragOver] = useState(false)
  const [tab, setTab] = useState<'upload' | 'vault' | 'private'>('upload')
  const [picked, setPicked] = useState<string>('')
  const [format, setFormat] = useState<'exact' | 'txt'>('exact')
  const [rerunTarget, setRerunTarget] = useState<Record<string, string>>({})
  const inputRef = useRef<HTMLInputElement>(null)
  const [now, setNow] = useState(Date.now())
  useEffect(() => {
    const t = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(t)
  }, [])

  const { data: runtime } = useQuery({ queryKey: ['translate-status'], queryFn: translateApi.status })
  const { data: jobs } = useQuery({
    queryKey: ['translate-jobs'],
    queryFn: translateApi.list,
    refetchInterval: (q) =>
      (q.state.data ?? []).some((j) => j.status !== 'done' && j.status !== 'failed') ? 1500 : false,
  })

  const { data: sources } = useQuery({
    queryKey: ['translate-sources'],
    queryFn: translateApi.sources,
    enabled: tab !== 'upload',
  })

  const create = useMutation({
    mutationFn: () => {
      if (tab !== 'upload') {
        if (!picked) throw new Error('Choose a document first')
        return translateApi.createFromVault(tab, picked, source, target, format)
      }
      if (!file) throw new Error('Choose a file first')
      setUploadPct(0)
      return translateApi.create(file, source, target, setUploadPct, format)
    },
    onSuccess: () => {
      setFile(null)
      setPicked('')
      setUploadPct(null)
      setError(null)
      void queryClient.invalidateQueries({ queryKey: ['translate-jobs'] })
    },
    onError: (e: Error) => {
      setUploadPct(null)
      setError(e.message)
    },
  })

  function pick(f: File | undefined) {
    if (!f) return
    if (!/\.(pdf|png|jpe?g|webp|bmp|tiff?|gif|docx|txt)$/i.test(f.name)) {
      setError('Supported: PDF, images (png/jpg/webp/bmp/tiff/gif), Word .docx and .txt.')
      return
    }
    setError(null)
    setFile(f)
  }

  function onDrop(e: DragEvent) {
    e.preventDefault()
    setDragOver(false)
    pick(e.dataTransfer.files?.[0])
  }

  const selectCls =
    'w-full rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-2 text-[13px] outline-none focus:border-stone-400'

  return (
    <div className="mx-auto w-full max-w-5xl px-6 py-8">
      <div className="flex items-center gap-4">
        <span className="flex h-16 w-16 shrink-0 items-center justify-center rounded-lex-lg border border-emerald-200 bg-white text-emerald-700 shadow-sm dark:border-emerald-900/60 dark:bg-[#0a1a12] dark:text-emerald-400">
          <Languages size={28} />
        </span>
        <div>
          <h1 className="font-display text-[2rem] leading-tight tracking-tight">Translate</h1>
          <p className="text-[13px] text-stone-500 dark:text-stone-400">
            Translate a PDF, image, Word document or text file — upload it, or pull it from your
            Vault / Private Vault. PDFs and images keep the exact original format and download as PDF;
            Word stays .docx, text stays .txt. Scanned and handwritten pages are read with OCR first.
          </p>
        </div>
      </div>

      {runtime && !runtime.ready && (
        <div className="mt-6 rounded-lex-lg border border-amber-500/30 bg-amber-50/80 px-4 py-3 text-[13px] text-amber-800 dark:bg-amber-950/30 dark:text-amber-200">
          Translation runtime is not ready on this server yet. Missing: {runtime.missing.join(', ')}.
          Jobs cannot start until it is installed.
        </div>
      )}

      <section className="mt-6 rounded-lex-lg border border-stone-200 bg-white p-5 dark:border-white/10 dark:bg-[#0a1a12]">
        <div className="mb-4 flex gap-2">
          {([
            ['upload', 'Upload', Upload],
            ['vault', 'From Vault', Vault],
            ['private', 'From Private Vault', Lock],
          ] as const).map(([key, label, Icon]) => (
            <button
              key={key}
              onClick={() => { setTab(key); setPicked(''); setError(null) }}
              className={`inline-flex items-center gap-1.5 rounded-lex border px-3 py-1.5 text-[13px] font-medium ${
                tab === key
                  ? 'border-emerald-600 bg-emerald-50 text-emerald-800 dark:bg-emerald-950/40 dark:text-emerald-300'
                  : 'border-stone-300 hover:bg-stone-50 dark:border-white/10 dark:hover:bg-white/5'
              }`}
            >
              <Icon size={14} /> {label}
            </button>
          ))}
        </div>
        {tab !== 'upload' ? (
          <div>
            {tab === 'private' && sources?.private_locked ? (
              <p className="rounded-lex border border-amber-500/30 bg-amber-50/80 px-3 py-2.5 text-[13px] text-amber-800 dark:bg-amber-950/30 dark:text-amber-200">
                Your Private Vault is locked — unlock it in the Private Vault section, then come back to pick a document.
              </p>
            ) : (
              <label className="block">
                <span className="mb-1.5 block text-[12.5px] font-medium text-stone-500 dark:text-stone-400">
                  {tab === 'vault' ? 'Your Vault documents' : 'Your Private Vault documents'}
                </span>
                <select value={picked} onChange={(e) => setPicked(e.target.value)} className={selectCls}>
                  <option value="">Choose a document…</option>
                  {(tab === 'vault' ? sources?.vault ?? [] : sources?.private ?? []).map((d) => (
                    <option key={d.id} value={d.id} disabled={!d.has_original || d.format === 'unsupported'}>
                      {d.filename} ({d.format}{d.has_original ? '' : ' — original not retained'})
                    </option>
                  ))}
                </select>
                {tab === 'private' && (
                  <span className="mt-1.5 block text-[12px] text-stone-500 dark:text-stone-400">
                    Private Vault documents translate from their decrypted text and download as .txt.
                  </span>
                )}
              </label>
            )}
          </div>
        ) : (
        <div
          role="button"
          tabIndex={0}
          onClick={() => inputRef.current?.click()}
          onKeyDown={(e) => { if (e.key === 'Enter') inputRef.current?.click() }}
          onDragOver={(e) => { e.preventDefault(); setDragOver(true) }}
          onDragLeave={() => setDragOver(false)}
          onDrop={onDrop}
          className={`flex cursor-pointer flex-col items-center justify-center rounded-lex-lg border border-dashed px-4 py-10 text-center transition-colors ${
            dragOver
              ? 'border-emerald-600 bg-emerald-50/60 dark:bg-emerald-950/30'
              : 'border-stone-300 hover:bg-stone-50 dark:border-white/15 dark:hover:bg-white/5'
          }`}
        >
          <Upload size={26} className="text-stone-400" />
          {file ? (
            <>
              <p className="mt-3 flex items-center gap-2 text-[14px] font-medium">
                <FileText size={15} /> {file.name}
              </p>
              <p className="mt-1 text-[12px] text-stone-500 dark:text-stone-400">
                {(file.size / (1024 * 1024)).toFixed(2)} MB — click to choose a different file
              </p>
            </>
          ) : (
            <>
              <p className="mt-3 text-[14px] font-medium">Drop a PDF, image, Word or text file here, or click to choose</p>
              <p className="mt-1 text-[12px] text-stone-500 dark:text-stone-400">
                PDF / image → translated PDF · .docx → .docx · .txt → .txt. Up to 500 MB; large PDFs
                translate in rounds of at most 250 pages / 9 MB.
              </p>
            </>
          )}
          <input
            ref={inputRef}
            type="file"
            accept=".pdf,.png,.jpg,.jpeg,.webp,.bmp,.tif,.tiff,.gif,.docx,.txt,application/pdf,image/*"
            className="hidden"
            onChange={(e) => pick(e.target.files?.[0])}
          />
        </div>
        )}

        <div className="mt-5 grid grid-cols-[1fr_auto_1fr] items-end gap-3">
          <label className="block">
            <span className="mb-1.5 block text-[12.5px] font-medium text-stone-500 dark:text-stone-400">From</span>
            <select value={source} onChange={(e) => setSource(e.target.value)} className={selectCls}>
              <option value="auto">Auto-detect</option>
              {LANGUAGES.map((l) => (
                <option key={l.code} value={l.code}>{l.label}</option>
              ))}
            </select>
          </label>
          <ArrowRight size={16} className="mb-2.5 text-stone-400" />
          <label className="block">
            <span className="mb-1.5 block text-[12.5px] font-medium text-stone-500 dark:text-stone-400">To</span>
            <select value={target} onChange={(e) => setTarget(e.target.value)} className={selectCls}>
              {LANGUAGES.map((l) => (
                <option key={l.code} value={l.code}>{l.label}</option>
              ))}
            </select>
          </label>
        </div>

        <div className="mt-4 flex flex-wrap gap-2">
          {([
            ['exact', 'Exact format', 'Same layout, tables and pages — only text changes (PDF/DOCX)'],
            ['txt', 'Text file (.txt)', 'Fast — skips document reconstruction, plain translated text'],
          ] as const).map(([key, label, hint]) => (
            <button key={key} onClick={() => setFormat(key)} title={hint}
              className={`rounded-lex border px-3 py-1.5 text-[13px] font-medium ${
                format === key
                  ? 'border-emerald-600 bg-emerald-50 text-emerald-800 dark:bg-emerald-950/40 dark:text-emerald-300'
                  : 'border-stone-300 hover:bg-stone-50 dark:border-white/10 dark:hover:bg-white/5'}`}>
              {label}
            </button>
          ))}
          <span className="self-center text-[12px] text-stone-500 dark:text-stone-400">
            {format === 'txt' ? 'Fast path: no layout rebuild.' : 'Preserves original layout exactly.'}
            {' '}Large files auto-scale parallel workers.
          </span>
        </div>

        {error && <p className="mt-4 text-[13px] text-red-600 dark:text-red-400">{error}</p>}

        <button
          onClick={() => create.mutate()}
          disabled={(tab === 'upload' ? !file : !picked) || create.isPending || (runtime ? !runtime.ready : false)}
          className="btn-brand mt-5 inline-flex items-center gap-2 rounded-lex px-4 py-2.5 text-[14px] font-medium disabled:opacity-40"
        >
          {create.isPending ? <Spinner /> : <Languages size={15} />}
          {create.isPending
            ? uploadPct !== null && uploadPct < 100
              ? `Uploading… ${uploadPct}%`
              : 'Starting…'
            : 'Translate'}
        </button>
      </section>

      {(jobs ?? []).length > 0 && (
        <section className="mt-6 space-y-3">
          <h2 className="text-[13px] font-medium uppercase tracking-[0.08em] text-stone-400">Your translations</h2>
          {(jobs ?? []).map((job) => (
            <div
              key={job.id}
              className="rounded-lex-lg border border-stone-200 bg-white p-4 dark:border-white/10 dark:bg-[#0a1a12]"
            >
              <div className="flex flex-wrap items-center gap-3">
                {job.status === 'done' ? (
                  <CheckCircle2 size={17} className="shrink-0 text-emerald-600" />
                ) : job.status === 'failed' ? (
                  <XCircle size={17} className="shrink-0 text-red-500" />
                ) : (
                  <Spinner />
                )}
                <div className="min-w-0 flex-1">
                  <p className="truncate text-[14px] font-medium">{job.filename}</p>
                  <p className="text-[12px] text-stone-500 dark:text-stone-400">
                    {langLabel(job.source)} → {langLabel(job.target)}
                    {job.input_format && ` · ${job.input_format} → ${job.output_format ?? 'pdf'}`}
                    {job.source_kind && job.source_kind !== 'upload' && ` · from ${job.source_kind === 'private_vault' ? 'Private Vault' : 'Vault'}`}
                    {job.total_pages > 0 &&
                      ` · ${job.pages_done ?? 0}/${job.total_pages} ${job.progress_unit ?? 'pages'} done`}
                    {job.chunks_total > 1 && ` · chunk ${job.chunks_done}/${job.chunks_total} done`}
                    {job.status !== 'failed' && ` · ${progressPct(job)}%`}
                  </p>
                </div>
                <span className="flex shrink-0 flex-wrap items-center gap-2">
                  <select
                    value={rerunTarget[job.id] ?? job.target}
                    onChange={(e) => setRerunTarget((m) => ({ ...m, [job.id]: e.target.value }))}
                    className="rounded-lex border border-stone-300 bg-white px-2 py-1.5 text-[12px] dark:border-white/10 dark:bg-[#0a1a12]"
                    title="Change language (reuses your uploaded file, no re-upload)"
                  >
                    {LANGUAGES.map((l) => (<option key={l.code} value={l.code}>{l.label}</option>))}
                  </select>
                  <button
                    onClick={() => void translateApi.rerun(job.id, rerunTarget[job.id] ?? job.target, job.output_choice ?? 'exact')
                      .then(() => queryClient.invalidateQueries({ queryKey: ['translate-jobs'] }))
                      .catch((e: Error) => setError(e.message))}
                    className="inline-flex items-center gap-1.5 rounded-lex border border-stone-300 px-2.5 py-1.5 text-[12px] font-medium hover:bg-stone-100 dark:border-white/10 dark:hover:bg-white/10"
                    title="Translate again in the chosen language without re-uploading"
                  >
                    <RefreshCw size={13} /> Change language
                  </button>
                  <button
                    onClick={() => void translateApi.remove(job.id)
                      .then(() => queryClient.invalidateQueries({ queryKey: ['translate-jobs'] }))
                      .catch((e: Error) => setError(e.message))}
                    className="inline-flex items-center gap-1.5 rounded-lex border border-red-300 px-2.5 py-1.5 text-[12px] font-medium text-red-600 hover:bg-red-50 dark:border-red-900/60 dark:hover:bg-red-950/30"
                    title="Delete this translation and its files"
                  >
                    <Trash2 size={13} /> Delete
                  </button>
                </span>
                {job.status === 'done' && (
                  <span className="flex shrink-0 gap-2">
                    <button
                      onClick={() => void translateApi.openView(job.id)}
                      className="inline-flex items-center gap-1.5 rounded-lex border border-stone-300 px-2.5 py-1.5 text-[12px] font-medium hover:bg-stone-100 dark:border-white/10 dark:hover:bg-white/10"
                    >
                      <Printer size={13} /> View / Print
                    </button>
                    <button
                      onClick={() => void translateApi.download(job.id)}
                      className="btn-brand inline-flex items-center gap-1.5 rounded-lex px-2.5 py-1.5 text-[12px]"
                    >
                      <Download size={13} /> Download
                    </button>
                  </span>
                )}
              </div>
              <p className={`mt-2 text-[12.5px] ${job.status === 'failed' ? 'text-red-600 dark:text-red-400' : 'text-stone-500 dark:text-stone-400'}`}>
                {job.error ?? job.message}
              </p>
              {job.status !== 'failed' && (
                <div className="mt-3">
                  <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
                    <span className="text-[20px] font-semibold leading-none text-emerald-700 dark:text-emerald-400">
                      {progressPct(job)}%
                    </span>
                    <span className="text-[13px] font-medium">
                      {job.total_pages > 0
                        ? `${job.pages_done ?? 0} / ${job.total_pages} ${job.progress_unit ?? 'pages'} done`
                        : 'Counting pages…'}
                    </span>
                    {job.chunks_total > 0 && (
                      <span className="text-[12.5px] text-stone-500 dark:text-stone-400">
                        chunks {job.chunks_done}/{job.chunks_total}
                      </span>
                    )}
                    {(job.workers ?? 0) > 0 && (
                      <span className="text-[12.5px] text-stone-500 dark:text-stone-400">
                        {job.workers} parallel workers
                        {(job.pages_per_min ?? 0) > 0 && ` · ${job.pages_per_min} pages/min`}
                      </span>
                    )}
                    {(job.queue_position ?? 0) > 0 && (
                      <span className="text-[12.5px] text-stone-500 dark:text-stone-400">
                        queue position {job.queue_position}
                      </span>
                    )}
                    <span className="text-[12.5px] text-stone-500 dark:text-stone-400">
                      {STAGE_LABEL[job.status] ?? job.status}
                      {job.current_chunk ? ` · ${job.current_chunk}` : ''}
                    </span>
                    <span className="text-[12.5px] text-stone-500 dark:text-stone-400">
                      elapsed {fmtElapsed(now - Date.parse(job.created_at))}
                    </span>
                  </div>
                  <div className="mt-2 h-3 overflow-hidden rounded-full bg-stone-100 dark:bg-white/10">
                    <div
                      className={`h-full rounded-full bg-emerald-600 transition-all duration-700 ${job.status !== 'done' ? 'animate-pulse' : ''}`}
                      style={{ width: `${Math.max(progressPct(job), 2)}%` }}
                    />
                  </div>
                  {(job.pages_state ?? []).length > 0 && (job.pages_state ?? []).length <= 1000 && (
                    <div className="mt-2 flex flex-wrap gap-[3px]" title="Each square is a page: green done, pulsing working, grey pending">
                      {(job.pages_state ?? []).map((st, i) => (
                        <span key={i} title={`Page ${i + 1}: ${st}`}
                          className={`h-2.5 w-2.5 rounded-[2px] ${
                            st === 'done' ? 'bg-emerald-600'
                            : st === 'working' ? 'animate-pulse bg-amber-400'
                            : 'bg-stone-200 dark:bg-white/15'}`} />
                      ))}
                    </div>
                  )}
                  {job.status !== 'done' && (
                    <p className="mt-1.5 flex items-center gap-1.5 text-[12px] text-stone-500 dark:text-stone-400">
                      <span className="inline-block h-2 w-2 animate-pulse rounded-full bg-emerald-500" />
                      {(() => {
                        const age = job.updated_at ? Math.max(0, Math.floor((now - Date.parse(job.updated_at)) / 1000)) : null
                        return age === null
                          ? 'Working… progress updates live'
                          : age <= 15
                            ? `Working… updated ${age}s ago`
                            : `Still working — this stage can take a while (last update ${fmtElapsed(age * 1000)} ago, not stuck)`
                      })()}
                    </p>
                  )}
                </div>
              )}
            </div>
          ))}
        </section>
      )}
    </div>
  )
}
