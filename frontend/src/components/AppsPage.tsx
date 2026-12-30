import { useEffect, useState } from 'react'
import { createPortal } from 'react-dom'
import {
  BookOpen, Brain, BrainCircuit, CalendarCheck, CheckCircle2, Eye, ExternalLink, FilePenLine,
  FileSearch2, FileSignature, FileText, FolderLock, Info, Lightbulb, ListChecks, Presentation,
  Scale, Search, Table, TextCursorInput, WalletCards, WandSparkles, X,
} from 'lucide-react'
import type { View } from './AppShell'

type AppInformation = {
  introduction: string
  points: string[]
  example: string
}

export type AppDefinition = {
  name: string
  description: string
  icon: React.ElementType
  iconClass: string
  iconBackgroundClass: string
  view?: View
  information: AppInformation
}

export type AppCollectionFilter = 'my' | 'all'

export function filterAppDefinitions(apps: AppDefinition[], filter: AppCollectionFilter) {
  return filter === 'my' ? apps.slice(0, 8) : apps
}

export function AppCollectionFilters({
  value,
  onChange,
}: {
  value: AppCollectionFilter
  onChange: (value: AppCollectionFilter) => void
}) {
  return (
    <div role="group" aria-label="App collection filter" className="inline-flex rounded-lex-lg border border-stone-200 bg-white/80 p-1 dark:border-white/10 dark:bg-[#0a1a12]">
      {([
        { id: 'my', label: 'My Apps' },
        { id: 'all', label: 'All Apps' },
      ] as const).map((filter) => (
        <button
          key={filter.id}
          type="button"
          aria-pressed={value === filter.id}
          onClick={() => onChange(filter.id)}
          className={`rounded-lex px-3 py-1.5 text-[12px] font-medium transition-colors ${
            value === filter.id
              ? 'bg-emerald-800 text-white shadow-sm dark:bg-emerald-700'
              : 'text-stone-600 hover:bg-stone-100 dark:text-stone-300 dark:hover:bg-white/5'
          }`}
        >
          {filter.label}
        </button>
      ))}
    </div>
  )
}

function ClauseAppIcon({ className }: { className: string }) {
  return (
    <span className="relative inline-flex h-[21.6px] w-[21.6px] shrink-0">
      <FileText size={19.2} strokeWidth={1.7} className={className} />
      <Scale size={10.2} strokeWidth={1.7} className={`absolute -right-1 -bottom-0.5 ${className}`} />
    </span>
  )
}

export const APP_DEFINITIONS: AppDefinition[] = [
  {
    name: 'Research', description: 'Investigate legal questions with evidence-backed reports.', icon: Search,
    iconClass: 'text-blue-600 dark:text-blue-400', iconBackgroundClass: 'bg-blue-100 dark:bg-blue-900/40', view: 'research',
    information: {
      introduction: 'Investigate legal questions using relevant laws, judgments, precedents, and cited source material.',
      points: ['Frame a legal question for research.', 'Review relevant authorities and judgments.', 'Prepare an evidence-backed research report with citations.'],
      example: 'Research authorities and judgments that support a particular legal argument, then review the cited sources.',
    },
  },
  {
    name: 'Knowledge', description: 'Get cited answers from your documents and vault.', icon: BookOpen,
    iconClass: 'text-violet-600 dark:text-violet-400', iconBackgroundClass: 'bg-violet-100 dark:bg-violet-900/40', view: 'assistant',
    information: {
      introduction: 'Find answers grounded in the legal documents available in your workspace, with relevant citations.',
      points: ['Ask questions about uploaded documents.', 'Review the cited passages behind an answer.', 'Use document-based insights to locate relevant material.'],
      example: 'Ask what a particular agreement says about termination and inspect the cited passages before advising a client.',
    },
  },
  {
    name: 'Intelligence', description: 'Explore summaries, chronologies, and clause maps.', icon: Brain,
    iconClass: 'text-purple-600 dark:text-purple-400', iconBackgroundClass: 'bg-purple-100 dark:bg-purple-900/40', view: 'interact',
    information: {
      introduction: 'Analyze legal documents and materials with the available document-intelligence workflows.',
      points: ['Create summaries and chronologies.', 'Explore clause maps and document structure.', 'Review available risks and insights in source material.'],
      example: 'Build a chronology from a matter’s documents and inspect key clauses or potential risks.',
    },
  },
  {
    name: 'Draft', description: 'Create legal notices, agreements, and petitions.', icon: FilePenLine,
    iconClass: 'text-orange-600 dark:text-orange-400', iconBackgroundClass: 'bg-orange-100 dark:bg-orange-900/40', view: 'draft',
    information: {
      introduction: 'Prepare structured legal documents from instructions, with the option to ground a draft in vault sources.',
      points: ['Choose a supported document type, including notices, agreements, IRAC memos, petition outlines, and advocate letters.', 'Describe the facts and drafting requirements.', 'Review generated text and any available source citations.'],
      example: 'Prepare a first draft of a payment-demand notice from the relevant facts, then review it against cited vault sources.',
    },
  },
  {
    name: 'Transform', description: 'Translate text and documents across supported languages.', icon: WandSparkles,
    iconClass: 'text-fuchsia-600 dark:text-fuchsia-400', iconBackgroundClass: 'bg-fuchsia-100 dark:bg-fuchsia-900/40', view: 'transform',
    information: {
      introduction: 'Translate legal documents and text inside JurisVault using the integrated Language Transform workspace.',
      points: ['Translate between English and supported Indian languages.', 'Upload PDF, DOCX, or TXT documents and translate extracted text.', 'Associate translations with the currently selected JurisVault matter.'],
      example: 'Upload an agreement, extract its text, and translate it into Marathi while keeping the translation associated with the selected matter.',
    },
  },
  {
    name: 'Clause', description: 'Review contracts and work with legal agents.', icon: ClauseAppIcon,
    iconClass: 'text-emerald-700 dark:text-emerald-400', iconBackgroundClass: 'bg-emerald-100 dark:bg-emerald-900/40', view: 'agents',
    information: {
      introduction: 'Run available legal-agent workflows to examine contract language and related legal issues.',
      points: ['Use the available contract-review workflow.', 'Examine obligations, risks, and potential gaps in the provided material.', 'Review the resulting analysis and any cited sources.'],
      example: 'Run a contract risk review on an agreement and examine the obligations and missing protections it identifies.',
    },
  },
  {
    name: 'ADD-INS', description: 'Work with Vault-AI from Microsoft Word.', icon: FileText,
    iconClass: 'text-sky-600 dark:text-sky-400', iconBackgroundClass: 'bg-sky-100 dark:bg-sky-900/40',
    information: {
      introduction: 'Coming Soon. The app is intended to make JurisVault capabilities available from Microsoft Word; a working Word workflow is not available from this app card yet.',
      points: ['Planned focus: access relevant JurisVault capabilities while working with Word documents.', 'The available integration and supported actions have not yet been confirmed.', 'No Word action is launched from this information view.'],
      example: 'An intended use could be consulting JurisVault while editing a legal document in Word; supported workflows will be described when available.',
    },
  },
  {
    name: 'Vault', description: 'Browse and manage documents in your workspace.', icon: FolderLock,
    iconClass: 'text-emerald-700 dark:text-emerald-400', iconBackgroundClass: 'bg-teal-100 dark:bg-teal-900/40', view: 'vault',
    information: {
      introduction: 'Store, browse, organize, and manage legal documents in your workspace.',
      points: ['Browse documents and folders in the workspace.', 'Add and organize legal material in the vault.', 'Find documents that can support your legal work.'],
      example: 'Open a workspace vault to locate an agreement or add a new source document for later review.',
    },
  },
  {
    name: 'Extract to Table', description: 'Extract structured information into tables.', icon: Table,
    iconClass: 'text-teal-600 dark:text-teal-400', iconBackgroundClass: 'bg-teal-100 dark:bg-teal-900/40',
    information: {
      introduction: 'Coming Soon. This app is intended to extract structured information from documents and organize it into tables.',
      points: ['Planned focus: identify selected information in source documents.', 'Planned focus: organize extracted items in a table.', 'Supported fields and extraction workflows are not yet available.'],
      example: 'An intended use could be collecting key dates or parties from a set of documents into a review table; supported extraction details will be confirmed at launch.',
    },
  },
  {
    name: 'Briefing', description: 'Prepare concise briefings from your materials.', icon: Presentation,
    iconClass: 'text-indigo-600 dark:text-indigo-400', iconBackgroundClass: 'bg-indigo-100 dark:bg-indigo-900/40',
    information: {
      introduction: 'Coming Soon. Briefing is intended to prepare concise legal briefings from relevant documents and materials.',
      points: ['Planned focus: bring relevant matter materials together.', 'Planned focus: present key information in a concise briefing.', 'Briefing formats and supported source types are not yet available.'],
      example: 'An intended use could be preparing a concise matter briefing before a client meeting; available outputs will be confirmed at launch.',
    },
  },
  {
    name: 'Fill in the Blanks', description: 'Complete documents using your saved information.', icon: TextCursorInput,
    iconClass: 'text-cyan-600 dark:text-cyan-400', iconBackgroundClass: 'bg-cyan-100 dark:bg-cyan-900/40',
    information: {
      introduction: 'Coming Soon. This app is intended to populate document fields and placeholders using available saved information.',
      points: ['Planned focus: identify blank fields or placeholders.', 'Planned focus: use available saved information to populate documents.', 'Supported document types and data sources are not yet available.'],
      example: 'An intended use could be filling standard party details in a template from saved matter information; supported fields will be confirmed at launch.',
    },
  },
  {
    name: 'Case Management', description: 'Coming Soon; specific functionality is not yet available.', icon: WalletCards,
    iconClass: 'text-lime-700 dark:text-lime-400', iconBackgroundClass: 'bg-lime-100 dark:bg-lime-900/40',
    information: {
      introduction: 'Coming Soon. No supported Case Management workflow is currently available from this app card.',
      points: ['This listing does not perform case-management operations.', 'No specific functionality is available to describe yet.', 'Further information can be added when a supported page is available.'],
      example: 'No example workflow is available yet.',
    },
  },
  {
    name: 'Contract', description: 'Manage contract workflows and key details.', icon: FileSignature,
    iconClass: 'text-rose-600 dark:text-rose-400', iconBackgroundClass: 'bg-rose-100 dark:bg-rose-900/40',
    information: {
      introduction: 'Coming Soon. Contract is intended to help manage contract-related workflows, documents, and key details.',
      points: ['Planned focus: organize contract-related work.', 'Planned focus: keep track of contract documents and details.', 'Available workflow stages and fields are not yet confirmed.'],
      example: 'An intended use could be organizing contract documents and key details for a matter; the supported workflow will be described when available.',
    },
  },
  {
    name: 'Compliance Calendar', description: 'Keep track of important compliance dates.', icon: CalendarCheck,
    iconClass: 'text-green-700 dark:text-green-400', iconBackgroundClass: 'bg-green-100 dark:bg-green-900/40',
    information: {
      introduction: 'Coming Soon. Compliance Calendar is intended to organize and track compliance dates, obligations, and deadlines.',
      points: ['Planned focus: record important compliance dates.', 'Planned focus: keep obligations and deadlines visible.', 'Reminder behavior and supported calendars are not yet confirmed.'],
      example: 'An intended use could be organizing upcoming filing or renewal dates for a client; reminder and calendar features will be confirmed at launch.',
    },
  },
  {
    name: "Devil's Advocate", description: 'Test your position with a considered counterargument.', icon: Scale,
    iconClass: 'text-red-600 dark:text-red-400', iconBackgroundClass: 'bg-red-100 dark:bg-red-900/40',
    information: {
      introduction: 'Coming Soon. This app is intended to challenge a legal position by exploring counterarguments, weaknesses, and alternative interpretations.',
      points: ['Planned focus: surface possible counterarguments.', 'Planned focus: identify weaknesses or assumptions in a position.', 'Supported analysis workflows are not yet available.'],
      example: 'An intended use could be stress-testing an argument before a hearing by considering possible opposing interpretations.',
    },
  },
  {
    name: 'Truth & Dare', description: 'Explore questions and challenges for your matter.', icon: Eye,
    iconClass: 'text-cyan-700 dark:text-cyan-300', iconBackgroundClass: 'bg-cyan-100 dark:bg-cyan-900/40',
    information: {
      introduction: 'Coming Soon. The current app listing describes exploring questions and challenges for a matter. Further implemented capabilities are not available to verify yet.',
      points: ['The published listing describes questions and challenges related to a matter.', 'No additional workflow or feature set is currently documented.', 'This information view does not launch or simulate the app.'],
      example: 'A legal professional may want to explore questions relevant to a matter; a verified workflow will be described when the app is available.',
    },
  },
  {
    name: 'Task', description: 'Organize and follow up on work to be done.', icon: ListChecks,
    iconClass: 'text-amber-700 dark:text-amber-300', iconBackgroundClass: 'bg-amber-100 dark:bg-amber-900/40',
    information: {
      introduction: 'Coming Soon. Task is intended to organize work activities, tasks, and follow-ups.',
      points: ['Planned focus: organize tasks related to legal work.', 'Planned focus: keep follow-ups visible.', 'Assignment, status, and reminder behavior are not yet confirmed.'],
      example: 'An intended use could be noting follow-ups after reviewing a matter; supported task-management features will be confirmed at launch.',
    },
  },
  {
    name: 'Due Diligence', description: 'Review materials for a due diligence process.', icon: FileSearch2,
    iconClass: 'text-blue-700 dark:text-blue-300', iconBackgroundClass: 'bg-blue-100 dark:bg-blue-900/40',
    information: {
      introduction: 'Coming Soon. Due Diligence is intended to review documents and information for risks, missing information, and important findings.',
      points: ['Planned focus: review due-diligence materials.', 'Planned focus: identify risks and missing information.', 'Supported review checklists and outputs are not yet available.'],
      example: 'An intended use could be reviewing a document set during a transaction to identify issues for follow-up; available review features will be confirmed at launch.',
    },
  },
  {
    name: 'Memories', description: 'Coming Soon; specific functionality is not yet available.', icon: BrainCircuit,
    iconClass: 'text-violet-600 dark:text-violet-400', iconBackgroundClass: 'bg-violet-100 dark:bg-violet-900/40',
    information: {
      introduction: 'Coming Soon. No supported Memories page or workflow is currently available from this app card.',
      points: ['This listing does not perform memory operations.', 'No specific functionality is available to describe yet.', 'Further information can be added when a supported page is available.'],
      example: 'No example workflow is available yet.',
    },
  },
]

type AppInformationModalProps = {
  app: AppDefinition
  onClose: () => void
  onOpen: (view: View) => void
  icon?: React.ElementType
  iconClass?: string
  iconBackgroundClass?: string
}

export function AppInformationModal({
  app,
  onClose,
  onOpen,
  icon: Icon = app.icon,
  iconClass = app.iconClass,
  iconBackgroundClass = app.iconBackgroundClass,
}: AppInformationModalProps) {
  useEffect(() => {
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') onClose()
    }
    window.addEventListener('keydown', closeOnEscape)
    return () => window.removeEventListener('keydown', closeOnEscape)
  }, [onClose])

  const comingSoon = !app.view
  return createPortal(
    <div
      className="fixed inset-0 z-[100] flex items-center justify-center bg-ink/35 p-4 backdrop-blur-sm"
      onClick={onClose}
    >
      <section
        role="dialog"
        aria-modal="true"
        aria-labelledby="app-information-title"
        className="relative max-h-[88vh] w-full max-w-[570px] overflow-y-auto rounded-2xl border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] p-5 shadow-2xl sm:p-6"
        onClick={(event) => event.stopPropagation()}
      >
        <div className="pointer-events-none absolute inset-x-0 top-0 h-32 bg-gradient-to-br from-emerald-100/80 via-teal-50/60 to-transparent dark:from-emerald-900/30 dark:via-teal-900/10" aria-hidden />
        <div className="relative flex items-start justify-between gap-4">
          <div className="flex min-w-0 items-center gap-4">
            <span className={`flex h-12 w-12 shrink-0 items-center justify-center rounded-xl ${iconBackgroundClass}`}>
              <Icon size={36} strokeWidth={1.7} className={iconClass} />
            </span>
            <div className="min-w-0">
              <h2 id="app-information-title" className="font-display text-2xl leading-tight tracking-tight">{app.name}</h2>
              <span className="mt-1.5 inline-flex items-center gap-1.5 rounded-full bg-emerald-100 px-2.5 py-1 text-[11px] font-semibold text-emerald-800 dark:bg-emerald-900/50 dark:text-emerald-200">
                <Info size={12} />
                {comingSoon ? 'Coming Soon · App Information' : 'App Information'}
              </span>
            </div>
          </div>
          <button
            type="button"
            aria-label={`Close ${app.name} information`}
            onClick={onClose}
            className="shrink-0 rounded-full border border-stone-200 bg-white/80 p-2 text-stone-600 shadow-sm transition-colors hover:text-ink dark:border-white/10 dark:bg-white/5 dark:text-stone-300 dark:hover:text-white"
          >
            <X size={17} />
          </button>
        </div>

        <div className="relative mt-5">
          <div className="pointer-events-none absolute right-1 top-0 hidden h-28 w-32 items-end justify-center sm:flex" aria-hidden>
            <span className="absolute inset-3 rounded-full bg-emerald-300/30 blur-xl dark:bg-emerald-500/15" />
            <Scale size={76} strokeWidth={1.5} className="absolute top-0 text-emerald-700/35 dark:text-emerald-300/30" />
            <BookOpen size={84} strokeWidth={1.5} className="absolute bottom-0 text-teal-700/45 dark:text-teal-300/40" />
          </div>
          <div className="sm:max-w-[76%]">
            <h3 className="flex items-center gap-2 text-[15px] font-semibold">
              <Info size={16} className="shrink-0 text-emerald-600 dark:text-emerald-400" />
              What is {app.name}?
            </h3>
            <p className="mt-2 text-[13px] leading-5 text-stone-600 dark:text-stone-300">{app.information.introduction}</p>
          </div>
        </div>

        <div className="relative mt-5">
          <h3 className="flex items-center gap-2 text-[15px] font-semibold">
            <BookOpen size={16} className="shrink-0 text-violet-600 dark:text-violet-400" />
            What can you do with it?
          </h3>
          {comingSoon && (
            <p className="mt-1 text-[12px] leading-5 text-stone-500 dark:text-stone-400">
              The following describes the app’s intended purpose, not functionality available today.
            </p>
          )}
          <ul className="mt-2 space-y-2">
            {app.information.points.map((point) => (
              <li key={point} className="flex items-start gap-2.5 text-[13px] leading-5 text-stone-700 dark:text-stone-300">
                <CheckCircle2 size={16} className="mt-0.5 shrink-0 text-emerald-600 dark:text-emerald-400" />
                <span>{point}</span>
              </li>
            ))}
          </ul>
        </div>

        <div className="mt-5 flex items-start gap-3 rounded-xl border border-emerald-100 bg-emerald-50/80 p-3.5 dark:border-emerald-900/40 dark:bg-emerald-900/20">
          <Lightbulb size={21} className="mt-0.5 shrink-0 text-amber-500" />
          <div>
            <h3 className="text-[13px] font-semibold">{comingSoon ? 'Intended example use case' : 'Example Use Case'}</h3>
            <p className="mt-1 text-[12px] leading-5 text-stone-700 dark:text-stone-300">{app.information.example}</p>
          </div>
        </div>

        <div className="mt-5 flex flex-col-reverse gap-2 border-t border-stone-200 pt-4 dark:border-white/10 sm:flex-row sm:justify-end">
          <button
            type="button"
            onClick={onClose}
            className="rounded-xl border border-stone-200 bg-white px-4 py-2 text-[13px] font-medium text-stone-700 transition-colors hover:bg-stone-50 dark:border-white/10 dark:bg-white/5 dark:text-stone-200 dark:hover:bg-white/10"
          >
            Close
          </button>
          <button
            type="button"
            disabled={comingSoon}
            onClick={() => {
              if (!app.view) return
              onClose()
              onOpen(app.view)
            }}
            className="btn-brand inline-flex items-center justify-center gap-2 rounded-xl px-4 py-2 text-[13px] font-semibold text-ivory transition-colors disabled:cursor-not-allowed disabled:opacity-50"
          >
            {comingSoon ? 'Coming Soon' : 'Open App'}
            {!comingSoon && <ExternalLink size={14} />}
          </button>
        </div>
      </section>
    </div>,
    document.body,
  )
}

export default function AppsPage({ go }: { go: (view: View) => void }) {
  const [selectedApp, setSelectedApp] = useState<AppDefinition | null>(null)
  const [appFilter, setAppFilter] = useState<AppCollectionFilter>('my')
  const visibleApps = filterAppDefinitions(APP_DEFINITIONS, appFilter)

  return (
    <div className="w-full px-6 py-6 pb-10">
      <div className="mb-6 flex flex-col gap-4 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="font-display text-2xl tracking-tight">Apps</h1>
          <p className="text-meta text-stone-500 dark:text-stone-400 mt-1">Explore your legal apps and learn how each can support your work.</p>
        </div>
        <AppCollectionFilters value={appFilter} onChange={setAppFilter} />
      </div>
      <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
        {visibleApps.map((app) => {
          const Icon = app.icon
          const comingSoon = !app.view
          return (
            <article
              key={app.name}
              className={`group relative min-h-[108px] rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white/80 dark:bg-[#0a1a12]/80 p-3 pb-11 transition-colors ${
                comingSoon ? 'cursor-pointer' : 'cursor-pointer hover:border-emerald-200 hover:shadow-sm'
              }`}
            >
              <button
                type="button"
                aria-label={comingSoon ? `Learn more about ${app.name}` : `Open ${app.name}`}
                onClick={() => app.view ? go(app.view) : setSelectedApp(app)}
                className="absolute inset-0 z-0 rounded-lex-lg focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-emerald-500"
              />
              <div className="pointer-events-none relative z-10 flex items-center gap-2.5">
                <span className={`flex h-[28.8px] w-[28.8px] shrink-0 items-center justify-center rounded-lg ${app.iconBackgroundClass}`}>
                  <Icon size={19.2} strokeWidth={1.7} className={app.iconClass} />
                </span>
                <span className="min-w-0 flex-1">
                  <span className="block font-display text-[15px] leading-tight">{app.name}</span>
                  <span className="mt-1 block text-[12px] leading-4 text-stone-500 dark:text-stone-400">{app.description}</span>
                </span>
              </div>
              {comingSoon && (
                <span className="pointer-events-none absolute bottom-3 left-3 z-10 whitespace-nowrap rounded-full border border-amber-200/80 bg-transparent px-0.5 py-0.5 text-[10px] font-medium leading-none text-blue-700 dark:border-amber-800/40 dark:bg-transparent dark:text-blue-300">
                  Beta Version
                </span>
              )}
            </article>
          )
        })}
      </div>
      {selectedApp && (
        <AppInformationModal
          app={selectedApp}
          onClose={() => setSelectedApp(null)}
          onOpen={go}
        />
      )}
    </div>
  )
}
