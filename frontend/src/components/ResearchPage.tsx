import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { useMutation, useQuery } from '@tanstack/react-query'
import { ArrowRight, BookOpen, Check, ChevronDown, FileText, FlaskConical, Globe, Lightbulb, AlertTriangle, Lock, Paperclip, Play, Search, ShieldCheck, X } from 'lucide-react'
import ReactMarkdown from 'react-markdown'
import remarkGfm from 'remark-gfm'
import { createApi, privateVaultApi, publicSettingsApi, ragApi, vaultApi, type DraftResponse, type InteractResponse, type InteractSource } from '../api/client'
import type { DocumentInfo, PrivateDocMeta, QueryAnswer, QueryMode } from '../api/types'
import { useSession } from '../stores/session'
import { useMatter } from '../stores/matter'
import { RefineControls, useRefine } from './RefineControls'
import CourtResearchWorkspace from './CourtResearchWorkspace'
import { ComposerLibraryButtons, promptInsert } from './PromptPicker'
import type { ResearchReport } from '../api/types'
import { CitationCard, Spinner, StatusBadge } from './ui'
import { CitedText, SourceModal, citeMarkdownComponents, linkifyCitations } from './SourceModal'
import { ResponseDownload, exportCitations } from './ResponseDownload'
import type { Citation } from '../api/types'
type SourceSelection = { vault: string[]; private: string[] }

const EMPTY_SOURCE_SELECTION: SourceSelection = { vault: [], private: [] }
const MAX_ATTACHED_SOURCES = 20
const KNOWLEDGE_MODES: QueryMode[] = ['naive', 'local', 'global', 'hybrid', 'mix', 'bypass']
const researchExamples = [
  'What are the latest amendments in Companies Act 2013?',
  'Key judgments on data privacy in India',
  'Draft a legal notice for breach of contract',
]
const researchFeatures = [
  { title: 'Research a question', description: 'Get authoritative answers', Icon: Search },
  { title: 'Analyse legal documents', description: 'Extract key insights', Icon: FileText },
  { title: 'Explore legal issues', description: 'Understand complex matters', Icon: ShieldCheck },
]

type IntegratedResult =
  | { id: number; kind: 'intelligence'; instruction: string; response: InteractResponse }
  | { id: number; kind: 'draft'; instruction: string; response: DraftResponse }
  | { id: number; kind: 'knowledge'; instruction: string; response: QueryAnswer }

let integratedResultId = 0

function intelligenceAction(instruction: string): string {
  const text = instruction.toLowerCase()
  if (/\b(chronology|timeline|sequence of events)\b/.test(text)) return 'chronology'
  if (/\b(key clauses?|extract clauses?|clause analysis)\b/.test(text)) return 'clauses'
  if (/\b(risk review|risks?|red flags| onerous)\b/.test(text)) return 'risks'
  if (/\b(summary|summari[sz]e|summarise)\b/.test(text)) return 'summary'
  return 'chat'
}

function draftKind(instruction: string): string {
  const text = instruction.toLowerCase()
  if (/\b(irac|legal memo|memorandum)\b/.test(text)) return 'memo'
  if (/\b(agreement|contract)\b/.test(text)) return 'agreement'
  if (/\b(petition|pleading)\b/.test(text)) return 'petition'
  if (/\b(advocate'?s letter|client letter|legal letter)\b/.test(text)) return 'letter'
  return 'legal_notice'
}

export default function ResearchPage({ go, matterId: matterIdProp }: { go?: (view: string) => void; matterId?: string } = {}) {
  const toast = useSession((st) => st.toast)
  const currentMatterId = useMatter((st) => st.currentMatterId)
  const matterId = matterIdProp ?? currentMatterId
  const [mode, setMode] = useState<'ask' | 'cases'>('ask')
  const [q, setQ] = useState('')
  const textareaRef = useRef<HTMLTextAreaElement>(null)
  const [web, setWeb] = useState(false)
  const [sourceCount, setSourceCount] = useState(5)
  const [sourceCountOpen, setSourceCountOpen] = useState(false)
  const [report, setReport] = useState<ResearchReport | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [knowledgeMode, setKnowledgeMode] = useState<QueryMode>('mix')
  const [integratedResult, setIntegratedResult] = useState<IntegratedResult | null>(null)
  const [sourcePickerOpen, setSourcePickerOpen] = useState(false)
  const [attachedSources, setAttachedSources] = useState<SourceSelection>(EMPTY_SOURCE_SELECTION)
  const [modalCitation, setModalCitation] = useState<Citation | null>(null)
  const vaultDocs = useQuery({
    queryKey: ['vault-docs', matterId ?? 'none'],
    queryFn: () => vaultApi.listInMatter(matterId!),
    enabled: sourcePickerOpen && !!matterId,
  })
  const privateStatus = useQuery({
    queryKey: ['private-vault-status'],
    queryFn: privateVaultApi.status,
  })
  const privateDocs = useQuery({
    queryKey: ['private-vault-docs'],
    queryFn: privateVaultApi.list,
    enabled: sourcePickerOpen && privateStatus.data?.unlocked === true,
  })
  const knowledgeSettings = useQuery({ queryKey: ['public-settings'], queryFn: publicSettingsApi.get })

  useEffect(() => {
    setAttachedSources((current) => current.vault.length
      ? { ...current, vault: [] }
      : current)
  }, [matterId])

  const attachedSource: InteractSource = attachedSources.vault.length && attachedSources.private.length
    ? 'both'
    : attachedSources.private.length
      ? 'private'
      : 'vault'
  useEffect(() => {
    const defaultMode = knowledgeSettings.data?.default_mode
    if (KNOWLEDGE_MODES.includes(defaultMode as QueryMode)) setKnowledgeMode(defaultMode as QueryMode)
  }, [knowledgeSettings.data?.default_mode])

  // History restore: reopen the exact report, no re-run.
  const restore = useSession((st) => st.restore)
  const consumeRestore = useSession((st) => st.consumeRestore)
  useEffect(() => {
    if (!restore || restore.kind !== 'research') return
    const p = consumeRestore('research')
    if (!p) return
    setReport(p.report as ResearchReport)
    setQ(String(p.question ?? ''))
    setError(null)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [restore])

  // Prompt refinement (Piece 13) for the research question.
  const refineCtl = useRefine({ value: q, setValue: setQ, surface: 'research' })
  const attachedCount = attachedSources.vault.length + attachedSources.private.length

  useLayoutEffect(() => {
    const textarea = textareaRef.current
    if (!textarea) return
    textarea.style.height = 'auto'
    textarea.style.height = `${textarea.scrollHeight}px`
    textarea.style.overflowY = 'hidden'
  }, [q])

  const clearPreviousResponse = () => {
    setReport(null)
    setIntegratedResult(null)
    setError(null)
  }

  const run = useMutation({
    mutationFn: (input: string) => ragApi.research(input, web, refineCtl.consumeTerms()),
    onSuccess: (r) => { setReport(r); setError(null) },
    onError: (e) => setError((e as Error).message),
    onMutate: clearPreviousResponse,
  })
  const intelligenceRun = useMutation({
    mutationFn: async (input: string) => {
      if (!input.trim()) throw new Error('Enter an instruction before running Intelligence.')
      if (attachedSources.vault.length + attachedSources.private.length === 0) {
        throw new Error('Attach at least one document before running Intelligence.')
      }
      if (attachedSources.private.length > 0 && !privateStatus.data?.unlocked) {
        throw new Error('Unlock Private Vault before using its attached documents.')
      }
      const action = intelligenceAction(input)
      return createApi.interact(
        attachedSources.vault,
        action,
        input,
        refineCtl.consumeTerms(),
        attachedSource,
      )
    },
    onSuccess: (response, instruction) => {
      setIntegratedResult({ id: ++integratedResultId, kind: 'intelligence', instruction, response })
    },
    onMutate: clearPreviousResponse,
  })
  const draftRun = useMutation({
    mutationFn: (input: string) => {
      if (!input.trim()) throw new Error('Enter drafting instructions before generating a draft.')
      if (attachedSources.private.length > 0 && !privateStatus.data?.unlocked) {
        throw new Error('Unlock Private Vault before using its attached documents.')
      }
      return createApi.draft(
        draftKind(input),
        input,
        true,
        matterId ?? undefined,
        refineCtl.consumeTerms(),
        attachedSources.private.length ? true : undefined,
      )
    },
    onSuccess: (response, instruction) => {
      setIntegratedResult({ id: ++integratedResultId, kind: 'draft', instruction, response })
    },
    onMutate: clearPreviousResponse,
  })
  const knowledgeRun = useMutation({
    mutationFn: (input: string) => {
      if (!input.trim()) throw new Error('Enter a legal question before running Knowledge.')
      if (attachedSources.private.length > 0 && !privateStatus.data?.unlocked) {
        throw new Error('Unlock Private Vault before using its attached documents.')
      }
      return ragApi.query(
        input,
        knowledgeMode,
        sourceCount,
        web,
        3,
        matterId ?? undefined,
        attachedSources.private.length ? true : undefined,
        undefined,
        refineCtl.consumeTerms(),
      )
    },
    onSuccess: (response, instruction) => {
      setIntegratedResult({ id: ++integratedResultId, kind: 'knowledge', instruction, response })
    },
    onMutate: clearPreviousResponse,
  })

  const composerPill = 'flex min-h-8 items-center gap-1 rounded-xl border border-slate-200 bg-white px-2 py-1 text-[11px] font-medium text-slate-700 transition-colors hover:border-emerald-300 hover:bg-emerald-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-emerald-300 dark:border-white/10 dark:bg-[#0a1a12] dark:text-stone-300 dark:hover:bg-white/5'

  return (
    <div className="min-h-full bg-[#f3fbf6] px-4 pb-10 pt-6 dark:bg-[#09130e] sm:px-5 md:pl-6 md:pr-4 md:pt-8">
      <header className="flex flex-wrap items-start justify-between gap-x-4 gap-y-3">
        <div className="min-w-0 flex-1">
          <h1 className="flex items-center gap-2.5 font-display text-[28px] leading-tight tracking-tight text-slate-900 dark:text-stone-100">
            <FlaskConical size={25} strokeWidth={1.8} className="text-emerald-700 dark:text-emerald-400" />
            Research
          </h1>
          <p className="mt-2 max-w-4xl text-[14px] leading-relaxed text-slate-600 dark:text-stone-400 sm:text-[15px]">
            Deep research runs an epistemic loop: frame hypotheses, gather cited evidence for each, then adjudicate.
          </p>
        </div>
        <button
          type="button"
          aria-disabled="true"
          title="Research Guide is not available yet."
          className="inline-flex shrink-0 items-center gap-2 rounded-xl border border-emerald-200 bg-white/70 px-3 py-2 text-[12px] font-semibold text-emerald-800 dark:border-emerald-900 dark:bg-[#0a1a12] dark:text-emerald-300"
        >
          <BookOpen size={14} strokeWidth={1.8} />
          Research Guide
        </button>
      </header>

      <div className="mt-4 inline-flex rounded-xl border border-emerald-200 bg-white/70 p-1 dark:border-emerald-900 dark:bg-[#0a1a12]" role="tablist" aria-label="Research mode">
        {([['ask', 'Ask a question'], ['cases', 'Case research']] as const).map(([value, label]) => (
          <button
            key={value}
            type="button"
            role="tab"
            aria-selected={mode === value}
            onClick={() => setMode(value)}
            className={`rounded-lg px-3.5 py-1.5 text-[13px] font-medium transition-colors ${
              mode === value
                ? 'bg-emerald-800 text-white dark:bg-emerald-700'
                : 'text-slate-600 hover:text-slate-900 dark:text-stone-300 dark:hover:text-stone-100'
            }`}
          >
            {label}
          </button>
        ))}
      </div>
      {mode === 'cases' && <CourtResearchWorkspace />}
      {mode === 'ask' && (<>

      <div className="mt-2 rounded-2xl border border-emerald-200 bg-white shadow-[0_8px_28px_-14px_rgba(33,192,99,0.3)] transition-colors focus-within:border-emerald-400 focus-within:shadow-[0_10px_30px_-14px_rgba(33,192,99,0.4)] dark:border-emerald-950 dark:bg-[#0a1a12] dark:shadow-[0_8px_28px_-14px_rgba(0,0,0,0.5)]">
        <textarea
          id="research-input"
          ref={textareaRef}
          value={q} onChange={(e) => setQ(e.target.value)} rows={1}
          placeholder="Ask a legal question, e.g. 'What are the key judgments on contractual damages?'..."
          className="min-h-[76px] w-full resize-none border-0 bg-transparent px-5 pt-5 pb-0 text-[15px] leading-relaxed text-slate-800 shadow-none outline-none ring-0 placeholder:text-slate-400 focus:border-0 focus:shadow-none focus:outline-none focus:ring-0 focus-visible:outline-none dark:text-stone-100 dark:placeholder:text-stone-500 sm:px-6"
          style={{ background: 'transparent', border: 'none', boxShadow: 'none', outline: 'none', outlineOffset: 0 }}
          onKeyDown={(e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); if (q.trim()) run.mutate(q.trim()) } }}
        />
        {attachedCount > 0 && (
          <div className="mx-4 mb-3">
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="mr-1 text-[11px] text-stone-500 dark:text-stone-400">Attached sources:</span>
              {attachedSources.vault.map((id) => {
                const title = vaultDocs.data?.find((doc) => doc.id === id)?.title ?? id
                return <AttachedSource key={`vault-${id}`} title={title} onRemove={() => setAttachedSources((current) => ({ ...current, vault: current.vault.filter((item) => item !== id) }))} />
              })}
              {attachedSources.private.map((id) => {
                const title = privateDocs.data?.find((doc) => doc.id === id)?.title ?? id
                return <AttachedSource key={`private-${id}`} title={title} privateSource onRemove={() => setAttachedSources((current) => ({ ...current, private: current.private.filter((item) => item !== id) }))} />
              })}
            </div>
            <p className="mt-1 text-[10.5px] text-stone-400 dark:text-stone-500">
              Intelligence accepts selected Vault document IDs. Other actions use their existing scope options; those APIs do not accept individual attached document IDs.
            </p>
          </div>
        )}
        {(error || run.isPending || intelligenceRun.error || intelligenceRun.isPending || draftRun.error || draftRun.isPending || knowledgeRun.error || knowledgeRun.isPending || report || integratedResult) && (
          <div className="mx-4 mb-4 border-t border-stone-100 pt-4 dark:border-white/10">
            {error && <ActionError label="Research" message={error} />}
            {run.isPending && <Spinner label="Framing hypotheses and gathering evidence — this takes a little while…" />}
            {intelligenceRun.error && <ActionError label="Intelligence" message={(intelligenceRun.error as Error).message} />}
            {intelligenceRun.isPending && <Spinner label="Analyzing selected documents…" />}
            {draftRun.error && <ActionError label="Draft" message={(draftRun.error as Error).message} />}
            {draftRun.isPending && <Spinner label="Generating draft…" />}
            {knowledgeRun.error && <ActionError label="Knowledge" message={(knowledgeRun.error as Error).message} />}
            {knowledgeRun.isPending && <Spinner label="Searching the Knowledge base…" />}
            {report && !run.isPending && (
              <ResearchReportResult report={report} onCite={setModalCitation} go={go} />
            )}
            {integratedResult && (
              <IntegratedResultCard result={integratedResult} onCite={setModalCitation} go={go} />
            )}
          </div>
        )}
        <div className="flex flex-wrap items-end gap-3 border-t border-emerald-50 px-3 pb-3 pt-1 dark:border-white/10 sm:px-4">
          <div className="flex min-w-0 flex-1 flex-wrap items-center gap-1.5">
            <div className="[&_button]:gap-1 [&_button]:px-2 [&_button]:text-[11px]">
              <ComposerLibraryButtons withTemplates onPick={promptInsert(q, setQ, 'research-input')} />
            </div>
            <button
              type="button"
              onClick={() => setSourcePickerOpen(true)}
              className={composerPill}
            >
              <Paperclip size={13} strokeWidth={1.8} />
              Attach Sources
              {attachedCount > 0 && (
                <span className="ml-0.5 inline-flex min-w-4 items-center justify-center rounded-full bg-emerald-100 px-1 text-[10px] font-semibold leading-4 text-emerald-800 dark:bg-emerald-950 dark:text-emerald-300">
                  {attachedCount}
                </span>
              )}
            </button>
            <button
              type="button"
              aria-pressed={web}
              onClick={() => setWeb(!web)}
              className={`${composerPill} ${web ? 'border-emerald-700 bg-emerald-800 text-white hover:bg-emerald-900 dark:border-emerald-700 dark:bg-emerald-800 dark:text-white' : ''}`}
            >
              <Globe size={13} strokeWidth={1.8} /> Include Web Evidence
            </button>
            <button
              type="button"
              onClick={() => q.trim() && intelligenceRun.mutate(q)}
              disabled={!q.trim() || intelligenceRun.isPending}
              className={composerPill}
            >
              <Lightbulb size={13} strokeWidth={1.8} />
              {intelligenceRun.isPending ? 'Analyzing…' : 'Intelligence'}
            </button>
            <button
              type="button"
              onClick={() => q.trim() && draftRun.mutate(q)}
              disabled={!q.trim() || draftRun.isPending}
              className={composerPill}
            >
              <FileText size={13} strokeWidth={1.8} />
              {draftRun.isPending ? 'Drafting…' : 'Draft'}
            </button>
            <div className="relative inline-flex">
              <button
                type="button"
                onClick={() => q.trim() && knowledgeRun.mutate(q)}
                disabled={!q.trim() || knowledgeRun.isPending}
                className={`${composerPill} rounded-r-none`}
              >
                <BookOpen size={13} strokeWidth={1.8} />
                {knowledgeRun.isPending ? 'Searching…' : 'Knowledge'}
              </button>
              <button
                type="button"
                aria-label={`Choose Knowledge result count, currently ${sourceCount}`}
                aria-expanded={sourceCountOpen}
                title="Choose how many results Knowledge returns."
                onClick={() => setSourceCountOpen((open) => !open)}
                className={`${composerPill} -ml-px rounded-l-none px-1.5`}
              >
                <ChevronDown size={12} />
              </button>
              {sourceCountOpen && (
                <div className="menu-pop absolute bottom-full left-0 z-20 mb-1.5 w-36 rounded-xl border border-stone-200 bg-white py-1 shadow-lex-md dark:border-white/10 dark:bg-[#0a1a12]">
                  {[3, 5, 10, 20].map((count) => (
                    <button
                      key={count}
                      type="button"
                      onClick={() => { setSourceCount(count); setSourceCountOpen(false) }}
                      className="flex w-full items-center justify-between px-3 py-1.5 text-left text-[13px] text-slate-700 hover:bg-emerald-50 dark:text-stone-300 dark:hover:bg-white/10"
                    >
                      {count} sources {sourceCount === count && <Check size={13} />}
                    </button>
                  ))}
                </div>
              )}
            </div>
            <RefineControls ctl={refineCtl} disabled={!q.trim()} />
          </div>
          <button
            type="button"
            onClick={() => q.trim() && run.mutate(q.trim())}
            disabled={!q.trim() || run.isPending}
            className="ml-auto inline-flex min-h-8 shrink-0 items-center gap-2 rounded-xl bg-emerald-800 px-3 py-2 text-[11px] font-semibold text-white shadow-sm transition-colors hover:bg-emerald-900 disabled:cursor-not-allowed disabled:opacity-40 dark:bg-emerald-700 dark:hover:bg-emerald-600"
          >
            <Play size={13} fill="currentColor" strokeWidth={1.6} />
            {run.isPending ? 'Researching…' : 'Run Research'}
          </button>
        </div>
      </div>

      {!report && !integratedResult && !error && !intelligenceRun.error && !draftRun.error && !knowledgeRun.error && !run.isPending && !intelligenceRun.isPending && !draftRun.isPending && !knowledgeRun.isPending && (
        <ResearchEmptyState onSelectQuestion={(question) => {
          setQ(question)
          requestAnimationFrame(() => textareaRef.current?.focus())
        }} />
      )}

      {sourcePickerOpen && (
        <ResearchSourcePicker
          matterId={matterId}
          vaultDocs={vaultDocs.data}
          vaultLoading={vaultDocs.isPending}
          vaultError={vaultDocs.error instanceof Error ? vaultDocs.error.message : null}
          privateStatus={privateStatus.data}
          privateStatusLoading={privateStatus.isPending}
          privateStatusError={privateStatus.error instanceof Error ? privateStatus.error.message : null}
          privateDocs={privateDocs.data}
          privateDocsLoading={privateDocs.isPending}
          privateDocsError={privateDocs.error instanceof Error ? privateDocs.error.message : null}
          initialSelection={attachedSources}
          onCancel={() => setSourcePickerOpen(false)}
          onApply={(selection) => {
            setAttachedSources(selection)
            setSourcePickerOpen(false)
          }}
          toast={toast}
          go={go}
        />
      )}
      {modalCitation && (
        <SourceModal citation={modalCitation} onClose={() => setModalCitation(null)} go={go} />
      )}
      </>)}
    </div>
  )
}

function ResearchEmptyState({ onSelectQuestion }: { onSelectQuestion: (question: string) => void }) {
  return (
    <section className="mx-auto mt-6 max-w-[740px] pb-2 text-center">
      <div className="mx-auto flex h-[140px] w-[330px] max-w-full items-end justify-center" role="img" aria-label="Illustration of legal scales with books">
        <svg viewBox="0 0 300 150" className="h-full w-full" aria-hidden="true">
          <ellipse cx="150" cy="93" rx="112" ry="56" fill="#e7f7ee" />
          <path d="M47 131c9-22 16-37 25-43 8 6 14 17 20 33M253 131c-9-22-16-37-25-43-8 6-14 17-20 33" fill="#c9eed9" />
          <path d="M62 112c-8-10-12-20-10-29 10 5 17 13 19 24M238 112c8-10 12-20 10-29-10 5-17 13-19 24" fill="#b9e8cc" />
          <g stroke="#187a4b" strokeLinecap="round" strokeLinejoin="round">
            <path d="M150 31v87M134 130h32M139 124h22" strokeWidth="5" />
            <path d="M150 37 108 49M150 37l42 12" strokeWidth="3" />
            <path d="M108 49v30M192 49v30" strokeWidth="2" />
            <path d="M86 79h44c-2 16-10 22-22 22s-20-6-22-22ZM170 79h44c-2 16-10 22-22 22s-20-6-22-22Z" fill="#f7fffa" strokeWidth="2.5" />
            <path d="M150 26a6 6 0 1 0 0 12 6 6 0 0 0 0-12Z" fill="#187a4b" strokeWidth="1" />
            <path d="M30 112h111v9H30zM26 123h115v8H26zM159 112h111v9H159zM159 123h115v8H159z" fill="#78c99a" strokeWidth="2" />
            <path d="M36 112h99M32 123h105M165 112h99M163 123h105" stroke="#f7fffa" strokeWidth="1.5" />
            <path d="M74 101c-3-7-3-13 0-18M226 101c3-7 3-13 0-18" fill="none" stroke="#8bd4a8" strokeWidth="3" />
          </g>
        </svg>
      </div>
      <h2 className="mt-4 font-display text-[22px] leading-tight tracking-tight text-slate-900 dark:text-stone-100 sm:text-[24px]">
        Start Your Legal Research
      </h2>
      <p className="mt-1.5 text-[14px] leading-5 text-slate-600 dark:text-stone-400 sm:text-[15px]">
        Ask a question, analyse legal documents, and get trusted, cited insights.
      </p>

      <div className="mt-5 grid grid-cols-1 gap-3 text-left sm:grid-cols-3">
        {researchFeatures.map(({ title, description, Icon }) => (
          <div
            key={title}
            className="flex min-h-[58px] items-center gap-3 rounded-2xl border border-emerald-100 bg-white/80 px-3.5 py-2.5 dark:border-emerald-950 dark:bg-[#0a1a12]"
          >
            <Icon size={20} strokeWidth={1.8} className="shrink-0 text-emerald-700 dark:text-emerald-400" />
            <div className="min-w-0">
              <p className="text-[12px] font-semibold leading-snug text-slate-800 dark:text-stone-200">{title}</p>
              <p className="mt-0.5 text-[11px] leading-snug text-slate-500 dark:text-stone-400">{description}</p>
            </div>
          </div>
        ))}
      </div>

      <div className="mt-5 flex items-center gap-3 text-[12px] font-medium text-slate-700 dark:text-stone-300">
        <span className="h-px flex-1 bg-emerald-100 dark:bg-white/10" />
        <span className="shrink-0">Try these example questions</span>
        <span className="h-px flex-1 bg-emerald-100 dark:bg-white/10" />
      </div>
      <div className="mt-1.5 grid grid-cols-1 gap-2.5 text-left sm:grid-cols-3">
        {researchExamples.map((question) => (
          <button
            key={question}
            type="button"
            onClick={() => onSelectQuestion(question)}
            className="group flex min-h-[54px] items-center justify-between gap-2 rounded-2xl border border-slate-200 bg-white px-3.5 py-2.5 text-left text-[12px] leading-snug text-slate-800 transition-colors hover:border-emerald-300 hover:bg-emerald-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-emerald-300 dark:border-white/10 dark:bg-[#0a1a12] dark:text-stone-200 dark:hover:bg-white/5"
          >
            <span>{question}</span>
            <ArrowRight size={14} className="shrink-0 text-slate-500 transition-colors group-hover:text-emerald-700 dark:text-stone-400 dark:group-hover:text-emerald-400" />
          </button>
        ))}
      </div>
    </section>
  )
}

function ActionError({ label, message }: { label: string; message: string }) {
  return (
    <div role="alert" className="mt-4 rounded-lex border border-brand-red/30 bg-[#feeaea] px-4 py-3 text-meta2 text-[#a02c2c]">
      {label}: {message}
    </div>
  )
}

function ResearchReportResult({ report, onCite, go }: {
  report: ResearchReport
  onCite: (citation: Citation) => void
  go?: (view: string) => void
}) {
  const answerMarkdown = [
    '## Conclusion',
    report.conclusion,
    '',
    '## Hypotheses',
    ...report.hypotheses.flatMap((hypothesis) => [
      `### ${hypothesis.question} — ${hypothesis.status}`,
      `Prediction: ${hypothesis.prediction}`,
      ...hypothesis.evidence.map((evidence) => `- ${evidence.claim} [${evidence.source}]`),
      '',
    ]),
    ...(report.conflicts.length
      ? ['## Conflicts', ...report.conflicts.flatMap((conflict) => [`### ${conflict.topic}`, `A: ${conflict.position_a}`, `B: ${conflict.position_b}`, ''])]
      : []),
    ...(report.open_points.length ? ['## Open points', ...report.open_points.map((point) => `- ${point}`)] : []),
  ].join('\n')

  return (
    <div className="fade-up">
      <header className="flex flex-wrap items-center justify-between gap-3">
        <h2 className="font-display text-xl tracking-tight">{report.question}</h2>
        <ResponseDownload
          question={report.question}
          title="Research report"
          answerMarkdown={answerMarkdown}
          citations={exportCitations(report.citations)}
        />
      </header>
      <div className="mt-4 rounded-lex border border-stone-200 dark:border-white/10 bg-white/70 dark:bg-white/[0.03] p-4">
        <p className="text-[13px] text-stone-400 dark:text-stone-500 font-medium">Conclusion</p>
        <p className="mt-2 whitespace-pre-wrap text-[15px] leading-relaxed">
          <CitedText text={report.conclusion} citations={report.citations} onOpen={onCite} />
        </p>
      </div>

      <h3 className="mb-3 mt-6 font-display text-lg tracking-tight">Hypotheses</h3>
      <div className="space-y-3">
        {report.hypotheses.map((hypothesis, index) => (
          <div key={index} className="rounded-lex border border-stone-200 dark:border-white/10 bg-white/70 dark:bg-white/[0.03] p-4">
            <div className="flex items-start justify-between gap-3">
              <p className="text-[15px] font-medium">{hypothesis.question}</p>
              <StatusBadge status={hypothesis.status} />
            </div>
            <p className="mt-1.5 text-meta2 text-stone-600 dark:text-stone-300">
              <span className="font-medium text-ink-800 dark:text-[#e8e5e0]">Prediction:</span> {hypothesis.prediction}
            </p>
            {hypothesis.evidence.length > 0 && (
              <div className="mt-3 space-y-1.5 border-t border-stone-200 pt-3 dark:border-white/10">
                {hypothesis.evidence.map((evidence, evidenceIndex) => {
                  const sourceId = evidence.source.replace(/^\[|\]$/g, '')
                  const citation = report.citations.find((item) => item.doc_id === sourceId)
                  return (
                    <p key={evidenceIndex} className="text-meta2 leading-relaxed text-stone-600 dark:text-stone-300">
                      <span className="mr-1.5 text-stone-400 dark:text-stone-500">—</span>{evidence.claim}
                      {citation ? (
                        <button
                          type="button"
                          onClick={() => onCite(citation)}
                          className="cite-chip ml-1.5"
                          title="Open the full source document"
                        >
                          {sourceId}
                        </button>
                      ) : (
                        <span className="ml-1.5 text-meta text-stone-400 dark:text-stone-500">[{evidence.source}]</span>
                      )}
                    </p>
                  )
                })}
              </div>
            )}
          </div>
        ))}
      </div>

      {report.conflicts.length > 0 && (
        <>
          <h3 className="mt-6 mb-3 flex items-center gap-2 font-display text-lg tracking-tight">
            <AlertTriangle size={18} className="text-amber-600" /> Conflicts
          </h3>
          <div className="space-y-2">
            {report.conflicts.map((conflict, index) => (
              <div key={index} className="rounded-lex border border-stone-200 dark:border-white/10 bg-white/70 dark:bg-white/[0.03] px-4 py-3">
                <p className="text-[14px] font-medium">{conflict.topic}</p>
                <p className="mt-1 text-meta2 text-stone-700 dark:text-stone-200">A: {conflict.position_a}</p>
                <p className="text-meta2 text-stone-700 dark:text-stone-200">B: {conflict.position_b}</p>
              </div>
            ))}
          </div>
        </>
      )}

      {report.open_points.length > 0 && (
        <>
          <h3 className="mt-6 mb-3 flex items-center gap-2 font-display text-lg tracking-tight">
            <Lightbulb size={18} className="text-stone-500 dark:text-stone-400" /> Open points
          </h3>
          <ul className="list-disc space-y-1 pl-5 text-[15px] text-stone-700 dark:text-stone-200">
            {report.open_points.map((point, index) => <li key={index}>{point}</li>)}
          </ul>
        </>
      )}

      {report.citations.length > 0 && (
        <div className="mt-6">
          <p className="mb-2.5 text-[13px] font-medium text-stone-400 dark:text-stone-500">Sources · {report.citations.length}</p>
          <div className="grid gap-2">
            {report.citations.map((citation) => (
              <CitationCard key={citation.chunk_id} citation={citation} go={go} />
            ))}
          </div>
        </div>
      )}
    </div>
  )
}

function IntegratedResultCard({ result, onCite, go }: {
  result: IntegratedResult
  onCite: (citation: Citation) => void
  go?: (view: string) => void
}) {
  const toast = useSession((state) => state.toast)
  const isIntelligence = result.kind === 'intelligence'
  const isDraft = result.kind === 'draft'
  const title = isIntelligence
    ? `Intelligence · ${result.response.action}`
    : isDraft
      ? `Draft · ${result.response.kind}`
      : 'Knowledge'
  const answer = isIntelligence
    ? result.response.output
    : isDraft
      ? result.response.draft
      : result.response.answer
  const citations = result.response.citations ?? []

  const copy = async () => {
    try {
      await navigator.clipboard.writeText(answer)
      toast('success', 'Result copied.')
    } catch (error) {
      toast('error', `Could not copy result: ${(error as Error).message}`)
    }
  }

  return (
    <section className="fade-up">
      <header className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <h2 className="font-display text-xl">{title}</h2>
          <p className="mt-1 text-[12px] text-stone-500 dark:text-stone-400">{result.instruction}</p>
        </div>
        <div className="flex items-center gap-2">
          {isDraft && <button type="button" onClick={() => void copy()} className="rounded-lex border border-stone-200 dark:border-white/10 px-2.5 py-1.5 text-[12px] font-medium">Copy</button>}
          <ResponseDownload
            question={result.instruction}
            title={title}
            answerMarkdown={answer}
            citations={exportCitations(citations)}
          />
        </div>
      </header>
      <div className="prose-lex mt-4 text-[14.5px] leading-relaxed">
        <ReactMarkdown
          remarkPlugins={[remarkGfm]}
          components={citations.length ? citeMarkdownComponents(citations, onCite) : undefined}
        >
          {citations.length ? linkifyCitations(answer, citations) : answer}
        </ReactMarkdown>
      </div>
      {citations.length > 0 && (
        <div className="mt-4">
          <p className="mb-2 text-[12px] font-medium text-stone-500 dark:text-stone-400">Sources · {citations.length}</p>
          <div className="grid gap-2 sm:grid-cols-2">
            {citations.map((citation) => (
              <CitationCard key={`${citation.doc_id}-${citation.chunk_id}`} citation={citation} go={go} />
            ))}
          </div>
        </div>
      )}
    </section>
  )
}

function AttachedSource({ title, privateSource = false, onRemove }: {
  title: string
  privateSource?: boolean
  onRemove: () => void
}) {
  return (
    <span className="inline-flex max-w-full items-center gap-1 rounded-full border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] py-1 pl-2.5 pr-1 text-[11px] text-stone-600 dark:text-stone-300">
      {privateSource && <Lock size={11} />}
      <span className="max-w-48 truncate">{title}</span>
      <button type="button" aria-label={`Remove ${title}`} onClick={onRemove} className="rounded-full p-0.5 hover:bg-stone-100 dark:hover:bg-white/10">
        <X size={12} />
      </button>
    </span>
  )
}

function ResearchSourcePicker({
  matterId,
  vaultDocs,
  vaultLoading,
  vaultError,
  privateStatus,
  privateStatusLoading,
  privateStatusError,
  privateDocs,
  privateDocsLoading,
  privateDocsError,
  initialSelection,
  onCancel,
  onApply,
  toast,
  go,
}: {
  matterId: string | null
  vaultDocs?: DocumentInfo[]
  vaultLoading: boolean
  vaultError: string | null
  privateStatus?: { has_password: boolean; unlocked: boolean; documents: number }
  privateStatusLoading: boolean
  privateStatusError: string | null
  privateDocs?: PrivateDocMeta[]
  privateDocsLoading: boolean
  privateDocsError: string | null
  initialSelection: SourceSelection
  onCancel: () => void
  onApply: (selection: SourceSelection) => void
  toast: (kind: 'success' | 'error' | 'info', message: string) => void
  go?: (view: string) => void
}) {
  const [tab, setTab] = useState<'vault' | 'private'>('vault')
  const [search, setSearch] = useState('')
  const [selection, setSelection] = useState<SourceSelection>(() => ({
    vault: [...initialSelection.vault],
    private: [...initialSelection.private],
  }))
  const selectedCount = selection.vault.length + selection.private.length
  const needle = search.trim().toLowerCase()

  const toggle = (source: keyof SourceSelection, id: string) => {
    setSelection((current) => {
      const currentIds = current[source]
      if (currentIds.includes(id)) {
        return { ...current, [source]: currentIds.filter((item) => item !== id) }
      }
      if (current.vault.length + current.private.length >= MAX_ATTACHED_SOURCES) {
        toast('error', `You can attach at most ${MAX_ATTACHED_SOURCES} documents.`)
        return current
      }
      return { ...current, [source]: [...currentIds, id] }
    })
  }

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4" onClick={onCancel}>
      <section
        role="dialog"
        aria-modal="true"
        aria-labelledby="research-source-picker-title"
        className="flex max-h-[85vh] w-full max-w-2xl flex-col rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] shadow-lex-md"
        onClick={(event) => event.stopPropagation()}
      >
        <header className="flex items-center gap-3 border-b border-stone-200 dark:border-white/10 px-5 py-4">
          <div className="min-w-0 flex-1">
            <h2 id="research-source-picker-title" className="font-display text-lg">Attach Sources</h2>
            <p className="mt-0.5 text-[12px] text-stone-500 dark:text-stone-400">{selectedCount}/{MAX_ATTACHED_SOURCES} documents selected</p>
          </div>
          <button type="button" onClick={onCancel} aria-label="Close source picker" className="rounded-lex p-1.5 text-stone-500 hover:bg-stone-100 dark:hover:bg-white/10">
            <X size={17} />
          </button>
        </header>

        <div className="flex flex-wrap items-center gap-2 border-b border-stone-200 dark:border-white/10 px-5 py-3">
          {(['vault', 'private'] as const).map((source) => (
            <button
              key={source}
              type="button"
              aria-pressed={tab === source}
              onClick={() => setTab(source)}
              className={`rounded-lex border px-3 py-1.5 text-[12.5px] font-medium ${
                tab === source
                  ? 'border-emerald-700 bg-emerald-700 text-white'
                  : 'border-stone-200 dark:border-white/10 text-stone-600 dark:text-stone-300'
              }`}
            >
              {source === 'vault' ? 'Vault' : 'Private Vault'}
            </button>
          ))}
          <label className="relative ml-auto w-full sm:w-48">
            <Search size={14} className="absolute left-2.5 top-1/2 -translate-y-1/2 text-stone-400" />
            <input
              value={search}
              onChange={(event) => setSearch(event.target.value)}
              placeholder="Search documents"
              aria-label="Search documents"
              className="w-full rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-white/5 py-1.5 pl-8 pr-2.5 text-[12px] outline-none focus:border-emerald-600"
            />
          </label>
        </div>

        {tab === 'private' && privateStatus?.unlocked && (
          <p className="mx-5 mt-3 rounded-lex border border-amber-600/25 bg-amber-50/60 px-3 py-2 text-[11px] leading-relaxed text-amber-900 dark:bg-amber-950/30 dark:text-amber-200">
            Existing APIs can search the unlocked Private Vault, but cannot restrict a run to the individual private documents selected here.
          </p>
        )}

        <div className="min-h-40 flex-1 overflow-y-auto px-5 py-3">
          {tab === 'vault' ? (
            !matterId ? (
              <p className="py-6 text-center text-[13px] text-stone-500 dark:text-stone-400">No workspace is active. Select a workspace to browse its Vault documents.</p>
            ) : vaultLoading ? (
              <p className="py-6 text-center text-[13px] text-stone-500 dark:text-stone-400">Loading Vault documents…</p>
            ) : vaultError ? (
              <p role="alert" className="py-6 text-center text-[13px] text-red-700 dark:text-red-300">{vaultError}</p>
            ) : !vaultDocs?.length ? (
              <p className="py-6 text-center text-[13px] text-stone-500 dark:text-stone-400">No Vault documents are available in this workspace.</p>
            ) : (
              <DocumentRows
                documents={vaultDocs.filter((document) => document.title.toLowerCase().includes(needle))}
                selectedIds={selection.vault}
                selectedCount={selectedCount}
                onToggle={(id) => toggle('vault', id)}
                getTitle={(document) => document.title}
                getMetadata={(document) => `${document.chunks} chunks`}
              />
            )
          ) : privateStatusLoading ? (
            <p className="py-6 text-center text-[13px] text-stone-500 dark:text-stone-400">Checking Private Vault status…</p>
          ) : privateStatusError ? (
            <p role="alert" className="py-6 text-center text-[13px] text-red-700 dark:text-red-300">{privateStatusError}</p>
          ) : !privateStatus?.unlocked ? (
            <div className="py-6 text-center">
              <Lock size={20} className="mx-auto text-stone-400" />
              <p className="mt-2 text-[13px] text-stone-600 dark:text-stone-300">Private Vault is locked. Unlock it to browse its documents.</p>
              {go && <button type="button" onClick={() => go('private')} className="mt-3 text-[12px] font-medium text-emerald-700 underline dark:text-emerald-300">Open Private Vault</button>}
            </div>
          ) : privateDocsLoading ? (
            <p className="py-6 text-center text-[13px] text-stone-500 dark:text-stone-400">Loading Private Vault documents…</p>
          ) : privateDocsError ? (
            <p role="alert" className="py-6 text-center text-[13px] text-red-700 dark:text-red-300">{privateDocsError}</p>
          ) : !privateDocs?.length ? (
            <p className="py-6 text-center text-[13px] text-stone-500 dark:text-stone-400">No documents are available in Private Vault.</p>
          ) : (
            <DocumentRows
              documents={privateDocs.filter((document) => document.title.toLowerCase().includes(needle))}
              selectedIds={selection.private}
              selectedCount={selectedCount}
              onToggle={(id) => toggle('private', id)}
              getTitle={(document) => document.title}
              getMetadata={(document) => `${document.chunks} chunks`}
            />
          )}
        </div>

        <footer className="flex justify-end gap-2 border-t border-stone-200 dark:border-white/10 px-5 py-3">
          <button type="button" onClick={onCancel} className="rounded-lex border border-stone-200 dark:border-white/10 px-3.5 py-2 text-[12.5px] font-medium">Cancel</button>
          <button type="button" onClick={() => onApply(selection)} className="btn-brand rounded-lex px-3.5 py-2 text-[12.5px] font-medium">Apply Sources</button>
        </footer>
      </section>
    </div>
  )
}

function DocumentRows<T extends { id: string }>({
  documents,
  selectedIds,
  selectedCount,
  onToggle,
  getTitle,
  getMetadata,
}: {
  documents: T[]
  selectedIds: string[]
  selectedCount: number
  onToggle: (id: string) => void
  getTitle: (document: T) => string
  getMetadata?: (document: T) => string
}) {
  if (documents.length === 0) {
    return <p className="py-6 text-center text-[13px] text-stone-500 dark:text-stone-400">No matching documents.</p>
  }
  return (
    <div className="divide-y divide-stone-100 dark:divide-white/10">
      {documents.map((document) => {
        const checked = selectedIds.includes(document.id)
        return (
          <label key={document.id} className="flex cursor-pointer items-center gap-3 py-3">
            <input
              type="checkbox"
              checked={checked}
              disabled={!checked && selectedCount >= MAX_ATTACHED_SOURCES}
              onChange={() => onToggle(document.id)}
              className="accent-emerald-700"
            />
            <span className="min-w-0 flex-1 truncate text-[13px]">{getTitle(document)}</span>
            {getMetadata && <span className="shrink-0 text-[11px] text-stone-400 dark:text-stone-500">{getMetadata(document)}</span>}
          </label>
        )
      })}
    </div>
  )
}
