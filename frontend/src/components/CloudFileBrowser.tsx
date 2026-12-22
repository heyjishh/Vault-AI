import { useEffect, useMemo, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertCircle, Check, ChevronDown, ChevronRight, Cloud, Download, ExternalLink, FileText, Loader2, RefreshCw, Search } from 'lucide-react'
import { connectorsApi, type RemoteFile } from '../api/client'
import { demoMode } from '../api/demo'
import { useSession } from '../stores/session'
import { Spinner } from './ui'
import CloudProviderLogo from './CloudProviderLogo'

const PROVIDER_ORDER = ['google', 'microsoft', 'dropbox']

export default function CloudFileBrowser({
  destination,
  importLabel,
  disabledReason,
  onImport,
  onOpenConnectors,
  variant = 'panel',
}: {
  destination: string
  importLabel: string
  disabledReason?: string
  onImport: (provider: string, file: RemoteFile) => Promise<string>
  onOpenConnectors: () => void
  variant?: 'panel' | 'dropdown'
}) {
  const queryClient = useQueryClient()
  const toast = useSession((s) => s.toast)
  const [expanded, setExpanded] = useState<string | null>(null)
  const [query, setQuery] = useState('')
  const [search, setSearch] = useState('')
  const [importing, setImporting] = useState<{ provider: string; fileId: string } | null>(null)
  const [bulkImporting, setBulkImporting] = useState(false)
  const [selectedIds, setSelectedIds] = useState<string[]>([])
  const [importError, setImportError] = useState<string | null>(null)
  const [menuOpen, setMenuOpen] = useState(false)
  const rootRef = useRef<HTMLDivElement>(null)
  const providers = useQuery({ queryKey: ['connectors'], queryFn: connectorsApi.list })
  const activeProvider = providers.data?.find((provider) => provider.id === expanded && provider.connected)
  const files = useQuery({
    queryKey: ['connector-files', expanded, search],
    queryFn: () => connectorsApi.files(expanded!, search),
    enabled: !!activeProvider,
  })
  const filesData = files.data ?? []
  const selectedFiles = useMemo(
    () => filesData.filter((file) => selectedIds.includes(file.id)),
    [filesData, selectedIds],
  )
  const allSelected = filesData.length > 0 && filesData.every((file) => selectedIds.includes(file.id))

  useEffect(() => {
    if (!menuOpen) return
    const onPointerDown = (event: MouseEvent) => {
      if (event.target instanceof Node && !rootRef.current?.contains(event.target)) setMenuOpen(false)
    }
    document.addEventListener('mousedown', onPointerDown)
    return () => document.removeEventListener('mousedown', onPointerDown)
  }, [menuOpen])

  async function importFile(provider: string, file: RemoteFile, quiet = false): Promise<boolean> {
    if (importing || (bulkImporting && !quiet)) return false
    if (disabledReason) {
      if (!quiet) toast('error', disabledReason)
      return false
    }
    setImporting({ provider, fileId: file.id })
    setImportError(null)
    try {
      const message = await onImport(provider, file)
      setImportError(null)
      setSelectedIds((ids) => ids.filter((id) => id !== file.id))
      if (variant === 'dropdown') setMenuOpen(false)
      if (!quiet) toast('success', message)
      return true
    } catch (error) {
      const message = error instanceof Error ? error.message : 'Cloud import failed.'
      setImportError(message)
      if (!quiet) toast('error', message)
      await queryClient.invalidateQueries({ queryKey: ['connectors'] })
      await queryClient.invalidateQueries({ queryKey: ['connector-files', provider] })
      if (quiet) throw error
      return false
    } finally {
      setImporting(null)
    }
  }

  async function importSelected() {
    if (bulkImporting || importing || selectedFiles.length === 0 || !expanded) return
    if (disabledReason) {
      toast('error', disabledReason)
      return
    }

    setBulkImporting(true)
    setImportError(null)
    let imported = 0
    const failures: string[] = []
    try {
      for (const file of selectedFiles) {
        try {
          if (await importFile(expanded, file, true)) imported += 1
        } catch (error) {
          failures.push(`${file.name}: ${error instanceof Error ? error.message : 'Import failed.'}`)
        }
      }

      if (imported > 0) {
        const demoMessage = destination === 'Confidential Vault'
          ? `Demo imports simulated for ${imported} file${imported === 1 ? '' : 's'}; no cloud file was accessed, encrypted, or saved.`
          : `Demo imports simulated for ${imported} file${imported === 1 ? '' : 's'}; no external file was accessed or saved.`
        toast('success', demoMode ? demoMessage : `Imported ${imported} file${imported === 1 ? '' : 's'} into ${destination}.`)
      }
      if (failures.length > 0) {
        const message = `${imported} of ${selectedFiles.length} files imported. ${failures[0]}`
        setImportError(message)
        toast('error', message)
      }
      if (variant === 'dropdown' && imported > 0 && failures.length === 0) setMenuOpen(false)
    } finally {
      setBulkImporting(false)
    }
  }

  return (
    <div ref={rootRef} className={variant === 'dropdown' ? 'relative inline-block' : 'w-full'}>
      {variant === 'dropdown' && (
        <button
          type="button"
          onClick={() => setMenuOpen((open) => !open)}
          aria-expanded={menuOpen}
          className="inline-flex items-center gap-2 rounded-lex border border-emerald-200 dark:border-emerald-900/60 bg-white dark:bg-[#0a1a12] px-3.5 py-2 text-[13px] font-medium text-emerald-900 dark:text-emerald-200 hover:border-emerald-500 transition-colors"
        >
          <Cloud size={15} className="text-emerald-700 dark:text-emerald-300" />
          Import from Cloud
          <ChevronDown size={14} className={`transition-transform ${menuOpen ? 'rotate-180' : ''}`} />
        </button>
      )}
      {(variant === 'panel' || menuOpen) && (
      <section className={variant === 'dropdown'
        ? 'absolute left-0 top-full z-50 mt-2 max-h-[75vh] w-[min(90vw,640px)] overflow-y-auto rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-3 shadow-lex-md'
        : 'rounded-lex-lg border border-emerald-200/80 dark:border-emerald-900/50 bg-emerald-50/50 dark:bg-emerald-950/10 p-4 sm:p-5'}>
      <div className="flex flex-wrap items-center gap-2">
        {variant === 'panel' && <Cloud size={17} className="text-emerald-800 dark:text-emerald-300" />}
        <div>
          <h3 className="font-display text-[16px]">{variant === 'dropdown' ? 'Choose a cloud provider' : 'Import from Cloud'}</h3>
          <p className="text-[12px] text-stone-500 dark:text-stone-400">Browse connected services and import into {destination}.</p>
        </div>
        <button
          type="button"
          onClick={() => {
            if (variant === 'dropdown') setMenuOpen(false)
            onOpenConnectors()
          }}
          className="ml-auto inline-flex items-center gap-1.5 rounded-lex border border-emerald-200 dark:border-emerald-900/60 bg-white/80 dark:bg-[#0a1a12] px-3 py-1.5 text-[12px] font-medium text-emerald-900 dark:text-emerald-200 hover:border-emerald-400"
        >
          Manage connections <ExternalLink size={12} />
        </button>
      </div>
      {disabledReason && (
        <p className="mt-2 text-[12px] text-amber-700 dark:text-amber-300">{disabledReason}</p>
      )}
      {providers.isLoading ? (
        <div className="mt-3"><Spinner label="Checking cloud connections…" /></div>
      ) : providers.isError ? (
        <div role="alert" className="mt-3 flex items-start gap-2 text-[12px] text-[#a02c2c]">
          <AlertCircle size={14} className="mt-0.5 shrink-0" />
          <span>Could not load cloud connections: {providers.error instanceof Error ? providers.error.message : 'Unknown error'}.</span>
          <button onClick={() => void providers.refetch()} className="ml-auto underline">Retry</button>
        </div>
      ) : (
        <div className={variant === 'dropdown' ? 'mt-3 grid gap-1.5' : 'mt-4 grid gap-2 md:grid-cols-3'}>
          {PROVIDER_ORDER.map((id) => {
            const provider = providers.data?.find((item) => item.id === id)
            if (!provider) return null
            const isExpanded = expanded === id
            return (
              <div key={id} className={`min-w-0 ${variant === 'panel' && isExpanded ? 'md:col-span-3' : ''}`}>
                <div className={`rounded-lex-lg border bg-white dark:bg-[#0a1a12] ${variant === 'dropdown' ? 'px-2.5 py-2' : 'p-3'} ${
                  isExpanded ? 'border-emerald-500/60 shadow-sm' : 'border-stone-200 dark:border-white/10'
                }`}>
                <div className="flex items-center gap-2">
                  {provider.connected ? (
                    <button
                      type="button"
                      onClick={() => {
                        setExpanded(isExpanded ? null : id)
                        setQuery('')
                        setSearch('')
                        setSelectedIds([])
                        setImportError(null)
                      }}
                      aria-expanded={isExpanded}
                      className="flex min-w-0 flex-1 items-center gap-2 text-left"
                    >
                      <CloudProviderLogo providerId={id} />
                      <span className="min-w-0 flex-1">
                        <span className="block truncate text-[13px] font-semibold">{provider.name}</span>
                        <span className="block truncate text-[10px] text-stone-400 dark:text-stone-500">
                          {provider.account_email ?? 'Connected'}
                        </span>
                      </span>
                      <span className="rounded-full bg-[#e6f4ea] px-2 py-0.5 text-[10px] text-[#2f6b2f] dark:bg-[#12351c] dark:text-[#9fd3a8]">
                        Connected
                      </span>
                      {isExpanded ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                    </button>
                  ) : (
                    <>
                      <CloudProviderLogo providerId={id} />
                      <span className="min-w-0 flex-1 truncate text-[13px] font-medium">{provider.name}</span>
                      <span className="rounded-full bg-stone-100 px-2 py-0.5 text-[10px] text-stone-500 dark:bg-white/10 dark:text-stone-400">
                        {provider.note ? 'Unavailable' : provider.configured ? 'Not connected' : 'Setup required'}
                      </span>
                    </>
                  )}
                  {!provider.connected && (
                    <button
                      type="button"
                      onClick={() => {
                        if (variant === 'dropdown') setMenuOpen(false)
                        onOpenConnectors()
                      }}
                      className="inline-flex shrink-0 items-center gap-1 text-[11px] font-medium text-stone-600 hover:text-ink dark:text-stone-300 dark:hover:text-white"
                    >
                      Connect <ExternalLink size={11} />
                    </button>
                  )}
                </div>
                {provider.connected && isExpanded && (
                  <div className="mt-3 border-t border-stone-100 dark:border-white/10 pt-3">
                    <div className="mb-3 flex items-center gap-2">
                      <CloudProviderLogo providerId={id} className="h-6 w-6" />
                      <span className="text-[12px] font-semibold">{provider.name} files</span>
                    </div>
                    <form
                      className="flex flex-wrap items-center gap-2"
                      onSubmit={(event) => {
                        event.preventDefault()
                        setSearch(query.trim())
                      }}
                    >
                      <div className="relative min-w-[180px] flex-1">
                        <Search size={13} className="absolute left-2.5 top-1/2 -translate-y-1/2 text-stone-400" />
                        <input
                          value={query}
                          onChange={(event) => setQuery(event.target.value)}
                          placeholder={`Search ${provider.name} files…`}
                          aria-label={`Search ${provider.name} files`}
                          className="w-full rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] py-1.5 pl-7 pr-2 text-[12px] outline-none focus:border-ink"
                        />
                      </div>
                      <button type="submit" className="rounded-lex border border-stone-200 dark:border-white/10 px-2.5 py-1.5 text-[11px] font-medium hover:border-stone-300">
                        Search
                      </button>
                      <button
                        type="button"
                        disabled={files.isFetching || !!importing || bulkImporting}
                        onClick={() => void files.refetch()}
                        title="Refresh files"
                        aria-label={`Refresh ${provider.name} files`}
                        className="rounded-lex p-1.5 text-stone-400 hover:text-ink disabled:opacity-40"
                      >
                        <RefreshCw size={13} className={files.isFetching ? 'animate-spin' : ''} />
                      </button>
                    </form>

                    <div className="mt-3 flex flex-wrap items-center gap-2">
                      <button
                        type="button"
                        disabled={filesData.length === 0 || !!importing || bulkImporting}
                        onClick={() => setSelectedIds(allSelected ? [] : filesData.map((file) => file.id))}
                        className="inline-flex items-center gap-1.5 rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-1.5 text-[11px] font-medium disabled:opacity-40"
                      >
                        <span className={`flex h-3.5 w-3.5 items-center justify-center rounded-sm border ${
                          allSelected ? 'border-emerald-700 bg-emerald-700 text-white' : 'border-stone-300 dark:border-white/20'
                        }`}>{allSelected && <Check size={10} />}</span>
                        {allSelected ? 'Clear selection' : 'Select all'}
                      </button>
                      <button
                        type="button"
                        onClick={() => void importSelected()}
                        disabled={selectedFiles.length === 0 || !!importing || bulkImporting || !!disabledReason}
                        className="ml-auto inline-flex items-center gap-1.5 rounded-lex bg-emerald-800 px-3 py-1.5 text-[11px] font-semibold text-white hover:bg-emerald-700 disabled:opacity-40 dark:bg-emerald-700 dark:hover:bg-emerald-600"
                      >
                        {bulkImporting ? <Loader2 size={12} className="animate-spin" /> : <Download size={12} />}
                        {bulkImporting ? 'Importing selected…' : `Import Selected (${selectedFiles.length})`}
                      </button>
                    </div>

                    <div className="mt-2 max-h-56 overflow-y-auto divide-y divide-stone-100 dark:divide-white/5">
                      {files.isLoading && <p className="py-3 text-[12px] text-stone-400">Loading cloud files…</p>}
                      {files.isError && (
                        <div role="alert" className="flex items-start gap-2 py-3 text-[12px] text-[#a02c2c]">
                          <AlertCircle size={14} className="mt-0.5 shrink-0" />
                          <span className="min-w-0 flex-1">
                            Could not list files: {files.error instanceof Error ? files.error.message : 'Unknown error'}.
                            <span className="block text-stone-500 dark:text-stone-400">Your connection may have expired. Reconnect from Connectors and try again.</span>
                          </span>
                          <div className="flex shrink-0 flex-col items-end gap-1">
                            <button onClick={() => void files.refetch()} className="underline">Retry</button>
                            <button onClick={onOpenConnectors} className="underline">Connectors</button>
                          </div>
                        </div>
                      )}
                      {files.data?.length === 0 && (
                        <p className="py-3 text-[12px] text-stone-400">
                          {search ? 'No files match your search.' : 'No files available in this cloud account.'}
                        </p>
                      )}
                      {(files.data ?? []).map((file) => {
                        const thisImport = importing?.provider === id && importing.fileId === file.id
                        return (
                          <div key={file.id} className="flex items-center gap-2.5 py-2">
                            <input
                              type="checkbox"
                              checked={selectedIds.includes(file.id)}
                              disabled={!!importing || bulkImporting}
                              onChange={(event) => setSelectedIds((ids) => event.target.checked
                                ? [...ids, file.id]
                                : ids.filter((selectedId) => selectedId !== file.id))}
                              aria-label={`Select ${file.name}`}
                              className="h-4 w-4 shrink-0 accent-emerald-700"
                            />
                            <FileText size={14} className="shrink-0 text-stone-400" />
                            <div className="min-w-0 flex-1">
                              <p className="truncate text-[12px] font-medium" title={file.name}>{file.name}</p>
                              <p className="text-[10px] text-stone-400 dark:text-stone-500">
                                {file.size != null ? `${(file.size / 1024).toFixed(0)} KB` : 'Size unavailable'}
                                {file.modified ? ` · ${new Date(file.modified).toLocaleDateString('en-IN', { day: 'numeric', month: 'short', year: 'numeric' })}` : ''}
                              </p>
                            </div>
                            <button
                              type="button"
                              onClick={() => void importFile(id, file)}
                              disabled={!!importing || bulkImporting || !!disabledReason}
                              className="inline-flex shrink-0 items-center gap-1 rounded-lex border border-stone-200 dark:border-white/10 px-2 py-1.5 text-[11px] font-medium hover:border-stone-300 disabled:opacity-40"
                            >
                              {thisImport ? <Loader2 size={12} className="animate-spin" /> : <Download size={12} />}
                              {thisImport ? 'Importing…' : 'Import'}
                            </button>
                          </div>
                        )
                      })}
                    </div>
                    {bulkImporting && (
                      <p role="status" aria-live="polite" className="mt-1 text-[11px] text-stone-500 dark:text-stone-400">
                        Importing selected files one at a time…
                      </p>
                    )}
                    {importing?.provider === id && (
                      <p role="status" aria-live="polite" className="mt-1 text-[11px] text-stone-500 dark:text-stone-400">
                        {importLabel}
                      </p>
                    )}
                    {importError && <p role="alert" className="mt-1 text-[11px] text-[#a02c2c]">{importError}</p>}
                  </div>
                )}
                </div>
              </div>
            )
          })}
        </div>
      )}
      </section>
      )}
    </div>
  )
}
