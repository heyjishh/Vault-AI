import axios, { AxiosHeaders } from 'axios'
import type { AxiosAdapter, AxiosResponse, InternalAxiosRequestConfig } from 'axios'
import type {
  AgentChatThread, AgentChatThreadSummary, AgentChatTurn, AlertCheckResult, AutonomousRun,
  CacheStats, Citation, ChunkAug, DocMeta, DocSearchHit, DocumentInfo, EditRecord,
  ExportInfo, GraphView, IngestReport, Matter, MatterDetail, MatterMemory, MatterSummary,
  PrivateDocMeta, PublicSettings, QueryAnswer, QueryMode, ResearchReport, RunRecord,
  RunSummary, SourceDocument, Space, TimelineItem, ToolRun, VersionView, WatchView,
  WorkflowDef, WorkflowRun,
} from './types'
import type {
  ActivityEvent, ConnectorStatus, DraftResponse, InteractResponse, MyBilling, MyDashboard,
  Plan, PromptItem, RemoteFile, TemplateItem,
} from './client'

export const demoMode = import.meta.env.VITE_DEMO_MODE === 'true'

const demoDate = (daysAgo: number) => new Date(Date.now() - daysAgo * 86_400_000).toISOString()
const userId = 'demo-user-001'
const userEmail = 'demo.counsel@northstar.example'

const documents: DocumentInfo[] = [
  {
    id: 'doc-northstar-agreement', title: 'Northstar Supply Agreement - 2025',
    source_uri: 'demo://northstar/supply-agreement.pdf', chars: 18420, chunks: 12,
    chunk_ids: ['chunk-northstar-1', 'chunk-northstar-2'],
    ingested_at: demoDate(2), meta: { jurisdiction: 'India', effective_from: '2025-01-01' },
  },
  {
    id: 'doc-meridian-notice', title: 'Meridian Components - Draft Legal Notice',
    source_uri: 'demo://meridian/demand-notice.docx', chars: 9370, chunks: 7,
    chunk_ids: ['chunk-meridian-1'], ingested_at: demoDate(5),
    meta: { jurisdiction: 'India' },
  },
  {
    id: 'doc-aster-lease', title: 'Aster Properties - Commercial Lease',
    source_uri: 'demo://aster/commercial-lease.pdf', chars: 27120, chunks: 19,
    chunk_ids: ['chunk-aster-1'], ingested_at: demoDate(11),
    meta: { jurisdiction: 'India', effective_from: '2024-07-01' },
  },
  {
    id: 'doc-arbitration-note', title: 'Arbitration Clause Review Memorandum',
    source_uri: 'demo://northstar/arbitration-memo.md', chars: 6320, chunks: 5,
    chunk_ids: ['chunk-arbitration-1'], ingested_at: demoDate(18),
    meta: { jurisdiction: 'India' },
  },
]

const spaces: Space[] = [
  {
    id: 'space-commercial', name: 'Commercial & Contracts', owner_id: userId,
    members: [{ user_id: userId, email: userEmail, role: 'owner' }, { user_id: 'demo-user-002', email: 'associate@northstar.example', role: 'editor' }],
    created_at: demoDate(120), updated_at: demoDate(3),
  },
  {
    id: 'space-disputes', name: 'Disputes', owner_id: userId,
    members: [{ user_id: userId, email: userEmail, role: 'owner' }],
    created_at: demoDate(90), updated_at: demoDate(12),
  },
]

const matters: MatterSummary[] = [
  {
    id: 'matter-northstar', title: 'Northstar Supply Agreement', client: 'Northstar Components Pvt. Ltd.',
    kind: 'Commercial contract', status: 'Active',
    notes: 'Review of supply obligations, service levels, and dispute resolution terms.',
    document_ids: ['doc-northstar-agreement', 'doc-arbitration-note'], folders: [], is_default: true,
    space_id: 'space-commercial', created_by: userId, created_at: demoDate(45), updated_at: demoDate(2),
    document_count: 2, activity_count: 14,
  },
  {
    id: 'matter-meridian', title: 'Meridian Components Payment Dispute', client: 'Meridian Components Ltd.',
    kind: 'Commercial dispute', status: 'Active',
    notes: 'Prepare a factual chronology and review draft correspondence regarding delayed invoices.',
    document_ids: ['doc-meridian-notice'], folders: [], is_default: false,
    space_id: 'space-disputes', created_by: userId, created_at: demoDate(32), updated_at: demoDate(5),
    document_count: 1, activity_count: 8,
  },
  {
    id: 'matter-aster', title: 'Aster Properties Lease Review', client: 'Aster Properties LLP',
    kind: 'Real estate', status: 'On hold',
    notes: 'Commercial lease review; pending client instructions on renewal terms.',
    document_ids: ['doc-aster-lease'], folders: [], is_default: false,
    space_id: 'space-commercial', created_by: userId, created_at: demoDate(21), updated_at: demoDate(11),
    document_count: 1, activity_count: 4,
  },
]

const citations: Citation[] = [
  {
    doc_id: 'doc-northstar-agreement', doc_title: documents[0].title, chunk_id: 'chunk-northstar-1',
    ordinal: 1, score: 0.94,
    snippet: 'Disputes arising out of or in connection with this Agreement shall be referred to arbitration in accordance with the agreed procedure.',
    sentence: 'Disputes arising out of or in connection with this Agreement shall be referred to arbitration.',
    treatment: { status: 'unknown' },
  },
  {
    doc_id: 'doc-arbitration-note', doc_title: documents[3].title, chunk_id: 'chunk-arbitration-1',
    ordinal: 1, score: 0.88,
    snippet: 'The current draft identifies the seat, language, and appointment mechanism as points requiring confirmation.',
    sentence: 'The current draft identifies the seat, language, and appointment mechanism as points requiring confirmation.',
    treatment: { status: 'unknown' },
  },
]

const activity: ActivityEvent[] = [
  { id: 'activity-1', kind: 'query', title: 'Review the arbitration clause', detail: 'Northstar Supply Agreement', result_excerpt: 'The clause sets out an arbitration process; confirm the seat and appointment mechanism.', citations: 2, tokens: 1240, matter_id: 'matter-northstar', created_at: demoDate(1) },
  { id: 'activity-2', kind: 'research', title: 'Payment delay and notice requirements', detail: 'Meridian Components', result_excerpt: 'Sample research outline with issues to verify against current primary sources.', citations: 2, tokens: 2380, matter_id: 'matter-meridian', created_at: demoDate(2) },
  { id: 'activity-3', kind: 'workflow', title: 'Contract review checklist', detail: 'Northstar Supply Agreement', result_excerpt: 'Organised the review into obligations, risk flags, and follow-up questions.', citations: 2, tokens: 3110, matter_id: 'matter-northstar', created_at: demoDate(3) },
  { id: 'activity-4', kind: 'draft', title: 'Draft payment reminder notice', detail: 'Meridian Components', result_excerpt: 'Illustrative draft prepared from the matter’s sample documents.', citations: 1, tokens: 1760, matter_id: 'matter-meridian', created_at: demoDate(5) },
  { id: 'activity-5', kind: 'upload', title: 'Commercial Lease added', detail: 'Aster Properties', result_excerpt: 'Sample document indexed for this demonstration.', citations: 0, tokens: 0, matter_id: 'matter-aster', created_at: demoDate(11) },
].map((event) => ({ ...event, user_id: userId, user_email: userEmail, payload: null }))

const plans: Plan[] = [
  { id: 'free', name: 'Starter', price_inr: 0, monthly_tokens: 100_000, features: ['Core research', 'Document vault', 'Community support'] },
  { id: 'professional', name: 'Professional', price_inr: 2499, monthly_tokens: 1_000_000, features: ['Advanced research', 'Agent workflows', 'Priority support'] },
  { id: 'chambers', name: 'Chambers', price_inr: 8999, monthly_tokens: 5_000_000, features: ['Team workspaces', 'Shared vaults', 'Advanced controls'] },
]

const prompts: PromptItem[] = [
  { id: 'prompt-contract-risk', title: 'Contract risk review', body: 'Review this agreement for material obligations, risk allocation, termination rights, and open questions. Cite the source passages.', category: 'Contracts', owner_email: null, shared: true, suggested: true, created_at: demoDate(40), updated_at: demoDate(2), mine: false, starred: true },
  { id: 'prompt-case-chronology', title: 'Build a case chronology', body: 'Create a dated chronology from the supplied matter documents. Mark uncertain dates and cite each entry.', category: 'Disputes', owner_email: null, shared: true, suggested: true, created_at: demoDate(32), updated_at: demoDate(4), mine: false, starred: false },
  { id: 'prompt-client-update', title: 'Client update', body: 'Draft a concise client update distinguishing confirmed facts, pending questions, and proposed next steps.', category: 'Correspondence', owner_email: userEmail, shared: false, suggested: false, created_at: demoDate(6), updated_at: demoDate(6), mine: true, starred: true },
]

const templates: TemplateItem[] = [
  { id: 'template-notice', title: 'Payment demand notice', body: 'To: {{recipient}}\\nRe: Outstanding amount under {{agreement}}\\n\\nWe write on behalf of {{client}} regarding the amount of {{amount}} stated to be outstanding as of {{date}}. Please review the underlying records and provide a response by {{response_date}}.\\n\\nThis illustrative template requires review and completion before use.', category: 'Notices', owner_email: null, shared: true, suggested: true, created_at: demoDate(60), updated_at: demoDate(8), mine: false, starred: true },
  { id: 'template-services', title: 'Services agreement outline', body: '1. Parties and scope\\n2. Deliverables and acceptance\\n3. Fees and invoicing\\n4. Confidentiality and data handling\\n5. Term and termination\\n6. Dispute resolution\\n\\nIllustrative outline only; complete and verify for the transaction.', category: 'Agreements', owner_email: null, shared: true, suggested: true, created_at: demoDate(55), updated_at: demoDate(10), mine: false, starred: false },
  { id: 'template-petition', title: 'Petition structure checklist', body: 'Parties and jurisdiction\\nMaterial facts and dates\\nIssues for determination\\nRelief sought\\nSupporting documents\\nVerification and annexures\\n\\nIllustrative checklist; not a filing-ready document.', category: 'Pleadings', owner_email: userEmail, shared: false, suggested: false, created_at: demoDate(7), updated_at: demoDate(7), mine: true, starred: false },
]

const workflows: WorkflowDef[] = [
  { id: 'contract-review', name: 'Contract Review', description: 'Map obligations, flag review points, and prepare questions for counsel.', input_label: 'Agreement or review objective', steps: [{ id: 'extract', name: 'Extract key terms', mode: 'local' }, { id: 'risk', name: 'Identify review points', mode: 'hybrid' }, { id: 'report', name: 'Prepare review memo', mode: 'local' }] },
  { id: 'matter-chronology', name: 'Matter Chronology', description: 'Organise matter events and identify gaps in the record.', input_label: 'Matter question or scope', steps: [{ id: 'events', name: 'Collect dated events' }, { id: 'gaps', name: 'Check gaps and conflicts' }, { id: 'summary', name: 'Summarise chronology' }] },
  { id: 'due-diligence', name: 'Document Due Diligence', description: 'Review a sample document set against a diligence checklist.', input_label: 'Diligence scope', steps: [{ id: 'inventory', name: 'Inventory materials' }, { id: 'review', name: 'Review requested issues' }, { id: 'findings', name: 'Prepare findings' }] },
]

const privateDocuments: PrivateDocMeta[] = [
  { id: 'private-board-minutes', title: 'Board Minutes - Confidential', sha256: 'demo-sha256-board-minutes', chunks: 4, created_at: demoDate(8) },
  { id: 'private-client-notes', title: 'Privileged Client Conference Notes', sha256: 'demo-sha256-client-notes', chunks: 3, created_at: demoDate(3) },
]

const connectors: ConnectorStatus[] = [
  { id: 'google', name: 'Google Drive', blurb: 'Import selected files from a connected Drive account.', configured: true, connected: true, account_email: userEmail, note: 'Demo connection — sample file list only.' },
  { id: 'microsoft', name: 'OneDrive', blurb: 'Browse and import files from Microsoft OneDrive.', configured: true, connected: false, account_email: null, note: 'Demo authorization is not available.' },
  { id: 'dropbox', name: 'Dropbox', blurb: 'Import selected files from a Dropbox account.', configured: false, connected: false, account_email: null, note: 'Connector setup is simulated.' },
]

const remoteFiles: RemoteFile[] = [
  { id: 'remote-contract', name: 'Vendor Master Services Agreement.pdf', mime_type: 'application/pdf', size: 482100, modified: demoDate(4) },
  { id: 'remote-board', name: 'Quarterly Board Pack.docx', mime_type: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document', size: 218000, modified: demoDate(9) },
  { id: 'remote-policy', name: 'Data Processing Schedule.docx', mime_type: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document', size: 95500, modified: demoDate(13) },
]

const watches: WatchView[] = [
  {
    id: 'watch-northstar', owner_email: userEmail, matter_id: 'matter-northstar', kind: 'query',
    text: 'Northstar supplier dispute resolution updates', created_at: demoDate(12),
    last_checked_at: demoDate(1), seen_keys: ['demo-watch-hit-1'], unread: 1,
    hits: [{ id: 'demo-watch-hit-1', watch_id: 'watch-northstar', key: 'demo-hit-1', title: 'Sample watch result: arbitration clause review', snippet: 'Illustrative alert result generated from the demo corpus; no live monitoring occurred.', source: 'corpus', found_at: demoDate(1), read: false }],
  },
]

const threads: AgentChatThread[] = [{
  id: 'thread-contract-review', matter_id: 'matter-northstar', title: 'Supplier agreement review',
  profile: 'research', created_at: demoDate(2), updated_at: demoDate(1),
  messages: [
    { role: 'user', text: 'What should I check in the dispute resolution clause?', created_at: demoDate(2) },
    { role: 'assistant', text: 'In this sample agreement, confirm the seat, language, appointment process, and any escalation steps. This is demonstration content, not legal advice.', created_at: demoDate(2), citations },
  ],
  events: [],
}]

const edits: EditRecord[] = [{
  id: 'edit-sample-1', owner_email: userEmail, owner_id: userId, source: 'shared', kind: 'edit',
  doc_id: 'doc-northstar-agreement', root_doc_id: 'doc-northstar-agreement', doc_title: documents[0].title,
  instruction: 'Clarify the review note on appointment procedure', status: 'pending',
  edited_text: 'Confirm the appointment process and escalation sequence with the client.',
  diff: { added: ['Confirm the appointment process and escalation sequence with the client.'], removed: [] },
  run_id: 'run-demo-1', created_at: demoDate(1), chunk_count: 1,
}]

const exports: ExportInfo[] = [
  { id: 'export-review-memo', doc_id: 'doc-arbitration-note', doc_title: documents[3].title, format: 'pdf', filename: 'arbitration-review-demo.pdf' },
]

const demoState = {
  documents, matters, spaces, activity, plans, prompts, templates, workflows, privateDocuments,
  connectors, remoteFiles, watches, threads, edits, exports,
  uploads: new Map<string, { title: string; fileName: string; matterId?: string }>(),
  privateUploads: new Map<string, { title: string; fileName: string }>(),
  privateUnlocked: true,
  privateHasPassword: true,
}

function record(value: unknown): Record<string, unknown> {
  if (typeof value === 'string') {
    try { return record(JSON.parse(value) as unknown) } catch { return {} }
  }
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown>
    : {}
}

function str(value: unknown, fallback = ''): string {
  return typeof value === 'string' ? value : fallback
}

function num(value: unknown, fallback = 0): number {
  return typeof value === 'number' && Number.isFinite(value) ? value : fallback
}

function methodOf(config: InternalAxiosRequestConfig): string {
  return (config.method ?? 'get').toUpperCase()
}

function paramsOf(config: InternalAxiosRequestConfig): Record<string, unknown> {
  return record(config.params)
}

function findDocument(id: string): DocumentInfo | undefined {
  return demoState.documents.find((document) => document.id === id)
}

function matterDetail(matter: MatterSummary): MatterDetail {
  const { document_count: _documentCount, activity_count: _activityCount, ...base } = matter
  return { ...base, documents: demoState.documents.filter((doc) => matter.document_ids.includes(doc.id)) }
}

function summary(matter: Matter): MatterSummary {
  return {
    ...matter,
    document_count: matter.document_ids.length,
    activity_count: demoState.activity.filter((event) => event.matter_id === matter.id).length,
  }
}

function sampleAnswer(question: string, mode: QueryMode = 'hybrid'): QueryAnswer {
  const focus = question.trim() || 'the selected matter'
  return {
    answer: `Demo response for “${focus}”: the sample workspace materials identify review points around the written obligations, applicable dates, dispute process, and any missing supporting records. Verify each point against the governing documents and current primary sources before relying on it. No live AI inference or legal research was performed.`,
    citations, mode, verified: false, citation_audit: { checked: 2, verified: 2, stripped: 0 },
    scope_note: 'Demonstration corpus only; not a live legal research result.',
  }
}

function sampleResearch(question: string): ResearchReport {
  return {
    question,
    conclusion: 'The sample record supports a structured review, but it is insufficient to establish the parties’ position without checking the complete agreement and current primary sources. This report is illustrative demonstration data.',
    hypotheses: [
      { question: 'Does the record specify the dispute process?', prediction: 'The sample agreement contains a process requiring review.', status: 'supported', evidence: [{ claim: 'The agreement excerpt refers disputes to arbitration.', source: documents[0].title }] },
      { question: 'Are all procedural details settled?', prediction: 'The seat and appointment steps may need confirmation.', status: 'inconclusive', evidence: [{ claim: 'The review memorandum lists these as open points.', source: documents[3].title }] },
    ],
    conflicts: [{ topic: 'Procedure details', position_a: 'The agreement refers disputes to arbitration.', position_b: 'The review note flags procedural details for confirmation.' }],
    open_points: ['Confirm the complete agreement and amendments.', 'Check current law and relevant primary sources.', 'Confirm client instructions on procedural choices.'],
    citations,
  }
}

function makeDocument(title: string, fileName: string, matterId?: string): DocumentInfo {
  const id = `doc-demo-${Date.now()}`
  const item: DocumentInfo = {
    id, title: title || fileName || 'New demonstration document', source_uri: `demo://${id}`,
    chars: 2400, chunks: 2, chunk_ids: [`${id}-chunk-1`], ingested_at: new Date().toISOString(),
    meta: { jurisdiction: 'India' },
  }
  demoState.documents.unshift(item)
  const matter = demoState.matters.find((entry) => entry.id === matterId) ?? demoState.matters.find((entry) => entry.is_default)
  if (matter) matter.document_ids.unshift(id)
  demoState.matters.forEach((entry) => Object.assign(entry, summary(entry)))
  demoState.activity.unshift({
    id: `activity-${Date.now()}`, user_id: userId, user_email: userEmail, kind: 'upload',
    title: item.title, detail: 'Demonstration upload', result_excerpt: 'This document exists only in temporary browser memory.',
    citations: 0, tokens: 0, matter_id: matter?.id ?? null, created_at: item.ingested_at, payload: null,
  })
  return item
}

function answerResponse(config: InternalAxiosRequestConfig, data: unknown, status = 200): AxiosResponse<unknown> {
  return { data, status, statusText: 'OK', headers: AxiosHeaders.from({}), config }
}

const demoHandler: AxiosAdapter = async (config) => {
  const method = methodOf(config)
  const path = (config.url ?? '').replace(/^\/api\/v1/, '').split('?')[0]
  const body = record(config.data)
  const params = paramsOf(config)
  const notFound = (): never => { throw new Error(`Demo Mode has no response for ${method} ${path}; no backend request was sent.`) }

  if (path === '/dashboard/me' && method === 'GET') {
    const data: MyDashboard = {
      plan_name: 'Professional Demo', plan_id: 'professional', tokens_used: 284_600,
      token_quota: 1_000_000, period_end: demoDate(-21),
      counts: { queries: 48, researches: 12, workflows: 7, interacts: 16, drafts: 9, uploads: 6 },
      recent_activity: demoState.activity, documents: demoState.documents, corpus_documents: demoState.documents.length, corpus_chunks: 43,
    }
    return answerResponse(config, data)
  }
  if (path === '/dashboard/activity/delete-many' && method === 'POST') {
    const ids = Array.isArray(body.ids) ? body.ids : []
    const before = demoState.activity.length
    demoState.activity.splice(0, demoState.activity.length, ...demoState.activity.filter((event) => !ids.includes(event.id)))
    return answerResponse(config, { deleted: before - demoState.activity.length })
  }
  const activityMatch = path.match(/^\/dashboard\/activity\/([^/]+)$/)
  if (activityMatch && method === 'DELETE') {
    const idx = demoState.activity.findIndex((event) => event.id === activityMatch[1])
    if (idx >= 0) demoState.activity.splice(idx, 1)
    return answerResponse(config, {})
  }

  if (path === '/matters' && method === 'GET') return answerResponse(config, demoState.matters)
  if (path === '/matters' && method === 'POST') {
    const now = new Date().toISOString()
    const matter: Matter = {
      id: `matter-demo-${Date.now()}`, title: str(body.title, 'New demonstration matter'),
      client: str(body.client, 'Demo client'), kind: str(body.kind, 'General'),
      status: 'Active', notes: str(body.notes), document_ids: [], folders: [], is_default: false,
      space_id: str(body.space_id) || null, created_by: userId, created_at: now, updated_at: now,
    }
    demoState.matters.unshift(summary(matter))
    return answerResponse(config, matter)
  }
  const matterMatch = path.match(/^\/matters\/([^/]+)(?:\/(.*))?$/)
  if (matterMatch) {
    const [, id, subpath = ''] = matterMatch
    const idx = demoState.matters.findIndex((matter) => matter.id === id)
    const matter = demoState.matters[idx]
    if (subpath.endsWith('/alerts')) {
      if (method === 'GET') return answerResponse(config, { watches: demoState.watches.filter((watch) => watch.matter_id === id) })
      if (method === 'POST') {
        const watch: WatchView = { id: `watch-demo-${Date.now()}`, owner_email: userEmail, matter_id: id, kind: str(body.kind, 'query'), text: str(body.text), created_at: new Date().toISOString(), seen_keys: [], hits: [], unread: 0 }
        demoState.watches.unshift(watch)
        return answerResponse(config, watch)
      }
    }
    if (!matter) return answerResponse(config, { error: 'Matter not found in demo data.' }, 404)
    if (!subpath && method === 'GET') return answerResponse(config, matterDetail(matter))
    if (subpath === 'folders' && method === 'POST') {
      const name = str(body.name).trim()
      if (!name) return answerResponse(config, { error: 'Folder name is required.' }, 400)
      if (matter.folders.some((folder) => folder.name.toLowerCase() === name.toLowerCase())) {
        return answerResponse(config, { error: 'A folder with that name already exists.' }, 409)
      }
      matter.folders.push({ id: `folder-demo-${Date.now()}`, name, created_at: new Date().toISOString() })
      matter.updated_at = new Date().toISOString()
      return answerResponse(config, matter)
    }
    if (!subpath && method === 'PATCH') {
      Object.assign(matter, body, { updated_at: new Date().toISOString() })
      return answerResponse(config, matter)
    }
    if (!subpath && method === 'DELETE') {
      if (matter.is_default) return answerResponse(config, { error: 'The default demonstration matter cannot be deleted.' }, 400)
      demoState.matters.splice(idx, 1)
      return answerResponse(config, { deleted: true, history_removed: 0, documents_rehomed: 0 })
    }
    if (subpath === 'documents' && method === 'POST') {
      const docId = str(body.doc_id)
      if (!matter.document_ids.includes(docId)) matter.document_ids.push(docId)
      Object.assign(matter, summary(matter))
      return answerResponse(config, matter)
    }
    const detachMatch = subpath.match(/^documents\/([^/]+)$/)
    if (detachMatch && method === 'DELETE') {
      matter.document_ids = matter.document_ids.filter((docId) => docId !== detachMatch[1])
      Object.assign(matter, summary(matter))
      return answerResponse(config, {})
    }
    if (subpath === 'timeline' && method === 'GET') {
      const rows: TimelineItem[] = demoState.activity.filter((event) => event.matter_id === id).map((event) => ({
        at: event.created_at, kind: event.kind, title: event.title, detail: event.detail,
        excerpt: event.result_excerpt, citations: event.citations, tokens: event.tokens, user_email: event.user_email, id: event.id,
      }))
      return answerResponse(config, rows)
    }
    if (subpath === 'memory' && method === 'GET') {
      const docs = matter.document_ids.map(findDocument).filter((doc): doc is DocumentInfo => !!doc)
      const memory: MatterMemory = {
        document_count: docs.length, chunk_count: docs.reduce((sum, doc) => sum + doc.chunks, 0),
        entities: [{ name: matter.client, kind: 'Organisation', mentions: 8 }, { name: 'Dispute resolution', kind: 'Topic', mentions: 5 }],
        activity_count: demoState.activity.filter((event) => event.matter_id === id).length,
        last_activity_at: matter.updated_at,
      }
      return answerResponse(config, memory)
    }
    return notFound()
  }

  if (path === '/spaces' && method === 'GET') return answerResponse(config, demoState.spaces)
  if (path === '/spaces' && method === 'POST') {
    const now = new Date().toISOString()
    const space: Space = { id: `space-demo-${Date.now()}`, name: str(body.name, 'New workspace'), owner_id: userId, members: [{ user_id: userId, email: userEmail, role: 'owner' }], created_at: now, updated_at: now }
    demoState.spaces.unshift(space)
    return answerResponse(config, space)
  }
  const spaceMatch = path.match(/^\/spaces\/([^/]+)(?:\/members(?:\/([^/]+))?)?$/)
  if (spaceMatch) {
    const [, id, memberId] = spaceMatch
    const index = demoState.spaces.findIndex((space) => space.id === id)
    const space = demoState.spaces[index]
    if (!space) return answerResponse(config, { error: 'Workspace not found in demo data.' }, 404)
    if (method === 'PATCH') {
      space.name = str(body.name, space.name)
      return answerResponse(config, space)
    }
    if (memberId && method === 'DELETE') {
      space.members = space.members.filter((member) => member.user_id !== memberId)
      return answerResponse(config, space)
    }
    if (method === 'DELETE') {
      demoState.spaces.splice(index, 1)
      return answerResponse(config, {})
    }
    if (path.endsWith('/members') && method === 'POST') {
      space.members.push({ user_id: `demo-user-${Date.now()}`, email: str(body.email), role: str(body.role, 'viewer') })
      return answerResponse(config, space)
    }
    return notFound()
  }

  if (path === '/vault/documents' && method === 'GET') {
    const matterId = str(params.matter_id)
    return answerResponse(config, matterId
      ? demoState.documents.filter((doc) => demoState.matters.some((matter) => matter.id === matterId && matter.document_ids.includes(doc.id)))
      : demoState.documents)
  }
  if (path === '/vault/documents' && method === 'POST') {
    const doc = makeDocument(str(body.title), str(body.file_name), str(body.matter_id))
    const report: IngestReport = { documents: 1, chunks: doc.chunks, entities: 3, relations: 2, modal_processed: 0, doc_id: doc.id, matter_id: str(body.matter_id) || null }
    return answerResponse(config, report)
  }
  if (path === '/vault/search' && method === 'GET') {
    const query = str(params.q).toLowerCase()
    const hits: DocSearchHit[] = demoState.documents
      .filter((doc) => !query || `${doc.title} ${doc.source_uri}`.toLowerCase().includes(query) || query.split(/\s+/).some((term) => doc.title.toLowerCase().includes(term)))
      .map((doc) => ({ doc_id: doc.id, title: doc.title, matches: 2, title_match: doc.title.toLowerCase().includes(query), snippets: [`Sample passage from ${doc.title}; review the source document for context.`] }))
    return answerResponse(config, hits)
  }
  if (path === '/vault/ingest' && method === 'POST') throw new Error('External bucket ingestion is unavailable in Demo Mode; no external storage was contacted.')
  if (path === '/vault/uploads' && method === 'POST') {
    const uploadId = `upload-demo-${Date.now()}`
    demoState.uploads.set(uploadId, { title: str(body.title), fileName: str(body.file_name), matterId: str(body.matter_id) || undefined })
    return answerResponse(config, { upload_id: uploadId })
  }
  const vaultUploadMatch = path.match(/^\/vault\/uploads\/([^/]+)(?:\/parts\/\d+|\/complete)?$/)
  if (vaultUploadMatch) {
    if (path.endsWith('/complete') && method === 'POST') {
      const upload = demoState.uploads.get(vaultUploadMatch[1])
      demoState.uploads.delete(vaultUploadMatch[1])
      const doc = makeDocument(upload?.title ?? '', upload?.fileName ?? 'uploaded-demo-file', upload?.matterId)
      return answerResponse(config, { documents: 1, chunks: doc.chunks, entities: 3, relations: 2, modal_processed: 0, doc_id: doc.id, matter_id: upload?.matterId ?? null })
    }
    if (method === 'DELETE') { demoState.uploads.delete(vaultUploadMatch[1]); return answerResponse(config, {}) }
    return answerResponse(config, {})
  }
  const docMatch = path.match(/^\/vault\/documents\/([^/]+)(?:\/(.*))?$/)
  if (docMatch) {
    const [, id, subpath = ''] = docMatch
    const doc = findDocument(id)
    if (subpath === 'original' && method === 'GET') {
      if (config.responseType === 'blob') return answerResponse(config, new Blob([`Demo document preview: ${doc?.title ?? 'Sample legal document'}\n\nThis file is demonstration content only.`], { type: 'text/plain' }))
      return answerResponse(config, {})
    }
    if (subpath === 'versions' && method === 'GET') {
      const versions: VersionView[] = [{ version: 1, doc_id: id, title: doc?.title ?? 'Sample document', current: true, instruction: 'Original demo version', approver: 'Demo Counsel', receipt: 'DEMO-ONLY' }]
      return answerResponse(config, versions)
    }
    if (subpath === 'chunks' && method === 'GET') {
      const rows: ChunkAug[] = (doc?.chunk_ids ?? []).map((chunkId, index) => ({ id: chunkId, ordinal: index + 1, text_preview: `Sample excerpt from ${doc?.title ?? 'document'} for demonstration purposes.`, aug_keywords: 'agreement, review, obligations', aug_questions: 'What obligations are described?' }))
      return answerResponse(config, rows)
    }
    if (subpath === 'metadata' && method === 'PATCH' && doc) {
      doc.meta = { ...doc.meta, ...(body as DocMeta) }
      return answerResponse(config, doc)
    }
    if (!subpath && method === 'DELETE') {
      demoState.documents.splice(demoState.documents.findIndex((item) => item.id === id), 1)
      demoState.matters.forEach((matter) => {
        matter.document_ids = matter.document_ids.filter((docId) => docId !== id)
        Object.assign(matter, summary(matter))
      })
      return answerResponse(config, {})
    }
  }

  if (path === '/knowledge/query' && method === 'POST') return answerResponse(config, sampleAnswer(str(body.query), str(body.mode, 'hybrid') as QueryMode))
  if (path === '/knowledge/refine' && method === 'POST') {
    const text = str(body.text)
    return answerResponse(config, { refined: text ? `${text.trim()} Include relevant source passages, dates, and unresolved questions.` : '', terms: ['source passage', 'effective date', 'unresolved issue'] })
  }
  if (path === '/knowledge/feedback' && method === 'POST') return answerResponse(config, {})
  if (path === '/knowledge/source-document' && method === 'POST') {
    const id = str(body.doc_id) || citations.find((citation) => citation.chunk_id === body.chunk_id)?.doc_id || 'doc-northstar-agreement'
    const doc = findDocument(id)
    const source: SourceDocument = {
      title: doc?.title ?? citations.find((citation) => citation.doc_id === id)?.doc_title ?? 'Sample legal source',
      text: `DEMONSTRATION EXCERPT\\n\\n${citations.find((citation) => citation.doc_id === id)?.snippet ?? 'Illustrative source passage. Verify the complete document before relying on this excerpt.'}`,
      document_id: doc?.id ?? id,
    }
    return answerResponse(config, source)
  }
  if (path === '/knowledge/stats' && method === 'GET') return answerResponse(config, { documents: demoState.documents.length, chunks: 43, entities: 86, relations: 54 })
  if (path === '/knowledge/graph' && method === 'GET') {
    const graph: GraphView = {
      entities: [
        { name: 'Northstar Components Pvt. Ltd.', kind: 'Organisation', description: 'Sample client entity', chunk_ids: ['chunk-northstar-1'] },
        { name: 'Supply Agreement', kind: 'Document', description: 'Sample agreement record', chunk_ids: ['chunk-northstar-1'] },
        { name: 'Arbitration', kind: 'Topic', description: 'Dispute resolution topic in the sample corpus', chunk_ids: ['chunk-arbitration-1'] },
        { name: 'Meridian Components Ltd.', kind: 'Organisation', description: 'Sample client entity', chunk_ids: ['chunk-meridian-1'] },
      ],
      relations: [
        { from: 'Northstar Components Pvt. Ltd.', to: 'Supply Agreement', description: 'party to', chunk_ids: ['chunk-northstar-1'] },
        { from: 'Supply Agreement', to: 'Arbitration', description: 'contains a review topic', chunk_ids: ['chunk-arbitration-1'] },
      ],
    }
    return answerResponse(config, graph)
  }
  if (path === '/knowledge/cache-stats' && method === 'GET') {
    const stats: CacheStats = { llm: { hits: 128, misses: 36, entries: 36 }, embeddings: { hits: 92, misses: 18, entries: 18 } }
    return answerResponse(config, stats)
  }
  if (path === '/knowledge/research' && method === 'POST') return answerResponse(config, sampleResearch(str(body.query)))
  if (path === '/knowledge/interact' && method === 'POST') {
    const doc = findDocument(str(Array.isArray(body.document_ids) ? body.document_ids[0] : body.document_id)) ?? documents[0]
    const action = str(body.action, 'Summarise')
    const data: InteractResponse = {
      document_id: doc.id, document_title: doc.title, action,
      output: `DEMONSTRATION OUTPUT — ${action}\\n\\nThis sample document describes obligations and review points relevant to ${doc.title}. Confirm the complete text, dates, and defined terms before relying on this summary. No document processing or AI inference occurred.`,
      truncated: false, source: str(body.source, 'vault') as InteractResponse['source'],
      documents: [{ document_id: doc.id, document_title: doc.title, truncated: false }], citations,
    }
    return answerResponse(config, data)
  }
  if (path === '/knowledge/draft' && method === 'POST') {
    const kind = str(body.kind, 'Legal notice')
    const data: DraftResponse = {
      kind,
      draft: `DEMONSTRATION DRAFT — ${kind}\\n\\n[Date]\\n\\nTo: [Recipient]\\n\\nRe: [Matter / agreement]\\n\\nWe write on behalf of [Client] concerning [brief description of the matter]. Based on the materials currently identified, please review and respond to the points set out below:\\n\\n1. [State the relevant obligation and cite the source]\\n2. [Set out the relevant dates and supporting records]\\n3. [Specify the response or action requested]\\n\\nThis sample is not legal advice or a filing-ready document. Verify all facts, law, dates, and citations with qualified counsel before use.`,
      citations,
    }
    return answerResponse(config, data)
  }

  if (path === '/settings/public' && method === 'GET') {
    const settings: PublicSettings = { brand: { product_name: 'Juris Vault AI', tagline: 'Legal Research, With Memory' }, default_mode: 'hybrid', tabs: [] }
    return answerResponse(config, settings)
  }

  if (path === '/private-vault/status' && method === 'GET') return answerResponse(config, { has_password: demoState.privateHasPassword, unlocked: demoState.privateUnlocked, documents: demoState.privateDocuments.length })
  if (path === '/private-vault/password' && method === 'POST') {
    demoState.privateHasPassword = true
    demoState.privateUnlocked = true
    return answerResponse(config, {})
  }
  if (path === '/private-vault/unlock' && method === 'POST') { demoState.privateUnlocked = true; return answerResponse(config, {}) }
  if (path === '/private-vault/lock' && method === 'POST') { demoState.privateUnlocked = false; return answerResponse(config, {}) }
  if (path === '/private-vault/password/change' && method === 'POST') return answerResponse(config, {})
  if (path === '/private-vault/documents' && method === 'GET') return answerResponse(config, { locked: !demoState.privateUnlocked, documents: demoState.privateUnlocked ? demoState.privateDocuments : [] })
  const privateConnectorImport = path.match(/^\/private-vault\/connectors\/([^/]+)\/import$/)
  if (privateConnectorImport && method === 'POST') {
    if (!demoState.privateUnlocked) {
      return answerResponse(config, { error: 'your confidential vault is locked — unlock it first' }, 400)
    }
    const connector = demoState.connectors.find((item) => item.id === privateConnectorImport[1])
    if (!connector?.connected) {
      return answerResponse(config, { error: 'This cloud provider is not connected in the demo.' }, 400)
    }
    const fileName = str(body.name, 'Private sample document')
    const item: PrivateDocMeta = {
      id: `private-demo-${Date.now()}`,
      title: fileName.replace(/\.[^.]+$/, ''),
      sha256: `demo-${Date.now()}`,
      chunks: 2,
      created_at: new Date().toISOString(),
    }
    demoState.privateDocuments.unshift(item)
    return answerResponse(config, item)
  }
  if (path === '/private-vault/documents' && method === 'POST') {
    const item: PrivateDocMeta = { id: `private-demo-${Date.now()}`, title: str(body.title, str(body.file_name, 'Private sample document')), sha256: `demo-${Date.now()}`, chunks: 2, created_at: new Date().toISOString() }
    demoState.privateDocuments.unshift(item)
    return answerResponse(config, item)
  }
  const privateDoc = path.match(/^\/private-vault\/documents\/([^/]+)$/)
  if (privateDoc && method === 'DELETE') {
    const index = demoState.privateDocuments.findIndex((item) => item.id === privateDoc[1])
    if (index >= 0) demoState.privateDocuments.splice(index, 1)
    return answerResponse(config, {})
  }
  if (path === '/private-vault/uploads' && method === 'POST') {
    const uploadId = `private-upload-demo-${Date.now()}`
    demoState.privateUploads.set(uploadId, { title: str(body.title), fileName: str(body.file_name) })
    return answerResponse(config, { upload_id: uploadId })
  }
  const privateUploadMatch = path.match(/^\/private-vault\/uploads\/([^/]+)(?:\/parts\/\d+|\/complete)?$/)
  if (privateUploadMatch) {
    if (path.endsWith('/complete') && method === 'POST') {
      const upload = demoState.privateUploads.get(privateUploadMatch[1])
      demoState.privateUploads.delete(privateUploadMatch[1])
      const item: PrivateDocMeta = {
        id: `private-demo-${Date.now()}`, title: upload?.title || upload?.fileName || 'Uploaded private sample',
        sha256: `demo-${Date.now()}`, chunks: 2, created_at: new Date().toISOString(),
      }
      demoState.privateDocuments.unshift(item)
      return answerResponse(config, item)
    }
    if (method === 'DELETE') { demoState.privateUploads.delete(privateUploadMatch[1]); return answerResponse(config, {}) }
    return answerResponse(config, {})
  }

  if (path === '/billing/plans' && method === 'GET') return answerResponse(config, demoState.plans)
  if (path === '/billing/me' && method === 'GET') {
    const billing: MyBilling = {
      plan: plans[1], subscription: { plan_id: 'professional', status: 'active', period_start: demoDate(-9), period_end: demoDate(-21) },
      tokens_used: 284_600, token_quota: 1_000_000, llm_prompt_tokens: 168_200, llm_completion_tokens: 91_400, embedding_tokens: 25_000,
      payments: [{ id: 'payment-demo-1', order_id: 'order-demo-1', plan_id: 'professional', amount_inr: 2499, provider: 'Demo', status: 'completed', utr: 'DEMO-ONLY', created_at: demoDate(9), completed_at: demoDate(9) }],
    }
    return answerResponse(config, billing)
  }
  if (path === '/billing/checkout' && method === 'POST') return answerResponse(config, { payment_id: `payment-demo-${Date.now()}`, mode: 'demo', amount_inr: 2499, checkout_url: null })
  const paymentMatch = path.match(/^\/billing\/payments\/([^/]+)(?:\/complete-mock)?$/)
  if (paymentMatch) {
    const payment: MyBilling['payments'][number] = { id: paymentMatch[1], order_id: 'order-demo-new', plan_id: 'professional', amount_inr: 2499, provider: 'Demo', status: 'completed', utr: 'DEMO-ONLY', created_at: new Date().toISOString(), completed_at: new Date().toISOString() }
    return answerResponse(config, payment)
  }

  if (path === '/prompts' && method === 'GET') return answerResponse(config, { prompts: demoState.prompts, categories: [...new Set(demoState.prompts.map((prompt) => prompt.category))] })
  if (path === '/prompts' && method === 'POST') {
    const now = new Date().toISOString()
    const item: PromptItem = { id: `prompt-demo-${Date.now()}`, title: str(body.title), body: str(body.body), category: str(body.category, 'General'), owner_email: userEmail, shared: false, suggested: false, created_at: now, updated_at: now, mine: true, starred: false }
    demoState.prompts.unshift(item)
    return answerResponse(config, item)
  }
  const promptMatch = path.match(/^\/prompts\/([^/]+)(?:\/(star|share))?$/)
  if (promptMatch) {
    const [, id, operation] = promptMatch
    const index = demoState.prompts.findIndex((prompt) => prompt.id === id)
    const prompt = demoState.prompts[index]
    if (method === 'DELETE') { if (index >= 0) demoState.prompts.splice(index, 1); return answerResponse(config, {}) }
    if (operation === 'star' && method === 'POST' && prompt) { prompt.starred = !prompt.starred; return answerResponse(config, { active: prompt.starred }) }
    if (operation === 'share' && method === 'POST' && prompt) { prompt.shared = !prompt.shared; return answerResponse(config, { active: prompt.shared }) }
    if (method === 'PATCH' && prompt) { Object.assign(prompt, body, { updated_at: new Date().toISOString() }); return answerResponse(config, prompt) }
  }

  if (path === '/templates' && method === 'GET') return answerResponse(config, { templates: demoState.templates, categories: [...new Set(demoState.templates.map((template) => template.category))] })
  if (path === '/templates' && method === 'POST') {
    const now = new Date().toISOString()
    const item: TemplateItem = { id: `template-demo-${Date.now()}`, title: str(body.title), body: str(body.body), category: str(body.category, 'General'), owner_email: userEmail, shared: false, suggested: false, created_at: now, updated_at: now, mine: true, starred: false }
    demoState.templates.unshift(item)
    return answerResponse(config, item)
  }
  if (path === '/templates/from-document' && method === 'POST') return answerResponse(config, { title: 'Sample document template', body: 'Parties: {{party_a}} and {{party_b}}\\nPurpose: {{purpose}}\\nKey terms: {{key_terms}}\\n\\nIllustrative template structure. Review before use.', skeletonized: true })
  const templateMatch = path.match(/^\/templates\/([^/]+)(?:\/(star|share))?$/)
  if (templateMatch) {
    const [, id, operation] = templateMatch
    const index = demoState.templates.findIndex((template) => template.id === id)
    const template = demoState.templates[index]
    if (method === 'DELETE') { if (index >= 0) demoState.templates.splice(index, 1); return answerResponse(config, {}) }
    if (operation === 'star' && method === 'POST' && template) { template.starred = !template.starred; return answerResponse(config, { active: template.starred }) }
    if (operation === 'share' && method === 'POST' && template) { template.shared = !template.shared; return answerResponse(config, { active: template.shared }) }
    if (method === 'PATCH' && template) { Object.assign(template, body, { updated_at: new Date().toISOString() }); return answerResponse(config, template) }
  }

  if (path === '/connectors' && method === 'GET') return answerResponse(config, demoState.connectors)
  const connectorMatch = path.match(/^\/connectors\/([^/]+)\/(auth-url|disconnect|files|import)$/)
  if (connectorMatch) {
    const [, provider, action] = connectorMatch
    const connector = demoState.connectors.find((item) => item.id === provider)
    if (action === 'auth-url' && method === 'GET') return answerResponse(config, { url: '#demo-authorization-disabled' })
    if (action === 'disconnect' && method === 'POST' && connector) { connector.connected = false; connector.account_email = null; connector.note = 'Disconnected in this demo session.'; return answerResponse(config, {}) }
    if (action === 'files' && method === 'GET') {
      const q = str(params.q).toLowerCase()
      return answerResponse(config, demoState.remoteFiles.filter((file) => !q || file.name.toLowerCase().includes(q)))
    }
    if (action === 'import' && method === 'POST') {
      const doc = makeDocument(str(body.name, 'Imported sample file'), str(body.name), str(body.matter_id))
      return answerResponse(config, { doc_id: doc.id, chunks: doc.chunks })
    }
  }

  if (path === '/knowledge/workflows' && method === 'GET') return answerResponse(config, demoState.workflows)
  if (path === '/knowledge/workflows/run' && method === 'POST') {
    const workflow = demoState.workflows.find((entry) => entry.id === body.workflow_id) ?? demoState.workflows[0]
    const result: WorkflowRun = {
      workflow_id: workflow.id, workflow_name: workflow.name, input: str(body.input),
      steps: workflow.steps.map((step) => ({ step_id: step.id, name: step.name, findings: `Illustrative ${step.name.toLowerCase()} result based on the demonstration matter.`, citations })),
      final_report: `DEMONSTRATION WORKFLOW — ${workflow.name}\\n\\nThis example organises the provided scope into a review outline. It did not perform live research, legal analysis, or document processing.`,
      citations, stopped: 'finished', tokens_estimate: 840,
    }
    return answerResponse(config, result)
  }
  if (path === '/knowledge/agents/autonomous/plan' && method === 'POST') return answerResponse(config, { branches: [{ query: `${str(body.goal)} — review source documents`, why: 'Locate the relevant sample passages.' }, { query: `${str(body.goal)} — identify open questions`, why: 'Separate confirmed facts from follow-up items.' }] })
  if (path === '/knowledge/agents/tools/plan' && method === 'POST') return answerResponse(config, { steps: [{ action: 'search', query: str(body.goal), reason: 'Find relevant sample documents.' }, { action: 'summarise', query: str(body.goal), reason: 'Prepare a concise demonstration outline.' }] })
  if (path === '/knowledge/agents/autonomous' && method === 'POST') {
    const result: AutonomousRun = { goal: str(body.goal), final_report: 'DEMONSTRATION AGENT REPORT\\n\\nThe sample materials suggest reviewing the relevant obligations, dates, and supporting records. This is not a real agent execution or legal opinion.', citations, stopped: 'finished', tokens_estimate: 960, total_tokens: 960, steps: [] }
    return answerResponse(config, result)
  }
  if (path === '/knowledge/agents/tools/run' && method === 'POST') {
    const result: ToolRun = { goal: str(body.goal), trace: [], final_report: 'DEMONSTRATION TOOL WORKFLOW\\n\\nNo external tools were called. This sample report illustrates the result panel only.', citations, stopped: 'finished', tokens_estimate: 720, plan: Array.isArray(body.approved_plan) ? body.approved_plan as ToolRun['plan'] : [] }
    return answerResponse(config, result)
  }
  if (path === '/knowledge/agents/runs' && method === 'GET') {
    const runs: RunSummary[] = [
      { id: 'run-demo-1', kind: 'workflow', name: 'Contract Review', input: 'Review the Northstar supplier agreement', status: 'finished', steps: 3, tokens: 960, created_at: demoDate(1) },
      { id: 'run-demo-2', kind: 'autonomous', name: 'Matter Chronology', input: 'Prepare a chronology for Meridian', status: 'finished', steps: 4, tokens: 1480, created_at: demoDate(3) },
    ]
    return answerResponse(config, runs.slice(0, num(params.limit, 50)))
  }
  const runMatch = path.match(/^\/knowledge\/agents\/runs\/([^/]+)$/)
  if (runMatch && method === 'GET') {
    const run: RunRecord = { id: runMatch[1], kind: 'workflow', name: 'Contract Review', input: 'Review the sample agreement', status: 'finished', steps: 3, tokens: 960, created_at: demoDate(1), report: 'Demonstration report: review obligations, dates, and open questions.', error: null }
    return answerResponse(config, run)
  }
  if (path === '/knowledge/agents/edits' && method === 'GET') return answerResponse(config, demoState.edits.filter((edit) => !params.status || edit.status === params.status))
  if (path === '/knowledge/agents/edits/propose' && method === 'POST') {
    const doc = findDocument(str(body.doc_id)) ?? documents[0]
    const edit: EditRecord = { id: `edit-demo-${Date.now()}`, owner_email: userEmail, owner_id: userId, source: 'shared', kind: 'edit', doc_id: doc.id, root_doc_id: doc.id, doc_title: doc.title, instruction: str(body.instruction), status: 'pending', edited_text: 'Illustrative suggested revision for review.', diff: { added: ['Illustrative suggested revision for review.'], removed: [] }, created_at: new Date().toISOString() }
    demoState.edits.unshift(edit)
    return answerResponse(config, edit)
  }
  const editMatch = path.match(/^\/knowledge\/agents\/edits\/([^/]+)\/(approve|reject|download)$/)
  if (editMatch) {
    const [, id, action] = editMatch
    const edit = demoState.edits.find((item) => item.id === id)
    if (action === 'download' && method === 'GET') return answerResponse(config, new Blob([edit?.edited_text ?? 'Demo proposal'], { type: 'text/plain' }))
    if (edit && (action === 'approve' || action === 'reject') && method === 'POST') {
      edit.status = action === 'approve' ? 'approved' : 'rejected'
      edit.decided_at = new Date().toISOString()
      edit.approver = 'Demo Counsel'
      edit.receipt = 'DEMO-ONLY — no document was changed.'
      return answerResponse(config, edit)
    }
  }
  if (path === '/agent/exports' && method === 'GET') return answerResponse(config, demoState.exports)
  const exportMatch = path.match(/^\/agent\/exports\/([^/]+)\/download$/)
  if (exportMatch && method === 'GET') {
    const item = demoState.exports.find((entry) => entry.id === exportMatch[1])
    return answerResponse(config, new Blob([`Demo export: ${item?.doc_title ?? 'Sample document'}\\nNo persistent file was generated.`], { type: 'text/plain' }))
  }
  if (path === '/agent/chat/threads' && method === 'GET') {
    const list: AgentChatThreadSummary[] = demoState.threads.map((thread) => ({ id: thread.id, matter_id: thread.matter_id, title: thread.title, message_count: thread.messages.length, profile: thread.profile, updated_at: thread.updated_at }))
    return answerResponse(config, list)
  }
  if (path === '/agent/chat' && method === 'POST') {
    const thread = demoState.threads.find((entry) => entry.id === body.thread_id) ?? {
      id: `thread-demo-${Date.now()}`, matter_id: str(body.matter_id) || null, title: str(body.message, 'New demo conversation').slice(0, 60), messages: [], profile: str(body.profile, 'research'), created_at: new Date().toISOString(), updated_at: new Date().toISOString(), events: [],
    }
    if (!demoState.threads.includes(thread)) demoState.threads.unshift(thread)
    thread.messages.push({ role: 'user', text: str(body.message), created_at: new Date().toISOString() })
    const message = { role: 'assistant' as const, text: sampleAnswer(str(body.message)).answer, created_at: new Date().toISOString(), run_id: 'run-demo-chat', tokens: 240, stopped: 'finished', citations }
    thread.messages.push(message)
    thread.updated_at = new Date().toISOString()
    const turn: AgentChatTurn = { thread_id: thread.id, message, run_id: 'run-demo-chat', tokens: 240, stopped: 'finished', citations, proposals: [], exports: [] }
    return answerResponse(config, turn)
  }
  const threadMatch = path.match(/^\/agent\/chat\/threads\/([^/]+)(?:\/(fork|cancel|grants\/revoke))?$/)
  if (threadMatch) {
    const [, id, action] = threadMatch
    const thread = demoState.threads.find((item) => item.id === id)
    if (action === 'cancel' && method === 'POST') return answerResponse(config, { thread_id: id, cancel_requested: true })
    if (action === 'fork' && method === 'POST' && thread) {
      const copy: AgentChatThread = { ...thread, id: `thread-demo-${Date.now()}`, title: `${thread.title} (copy)`, messages: thread.messages.slice(0, num(body.messages, thread.messages.length)), created_at: new Date().toISOString(), updated_at: new Date().toISOString() }
      demoState.threads.unshift(copy)
      return answerResponse(config, copy)
    }
    if (action === 'grants/revoke' && method === 'POST' && thread) return answerResponse(config, { ...thread, events: [...(thread.events ?? []), { type: 'approval_grant_revoked', class: str(body.class) }] })
    if (!action && method === 'GET' && thread) return answerResponse(config, thread)
  }
  if (path === '/vault/documents' && method === 'GET' && params.private === true) return answerResponse(config, demoState.documents)

  if (path === '/alerts' || path.startsWith('/alerts/')) {
    const match = path.match(/^\/alerts\/([^/]+)(?:\/(check|read))?$/)
    if (match) {
      const [, id, action] = match
      const watch = demoState.watches.find((item) => item.id === id)
      if (method === 'DELETE') { const index = demoState.watches.findIndex((item) => item.id === id); if (index >= 0) demoState.watches.splice(index, 1); return answerResponse(config, { deleted: true }) }
      if (action === 'read' && method === 'POST' && watch) { watch.hits.forEach((hit) => { hit.read = true }); watch.unread = 0; return answerResponse(config, { read: true }) }
      if (action === 'check' && method === 'POST' && watch) {
        const result: AlertCheckResult = { baseline: false, new_hits: 0, legs_failed: [], watch }
        watch.last_checked_at = new Date().toISOString()
        return answerResponse(config, result)
      }
    }
  }

  if (/^\/connectors\/[^/]+\/auth-url$/.test(path) && method === 'GET') throw new Error('Connector authorization is disabled in Demo Mode; no external account was connected.')
  return notFound()
}

export const demoAdapter: AxiosAdapter = async (config) => {
  const response = await demoHandler(config)
  return response
}

export function attachDemoAdapter(api: ReturnType<typeof axios.create>): void {
  const networkAdapter = axios.getAdapter(api.defaults.adapter)
  api.defaults.adapter = async (config) => {
    const path = (config.url ?? '').replace(/^\/api\/v1/, '')
    if (/^\/auth(?:\/|$)/.test(path)) return networkAdapter(config)
    return demoAdapter(config)
  }
}

const shortPause = (signal?: AbortSignal) => new Promise<void>((resolve, reject) => {
  if (signal?.aborted) {
    reject(new DOMException('The operation was aborted.', 'AbortError'))
    return
  }
  const onAbort = () => {
    window.clearTimeout(timer)
    reject(new DOMException('The operation was aborted.', 'AbortError'))
  }
  const timer = window.setTimeout(() => {
    signal?.removeEventListener('abort', onAbort)
    resolve()
  }, 55)
  signal?.addEventListener('abort', onAbort, { once: true })
})

export async function simulateQueryStream(
  payload: { query: string; mode: QueryMode },
  handlers: { onStatus?: (message: string) => void; onSources?: (citations: Citation[], mode: QueryMode, verified: boolean) => void; onDelta?: (text: string) => void; onDone?: (answer: string, audit?: { checked: number; verified: number; stripped: number } | null, expansions?: string[]) => void },
  signal?: AbortSignal,
): Promise<void> {
  await shortPause(signal)
  const result = sampleAnswer(payload.query, payload.mode)
  handlers.onStatus?.('Loading demonstration response')
  handlers.onSources?.(citations, payload.mode, false)
  for (let i = 0; i < result.answer.length; i += 28) {
    await shortPause(signal)
    handlers.onDelta?.(result.answer.slice(i, i + 28))
  }
  handlers.onDone?.(result.answer, result.citation_audit, [])
}

export async function simulateInteractStream(
  payload: { document_ids: string[]; action: string; question?: string; source: string },
  handlers: { onStatus?: (message: string) => void; onSources?: (citations: Citation[]) => void; onDelta?: (text: string) => void; onDone?: (response: InteractResponse) => void },
  signal?: AbortSignal,
): Promise<void> {
  await shortPause(signal)
  handlers.onStatus?.('Preparing demonstration output')
  handlers.onSources?.(citations)
  const doc = findDocument(payload.document_ids[0]) ?? documents[0]
  const result: InteractResponse = {
    document_id: doc.id, document_title: doc.title, action: payload.action,
    output: `DEMONSTRATION OUTPUT — ${payload.action}\n\nThis sample document describes obligations and review points relevant to ${doc.title}. Confirm the complete text, dates, and defined terms before relying on this summary. No document processing or AI inference occurred.`,
    truncated: false, source: payload.source as InteractResponse['source'],
    documents: [{ document_id: doc.id, document_title: doc.title, truncated: false }], citations,
  }
  handlers.onDelta?.(result.output)
  handlers.onDone?.(result)
}

export async function simulateAgentChatStream(
  payload: { message: string; thread_id?: string; matter_id?: string; doc_ids?: string[]; profile?: string },
  handlers: { onStatus?: (message: string) => void; onSources?: (citations: Citation[]) => void; onDelta?: (text: string) => void; onDone?: (done: { thread_id: string; run_id: string; tokens: number; stopped: string; edit_ids: string[]; exports: ExportInfo[] }) => void },
  signal?: AbortSignal,
): Promise<void> {
  await shortPause(signal)
  handlers.onStatus?.('Preparing demonstration response')
  handlers.onSources?.(citations)
  const existing = demoState.threads.find((thread) => thread.id === payload.thread_id)
  const thread: AgentChatThread = existing ?? {
    id: `thread-demo-${Date.now()}`, matter_id: payload.matter_id ?? null,
    title: payload.message.slice(0, 60), profile: payload.profile ?? 'research',
    messages: [], created_at: new Date().toISOString(), updated_at: new Date().toISOString(), events: [],
  }
  if (!existing) demoState.threads.unshift(thread)
  thread.messages.push({ role: 'user', text: payload.message, created_at: new Date().toISOString() })
  const message: AgentChatTurn['message'] = {
    role: 'assistant', text: sampleAnswer(payload.message).answer, created_at: new Date().toISOString(),
    run_id: 'run-demo-chat', tokens: 240, stopped: 'finished', citations,
  }
  thread.messages.push(message)
  thread.updated_at = new Date().toISOString()
  const turn: AgentChatTurn = { thread_id: thread.id, message, run_id: 'run-demo-chat', tokens: 240, stopped: 'finished', citations, proposals: [], exports: [] }
  for (let i = 0; i < turn.message.text.length; i += 28) {
    await shortPause(signal)
    handlers.onDelta?.(turn.message.text.slice(i, i + 28))
  }
  handlers.onDone?.({ thread_id: turn.thread_id, run_id: turn.run_id, tokens: turn.tokens, stopped: turn.stopped, edit_ids: [], exports: [] })
}
