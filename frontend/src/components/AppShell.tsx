import { useEffect, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { AnimatePresence, motion } from 'framer-motion'
import {
  MessageSquare, FlaskConical, Bot, FolderOpen, Network, LogOut, LayoutDashboard,
  PenSquare, Trash2, CreditCard, FileSearch, PenLine, Briefcase, ExternalLink, PanelTop, Search, X, BookOpen, LayoutTemplate, Plug, Menu, Scale,
} from 'lucide-react'
import { useAuth } from '../stores/auth'
import { useSession } from '../stores/session'
import { useMatter } from '../stores/matter'
import { dashboardApi, mattersApi, publicSettingsApi } from '../api/client'
import { demoMode } from '../api/demo'
import { BrandMark, ConfirmDialog, DualToneBackdrop, ThemeToggle } from './ui'
import AssistantPage from './AssistantPage'
import ResearchPage from './ResearchPage'
import AgentsPage from './AgentsPage'
import VaultPage from './VaultPage'
import GraphPage from './GraphPage'
import PlansPage from './PlansPage'
import DashboardPage from './DashboardPage'
import InteractPage from './InteractPage'
import DraftPage from './DraftPage'
import MattersPage from './MattersPage'
import CaseManagementPage from './CaseManagementPage'
import PrivateVaultPage from './PrivateVaultPage'
import CustomTabPage from './CustomTabPage'
import SearchPage from './SearchPage'
import PromptsPage from './PromptsPage'
import TemplatesPage from './TemplatesPage'
import ConnectorsPage from './ConnectorsPage'
import MatterPage from './MatterPage'
import ErrorBoundary from './ErrorBoundary'
import Toaster from './Toaster'
import ClausePet, { ClausePetToggle } from './ClausePet'

export type View = 'dashboard' | 'matters' | 'cases' | 'matter' | 'assistant' | 'interact' | 'draft' | 'research' | 'agents' | 'agentchat' | 'vault' | 'search' | 'private' | 'graph' | 'plans' | 'tab' | 'prompts' | 'templates' | 'connectors'

const NAV: { id: View; label: string; icon: React.ElementType }[] = [
  { id: 'dashboard', label: 'Dashboard', icon: LayoutDashboard },
  { id: 'matters', label: 'Workspaces', icon: Briefcase },
  { id: 'cases', label: 'Case Management', icon: Scale },
  { id: 'assistant', label: 'Knowledge', icon: MessageSquare },
  { id: 'interact', label: 'Intelligence', icon: FileSearch },
  { id: 'draft', label: 'Draft', icon: PenLine },
  { id: 'research', label: 'Research', icon: FlaskConical },
  { id: 'agents', label: 'Agents', icon: Bot },
  { id: 'prompts', label: 'Prompts', icon: BookOpen },
  { id: 'templates', label: 'Templates', icon: LayoutTemplate },
  { id: 'vault', label: 'Vault', icon: FolderOpen },
  { id: 'connectors', label: 'Connectors', icon: Plug },
  { id: 'search', label: 'Search documents', icon: Search },
  { id: 'graph', label: 'Knowledge Graph', icon: Network },
  { id: 'plans', label: 'Plans & Billing', icon: CreditCard },
]

export default function AppShell() {
  const [view, setView] = useState<View>('dashboard')
  const [vaultSection, setVaultSection] = useState<'vault' | 'private'>('vault')
  const [mobileNavOpen, setMobileNavOpen] = useState(false)
  const [chatNonce, setChatNonce] = useState(0)
  const [openMatterId, setOpenMatterId] = useState<string | null>(null)
  const currentMatterId = useMatter((s) => s.currentMatterId)
  const setCurrentMatter = useMatter((s) => s.setCurrentMatter)
  const { data: mattersList } = useQuery({ queryKey: ['matters'], queryFn: mattersApi.list })
  // Brief-only vault: an active brief always exists. When nothing
  // is chosen (or the stored pick no longer exists), the active
  // brief is the default brief — the same fallback uploads use
  // server-side. The resolution is written back to the store once
  // the list first loads; surfaces that must never be unscoped
  // (Vault, Interact) resolve the same fallback locally, so no
  // surface ever renders a "full vault".
  const defaultMatterId = mattersList?.find((m) => m.is_default)?.id ?? mattersList?.[0]?.id
  const currentIsValid = !!currentMatterId && !!mattersList?.some((m) => m.id === currentMatterId)
  const effectiveMatterId = currentIsValid
    ? currentMatterId
    : mattersList
      ? (defaultMatterId ?? null)
      : currentMatterId
  const resolvedOnce = useRef(false)
  useEffect(() => {
    if (!mattersList || resolvedOnce.current) return
    resolvedOnce.current = true
    if (effectiveMatterId && effectiveMatterId !== currentMatterId) {
      setCurrentMatter(effectiveMatterId)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mattersList])
  // A stored pick pointing at a brief that no longer exists (e.g.
  // deleted elsewhere) falls back to the default brief. A null pick
  // after load is left alone — that is Ask's in-session widening,
  // and Ask's behaviour is unchanged by the brief-only model.
  useEffect(() => {
    if (mattersList && currentMatterId && !currentIsValid && defaultMatterId) {
      setCurrentMatter(defaultMatterId)
    }
  }, [mattersList, currentMatterId, currentIsValid, defaultMatterId, setCurrentMatter])
  const { data: pubSettings } = useQuery({ queryKey: ['public-settings'], queryFn: publicSettingsApi.get })
  const [activeTabId, setActiveTabId] = useState<string | null>(null)
  // Piece 33 consent: sidebar history removals (single + clear-all)
  // ask first through the shared dialog, like every permanent delete.
  const [historyRemoval, setHistoryRemoval] = useState<string | 'all' | null>(null)
  const brand = pubSettings?.brand ?? { product_name: 'Juris Vault AI', tagline: 'Legal Research, With Memory' }
  const customTabs = pubSettings?.tabs ?? []
  const activeTab = customTabs.find((t) => t.id === activeTabId && t.kind === 'page')

  useEffect(() => {
    document.title = `${brand.product_name} — ${brand.tagline}`
  }, [brand.product_name, brand.tagline])

  function openMatter(id: string) {
    setMobileNavOpen(false)
    setOpenMatterId(id)
    setCurrentMatter(id)
    setView('matter')
  }
  const user = useAuth((s) => s.user)
  const logout = useAuth((s) => s.logout)
  const history = useSession((s) => s.history)
  const ask = useSession((s) => s.ask)
  const clearHistory = useSession((s) => s.clearHistory)
  const removeHistory = useSession((s) => s.removeHistory)
  const { data: dash } = useQuery({ queryKey: ['dashboard'], queryFn: dashboardApi.me, refetchInterval: 60_000 })

  function newChat() {
    setMobileNavOpen(false)
    setView('assistant')
    setChatNonce((n) => n + 1)
  }

  function reAsk(q: string) {
    setMobileNavOpen(false)
    setView('assistant')
    setChatNonce((n) => n + 1)
    // Let the fresh Assistant mount, then hand it the question.
    setTimeout(() => ask(q), 60)
  }

  function navigate(nextView: string) {
    setActiveTabId(null)
    if (nextView === 'private') {
      setVaultSection('private')
      setView('vault')
      return
    }
    if (nextView === 'vault') setVaultSection('vault')
    setView(nextView as View)
  }

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'n' && e.shiftKey) {
        e.preventDefault()
        newChat()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  return (
    <div className="h-screen flex relative app-wash text-ink dark:text-[#f4f2ee] overflow-hidden">
      {/* Piece 36: one glow layer fixed behind the whole app, over the
          page wash — the taste-skill page's background system. */}
      <DualToneBackdrop fixed />
      {mobileNavOpen && (
        <button
          type="button"
          aria-label="Close navigation"
          onClick={() => setMobileNavOpen(false)}
          className="fixed inset-0 z-20 bg-ink/35 backdrop-blur-[1px] md:hidden"
        />
      )}
      {/* Sidebar — transparent over the wash, hairline right border */}
      <aside className={`sidebar-raise fixed inset-y-0 left-0 z-30 flex w-64 flex-shrink-0 flex-col border-r border-stone-200 transition-transform dark:border-white/10 md:relative md:z-10 md:translate-x-0 ${
        mobileNavOpen ? 'translate-x-0' : '-translate-x-full md:translate-x-0'
      }`}>
        <div className="px-5 py-4 border-b border-stone-200 dark:border-white/10">
          <div className="flex items-center gap-3">
            <BrandMark size={36} />
            <div className="min-w-0">
              <p className="font-display text-[21px] leading-tight tracking-tight truncate">{brand.product_name}</p>
              <p className="text-[11.5px] text-stone-500 dark:text-stone-400 leading-tight mt-0.5 truncate">{brand.tagline}</p>
            </div>
          </div>
          <div className="mt-3 h-[2px] w-[44px] bg-bronze" />
          {demoMode && (
            <div role="status" title="Backend operations are simulated. Changes are temporary and will not be saved." className="mt-3 inline-flex flex-col rounded-lex border border-amber-500/30 bg-amber-50/80 px-2.5 py-1.5 text-[10px] dark:bg-amber-950/30">
              <span className="font-semibold tracking-[0.12em] text-amber-800 dark:text-amber-300">DEMO MODE</span>
              <span className="text-amber-700 dark:text-amber-200/80">Backend simulated · not saved</span>
            </div>
          )}
        </div>

        <div className="px-3 pt-4">
          <button
            onClick={newChat}
            className="w-full flex items-center gap-2.5 rounded-lex bg-ink text-ivory px-3 py-2.5 text-[14px] font-medium hover:bg-ink-900 transition-colors"
          >
            <PenSquare size={15} />
            New research
            <span className="ml-auto text-[10px] text-ivory/50 font-normal">⌘⇧N</span>
          </button>

          {/* Matter switcher: scopes Ask, Draft, Interact, Vault and
              uploads to one brief. Brief-only vault — the switcher
              only chooses WHICH brief; there is no full-vault view. */}
          <div className="mt-3">
            <p className="text-[12.5px] text-stone-400 dark:text-stone-500 font-medium px-1">Working in</p>
            <select
              value={effectiveMatterId ?? ''}
              onChange={(e) => setCurrentMatter(e.target.value)}
              className="mt-1.5 w-full rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-2 text-[13px] outline-none focus:border-stone-400"
            >
              {(mattersList ?? []).map((m) => (
                <option key={m.id} value={m.id}>{m.title}</option>
              ))}
            </select>
            {effectiveMatterId && (
              <button
                onClick={() => openMatter(effectiveMatterId)}
                className="mt-1.5 px-1 text-[12px] text-stone-500 dark:text-stone-400 hover:text-ink font-medium"
              >
                Open this workspace →
              </button>
            )}
          </div>
        </div>

        <nav className="flex-1 px-3 py-4 space-y-1 overflow-y-auto">
          {NAV.map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              onClick={() => {
                setMobileNavOpen(false)
                setActiveTabId(null)
                if (id === 'vault') setVaultSection('vault')
                setView(id)
              }}
              className={`w-full flex items-center gap-3 rounded-lex px-3 py-2 text-[14px] transition-colors active:scale-[.98] ${
                view === id || (id === 'matters' && view === 'matter') || (id === 'vault' && view === 'private')
                  ? 'bg-stone-100 dark:bg-[#122419] text-ink dark:text-[#f4f2ee] font-medium shadow-[inset_2px_0_0_var(--bronze)]'
                  : 'text-stone-600 dark:text-stone-300 hover:bg-stone-100/70 dark:hover:bg-white/5 hover:text-ink'
              }`}
            >
              <Icon size={16} strokeWidth={1.8} />
              {label}
            </button>
          ))}

          {user?.role === 'admin' && (
            <a
              href="/admin/"
              className="w-full flex items-center gap-3 rounded-lex px-3 py-2 text-[14px] text-stone-600 dark:text-stone-300 hover:bg-stone-100/70 dark:hover:bg-white/5 hover:text-ink transition-colors active:scale-[.98]"
            >
              <LayoutDashboard size={16} strokeWidth={1.8} />
              Command Center
              <span className="ml-auto text-[12px] text-stone-400 dark:text-stone-500">Admin</span>
            </a>
          )}

          {customTabs.map((t) =>
            t.kind === 'link' ? (
              <a
                key={t.id}
                href={t.url}
                target="_blank"
                rel="noreferrer"
                className="w-full flex items-center gap-3 rounded-lex px-3 py-2 text-[14px] text-stone-600 dark:text-stone-300 hover:bg-stone-100/70 dark:hover:bg-white/5 hover:text-ink transition-colors active:scale-[.98]"
              >
                <ExternalLink size={16} strokeWidth={1.8} />
                {t.label}
              </a>
            ) : (
              <button
                key={t.id}
                onClick={() => { setMobileNavOpen(false); setActiveTabId(t.id); setView('tab') }}
                className={`w-full flex items-center gap-3 rounded-lex px-3 py-2 text-[14px] transition-colors active:scale-[.98] ${
                  view === 'tab' && activeTabId === t.id
                    ? 'bg-stone-100 dark:bg-[#122419] text-ink dark:text-[#f4f2ee] font-medium shadow-[inset_2px_0_0_var(--bronze)]'
                    : 'text-stone-600 dark:text-stone-300 hover:bg-stone-100/70 dark:hover:bg-white/5 hover:text-ink'
                }`}
              >
                <PanelTop size={16} strokeWidth={1.8} />
                {t.label}
              </button>
            ),
          )}

          {history.length > 0 && (
            <div className="mt-6">
              <div className="flex items-center justify-between px-3">
                <p className="text-[12.5px] text-stone-400 dark:text-stone-500 font-medium">Recent research</p>
                <button onClick={() => setHistoryRemoval('all')} title="Clear history" className="text-stone-400 dark:text-stone-500 hover:text-ink p-0.5">
                  <Trash2 size={12} />
                </button>
              </div>
              <div className="mt-1.5 space-y-0.5">
                {history.map((h) => (
                  <div key={h} className="group relative flex items-center">
                    <button
                      onClick={() => reAsk(h)}
                      title={h}
                      className="w-full text-left rounded-lex px-3 py-1.5 pr-7 text-[13px] text-stone-600 dark:text-stone-300 hover:bg-stone-100/70 dark:hover:bg-white/5 hover:text-ink truncate transition-colors"
                    >
                      {h}
                    </button>
                    <button
                      onClick={() => setHistoryRemoval(h)}
                      title="Remove from history"
                      className="absolute right-1.5 p-0.5 rounded text-stone-400 dark:text-stone-500 hover:text-ink opacity-0 group-hover:opacity-100 focus:opacity-100 transition-opacity"
                    >
                      <X size={12} />
                    </button>
                  </div>
                ))}
              </div>
              {historyRemoval === 'all' ? (
                <ConfirmDialog
                  title="Clear your recent research history?"
                  body="Every entry in the sidebar's Recent research list will be removed permanently. Your Dashboard history and saved work are not affected."
                  confirmLabel="Clear history"
                  onConfirm={() => { clearHistory(); setHistoryRemoval(null) }}
                  onCancel={() => setHistoryRemoval(null)}
                />
              ) : historyRemoval ? (
                <ConfirmDialog
                  title="Remove this from your history?"
                  body={`"${historyRemoval}" will be removed from your Recent research list permanently.`}
                  confirmLabel="Remove permanently"
                  onConfirm={() => { removeHistory(historyRemoval); setHistoryRemoval(null) }}
                  onCancel={() => setHistoryRemoval(null)}
                />
              ) : null}
            </div>
          )}

          {dash && (
            <button
              onClick={() => { setActiveTabId(null); setView('plans') }}
              className="mt-6 mx-3 block text-left border-t border-stone-200 dark:border-white/10 px-1 pt-3 pb-1"
            >
              <span className="flex items-center justify-between">
                <span className="text-[12.5px] text-stone-400 dark:text-stone-500 font-medium">Your plan</span>
                <span className="text-[12px] text-stone-500 dark:text-stone-400">{dash.plan_name}</span>
              </span>
              <span className="block text-[19px] font-medium tabular-nums leading-tight mt-1.5">
                {Math.max(0, dash.token_quota - dash.tokens_used).toLocaleString('en-IN')}
                <span className="text-[12.5px] text-stone-500 dark:text-stone-400 font-normal"> tokens left</span>
              </span>
              <span className="block h-1.5 rounded-full bg-stone-100 dark:bg-[#122419] mt-2 overflow-hidden">
                <span
                  className={`block h-full rounded-full ${Math.round((dash.tokens_used / Math.max(1, dash.token_quota)) * 100) >= 90 ? 'bg-[#a02c2c]' : 'dual-tone-bar'}`}
                  style={{ width: `${Math.min(100, Math.round((dash.tokens_used / Math.max(1, dash.token_quota)) * 100))}%` }}
                />
              </span>
              <span className="block text-[11.5px] text-stone-400 dark:text-stone-500 mt-1.5">
                {dash.tokens_used.toLocaleString('en-IN')} of {dash.token_quota.toLocaleString('en-IN')} used this period
              </span>
            </button>
          )}
        </nav>

        <div className="border-t border-stone-200 dark:border-white/10 px-4 py-2">
          <ClausePetToggle />
        </div>

        <div className="border-t border-stone-200 dark:border-white/10 px-4 py-3.5 flex items-center justify-between">
          <div className="min-w-0">
            <p className="text-[13px] font-medium truncate">{user?.email ?? 'Signed in'}</p>
            <p className="text-[11px] text-stone-400 dark:text-stone-500">{user?.role === 'admin' ? 'Administrator' : `${brand.product_name} workspace`}</p>
          </div>
          <span className="flex items-center gap-0.5 shrink-0">
            <ThemeToggle />
            <button onClick={logout} title="Sign out" className="p-2 rounded-lex text-stone-500 dark:text-stone-400 hover:bg-stone-100 dark:hover:bg-white/10 hover:text-ink transition-colors">
              <LogOut size={16} />
            </button>
          </span>
        </div>
      </aside>

      {/* Main */}
      <main className="relative z-10 min-w-0 flex-1 overflow-y-auto pt-12 md:pt-0">
        <button
          type="button"
          onClick={() => setMobileNavOpen(true)}
          aria-label="Open navigation"
          className="fixed left-3 top-2 z-20 rounded-lex border border-stone-200 bg-white/95 p-2 text-stone-600 shadow-sm dark:border-white/10 dark:bg-[#0a1a12] dark:text-stone-300 md:hidden"
        >
          <Menu size={17} />
        </button>
        <ErrorBoundary>
          <AnimatePresence mode="wait">
            <motion.div
              key={view + (view === 'assistant' ? `:${chatNonce}` : '')}
              initial={{ opacity: 0, y: 8 }}
              animate={{ opacity: 1, y: 0 }}
              exit={{ opacity: 0, y: -6 }}
              transition={{ duration: 0.22, ease: 'easeOut' }}
            >
              {view === 'dashboard' && <DashboardPage go={(v) => navigate(v)} openMatter={openMatter} />}
              {view === 'matters' && <MattersPage open={openMatter} />}
              {view === 'cases' && <CaseManagementPage open={openMatter} />}
              {view === 'matter' && openMatterId && (
                <MatterPage matterId={openMatterId} back={() => setView('matters')} go={navigate} />
              )}
              {view === 'assistant' && (
                <AssistantPage
                  key={chatNonce}
                  go={navigate}
                />
              )}
              {view === 'interact' && (
                <InteractPage matterId={effectiveMatterId ?? undefined} go={navigate} />
              )}
              {view === 'draft' && <DraftPage go={navigate} />}
              {view === 'research' && <ResearchPage go={navigate} />}
              {view === 'agents' && <AgentsPage go={navigate} />}
              {/* Piece 89: the old standalone chat route aliases to the one-box Agents page (merged, not removed). */}
              {view === 'agentchat' && <AgentsPage go={navigate} />}
              {view === 'prompts' && <PromptsPage go={navigate} />}
              {view === 'templates' && <TemplatesPage go={navigate} />}
              {view === 'connectors' && <ConnectorsPage />}
              {view === 'vault' && (
                <>
                  <div className="px-6 pt-5">
                    <div
                      role="tablist"
                      aria-label="Vault sections"
                      className="inline-flex max-w-full flex-wrap gap-1 rounded-lex-lg border border-stone-200 bg-white/80 p-1 dark:border-white/10 dark:bg-[#0a1a12]"
                    >
                      {([
                        { id: 'vault', label: 'Vault' },
                        { id: 'private', label: 'Private Vault' },
                      ] as const).map(({ id, label }) => (
                        <button
                          key={id}
                          id={`vault-tab-${id}`}
                          type="button"
                          role="tab"
                          aria-selected={vaultSection === id}
                          onClick={() => setVaultSection(id)}
                          className={`min-h-9 rounded-lex px-4 text-[13px] font-medium transition-colors ${
                            vaultSection === id
                              ? 'bg-emerald-800 text-white shadow-sm dark:bg-emerald-700'
                              : 'text-stone-600 hover:bg-stone-100 dark:text-stone-300 dark:hover:bg-white/5'
                          }`}
                        >
                          {label}
                        </button>
                      ))}
                    </div>
                  </div>
                  <div role="tabpanel" aria-labelledby={`vault-tab-${vaultSection}`}>
                    {vaultSection === 'vault'
                      ? <VaultPage go={navigate} />
                      : <PrivateVaultPage go={navigate} />}
                  </div>
                </>
              )}
              {view === 'search' && <SearchPage go={navigate} />}
              {view === 'tab' && activeTab && <CustomTabPage tab={activeTab} />}
              {view === 'graph' && <GraphPage />}
              {view === 'plans' && <PlansPage />}
            </motion.div>
          </AnimatePresence>
        </ErrorBoundary>
      </main>
      <ClausePet
        view={view}
        go={navigate}
        askQuestion={reAsk}
        startNewChat={newChat}
      />
      <Toaster />
    </div>
  )
}
