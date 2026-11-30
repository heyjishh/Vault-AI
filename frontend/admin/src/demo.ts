import axios, { AxiosHeaders } from 'axios'
import type { AxiosAdapter, AxiosResponse, InternalAxiosRequestConfig } from 'axios'
import type {
  ActivityEvent, AdminInsights, AdminUser, AnnotationRecord, BillingOverview, BillingPayment,
  BillingSettings, CacheStats, CorpusStats, DocInfo, GoldenRule, GoldenRunResult,
  HitTestReport, Me, PanelSettings, RetrievalStatus, UserDataReceipt, UserDataSummary,
  WorkflowDef,
} from './api'

export const adminDemoMode = import.meta.env.VITE_DEMO_MODE === 'true'

const ago = (days: number) => new Date(Date.now() - days * 86_400_000).toISOString()
const users: AdminUser[] = [
  { id: 'demo-user-001', email: 'demo.counsel@northstar.example', role: 'user', created_at: ago(180) },
  { id: 'demo-user-002', email: 'associate@northstar.example', role: 'user', created_at: ago(92) },
  { id: 'demo-admin-001', email: 'admin@northstar.example', role: 'admin', created_at: ago(365) },
]
const docs: DocInfo[] = [
  { id: 'doc-northstar-agreement', title: 'Northstar Supply Agreement - 2025', source_uri: 'demo://northstar/supply-agreement.pdf', chars: 18420, chunks: 12, ingested_at: ago(2) },
  { id: 'doc-meridian-notice', title: 'Meridian Components - Draft Legal Notice', source_uri: 'demo://meridian/demand-notice.docx', chars: 9370, chunks: 7, ingested_at: ago(5) },
  { id: 'doc-aster-lease', title: 'Aster Properties - Commercial Lease', source_uri: 'demo://aster/commercial-lease.pdf', chars: 27120, chunks: 19, ingested_at: ago(11) },
  { id: 'doc-arbitration-note', title: 'Arbitration Clause Review Memorandum', source_uri: 'demo://northstar/arbitration-memo.md', chars: 6320, chunks: 5, ingested_at: ago(18) },
]
const events: ActivityEvent[] = [
  { id: 'demo-event-1', user_id: users[0].id, user_email: users[0].email, kind: 'query', title: 'Review the arbitration clause', detail: 'Northstar Supply Agreement', result_excerpt: 'Sample response with review points and source citations.', citations: 2, tokens: 1240, created_at: ago(1) },
  { id: 'demo-event-2', user_id: users[1].id, user_email: users[1].email, kind: 'research', title: 'Payment delay and notice requirements', detail: 'Meridian Components', result_excerpt: 'Illustrative research outline requiring primary-source verification.', citations: 2, tokens: 2380, created_at: ago(2) },
  { id: 'demo-event-3', user_id: users[0].id, user_email: users[0].email, kind: 'workflow', title: 'Contract review checklist', detail: 'Northstar Supply Agreement', result_excerpt: 'Demonstration workflow output only.', citations: 2, tokens: 3110, created_at: ago(3) },
]
const goldenRules: GoldenRule[] = [
  { id: 'golden-1', question: 'What does the sample dispute clause require?', expected_terms: ['arbitration', 'appointment'], expected_sources: ['Northstar Supply Agreement'], notes: 'Demo rule — not a legal benchmark.', source: 'manual', created_at: ago(20), last_result: { passed: true, missing_terms: [], missing_sources: [], answer_excerpt: 'The sample clause refers disputes to arbitration; confirm appointment details.', citations: 2, ran_at: ago(1) } },
  { id: 'golden-2', question: 'Which payment records remain outstanding?', expected_terms: ['invoice', 'date'], expected_sources: ['Meridian Components'], notes: 'Verify against the complete matter record.', source: 'manual', created_at: ago(12), last_result: null },
]
const annotations: AnnotationRecord[] = [
  { id: 'annotation-1', question: 'What are the review points in the arbitration clause?', answer: 'Sample review points include the seat, language, appointment method, and escalation sequence. Confirm against the complete agreement.', citations: [{ doc_id: docs[0].id, doc_title: docs[0].title, chunk_id: 'chunk-northstar-1', ordinal: 1, score: 0.94, snippet: 'Disputes arising out of or in connection with this Agreement shall be referred to arbitration.' }], scope_doc_ids: [docs[0].id], corpus_fp: 'demo-corpus', source: 'manual', created_by: users[2].email, created_at: ago(6), enabled: true },
]
const plans: WorkflowDef[] = [
  { id: 'contract-review', name: 'Contract Review', description: 'Map obligations and review points.', steps: [{ id: 'extract', name: 'Extract key terms' }, { id: 'review', name: 'Identify review points' }, { id: 'report', name: 'Prepare memo' }] },
  { id: 'matter-chronology', name: 'Matter Chronology', description: 'Organise events and identify gaps.', steps: [{ id: 'events', name: 'Collect dated events' }, { id: 'gaps', name: 'Check gaps' }] },
]
const defaults: Record<string, string> = { ask: 'Answer from the provided demonstration documents and cite each source.', draft: 'Prepare an illustrative draft and identify assumptions.', research: 'Separate supported findings from open questions.' }
const initialSettings: PanelSettings = {
  default_mode: 'hybrid', prompts: { ask: defaults.ask, draft: defaults.draft, research_frame: defaults.research },
  llm_model: 'Demo model (not connected)', embedding_model: 'Demo embeddings (not connected)',
  brand: { product_name: 'Juris Vault AI', tagline: 'Legal Research, With Memory' }, tabs: [],
}
let settings: PanelSettings = initialSettings
let billingSettings: BillingSettings = { provider: 'demo', youpi_base_url: 'https://payments.example.invalid', youpi_merchant_id: 'DEMO-MERCHANT', webhook_secret_set: false }

function record(value: unknown): Record<string, unknown> {
  if (typeof value === 'string') {
    try { return record(JSON.parse(value) as unknown) } catch { return {} }
  }
  return value !== null && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, unknown> : {}
}
function string(value: unknown, fallback = ''): string { return typeof value === 'string' ? value : fallback }
function response(config: InternalAxiosRequestConfig, data: unknown, status = 200): AxiosResponse<unknown> {
  return { data, status, statusText: 'OK', headers: AxiosHeaders.from({}), config }
}
function sampleInsight(): AdminInsights {
  const series_14d = Array.from({ length: 14 }, (_, i) => ({ date: ago(13 - i).slice(0, 10), events: 8 + (i % 5), tokens: 4200 + (i % 4) * 950 }))
  const per_user = users.map((user, i) => ({ user_id: user.id, email: user.email, role: user.role, plan_name: i === 2 ? 'Chambers' : 'Professional', events: 38 - i * 7, queries: 19 - i * 3, researches: 7 - i, tokens_activity: 284600 - i * 34000, tokens_billed: 284600 - i * 34000, token_quota: 1_000_000, spent_inr: 2499, last_active: ago(i + 1) }))
  return {
    total_users: users.length, total_events: events.length, total_queries: 48, total_tokens_billed: 624_200,
    documents: docs.length, chunks: 43, mrr_inr: 7497, collected_inr: 22491, active_subscriptions: 3,
    series_14d, plan_distribution: [{ plan: 'Professional', users: 2 }, { plan: 'Chambers', users: 1 }],
    per_user, top_queries: [{ question: 'Review the arbitration clause', count: 8, last_asked: ago(1) }, { question: 'Summarise the payment dispute record', count: 5, last_asked: ago(2) }],
    recent_activity: events,
  }
}

const adminHandler: AxiosAdapter = async (config) => {
  const method = (config.method ?? 'get').toUpperCase()
  const path = (config.url ?? '').replace(/^\/api\/v1/, '').split('?')[0]
  const body = record(config.data)
  const missing = (): never => { throw new Error(`Demo Mode has no response for ${method} ${path}; no backend request was sent.`) }

  if (path === '/admin/users' && method === 'GET') return response(config, users)
  const userPath = path.match(/^\/admin\/users\/([^/]+)(?:\/(role|data))?$/)
  if (userPath) {
    const [, id, action] = userPath
    const index = users.findIndex((user) => user.id === id)
    const user = users[index]
    if (action === 'role' && method === 'POST' && user) { user.role = string(body.role, user.role); return response(config, user) }
    if (action === 'data' && method === 'GET') {
      const summary: UserDataSummary = { user_id: id, email: user?.email ?? 'sample.user@example.invalid', documents: id === users[0].id ? 2 : 1, history_entries: 4 }
      return response(config, summary)
    }
    if (action === 'data' && method === 'DELETE') {
      const receipt: UserDataReceipt = { user_id: id, email: user?.email ?? 'sample.user@example.invalid', documents_removed: 2, chunks_removed: 10, brief_filings_removed: 1, history_entries_removed: 4 }
      return response(config, receipt)
    }
    if (!action && method === 'DELETE') { if (index >= 0) users.splice(index, 1); return response(config, {}) }
  }

  if (path === '/knowledge/stats' && method === 'GET') {
    const stats: CorpusStats = { documents: docs.length, chunks: 43, entities: 86, relations: 54 }
    return response(config, stats)
  }
  if (path === '/knowledge/cache-stats' && method === 'GET') {
    const cache: CacheStats = { llm: { hits: 128, misses: 36, entries: 36 }, embeddings: { hits: 92, misses: 18, entries: 18 }, answers: { hits: 41, misses: 24, entries: 24 } }
    return response(config, cache)
  }
  if (path === '/vault/documents' && method === 'GET') return response(config, docs)
  if (path === '/vault/documents' && method === 'DELETE') return response(config, {})
  if (/^\/vault\/documents\/[^/]+$/.test(path) && method === 'DELETE') {
    const id = path.split('/').pop()
    const index = docs.findIndex((doc) => doc.id === id)
    if (index >= 0) docs.splice(index, 1)
    return response(config, {})
  }
  if (path === '/vault/ingest' && method === 'POST') throw new Error('External bucket ingestion is unavailable in Demo Mode; no external storage was contacted.')
  if (path === '/knowledge/workflows' && method === 'GET') return response(config, plans)
  if (path === '/admin/billing/overview' && method === 'GET') {
    const billing: BillingOverview = {
      total_users: users.length, active_subscriptions: 3, mrr_inr: 7497, collected_inr: 22491, payments_count: 7,
      users: users.map((user, i) => ({ user_id: user.id, email: user.email, role: user.role, plan_id: i === 2 ? 'chambers' : 'professional', plan_name: i === 2 ? 'Chambers' : 'Professional', subscription_status: 'active', period_end: ago(-20), tokens_used: 284600 - i * 34000, token_quota: 1_000_000, spent_inr: 2499 })),
      recent_payments: [{ id: 'payment-demo-admin', order_id: 'order-demo-admin', user_email: users[0].email, plan_id: 'professional', amount_inr: 2499, provider: 'Demo', status: 'completed', utr: 'DEMO-ONLY', created_at: ago(3), completed_at: ago(3) }],
    }
    return response(config, billing)
  }
  if (path === '/admin/billing/settings' && method === 'GET') return response(config, billingSettings)
  if (path === '/admin/billing/settings' && method === 'PUT') {
    billingSettings = { ...billingSettings, provider: string(body.provider, billingSettings.provider), youpi_base_url: string(body.youpi_base_url, billingSettings.youpi_base_url), youpi_merchant_id: string(body.youpi_merchant_id, billingSettings.youpi_merchant_id), webhook_secret_set: Boolean(body.youpi_webhook_secret) || billingSettings.webhook_secret_set }
    return response(config, billingSettings)
  }
  if (path === '/admin/insights' && method === 'GET') return response(config, sampleInsight())
  const activityMatch = path.match(/^\/admin\/insights\/users\/([^/]+)\/activity$/)
  if (activityMatch && method === 'GET') return response(config, events.filter((event) => event.user_id === activityMatch[1]))
  if (path === '/admin/golden/rules' && method === 'GET') return response(config, { rules: goldenRules, last_run: { ran_at: ago(1), total: 2, passed: 1 } })
  if (path === '/admin/golden/rules' && method === 'POST') {
    const rule: GoldenRule = { id: `golden-demo-${Date.now()}`, question: string(body.question), expected_terms: Array.isArray(body.expected_terms) ? body.expected_terms as string[] : [], expected_sources: Array.isArray(body.expected_sources) ? body.expected_sources as string[] : [], notes: string(body.notes), source: 'manual', created_at: new Date().toISOString(), last_result: null }
    goldenRules.unshift(rule)
    return response(config, rule)
  }
  if (path === '/admin/golden/rules/from-activity' && method === 'POST') {
    const event = events.find((item) => item.id === body.activity_id) ?? events[0]
    const rule: GoldenRule = { id: `golden-demo-${Date.now()}`, question: event.title, expected_terms: ['sample', 'source'], expected_sources: [event.detail], notes: 'Created from sample activity.', source: 'activity', created_at: new Date().toISOString(), last_result: null }
    goldenRules.unshift(rule)
    return response(config, rule)
  }
  if (path === '/admin/golden/run' && method === 'POST') {
    const ran_at = new Date().toISOString()
    const result: GoldenRunResult = { ran_at, total: goldenRules.length, passed: goldenRules.filter((rule) => rule.last_result?.passed).length, results: goldenRules.map((rule) => ({ rule_id: rule.id, question: rule.question, result: rule.last_result ?? { passed: true, missing_terms: [], missing_sources: [], answer_excerpt: 'Illustrative demo check; no live corpus evaluation occurred.', citations: 1, ran_at } })) }
    return response(config, result)
  }
  const goldenMatch = path.match(/^\/admin\/golden\/rules\/([^/]+)$/)
  if (goldenMatch) {
    const index = goldenRules.findIndex((rule) => rule.id === goldenMatch[1])
    if (method === 'DELETE') { if (index >= 0) goldenRules.splice(index, 1); return response(config, {}) }
    if (method === 'PUT' && index >= 0) { Object.assign(goldenRules[index], body); return response(config, goldenRules[index]) }
  }
  if (path === '/admin/hit-test' && method === 'POST') {
    const report: HitTestReport = { question: string(body.question), stages: [{ name: 'Demonstration corpus', hits: docs.slice(0, 3).map((doc, index) => ({ chunk_id: `${doc.id}-chunk-1`, doc_id: doc.id, doc_title: doc.title, score: 0.94 - index * 0.08, snippet: `Sample passage from ${doc.title}; verify the full source.`, is_child: false })) }] }
    return response(config, report)
  }
  if (path === '/admin/retrieval-status' && method === 'GET') {
    const status: RetrievalStatus = { vector_store: 'Demo fixtures', fusion: 'Simulated', statute_boost: 'Not connected', bm25_engine: 'Sample', bm25_enabled: true, parent_child: true, augmentation: true, hyperedges: false, hyde: false, late_interaction: false, retrieval_cache: false, semantic_cache: false, mcp_enabled: false }
    return response(config, status)
  }
  if (path === '/admin/mcp' && method === 'GET') return response(config, { enabled: false, endpoint: 'Demo only', transport: 'Not connected', protocol_version: 'N/A', tools: [] })
  if (path === '/admin/annotations' && method === 'GET') return response(config, { annotations, current_corpus_fp: 'demo-corpus' })
  if (path === '/admin/annotations' && method === 'POST') {
    const annotation: AnnotationRecord = { id: `annotation-demo-${Date.now()}`, question: string(body.question), answer: string(body.answer), citations: [], scope_doc_ids: null, corpus_fp: 'demo-corpus', source: 'manual', created_by: 'admin@northstar.example', created_at: new Date().toISOString(), enabled: true }
    annotations.unshift(annotation)
    return response(config, annotation)
  }
  if (path === '/admin/annotations/from-activity' && method === 'POST') {
    const event = events.find((item) => item.id === body.activity_id) ?? events[0]
    const annotation: AnnotationRecord = { id: `annotation-demo-${Date.now()}`, question: event.title, answer: string(body.answer, event.result_excerpt), citations: [], scope_doc_ids: null, corpus_fp: 'demo-corpus', source: 'activity', created_by: 'admin@northstar.example', created_at: new Date().toISOString(), enabled: true }
    annotations.unshift(annotation)
    return response(config, annotation)
  }
  const annotationMatch = path.match(/^\/admin\/annotations\/([^/]+)(?:\/toggle)?$/)
  if (annotationMatch) {
    const index = annotations.findIndex((item) => item.id === annotationMatch[1])
    if (method === 'DELETE') { if (index >= 0) annotations.splice(index, 1); return response(config, {}) }
    if (path.endsWith('/toggle') && method === 'POST' && index >= 0) { annotations[index].enabled = Boolean(body.enabled); return response(config, {}) }
  }
  if (path === '/admin/settings' && method === 'GET') return response(config, { settings, defaults, agent_workflows: plans.map((workflow) => ({ id: workflow.id, name: workflow.name, report_instruction: 'Prepare a demonstration report with sample citations.' })), effective: { llm_model: 'Demo model (not connected)', embedding_model: 'Demo embeddings (not connected)', default_mode: settings.default_mode, prompts_active: { ask: true, draft: true, research: true } } })
  if (path === '/admin/settings' && method === 'PUT') {
    settings = { ...settings, ...(body as Partial<PanelSettings>) }
    return response(config, { ok: true, settings })
  }
  return missing()
}

export const adminDemoAdapter: AxiosAdapter = (config) => adminHandler(config)

export function attachAdminDemoAdapter(api: ReturnType<typeof axios.create>): void {
  const networkAdapter = axios.getAdapter(api.defaults.adapter)
  api.defaults.adapter = async (config) => {
    const path = (config.url ?? '').replace(/^\/api\/v1/, '')
    if (/^\/auth(?:\/|$)/.test(path)) return networkAdapter(config)
    return adminDemoAdapter(config)
  }
}
