import { useRef, useState, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  Clock3, Database, FileText, Fingerprint, FolderUp, Grid2X2, KeyRound,
  List, Lock, LockOpen, Search, ShieldCheck, Trash2, UploadCloud,
} from 'lucide-react'
import { privateVaultApi, type PrivateDocMeta } from '../api/client'
import { demoMode } from '../api/demo'
import { useSession } from '../stores/session'
import { ConfirmDialog, EmptyState, Spinner } from './ui'
import {
  UploadProgressList, UPLOAD_ACCEPT, UPLOAD_FORMATS_HINT,
  applyBatchCaps, batchLabelFor,
  filesFromDataTransfer,
  MAX_BATCH_FILES, MAX_BATCH_FOLDERS,
  type ProgressItemView,
} from './UploadProgress'
import CloudFileBrowser from './CloudFileBrowser'

/**
 * The Confidential Vault: documents encrypted under the user's own vault
 * password. Titles and text exist only as ciphertext on the server; the AI
 * can search them only while the vault is unlocked, and only for the owner.
 */
export default function PrivateVaultPage({ go }: { go?: (view: string) => void } = {}) {
  const queryClient = useQueryClient()
  const toast = useSession((s) => s.toast)
  const status = useQuery({ queryKey: ['private-vault-status'], queryFn: privateVaultApi.status })
  const docs = useQuery({
    queryKey: ['private-vault-docs'],
    queryFn: privateVaultApi.list,
    enabled: status.data?.unlocked === true,
  })
  const [password, setPassword] = useState('')
  const [newPassword, setNewPassword] = useState('')
  const [showChange, setShowChange] = useState(false)
  const [title, setTitle] = useState('')
  const [text, setText] = useState('')
  const [dragging, setDragging] = useState(false)
  const [privateQuery, setPrivateQuery] = useState('')
  const [privateViewMode, setPrivateViewMode] = useState<'list' | 'grid'>('list')
  const fileRef = useRef<HTMLInputElement>(null)
  const folderRef = useRef<HTMLInputElement>(null)

  const refresh = () => {
    void queryClient.invalidateQueries({ queryKey: ['private-vault-status'] })
    void queryClient.invalidateQueries({ queryKey: ['private-vault-docs'] })
  }
  const onErr = (e: unknown) => toast('error', (e as Error).message)

  const setPw = useMutation({
    mutationFn: () => privateVaultApi.setPassword(password),
    onSuccess: () => { setPassword(''); refresh(); toast('success', demoMode ? 'Demo vault setup simulated; no password was stored.' : 'Vault password set — vault unlocked') },
    onError: onErr,
  })
  const unlock = useMutation({
    mutationFn: () => privateVaultApi.unlock(password),
    onSuccess: () => { setPassword(''); refresh(); toast('success', demoMode ? 'Demo vault opened; no decryption occurred.' : 'Vault unlocked') },
    onError: onErr,
  })
  const lock = useMutation({
    mutationFn: () => privateVaultApi.lock(),
    onSuccess: () => {
      queryClient.removeQueries({ queryKey: ['private-vault-docs'] })
      refresh()
      toast('success', demoMode ? 'Demo vault locked.' : 'Vault locked — the key is gone from memory')
    },
    onError: onErr,
  })
  const change = useMutation({
    mutationFn: () => privateVaultApi.changePassword(password, newPassword),
    onSuccess: () => { setPassword(''); setNewPassword(''); setShowChange(false); toast('success', demoMode ? 'Demo password change simulated; no key was changed.' : 'Vault password changed — everything re-encrypted') },
    onError: onErr,
  })
  // ---- Universal intake (Piece 19): the seal pickers take many
  // files at once (`multiple`) and whole folders
  // (`webkitdirectory`), like every other upload surface — this
  // page was the last single-pick holdout. Everything picked feeds
  // ONE sequential seal queue rendered by the shared
  // UploadProgressList: per item, Uploading (the file is read into
  // memory) → Sealing (the per-document seal POST — the server
  // parses, encrypts and embeds; Ready only when it confirms,
  // noted "N chunks sealed") → Ready / Failed with the server's
  // actual error plus Retry/Dismiss. Pasted text joins the same
  // queue as a one-item job (its payload is already in memory, so
  // it starts at Sealing — the Piece 17 shape). Batch caps are the
  // shared 20 files / 10 folders; overflow stays in the list as
  // skipped-with-reason rows, never silently dropped.
  //
  // Locked gating is unchanged and exact: this queue can only be
  // started from the seal section, which renders only while the
  // vault is unlocked. If the vault is locked MID-queue, the
  // processor keeps going — each remaining item's POST fails with
  // the server's locked error and lands as a Failed row; the queue
  // never stops silently.
  type SealPayload =
    | { kind: 'file'; file: File; docTitle: string | undefined }
    | { kind: 'text'; docTitle: string | undefined; text: string }
  interface SealItem extends ProgressItemView { payload: SealPayload }
  const [sealItems, setSealItemsState] = useState<SealItem[]>([])
  const sealItemsRef = useRef<SealItem[]>([])
  const sealKeyRef = useRef(0)
  const sealProcessingRef = useRef(false)
  const [sealBatchLabel, setSealBatchLabel] = useState<string | null>(null)
  const setSealItems = (next: SealItem[]) => {
    sealItemsRef.current = next
    setSealItemsState(next)
  }
  const patchSealItem = (key: number, patch: Partial<SealItem>) =>
    setSealItems(sealItemsRef.current.map((i) => (i.key === key ? { ...i, ...patch } : i)))
  const processSealQueue = async () => {
    if (sealProcessingRef.current) return
    sealProcessingRef.current = true
    try {
      for (;;) {
        const item = sealItemsRef.current.find((i) => i.status === 'queued')
        if (!item) break
        const p = item.payload
        try {
          let meta: PrivateDocMeta
          if (p.kind === 'file') {
            patchSealItem(item.key, { status: 'uploading', progress: null, startedAt: Date.now() })
            meta = await privateVaultApi.uploadFile(
              p.docTitle,
              p.file,
              (fraction) => patchSealItem(item.key, { status: 'uploading', progress: fraction }),
              () => patchSealItem(item.key, { status: 'sealing', progress: null }),
            )
          } else {
            patchSealItem(item.key, { status: 'sealing', progress: null, startedAt: Date.now() })
            meta = await privateVaultApi.upload({
              title: p.docTitle,
              file_name: 'note.txt',
              text: p.text,
            })
          }
          patchSealItem(item.key, {
            status: 'ready', progress: 1, note: `${meta.chunks} chunks sealed`,
          })
          refresh()
          toast('success', demoMode
            ? 'Private document added to temporary demo data; it was not encrypted or saved.'
            : `Sealed into your vault — ${meta.chunks} chunks, fingerprint ${meta.sha256.slice(0, 12)}…`)
        } catch (e) {
          patchSealItem(item.key, { status: 'failed', error: (e as Error).message })
          toast('error', (e as Error).message)
        }
      }
    } finally {
      sealProcessingRef.current = false
    }
  }
  // Title rule: a batch file's document title is its own name
  // (minus extension) — one Title field cannot name many documents.
  // A LONE file picked while the Title field is filled uses that
  // title instead (the field's long-standing role from the
  // single-pick flow), and the field is consumed. Pasted text uses
  // the Title field, or stays untitled (named by file name).
  const enqueueSealFiles = (files: { file: File; relPath: string }[]) => {
    if (files.length === 0) return
    const loneTitle = files.length === 1 && title.trim() ? title.trim() : undefined
    if (loneTitle) setTitle('')
    const items: SealItem[] = applyBatchCaps(files).map(({ file, relPath, skipReason }) => ({
      key: ++sealKeyRef.current,
      name: relPath || file.name,
      status: skipReason ? ('skipped' as const) : ('queued' as const),
      error: skipReason,
      payload: {
        kind: 'file' as const,
        file,
        docTitle: loneTitle ?? file.name.replace(/\.[^.]+$/, ''),
      },
    }))
    setSealBatchLabel(batchLabelFor(files))
    setSealItems([...sealItemsRef.current, ...items])
    void processSealQueue()
  }
  const enqueueSealText = () => {
    if (!text.trim()) return
    const item: SealItem = {
      key: ++sealKeyRef.current,
      name: title.trim() || 'Pasted document',
      status: 'queued',
      payload: { kind: 'text', docTitle: title.trim() || undefined, text },
    }
    setTitle('')
    setText('')
    setSealItems([...sealItemsRef.current, item])
    void processSealQueue()
  }
  const remove = useMutation({
    mutationFn: (id: string) => privateVaultApi.remove(id),
    onSuccess: () => { refresh(); setPendingDestroy(null); toast('success', demoMode ? 'Removed from temporary demo data.' : 'Private document destroyed') },
    onError: onErr,
  })
  // Piece 33 consent: destroying a sealed document goes through the
  // shared consent dialog like every other permanent delete.
  const [pendingDestroy, setPendingDestroy] = useState<{ id: string; title: string } | null>(null)

  const st = status.data
  const privateDocuments = (st?.unlocked ? docs.data ?? [] : []).filter((document) => (
    document.title.toLowerCase().includes(privateQuery.trim().toLowerCase())
  ))
  const latestPrivateDocument = (st?.unlocked ? docs.data ?? [] : []).reduce<PrivateDocMeta | null>((latest, document) => (
    !latest || Date.parse(document.created_at) > Date.parse(latest.created_at) ? document : latest
  ), null)

  async function handlePrivateDrop(event: React.DragEvent) {
    event.preventDefault()
    setDragging(false)
    enqueueSealFiles(await filesFromDataTransfer(event.dataTransfer))
  }

  return (
    <div className="mx-auto w-full max-w-[1500px] px-4 py-6 sm:px-6 sm:py-8">
      <header className="mb-6 flex flex-col gap-4 md:flex-row md:items-start md:justify-between">
        <div className="flex items-start gap-3">
          <span className="mt-1 flex h-10 w-10 shrink-0 items-center justify-center rounded-lex-lg bg-emerald-100 text-emerald-800 dark:bg-emerald-950/60 dark:text-emerald-300">
            <Lock size={21} />
          </span>
          <div>
            <h1 className="font-display text-[2rem] tracking-tight">Private Vault</h1>
            <p className="mt-1 max-w-2xl text-[14px] text-stone-500 dark:text-stone-400">
              {demoMode
                ? 'A simulated space for sample sensitive documents — no files are encrypted or saved.'
                : 'Your most sensitive documents — encrypted, isolated and under your control.'}
            </p>
            <p className="mt-1 text-[12px] text-stone-500 dark:text-stone-400">
              {demoMode
                ? 'Demo only: password, unlock, upload and cloud operations are simulated. No file is encrypted, sent, or saved.'
                : 'Private documents stay separate from the shared Vault and are sealed through your Private Vault security flow.'}
            </p>
          </div>
        </div>
        <div className={`inline-flex w-fit items-center gap-2 rounded-full px-3 py-2 text-[12px] font-semibold ${
          demoMode
            ? 'bg-amber-50 text-amber-800 dark:bg-amber-950/30 dark:text-amber-200'
            : 'bg-emerald-50 text-emerald-800 dark:bg-emerald-950/40 dark:text-emerald-200'
        }`}>
          <ShieldCheck size={15} />
          {demoMode ? 'Demo · encryption simulated' : 'Encrypted & sealed'}
        </div>
      </header>

      <section aria-label="Private Vault statistics" className="mb-5 grid grid-cols-1 gap-3 sm:grid-cols-2 xl:grid-cols-4">
        <PrivateMetric icon={<FileText size={18} />} label="Total Documents" value={st ? String(st.documents) : '…'} hint="Private documents" tone="blue" />
        <PrivateMetric icon={<ShieldCheck size={18} />} label="Security Status" value={st ? (st.unlocked ? 'Unlocked' : 'Locked') : '…'} hint={demoMode ? 'Simulation only' : 'Private Vault session'} tone="green" />
        <PrivateMetric icon={<Database size={18} />} label="Storage Used" value="Unavailable" hint="Private file sizes are not provided" tone="teal" />
        <PrivateMetric
          icon={<Clock3 size={18} />}
          label="Last Updated"
          value={latestPrivateDocument ? new Date(latestPrivateDocument.created_at).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' }) : status.isLoading ? '…' : st?.unlocked ? '—' : 'Unlock to view'}
          hint={latestPrivateDocument ? latestPrivateDocument.title : 'Timestamp unavailable while locked'}
          tone="amber"
        />
      </section>

      {st?.routing && !demoMode && (
        <p className="mb-5 rounded-lex border border-stone-200 bg-white px-4 py-3 text-[11px] text-stone-500 dark:border-white/10 dark:bg-[#0a1a12] dark:text-stone-400">
          Private traffic: embeddings via <span className="font-medium text-stone-700 dark:text-stone-200">{st.routing.embeddings === 'local' ? 'a local endpoint' : 'the main provider'}</span>
          {' · '}answers via <span className="font-medium text-stone-700 dark:text-stone-200">{st.routing.llm === 'local' ? 'a local endpoint' : 'the main provider'}</span>
          {st.routing.embeddings !== 'local' || st.routing.llm !== 'local'
            ? ' — questions and decrypted passages may be processed by those providers while answering.'
            : ' — sealed content stays within this deployment while you ask about it.'}
        </p>
      )}

      {status.isError ? (
        <section role="alert" className="rounded-lex-lg border border-red-200 bg-red-50 p-5 text-[13px] text-red-800 dark:border-red-900/50 dark:bg-red-950/20 dark:text-red-200">
          <p>Could not check Private Vault status: {status.error instanceof Error ? status.error.message : 'Unknown error'}.</p>
          <button type="button" onClick={() => void status.refetch()} className="mt-2 font-semibold underline">Try again</button>
        </section>
      ) : status.isLoading || !st ? (
        <Spinner label="Checking your vault…" />
      ) : !st.has_password ? (
        <section className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-6">
          <div className="flex items-center gap-2.5">
            <ShieldCheck size={18} className="text-stone-500 dark:text-stone-400" />
            <h2 className="font-display text-lg">Set your vault password</h2>
          </div>
          <p className="text-[13.5px] text-stone-500 dark:text-stone-400 mt-2 leading-relaxed">
            {demoMode
              ? 'Demo only: setting a password changes temporary sample state. No password or encryption key is stored.'
              : 'This password is separate from your login. It derives the encryption key for everything you seal here — it is never stored, and we cannot recover it for you. Lose it, and the sealed documents cannot be opened again.'}
          </p>
          <div className="flex gap-2 mt-4">
            <input
              type="password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              placeholder="At least 8 characters"
              className="flex-1 rounded-lex border border-stone-200 dark:border-white/10 bg-ivory dark:bg-[#14120f] px-3 py-2 text-sm outline-none focus:border-stone-400"
            />
            <button
              onClick={() => setPw.mutate()}
              disabled={password.length < 8 || setPw.isPending}
              className="btn-brand px-4 py-2 rounded-lex text-ivory text-sm font-medium disabled:opacity-40 transition-colors"
            >
              {setPw.isPending ? 'Setting…' : 'Set password & open vault'}
            </button>
          </div>
        </section>
      ) : !st.unlocked ? (
        <section className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-6">
          <div className="flex items-center gap-2.5">
            <Lock size={18} className="text-stone-500 dark:text-stone-400" />
            <h2 className="font-display text-lg">Vault locked</h2>
          </div>
          <p className="text-[13.5px] text-stone-500 dark:text-stone-400 mt-2">
            {demoMode
              ? `${st.documents} sample documents in this demo. Unlock controls only change temporary state; no encryption key exists.`
              : `${st.documents} sealed document${st.documents === 1 ? '' : 's'} inside. While locked, the key exists nowhere — not in memory, not on disk — and the AI cannot read them.`}
          </p>
          <div className="flex gap-2 mt-4">
            <input
              type="password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              onKeyDown={(e) => { if (e.key === 'Enter') unlock.mutate() }}
              placeholder="Vault password"
              className="flex-1 rounded-lex border border-stone-200 dark:border-white/10 bg-ivory dark:bg-[#14120f] px-3 py-2 text-sm outline-none focus:border-stone-400"
            />
            <button
              onClick={() => unlock.mutate()}
              disabled={!password || unlock.isPending}
              className="btn-brand px-4 py-2 rounded-lex text-ivory text-sm font-medium disabled:opacity-40 transition-colors"
            >
              {unlock.isPending ? 'Unlocking…' : 'Unlock'}
            </button>
          </div>
        </section>
      ) : (
        <>
          <div className="mb-4 flex flex-col gap-3 rounded-lex-lg border border-emerald-200 bg-emerald-50/60 p-4 dark:border-emerald-900/50 dark:bg-emerald-950/10 sm:flex-row sm:items-center sm:justify-between">
            <p className="inline-flex items-center gap-2 text-[12px] text-stone-600 dark:text-stone-300">
              <LockOpen size={15} className="shrink-0 text-emerald-700 dark:text-emerald-300" />
              {demoMode
                ? `Demo vault open — ${st.documents} sample documents. Search and imports are simulated; no file is decrypted or saved.`
                : <>Unlocked for this session — {st.documents} sealed documents. In Knowledge, enable <span className="font-medium text-ink dark:text-[#f4f2ee]">Private</span> to include them in answers.</>}
            </p>
            <div className="flex flex-wrap gap-2">
              <button
                onClick={() => setShowChange((v) => !v)}
                className="inline-flex items-center gap-1.5 rounded-lex border border-stone-200 bg-white px-3 py-1.5 text-[12px] font-medium text-stone-600 transition-colors hover:border-emerald-400 dark:border-white/10 dark:bg-[#0a1a12] dark:text-stone-300"
              >
                <KeyRound size={13} /> Change password
              </button>
              <button
                onClick={() => lock.mutate()}
                disabled={lock.isPending}
                className="inline-flex items-center gap-1.5 rounded-lex border border-stone-200 bg-white px-3 py-1.5 text-[12px] font-medium text-stone-600 transition-colors hover:border-emerald-400 disabled:opacity-50 dark:border-white/10 dark:bg-[#0a1a12] dark:text-stone-300"
              >
                <Lock size={13} /> {lock.isPending ? 'Locking…' : 'Lock now'}
              </button>
            </div>
          </div>

          {showChange && (
            <section className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-5 mb-6">
              <h3 className="font-display text-[15px]">Change vault password</h3>
              <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1">{demoMode ? 'Demo only: no password or encryption key is changed.' : 'Every sealed document is re-encrypted under the new key.'}</p>
              <div className="flex flex-col sm:flex-row gap-2 mt-3">
                <input type="password" value={password} onChange={(e) => setPassword(e.target.value)} placeholder="Current password" className="flex-1 rounded-lex border border-stone-200 dark:border-white/10 bg-ivory dark:bg-[#14120f] px-3 py-2 text-sm outline-none focus:border-stone-400" />
                <input type="password" value={newPassword} onChange={(e) => setNewPassword(e.target.value)} placeholder="New password (8+ characters)" className="flex-1 rounded-lex border border-stone-200 dark:border-white/10 bg-ivory dark:bg-[#14120f] px-3 py-2 text-sm outline-none focus:border-stone-400" />
                <button onClick={() => change.mutate()} disabled={!password || newPassword.length < 8 || change.isPending} className="btn-brand px-4 py-2 rounded-lex text-ivory text-sm font-medium disabled:opacity-40 transition-colors">
                  {change.isPending ? (demoMode ? 'Simulating…' : 'Re-encrypting…') : 'Change'}
                </button>
              </div>
            </section>
          )}

          <section aria-label="Secure uploads and cloud imports" className="grid gap-3 xl:grid-cols-2">
            <div className="rounded-lex-lg border border-stone-200 bg-white p-4 dark:border-white/10 dark:bg-[#0a1a12] sm:p-5">
              <h3 className="font-display text-[16px]">{demoMode ? 'Add a sample document' : 'Secure file upload'}</h3>
              <p className="mt-1 text-[11px] text-stone-500 dark:text-stone-400">
                {demoMode ? 'Uploads only modify temporary sample data.' : 'Files use the same authenticated sealing pipeline as manual Private Vault uploads.'}
              </p>
              <input
                value={title}
                onChange={(event) => setTitle(event.target.value)}
                placeholder="Document title (optional)"
                className="mt-3 min-h-9 w-full rounded-lex border border-stone-200 bg-white px-3 text-[12px] outline-none focus:border-emerald-500 dark:border-white/10 dark:bg-[#0a1a12]"
              />
              <div
                onDragOver={(event) => { event.preventDefault(); setDragging(true) }}
                onDragLeave={() => setDragging(false)}
                onDrop={(event) => void handlePrivateDrop(event)}
                onClick={() => fileRef.current?.click()}
                className={`mt-3 flex min-h-[150px] cursor-pointer flex-col items-center justify-center rounded-lex-lg border-2 border-dashed p-5 text-center transition-colors ${
                  dragging ? 'border-emerald-600 bg-emerald-50 dark:bg-emerald-950/20' : 'border-emerald-200 bg-emerald-50/30 hover:border-emerald-400 dark:border-emerald-900/60 dark:bg-emerald-950/10'
                }`}
              >
                <UploadCloud size={28} className="text-emerald-700 dark:text-emerald-300" />
                <p className="mt-2 text-[13px] font-semibold">Drag files here, or click to browse</p>
                <p className="mt-1 text-[10px] leading-relaxed text-stone-500 dark:text-stone-400">{UPLOAD_FORMATS_HINT}</p>
                <input
                  ref={fileRef} type="file" multiple accept={UPLOAD_ACCEPT} className="hidden"
                  onClick={(event) => event.stopPropagation()}
                  onChange={(event) => {
                    const files = Array.from(event.target.files ?? []).map((file) => ({ file, relPath: '' }))
                    event.target.value = ''
                    enqueueSealFiles(files)
                  }}
                />
              </div>
              <div className="mt-2 flex flex-wrap items-center gap-2">
                <button type="button" onClick={() => folderRef.current?.click()} className="inline-flex min-h-8 items-center gap-1.5 rounded-lex border border-stone-200 px-2.5 text-[11px] font-medium hover:border-emerald-400 dark:border-white/10">
                  <FolderUp size={13} /> Choose folder
                </button>
                <span className="text-[10px] text-stone-400">Up to {MAX_BATCH_FILES} files and {MAX_BATCH_FOLDERS} folders per batch</span>
                <input
                  ref={folderRef} type="file" accept={UPLOAD_ACCEPT} className="hidden"
                  {...({ webkitdirectory: '' } as Record<string, string>)}
                  onChange={(event) => {
                    const files = Array.from(event.target.files ?? []).map((file) => ({ file, relPath: file.webkitRelativePath || '' }))
                    event.target.value = ''
                    enqueueSealFiles(files)
                  }}
                />
              </div>
              <label className="mt-4 block text-[11px] font-medium text-stone-500 dark:text-stone-400">
                Or paste confidential text
                <textarea
                  value={text}
                  onChange={(event) => setText(event.target.value)}
                  rows={3}
                  placeholder="Paste text to seal…"
                  className="mt-1.5 w-full resize-y rounded-lex border border-stone-200 bg-white px-3 py-2 text-[12px] outline-none focus:border-emerald-500 dark:border-white/10 dark:bg-[#0a1a12]"
                />
              </label>
              <div className="mt-2 flex justify-end">
                <button
                  onClick={enqueueSealText}
                  disabled={!text.trim()}
                  className="rounded-lex bg-emerald-800 px-3.5 py-2 text-[11px] font-semibold text-white hover:bg-emerald-700 disabled:opacity-40 dark:bg-emerald-700"
                >
                  {demoMode ? 'Add sample text' : 'Seal pasted text'}
                </button>
              </div>
              {sealItems.length > 0 && (
                <UploadProgressList
                  className="mt-3"
                  items={sealItems}
                  headerLabel={sealBatchLabel ?? undefined}
                  onClear={() => { setSealItems([]); setSealBatchLabel(null) }}
                  onRetry={(key) => {
                    patchSealItem(key, { status: 'queued', error: undefined, progress: null })
                    void processSealQueue()
                  }}
                  onDismiss={(key) => setSealItems(sealItemsRef.current.filter((item) => item.key !== key))}
                />
              )}
            </div>
            <div>
              <CloudFileBrowser
                destination="Confidential Vault"
                importLabel="Downloading and sealing securely on the server…"
                onOpenConnectors={() => go?.('connectors')}
                onImport={async (provider, file) => {
                  const meta = await privateVaultApi.importConnectorFile(provider, file)
                  refresh()
                  return demoMode
                    ? `Demo private import simulated for “${file.name}”; no cloud file was accessed, encrypted, or saved.`
                    : `Sealed “${meta.title}” into your Confidential Vault (${meta.chunks} chunks).`
                }}
              />
            </div>
          </section>

          <section className="mt-4 grid gap-3 lg:grid-cols-2">
            <div className="rounded-lex-lg border border-stone-200 bg-white p-4 dark:border-white/10 dark:bg-[#0a1a12]">
              <h3 className="text-[13px] font-semibold">Add a note (optional)</h3>
              <textarea
                disabled
                rows={3}
                maxLength={500}
                placeholder="Notes aren't available for Private Vault documents yet."
                className="mt-2 w-full resize-none rounded-lex border border-stone-200 bg-stone-50 px-3 py-2 text-[12px] text-stone-400 dark:border-white/10 dark:bg-white/5"
              />
              <p className="mt-1 text-[10px] text-stone-400">The Private Vault API has no note field, so notes cannot currently be saved.</p>
            </div>
            <div className="rounded-lex-lg border border-emerald-200 bg-emerald-50/50 p-4 dark:border-emerald-900/50 dark:bg-emerald-950/10">
              <div className="flex items-center gap-2">
                <ShieldCheck size={16} className="text-emerald-700 dark:text-emerald-300" />
                <h3 className="text-[13px] font-semibold">Security Information</h3>
              </div>
              <p className="mt-2 text-[11px] leading-relaxed text-stone-600 dark:text-stone-300">
                {demoMode
                  ? 'This demo stores sample records in temporary browser memory only. No encryption or secure storage is performed.'
                  : 'Private Vault documents are isolated from normal Vault documents and are sealed through the existing password-controlled Private Vault pipeline. Cloud imports use a dedicated server endpoint and never the normal Vault connector-import route.'}
              </p>
            </div>
          </section>

          <section className="mt-6">
            <div className="flex flex-wrap items-end justify-between gap-3">
              <div>
                <h2 className="font-display text-xl tracking-tight">Private Documents</h2>
                <p className="mt-1 text-[11px] text-stone-500 dark:text-stone-400">{privateDocuments.length} of {docs.data?.length ?? 0} documents</p>
              </div>
              <div className="flex min-w-[260px] flex-1 items-center gap-2 sm:max-w-xl">
                <label className="relative min-w-0 flex-1">
                  <Search size={14} className="absolute left-3 top-1/2 -translate-y-1/2 text-stone-400" />
                  <input
                    value={privateQuery}
                    onChange={(event) => setPrivateQuery(event.target.value)}
                    placeholder="Search private documents…"
                    aria-label="Search private documents"
                    className="h-9 w-full rounded-lex border border-stone-200 bg-white pl-9 pr-3 text-[12px] outline-none focus:border-emerald-500 dark:border-white/10 dark:bg-[#0a1a12]"
                  />
                </label>
                <div className="flex items-center gap-1 rounded-lex border border-stone-200 p-1 dark:border-white/10">
                  <button type="button" onClick={() => setPrivateViewMode('list')} aria-pressed={privateViewMode === 'list'} aria-label="Private document list view" className={`rounded px-2 py-1 ${privateViewMode === 'list' ? 'bg-emerald-800 text-white dark:bg-emerald-700' : 'text-stone-500'}`}><List size={15} /></button>
                  <button type="button" onClick={() => setPrivateViewMode('grid')} aria-pressed={privateViewMode === 'grid'} aria-label="Private document grid view" className={`rounded px-2 py-1 ${privateViewMode === 'grid' ? 'bg-emerald-800 text-white dark:bg-emerald-700' : 'text-stone-500'}`}><Grid2X2 size={15} /></button>
                </div>
              </div>
            </div>

            {docs.isLoading ? (
              <Spinner label="Opening your vault…" />
            ) : docs.isError ? (
              <div role="alert" className="mt-3 rounded-lex-lg border border-red-200 bg-red-50 p-4 text-[12px] text-red-800 dark:border-red-900/50 dark:bg-red-950/20 dark:text-red-200">
                <p>Could not load Private Vault documents: {docs.error instanceof Error ? docs.error.message : 'Unknown error'}.</p>
                <button type="button" onClick={() => void docs.refetch()} className="mt-2 font-semibold underline">Try again</button>
              </div>
            ) : (docs.data ?? []).length === 0 ? (
              <EmptyState title={demoMode ? 'No sample documents yet' : 'Nothing sealed yet'} hint={demoMode ? 'Temporary demo records appear here.' : 'Documents you seal appear here — and nowhere else in the product.'} />
            ) : privateDocuments.length === 0 ? (
              <EmptyState title="No private documents match" hint="Try another search." />
            ) : privateViewMode === 'list' ? (
              <div className="mt-3 overflow-hidden rounded-lex-lg border border-stone-200 bg-white dark:border-white/10 dark:bg-[#0a1a12]">
                {privateDocuments.map((document) => (
                  <div key={document.id} className="flex items-center gap-3 border-b border-stone-100 px-4 py-3 last:border-0 dark:border-white/5">
                    <span className="flex h-9 w-9 shrink-0 items-center justify-center rounded-full bg-emerald-50 text-emerald-700 dark:bg-emerald-950/40 dark:text-emerald-300"><Lock size={15} /></span>
                    <div className="min-w-0 flex-1">
                      <p className="truncate text-[12px] font-semibold">{document.title}</p>
                      <p className="mt-0.5 inline-flex flex-wrap items-center gap-1.5 text-[10px] text-stone-500 dark:text-stone-400">
                        <Fingerprint size={11} /> {demoMode ? `Demo ID ${document.sha256.slice(0, 12)}` : `${document.sha256.slice(0, 16)}…`}
                        · {document.chunks} chunks · {demoMode ? 'sample only' : 'sealed'}
                        · {new Date(document.created_at).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' })}
                      </p>
                    </div>
                    <span className="hidden rounded-full bg-emerald-50 px-2 py-1 text-[10px] font-medium text-emerald-700 dark:bg-emerald-950/30 dark:text-emerald-300 sm:inline-flex">Private</span>
                    <button
                      onClick={() => setPendingDestroy({ id: document.id, title: document.title })}
                      className="rounded-lex p-1.5 text-stone-400 transition-colors hover:bg-red-50 hover:text-red-700 dark:hover:bg-red-950/30 dark:hover:text-red-300"
                      title="Destroy document"
                      aria-label={`Destroy ${document.title}`}
                    >
                      <Trash2 size={15} />
                    </button>
                  </div>
                ))}
              </div>
            ) : (
              <div className="mt-3 grid gap-3 sm:grid-cols-2 xl:grid-cols-3">
                {privateDocuments.map((document) => (
                  <article key={document.id} className="rounded-lex-lg border border-stone-200 bg-white p-4 dark:border-white/10 dark:bg-[#0a1a12]">
                    <div className="flex items-start gap-2">
                      <span className="flex h-9 w-9 shrink-0 items-center justify-center rounded-full bg-emerald-50 text-emerald-700 dark:bg-emerald-950/40 dark:text-emerald-300"><Lock size={15} /></span>
                      <p className="min-w-0 flex-1 break-words text-[12px] font-semibold">{document.title}</p>
                    </div>
                    <p className="mt-3 text-[10px] text-stone-500">{document.chunks} chunks · {demoMode ? 'sample only' : 'sealed'} · {new Date(document.created_at).toLocaleDateString()}</p>
                    <div className="mt-2 flex items-center justify-between">
                      <span className="inline-flex items-center gap-1 text-[10px] text-emerald-700 dark:text-emerald-300"><Fingerprint size={11} /> {document.sha256.slice(0, 12)}…</span>
                      <button
                        onClick={() => setPendingDestroy({ id: document.id, title: document.title })}
                        className="rounded-lex p-1.5 text-stone-400 hover:bg-red-50 hover:text-red-700 dark:hover:bg-red-950/30 dark:hover:text-red-300"
                        title="Destroy document"
                        aria-label={`Destroy ${document.title}`}
                      ><Trash2 size={14} /></button>
                    </div>
                  </article>
                ))}
              </div>
            )}
          </section>
        </>
      )}
      {st && !st.unlocked && (
        <section className="mt-4 rounded-lex-lg border border-emerald-200 bg-emerald-50/50 p-4 dark:border-emerald-900/50 dark:bg-emerald-950/10">
          <div className="flex items-center gap-2">
            <ShieldCheck size={16} className="text-emerald-700 dark:text-emerald-300" />
            <h2 className="text-[13px] font-semibold">Security Information</h2>
          </div>
          <p className="mt-2 text-[11px] leading-relaxed text-stone-600 dark:text-stone-300">
            {demoMode
              ? 'This demo contains temporary sample records only. No encryption or secure storage is performed.'
              : 'Private Vault data is isolated from normal Vault documents. Uploads and remote imports require an unlocked vault and pass through the same sealed-document pipeline.'}
          </p>
        </section>
      )}
      {pendingDestroy && (
        <ConfirmDialog
          title={demoMode ? 'Remove this sample item from the demo?' : 'Destroy this sealed document permanently?'}
          body={demoMode
            ? `"${pendingDestroy.title}" will be removed from temporary browser memory only. Nothing will be encrypted or permanently deleted.`
            : `"${pendingDestroy.title}" will be destroyed for good — its ciphertext is erased and there is no recovery, by design. This cannot be undone.`}
          confirmLabel={demoMode ? 'Remove sample' : 'Destroy permanently'}
          busy={remove.isPending}
          onConfirm={() => remove.mutate(pendingDestroy.id)}
          onCancel={() => setPendingDestroy(null)}
        />
      )}
    </div>
  )
}

function PrivateMetric({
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
