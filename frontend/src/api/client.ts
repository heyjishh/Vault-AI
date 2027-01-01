import axios, { AxiosError, InternalAxiosRequestConfig } from 'axios'
import type {
  AuthResponse, CacheStats, ChunkAug, Citation, CitationAudit, CitationTreatment, CorpusStats, DocMeta, DocSearchHit, DocumentInfo, GraphView, Space,
  IngestReport, Matter, MatterDetail, MatterMemory, MatterSummary, PrivateDocMeta, PublicSettings,
  QueryAnswer, QueryMode, ResearchReport, SourceDocument, TimelineItem, TokenPair,
  WorkflowDef, WorkflowRun, AutonomousRun, PlanBranch, PlannedStep, RunRecord, RunSummary, ToolRun,
  EditRecord, VersionView,
  AgentApproval, AgentChatThread, AgentChatThreadSummary, AgentChatTurn, ExportInfo, PassageDiff,
  AlertCheckResult, WatchView, CaseCalendar, CaseReminder, CaseSummary, CaseTask, Client, Hearing, HearingProposal, ReportsView, WorkloadView,
  FeeEntry, InvoiceView, OutstandingView, SpaceActivity,
  CnrDetect, Court, CourtBench, CourtCaseDetail, CourtCaseSearchResponse, CourtCaseType, CourtFamily,
  CourtAlert, CourtCaseAnalysis, CourtHearingProposal, CourtImportInput, CourtLookupInput,
} from './types'
import {
  attachDemoAdapter, demoMode, simulateAgentChatStream, simulateInteractStream, simulateQueryStream,
} from './demo'

const ACCESS_KEY = 'jurisvault.access'
const REFRESH_KEY = 'jurisvault.refresh'

export const tokens = {
  get access(): string | null { return localStorage.getItem(ACCESS_KEY) },
  get refresh(): string | null { return localStorage.getItem(REFRESH_KEY) },
  save(pair: TokenPair) {
    localStorage.setItem(ACCESS_KEY, pair.access_token)
    localStorage.setItem(REFRESH_KEY, pair.refresh_token)
  },
  clear() {
    localStorage.removeItem(ACCESS_KEY)
    localStorage.removeItem(REFRESH_KEY)
  },
}

export const api = axios.create({ baseURL: '/api/v1' })
if (demoMode) attachDemoAdapter(api)

api.interceptors.request.use((config: InternalAxiosRequestConfig) => {
  const t = tokens.access
  if (t) config.headers.Authorization = `Bearer ${t}`
  return config
})

let refreshing: Promise<string | null> | null = null

api.interceptors.response.use(
  (r) => r,
  async (error: AxiosError) => {
    const original = error.config as (InternalAxiosRequestConfig & { _retried?: boolean }) | undefined
    if (error.response?.status === 401 && original && !original._retried && tokens.refresh) {
      original._retried = true
      try {
        refreshing = refreshing ?? axios
          .post<{ } & TokenPair>('/api/v1/auth/refresh', { refresh_token: tokens.refresh })
          .then((r) => { tokens.save(r.data); return r.data.access_token })
          .finally(() => { refreshing = null })
        const access = await refreshing
        if (access) {
          original.headers.Authorization = `Bearer ${access}`
          return api(original)
        }
      } catch {
        tokens.clear()
        window.location.reload()
      }
    }
    return Promise.reject(error)
  },
)

function err(e: unknown): string {
  if (axios.isAxiosError(e)) {
    const d = e.response?.data as { error?: string; message?: string } | undefined
    return d?.error ?? d?.message ?? e.message
  }
  return String(e)
}

/** The server has no retained original for this document (it was
 *  uploaded before originals were kept). Distinguished from real
 *  failures so the UI can fall back to the extracted text. */
export class OriginalNotRetainedError extends Error {
  constructor() {
    super('original file not retained for this document')
    this.name = 'OriginalNotRetainedError'
  }
}

export function isOriginalNotRetained(e: unknown): boolean {
  return e instanceof OriginalNotRetainedError
    || (e instanceof Error && e.message === 'original file not retained for this document')
}

export const authApi = {
  async register(email: string, password: string): Promise<AuthResponse> {
    try { const r = await api.post<AuthResponse>('/auth/register', { email, password }); return r.data }
    catch (e) { throw new Error(err(e)) }
  },
  async login(email: string, password: string): Promise<AuthResponse> {
    try { const r = await api.post<AuthResponse>('/auth/login', { email, password }); return r.data }
    catch (e) { throw new Error(err(e)) }
  },
  async me(): Promise<import('./types').UserView> {
    const r = await api.get<import('./types').UserView>('/auth/me'); return r.data
  },
  // Revoke the refresh token server-side (fire-and-forget: local
  // sign-out must not wait on the network).
  logout(): void {
    const refresh = tokens.refresh
    if (refresh && !demoMode) void axios.post('/api/v1/auth/logout', { refresh_token: refresh }).catch(() => {})
  },
}

export const ragApi = {
  async query(q: string, mode: QueryMode, top_k: number, web: boolean, web_results = 3, matter_id?: string, priv?: boolean, brief_vault?: boolean, refine_terms?: string[]): Promise<QueryAnswer> {
    try {
      const r = await api.post<QueryAnswer>('/knowledge/query', { query: q, mode, top_k, web, web_results, matter_id, private: priv || undefined, brief_vault: brief_vault || undefined, refine_terms: refine_terms?.length ? refine_terms : undefined })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 13: refine a prompt the user wrote — a visible rewrite
   * plus retrieval terms. Only ever called on the user's click. */
  async refine(text: string, surface: string): Promise<{ refined: string; terms: string[] }> {
    try {
      const r = await api.post<{ refined: string; terms: string[] }>('/knowledge/refine', { text, surface })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async voteFeedback(question: string, answer: string, vote: 'up' | 'down'): Promise<void> {
    try {
      await api.post('/knowledge/feedback', { question, answer, vote })
    } catch (e) { throw new Error(err(e)) }
  },
  async sourceDocument(body: { source_url?: string; chunk_id?: string; doc_id?: string }): Promise<SourceDocument> {
    try {
      const r = await api.post<SourceDocument>('/knowledge/source-document', body)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 29: the ORIGINAL uploaded file behind a document, as a
   *  Blob (the endpoint needs the auth header, so a plain link can't
   *  fetch it). Documents ingested before originals were retained
   *  have none — that 404 surfaces as OriginalNotRetainedError so
   *  callers can explain instead of dead-ending. */
  async originalDocument(id: string): Promise<Blob> {
    try {
      const r = await api.get<Blob>(`/vault/documents/${id}/original`, { responseType: 'blob' })
      return r.data
    } catch (e) {
      if (axios.isAxiosError(e) && e.response?.status === 404) throw new OriginalNotRetainedError()
      throw new Error(err(e))
    }
  },
  async research(query: string, web: boolean, refine_terms?: string[]): Promise<ResearchReport> {
    try { const r = await api.post<ResearchReport>('/knowledge/research', { query, web, refine_terms: refine_terms?.length ? refine_terms : undefined }); return r.data }
    catch (e) { throw new Error(err(e)) }
  },
  async stats(): Promise<CorpusStats> {
    const r = await api.get<CorpusStats>('/knowledge/stats'); return r.data
  },
  async graph(): Promise<GraphView> {
    const r = await api.get<GraphView>('/knowledge/graph'); return r.data
  },
  async cacheStats(): Promise<CacheStats> {
    const r = await api.get<CacheStats>('/knowledge/cache-stats'); return r.data
  },
  async runAutonomous(goal: string, matter_id?: string, max_steps?: number, refine_terms?: string[], opts?: { max_tokens?: number; approved_branches?: PlanBranch[] }): Promise<AutonomousRun> {
    try {
      const r = await api.post<AutonomousRun>('/knowledge/agents/autonomous', { goal, matter_id: matter_id ?? null, max_steps: max_steps ?? null, refine_terms: refine_terms?.length ? refine_terms : undefined, max_tokens: opts?.max_tokens ?? null, approved_branches: opts?.approved_branches?.length ? opts.approved_branches : undefined })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async planAutonomous(goal: string, matter_id?: string): Promise<{ branches: PlanBranch[] }> {
    try {
      const r = await api.post<{ branches: PlanBranch[] }>('/knowledge/agents/autonomous/plan', { goal, matter_id: matter_id ?? null })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 84: draft a plan for a tool-agent run (Piece 80 planner). */
  async planToolAgent(goal: string, matter_id?: string): Promise<{ steps: PlannedStep[] }> {
    try {
      const r = await api.post<{ steps: PlannedStep[] }>('/knowledge/agents/tools/plan', { goal, matter_id: matter_id ?? null })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 84: run the tool-use agent (schema-checked tool loop). */
  async runToolAgent(goal: string, matter_id?: string, opts?: { max_steps?: number; max_tokens?: number; approved_plan?: PlannedStep[] }): Promise<ToolRun> {
    try {
      const r = await api.post<ToolRun>('/knowledge/agents/tools/run', { goal, matter_id: matter_id ?? null, max_steps: opts?.max_steps ?? null, max_tokens: opts?.max_tokens ?? null, approved_plan: opts?.approved_plan?.length ? opts.approved_plan : undefined })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 85: propose a document edit (runs the edit pass; writes nothing back). */
  async proposeEdit(doc_id: string, instruction: string, priv = false): Promise<EditRecord> {
    try {
      const r = await api.post<EditRecord>('/knowledge/agents/edits/propose', { doc_id, instruction, private: priv })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 85: the caller's edit proposals, optionally by status. */
  async listEdits(status?: string): Promise<EditRecord[]> {
    const r = await api.get<EditRecord[]>('/knowledge/agents/edits', { params: status ? { status } : {} }); return r.data
  },
  /** Piece 85: approve a pending edit — writes back a new version.
   *  Piece 93: `grant` + `threadId` record a per-thread "don't ask
   *  again" approval grant for the proposal's class. */
  async approveEdit(id: string, opts?: { grant?: boolean; threadId?: string }): Promise<EditRecord> {
    try {
      const r = await api.post<EditRecord>(`/knowledge/agents/edits/${id}/approve`, {
        grant: opts?.grant ?? false,
        thread_id: opts?.threadId,
      })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 93: download a PENDING proposal's document from its
   *  approval card — original format, Word, RTF or PDF (server
   *  endpoint; the proposal text lives server-side). */
  async downloadEditProposal(id: string, format: 'original' | 'docx' | 'rtf' | 'pdf'): Promise<void> {
    const r = await api.get<Blob>(`/knowledge/agents/edits/${id}/download`, {
      params: { format },
      responseType: 'blob',
    })
    const disposition = (r.headers?.['content-disposition'] as string | undefined) ?? ''
    const name = /filename="([^"]+)"/.exec(disposition)?.[1] ?? `proposal.${format === 'original' ? 'txt' : format}`
    const url = URL.createObjectURL(r.data)
    const a = document.createElement('a')
    a.href = url
    a.download = name
    a.click()
    window.setTimeout(() => URL.revokeObjectURL(url), 60_000)
  },
  /** Piece 94: the caller's agent document exports, newest first —
   *  the chat resolves a message's export ids against this list. */
  async listExports(): Promise<ExportInfo[]> {
    const r = await api.get<ExportInfo[]>('/agent/exports'); return r.data
  },
  /** Piece 94: download one export's file — the format was fixed
   *  when the export was created; the server renders it fresh
   *  (or serves the retained original). Mirrors
   *  downloadEditProposal's authed-blob flow. */
  async downloadExport(id: string): Promise<void> {
    const r = await api.get<Blob>(`/agent/exports/${id}/download`, {
      responseType: 'blob',
    })
    const disposition = (r.headers?.['content-disposition'] as string | undefined) ?? ''
    const name = /filename="([^"]+)"/.exec(disposition)?.[1] ?? 'export'
    const url = URL.createObjectURL(r.data)
    const a = document.createElement('a')
    a.href = url
    a.download = name
    a.click()
    window.setTimeout(() => URL.revokeObjectURL(url), 60_000)
  },
  /** Piece 85: reject a pending edit — the proposal is discarded. */
  async rejectEdit(id: string): Promise<EditRecord> {
    try {
      const r = await api.post<EditRecord>(`/knowledge/agents/edits/${id}/reject`, {})
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 85: a document's version lineage with receipts. */
  async documentVersions(doc_id: string): Promise<VersionView[]> {
    const r = await api.get<VersionView[]>(`/vault/documents/${doc_id}/versions`); return r.data
  },
  async agentRuns(limit = 50): Promise<RunSummary[]> {
    const r = await api.get<RunSummary[]>('/knowledge/agents/runs', { params: { limit } }); return r.data
  },
  /** Piece 86: one blocking Agent Chat turn (the stream's fallback). */
  async agentChatSend(payload: { message: string; thread_id?: string; matter_id?: string; matter_ids?: string[]; doc_ids?: string[]; profile?: string; web?: boolean; thinking?: boolean }): Promise<AgentChatTurn> {
    try {
      const r = await api.post<AgentChatTurn>('/agent/chat', {
        message: payload.message,
        thread_id: payload.thread_id ?? null,
        matter_id: payload.matter_id ?? null,
        matter_ids: payload.matter_ids ?? [],
        doc_ids: payload.doc_ids ?? [],
        profile: payload.profile ?? null,
        web: payload.web ?? false,
        thinking: payload.thinking ?? false,
      })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 98: whether the Web toggle can do anything on this
   *  server — the composer asks once on load and says web is
   *  unavailable when the stealth sidecar is absent, rather
   *  than pretending a turn will search the live web. */
  async agentChatWebStatus(): Promise<{ available: boolean; name: string }> {
    const r = await api.get<{ available: boolean; name: string }>('/agent/chat/web'); return r.data
  },
  /** Piece 86: the caller's Agent Chat threads, newest first. */
  async agentChatThreads(): Promise<AgentChatThreadSummary[]> {
    const r = await api.get<AgentChatThreadSummary[]>('/agent/chat/threads'); return r.data
  },
  /** Piece 86: one Agent Chat thread in full. */
  async agentChatThread(id: string): Promise<AgentChatThread> {
    const r = await api.get<AgentChatThread>(`/agent/chat/threads/${id}`); return r.data
  },
  /** Piece 92: fork a thread after `messages` messages into a new thread. */
  async agentChatFork(id: string, messages: number): Promise<AgentChatThread> {
    const r = await api.post<AgentChatThread>(`/agent/chat/threads/${id}/fork`, { messages }); return r.data
  },
  /** Piece 92: request cancellation of a thread's in-flight turn. */
  async agentChatCancel(id: string): Promise<{ thread_id: string; cancel_requested: boolean }> {
    const r = await api.post<{ thread_id: string; cancel_requested: boolean }>(`/agent/chat/threads/${id}/cancel`, {}); return r.data
  },
  /** Piece 93: revoke a per-thread approval grant (edit | create | delete). */
  async agentChatRevokeGrant(id: string, cls: string): Promise<AgentChatThread> {
    const r = await api.post<AgentChatThread>(`/agent/chat/threads/${id}/grants/revoke`, { class: cls }); return r.data
  },
  async agentRun(id: string): Promise<RunRecord> {
    const r = await api.get<RunRecord>(`/knowledge/agents/runs/${id}`); return r.data
  },
  async workflows(): Promise<WorkflowDef[]> {
    const r = await api.get<WorkflowDef[]>('/knowledge/workflows'); return r.data
  },
  async runWorkflow(workflow_id: string, input: string, refine_terms?: string[], max_tokens?: number): Promise<WorkflowRun> {
    try {
      const r = await api.post<WorkflowRun>('/knowledge/workflows/run', { workflow_id, input, refine_terms: refine_terms?.length ? refine_terms : undefined, max_tokens: max_tokens ?? null })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
}

export type OpenOriginalResult = 'opened' | 'not-retained' | 'error'

/**
 * Piece 29, shared by every "Open original document" surface
 * (SourceModal, Ask sources panel, Vault rows): fetch the retained
 * original as an authed Blob and open it in a new tab via an object
 * URL. Returns 'not-retained' for pre-retention documents so each
 * surface can fall back its own way (modal note, source modal, or
 * toast) instead of the click dead-ending.
 */
export async function openOriginalDocument(id: string): Promise<OpenOriginalResult> {
  try {
    const blob = await ragApi.originalDocument(id)
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.target = '_blank'
    a.rel = 'noopener'
    a.click()
    window.setTimeout(() => URL.revokeObjectURL(url), 60_000)
    return 'opened'
  } catch (e) {
    return isOriginalNotRetained(e) ? 'not-retained' : 'error'
  }
}

/** Per-file size cap (100 MB), enforced identically by the server;
 *  checked here first so an oversize file fails fast with a clear
 *  message instead of a raw transport error. */
export const MAX_FILE_BYTES = 100 * 1024 * 1024
/** Files up to this size go in one request; larger files are sent as
 *  a sequence of parts (chunked upload sessions) because no single
 *  request may approach the public path's per-message ceilings. */
const SINGLE_SHOT_MAX = 8 * 1024 * 1024
const PART_BYTES = 4 * 1024 * 1024

/** Piece 72: upload completions STREAM their response (heartbeat
 *  frames, then the report) so a long ingest survives the public
 *  tunnel's first-frame deadline — an ingest failure therefore
 *  arrives as HTTP 200 with an `error` body instead of an error
 *  status. Unwrap it back into a thrown error here. */
function unwrapStreamed<T>(data: T): T {
  const e = (data as { error?: unknown })?.error
  if (typeof e === 'string' && e) throw new Error(e)
  return data
}

export function fileSizeError(file: File): Error {
  return new Error(
    `${file.name} is ${(file.size / 1048576).toFixed(1)} MB — the limit is 100 MB per file`,
  )
}

function bytesToBase64(bytes: Uint8Array): string {
  let binary = ''
  for (let i = 0; i < bytes.length; i += 0x8000) {
    binary += String.fromCharCode.apply(null, Array.from(bytes.subarray(i, i + 0x8000)))
  }
  return btoa(binary)
}

async function blobToBase64(blob: Blob): Promise<string> {
  return bytesToBase64(new Uint8Array(await blob.arrayBuffer()))
}

export const vaultApi = {
  async search(q: string): Promise<DocSearchHit[]> {
    const r = await api.get<DocSearchHit[]>('/vault/search', { params: { q } }); return r.data
  },
  async list(): Promise<DocumentInfo[]> {
    const r = await api.get<DocumentInfo[]>('/vault/documents'); return r.data
  },
  async listInMatter(matter_id: string): Promise<DocumentInfo[]> {
    const r = await api.get<DocumentInfo[]>('/vault/documents', { params: { matter_id } }); return r.data
  },
  /**
   * Upload one file through the vault ingest route. `onProgress`
   * reports the Uploading stage as a 0..1 fraction of the file's
   * bytes sent (null when the transport cannot measure it); the
   * promise itself resolves only when the server has finished
   * ingesting and indexing the document — that gap is the Indexing
   * stage, so a file is never "ready" before the server confirms it.
   * Files over SINGLE_SHOT_MAX travel as chunked-upload parts and
   * are assembled server-side into the same ingest call.
   */
  async uploadFile(
    title: string,
    file: File,
    matter_id?: string,
    onProgress?: (fraction: number | null) => void,
  ): Promise<IngestReport> {
    if (file.size > MAX_FILE_BYTES) throw fileSizeError(file)
    if (file.size <= SINGLE_SHOT_MAX) {
      const content_base64 = await blobToBase64(file)
      try {
        const r = await api.post<IngestReport>(
          '/vault/documents',
          { title, file_name: file.name, content_base64, matter_id },
          {
            onUploadProgress: onProgress
              ? (e) => onProgress(e.total ? Math.min(e.loaded / e.total, 1) : null)
              : undefined,
          },
        )
        return unwrapStreamed(r.data)
      } catch (e) { throw new Error(err(e)) }
    }
    let uploadId: string | null = null
    try {
      const init = await api.post<{ upload_id: string }>('/vault/uploads', {
        file_name: file.name,
        title,
        total_size: file.size,
        matter_id,
      })
      uploadId = init.data.upload_id
      let sent = 0
      for (let start = 0, idx = 0; start < file.size; start += PART_BYTES, idx++) {
        const slice = file.slice(start, Math.min(start + PART_BYTES, file.size))
        const content_base64 = await blobToBase64(slice)
        await api.post(`/vault/uploads/${uploadId}/parts/${idx}`, { content_base64 })
        sent += slice.size
        onProgress?.(sent / file.size)
      }
      const r = await api.post<IngestReport>(`/vault/uploads/${uploadId}/complete`, {})
      return unwrapStreamed(r.data)
    } catch (e) {
      if (uploadId) api.delete(`/vault/uploads/${uploadId}`).catch(() => {})
      throw new Error(err(e))
    }
  },
  async uploadText(title: string, file_name: string, text: string, matter_id?: string): Promise<IngestReport> {
    try {
      const r = await api.post<IngestReport>('/vault/documents', { title, file_name, text, matter_id })
      return unwrapStreamed(r.data)
    } catch (e) { throw new Error(err(e)) }
  },
  async ingestS3(prefix?: string): Promise<IngestReport> {
    try {
      const r = await api.post<IngestReport>('/vault/ingest', null, { params: prefix ? { prefix } : {} })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async remove(id: string): Promise<void> {
    try { await api.delete(`/vault/documents/${id}`) }
    catch (e) { throw new Error(err(e)) }
  },
  async chunks(id: string): Promise<ChunkAug[]> {
    const r = await api.get<ChunkAug[]>(`/vault/documents/${id}/chunks`); return r.data
  },
  async updateMeta(id: string, meta: DocMeta): Promise<DocumentInfo> {
    try {
      const r = await api.patch<DocumentInfo>(`/vault/documents/${id}/metadata`, meta)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
}

export interface Plan {
  id: string
  name: string
  price_inr: number
  monthly_tokens: number
  features: string[]
}

export interface BillingPayment {
  id: string
  order_id: string
  plan_id: string
  amount_inr: number
  provider: string
  status: string
  utr: string | null
  created_at: string
  completed_at: string | null
}

export interface MyBilling {
  plan: Plan
  subscription: { plan_id: string; status: string; period_start: string; period_end: string }
  tokens_used: number
  token_quota: number
  llm_prompt_tokens: number
  llm_completion_tokens: number
  embedding_tokens: number
  payments: BillingPayment[]
}

export const billingApi = {
  async plans(): Promise<Plan[]> {
    const r = await api.get<Plan[]>('/billing/plans'); return r.data
  },
  async me(): Promise<MyBilling> {
    const r = await api.get<MyBilling>('/billing/me'); return r.data
  },
  async checkout(plan_id: string): Promise<{ payment_id: string; mode: string; amount_inr: number; checkout_url: string | null }> {
    try {
      const r = await api.post('/billing/checkout', { plan_id }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async completeMock(payment_id: string): Promise<BillingPayment> {
    try {
      const r = await api.post<BillingPayment>(`/billing/payments/${payment_id}/complete-mock`); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async paymentStatus(payment_id: string): Promise<BillingPayment> {
    const r = await api.get<BillingPayment>(`/billing/payments/${payment_id}`); return r.data
  },
}

export interface ActivityEvent {
  id: string
  user_id: string
  user_email: string
  kind: string
  title: string
  detail: string
  result_excerpt: string
  payload?: Record<string, unknown> | null
  citations: number
  tokens: number
  matter_id?: string | null
  created_at: string
}

export interface MyDashboard {
  plan_name: string
  plan_id: string
  tokens_used: number
  token_quota: number
  period_end: string
  counts: { queries: number; researches: number; workflows: number; interacts: number; drafts: number; uploads: number }
  recent_activity: ActivityEvent[]
  documents: DocumentInfo[]
  corpus_documents: number
  corpus_chunks: number
}

export const dashboardApi = {
  async me(): Promise<MyDashboard> {
    const r = await api.get<MyDashboard>('/dashboard/me'); return r.data
  },
  /** Piece 33: delete one of the caller's own history entries. */
  async deleteActivity(id: string): Promise<void> {
    try { await api.delete(`/dashboard/activity/${id}`) }
    catch (e) { throw new Error(err(e)) }
  },
  /** Piece 64: multi-select delete — returns how many entries went. */
  async deleteActivities(ids: string[]): Promise<number> {
    try {
      const r = await api.post<{ deleted: number }>('/dashboard/activity/delete-many', { ids })
      return r.data.deleted
    } catch (e) { throw new Error(err(e)) }
  },
}

export interface InteractDocumentResult {
  document_id: string
  document_title: string
  truncated: boolean
  treatment?: CitationTreatment | null
}

/** Piece 16: the only sources Interact may read from. */
export type InteractSource = 'vault' | 'private' | 'both'

export interface InteractResponse {
  document_id: string
  document_title: string
  action: string
  output: string
  truncated: boolean
  /** Per-document results for the whole selection (Piece 5). */
  documents?: InteractDocumentResult[]
  /** The source mode the run actually used (Piece 16). */
  source?: InteractSource
  /** Chat citations: [doc:N] vault documents, [private:N] private hits. */
  citations?: Citation[]
  treatment?: CitationTreatment | null
}

export interface DraftResponse {
  kind: string
  draft: string
  citations: Citation[]
}

export const createApi = {
  async interact(document_ids: string[], action: string, question?: string, refine_terms?: string[], source: InteractSource = 'vault'): Promise<InteractResponse> {
    try {
      const r = await api.post<InteractResponse>('/knowledge/interact', {
        document_id: document_ids[0],
        document_ids,
        action,
        question,
        refine_terms: refine_terms?.length ? refine_terms : undefined,
        source,
      })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async draft(kind: string, instructions: string, use_corpus: boolean, matter_id?: string, refine_terms?: string[], priv?: boolean, brief_vault?: boolean): Promise<DraftResponse> {
    try {
      const r = await api.post<DraftResponse>('/knowledge/draft', { kind, instructions, use_corpus, matter_id, refine_terms: refine_terms?.length ? refine_terms : undefined, private: priv || undefined, brief_vault: brief_vault || undefined })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
}

export const publicSettingsApi = {
  async get(): Promise<PublicSettings> {
    const r = await api.get<PublicSettings>('/settings/public'); return r.data
  },
}

export type { PrivateDocMeta }

export const privateVaultApi = {
  async status(): Promise<{ has_password: boolean; unlocked: boolean; documents: number; routing?: { embeddings: string; llm: string } }> {
    const r = await api.get('/private-vault/status'); return r.data
  },
  async setPassword(password: string): Promise<void> {
    try { await api.post('/private-vault/password', { password }) }
    catch (e) { throw new Error(err(e)) }
  },
  async unlock(password: string): Promise<void> {
    try { await api.post('/private-vault/unlock', { password }) }
    catch (e) { throw new Error(err(e)) }
  },
  async lock(): Promise<void> {
    await api.post('/private-vault/lock', {})
  },
  async changePassword(current_password: string, new_password: string): Promise<void> {
    try { await api.post('/private-vault/password/change', { current_password, new_password }) }
    catch (e) { throw new Error(err(e)) }
  },
  async list(): Promise<PrivateDocMeta[]> {
    const r = await api.get<{ locked: boolean; documents: PrivateDocMeta[] }>('/private-vault/documents')
    return r.data.documents
  },
  async upload(body: { title?: string; file_name: string; text?: string; content_base64?: string }): Promise<PrivateDocMeta> {
    try {
      const r = await api.post<PrivateDocMeta>('/private-vault/documents', body); return unwrapStreamed(r.data)
    } catch (e) { throw new Error(err(e)) }
  },
  /**
   * Seal one file into the confidential vault. Same transport shape
   * as the vault upload: a single-shot POST for small files, a
   * chunked-upload session for large ones. `onBytesSent` fires when
   * every byte has reached the server and only the sealing
   * (parse/encrypt/embed) remains.
   */
  async uploadFile(
    title: string | undefined,
    file: File,
    onProgress?: (fraction: number | null) => void,
    onBytesSent?: () => void,
  ): Promise<PrivateDocMeta> {
    if (file.size > MAX_FILE_BYTES) throw fileSizeError(file)
    if (file.size <= SINGLE_SHOT_MAX) {
      const content_base64 = await blobToBase64(file)
      onBytesSent?.()
      return this.upload({ title, file_name: file.name, content_base64 })
    }
    let uploadId: string | null = null
    try {
      const init = await api.post<{ upload_id: string }>('/private-vault/uploads', {
        file_name: file.name,
        title,
        total_size: file.size,
      })
      uploadId = init.data.upload_id
      let sent = 0
      for (let start = 0, idx = 0; start < file.size; start += PART_BYTES, idx++) {
        const slice = file.slice(start, Math.min(start + PART_BYTES, file.size))
        const content_base64 = await blobToBase64(slice)
        await api.post(`/private-vault/uploads/${uploadId}/parts/${idx}`, { content_base64 })
        sent += slice.size
        onProgress?.(sent / file.size)
      }
      onBytesSent?.()
      const r = await api.post<PrivateDocMeta>(`/private-vault/uploads/${uploadId}/complete`, {})
      return unwrapStreamed(r.data)
    } catch (e) {
      if (uploadId) api.delete(`/private-vault/uploads/${uploadId}`).catch(() => {})
      throw new Error(err(e))
    }
  },
  async importConnectorFile(provider: string, file: RemoteFile): Promise<PrivateDocMeta> {
    try {
      const r = await api.post<PrivateDocMeta>(`/private-vault/connectors/${provider}/import`, {
        file_id: file.id,
        name: file.name,
        mime_type: file.mime_type ?? undefined,
        size: file.size ?? undefined,
      })
      return unwrapStreamed(r.data)
    } catch (e) { throw new Error(err(e)) }
  },
  async remove(id: string): Promise<void> {
    try { await api.delete(`/private-vault/documents/${id}`) }
    catch (e) { throw new Error(err(e)) }
  },
}

export const mattersApi = {
  async list(): Promise<MatterSummary[]> {
    const r = await api.get<MatterSummary[]>('/matters'); return r.data
  },
  async create(title: string, client: string, kind: string, notes: string, space_id?: string): Promise<Matter> {
    try {
      const r = await api.post<Matter>('/matters', { title, client, kind, notes, space_id }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async get(id: string): Promise<MatterDetail> {
    const r = await api.get<MatterDetail>(`/matters/${id}`); return r.data
  },
  async createFolder(id: string, name: string): Promise<Matter> {
    try {
      const r = await api.post<Matter>(`/matters/${id}/folders`, { name })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Case fields ride the same PATCH: null clears, absent leaves
   *  unchanged. Setting any requires case write access server-side,
   *  so file into a Space first — one PATCH doing both is refused. */
  async update(id: string, patch: Partial<Pick<Matter, 'title' | 'client' | 'kind' | 'status' | 'notes'>> & {
    /** Optimistic locking: mismatch is a plain 409 from the server. */
    expected_updated_at?: string
    space_id?: string
    case_number?: string | null
    cnr?: string | null
    court?: string | null
    bench?: string | null
    case_type?: string | null
    stage?: string | null
    filing_date?: string | null
    responsible_user_id?: string | null
    /** Linked client in the matter's Space; null unlinks. */
    client_id?: string | null
    /** district | high_court — which eCourts portal the CNR is on. */
    cnr_court_level?: string | null
  }): Promise<Matter> {
    try {
      const r = await api.patch<Matter>(`/matters/${id}`, patch); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Delete a brief. Piece 27: the server also permanently deletes
   *  the brief's history and reports how many entries went; documents
   *  are re-filed into the default brief (count in the response too).
   *  Payment/token-usage records are never part of this. */
  async remove(id: string): Promise<{ deleted: boolean; history_removed?: number; documents_rehomed?: number }> {
    try {
      const r = await api.delete<{ deleted: boolean; history_removed?: number; documents_rehomed?: number }>(`/matters/${id}`)
      return r.data
    }
    catch (e) { throw new Error(err(e)) }
  },
  async attach(id: string, doc_id: string): Promise<Matter> {
    try {
      const r = await api.post<Matter>(`/matters/${id}/documents`, { doc_id }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async detach(id: string, doc_id: string): Promise<void> {
    try { await api.delete(`/matters/${id}/documents/${doc_id}`) }
    catch (e) { throw new Error(err(e)) }
  },
  async timeline(id: string): Promise<TimelineItem[]> {
    const r = await api.get<TimelineItem[]>(`/matters/${id}/timeline`); return r.data
  },
  async memory(id: string): Promise<MatterMemory> {
    const r = await api.get<MatterMemory>(`/matters/${id}/memory`); return r.data
  },
}

/** A case party (mirrors crates/server/src/cases.rs Party). */
export interface Party {
  id: string
  matter_id: string
  space_id: string
  name: string
  role: string // petitioner | respondent | accused | complainant | other
  advocate?: string | null
  contact?: string | null
  created_by: string
  created_at: string
  updated_at: string
}

export interface PartyPatch {
  expected_updated_at?: string
  name?: string
  role?: string
  advocate?: string | null
  contact?: string | null
}

/** Dates are UTC instants; the UI enters/displays Asia/Kolkata. */
export interface HearingPatch {
  expected_updated_at?: string
  hearing_at?: string
  court?: string | null
  bench?: string | null
  purpose?: string
  outcome?: string | null
  next_date?: string | null
  order_document_id?: string | null
}

export interface CaseTaskPatch {
  expected_updated_at?: string
  title?: string
  due_at?: string | null
  assignee_user_id?: string | null
  status?: string // open | done
  priority?: string
  kind?: string // task | deadline | limitation
  completion_note?: string | null
}

/** Case management Phase 1: the practice list, due reminders and the
 *  calendar over the same matters, plus parties/hearings/tasks under
 *  one matter (Space-gated server-side; viewer read-only, legacy
 *  spaceless refused). Every call wraps err(e) so the server's plain
 *  reason reaches the user, never generic axios text. */
export const casesApi = {
  async list(filters?: { court?: string; stage?: string; responsible?: string; due_before?: string; include_closed?: boolean }): Promise<CaseSummary[]> {
    try {
      const r = await api.get<CaseSummary[]>('/cases', { params: filters }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Per-member workload across the caller's Spaces (or one
   *  Space): open cases responsible for, hearings this IST week,
   *  overdue assigned tasks. Members only, no admin bypass. */
  async workload(spaceId?: string): Promise<WorkloadView> {
    try {
      const r = await api.get<WorkloadView>('/cases/workload', {
        params: spaceId ? { space_id: spaceId } : undefined,
      }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Practice reports across the caller's Spaces (or one):
   *  cases by stage/court, hearings by IST month, fees billed
   *  vs collected (null without fee access). No admin bypass. */
  async reports(spaceId?: string): Promise<ReportsView> {
    try {
      const r = await api.get<ReportsView>('/cases/reports', {
        params: spaceId ? { space_id: spaceId } : undefined,
      }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Manual eCourts status import: the user checked the
   *  official portal themselves; this only records what they
   *  typed, stamped source/checked-at/by server-side. */
  async importCnrStatus(matterId: string, body: {
    stage?: string
    next_hearing_at?: string
    last_order_date?: string
    court_level?: string
  }): Promise<Matter> {
    try {
      const r = await api.post<Matter>(`/matters/${matterId}/cnr-status`, body)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async reminders(include_closed?: boolean): Promise<CaseReminder[]> {
    try {
      const r = await api.get<CaseReminder[]>('/cases/reminders', {
        params: include_closed ? { include_closed: true } : undefined,
      }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Hearings and open due tasks in [from, to], inclusive UTC
   *  instants. Closed cases excluded unless include_closed; the
   *  hearing-inclusive range is capped server-side at 400 days,
   *  tasks_only (open tasks, no hearings) is the uncapped route. */
  async calendar(from: string, to: string, opts?: { tasks_only?: boolean; include_closed?: boolean }): Promise<CaseCalendar> {
    try {
      const r = await api.get<CaseCalendar>('/cases/calendar', { params: { from, to, ...opts } }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async parties(matterId: string): Promise<Party[]> {
    try {
      const r = await api.get<Party[]>(`/matters/${matterId}/parties`); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async createParty(matterId: string, body: PartyPatch): Promise<Party> {
    try {
      const r = await api.post<Party>(`/matters/${matterId}/parties`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async updateParty(id: string, body: PartyPatch): Promise<Party> {
    try {
      const r = await api.patch<Party>(`/parties/${id}`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async deleteParty(id: string, expected_updated_at?: string): Promise<void> {
    try {
      await api.delete(`/parties/${id}`, {
        params: expected_updated_at ? { expected_updated_at } : undefined,
      })
    }
    catch (e) { throw new Error(err(e)) }
  },
  async hearings(matterId: string): Promise<Hearing[]> {
    try {
      const r = await api.get<Hearing[]>(`/matters/${matterId}/hearings`); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async createHearing(matterId: string, body: HearingPatch): Promise<Hearing> {
    try {
      const r = await api.post<Hearing>(`/matters/${matterId}/hearings`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Phase 4: propose outcome/next date from an uploaded order.
   *  Writes nothing — confirm via createHearing. */
  async proposeHearingFromOrder(matterId: string, documentId: string): Promise<HearingProposal> {
    try {
      const r = await api.post<HearingProposal>(
        `/matters/${matterId}/hearings/propose-from-order`, { document_id: documentId })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async updateHearing(id: string, body: HearingPatch): Promise<Hearing> {
    try {
      const r = await api.patch<Hearing>(`/hearings/${id}`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async deleteHearing(id: string, expected_updated_at?: string): Promise<void> {
    try {
      await api.delete(`/hearings/${id}`, {
        params: expected_updated_at ? { expected_updated_at } : undefined,
      })
    }
    catch (e) { throw new Error(err(e)) }
  },
  async tasks(matterId: string): Promise<CaseTask[]> {
    try {
      const r = await api.get<CaseTask[]>(`/matters/${matterId}/tasks`); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async createTask(matterId: string, body: CaseTaskPatch): Promise<CaseTask> {
    try {
      const r = await api.post<CaseTask>(`/matters/${matterId}/tasks`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async updateTask(id: string, body: CaseTaskPatch): Promise<CaseTask> {
    try {
      const r = await api.patch<CaseTask>(`/tasks/${id}`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async deleteTask(id: string, expected_updated_at?: string): Promise<void> {
    try {
      await api.delete(`/tasks/${id}`, {
        params: expected_updated_at ? { expected_updated_at } : undefined,
      })
    }
    catch (e) { throw new Error(err(e)) }
  },
}

export interface ClientPatch {
  /** Create only: the Space the client belongs to (immutable). */
  space_id?: string
  /** Optimistic locking: mismatch is a plain 409 from the server. */
  expected_updated_at?: string
  name?: string
  kind?: string // individual | company
  email?: string | null
  phone?: string | null
  address?: string | null
  notes?: string | null
}

/** Clients (Phase 2): Space-scoped case data — viewer reads,
 *  editor/owner writes, owner deletes; delete is refused plainly
 *  while a matter links to the client. err(e) wrapping like
 *  casesApi, so the server's plain reason reaches the user. */
export const clientsApi = {
  /** Every client in Spaces the caller belongs to, or one Space. */
  async list(spaceId?: string): Promise<Client[]> {
    try {
      const r = await api.get<Client[]>('/clients', {
        params: spaceId ? { space_id: spaceId } : undefined,
      }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async create(body: ClientPatch): Promise<Client> {
    try {
      const r = await api.post<Client>('/clients', body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async update(id: string, body: ClientPatch): Promise<Client> {
    try {
      const r = await api.patch<Client>(`/clients/${id}`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async remove(id: string, expected_updated_at?: string): Promise<void> {
    try {
      await api.delete(`/clients/${id}`, {
        params: expected_updated_at ? { expected_updated_at } : undefined,
      })
    }
    catch (e) { throw new Error(err(e)) }
  },
}

/** Court registry (Phase A): dropdown cascade + CNR detect.
 *  Read-only server config; no external call. */
export const courtRegistryApi = {
  async families(): Promise<CourtFamily[]> {
    try { const r = await api.get<CourtFamily[]>('/court-registry/families'); return r.data }
    catch (e) { throw new Error(err(e)) }
  },
  async courts(family?: string, q?: string): Promise<Court[]> {
    try {
      const r = await api.get<Court[]>('/court-registry/courts', { params: { family, q } })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async benches(courtCode: string): Promise<CourtBench[]> {
    try {
      const r = await api.get<CourtBench[]>(`/court-registry/courts/${encodeURIComponent(courtCode)}/benches`)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async caseTypes(params: { court?: string; bench?: string; q?: string; limit?: number }): Promise<CourtCaseType[]> {
    try {
      const r = await api.get<CourtCaseType[]>('/court-registry/case-types', { params })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** CNR paste → cascade prefill; null when the prefix is not a
   *  verified registry prefix (server 404s, never guesses). */
  async detectCnr(cnr: string): Promise<CnrDetect | null> {
    try {
      const r = await api.get<CnrDetect>('/court-registry/detect', { params: { cnr } })
      return r.data
    } catch (e) {
      if (axios.isAxiosError(e) && e.response?.status === 404) return null
      throw new Error(err(e))
    }
  },
}

/** Court cases (Phase B search/detail; Phase C lookup/import/link). */
export const courtCasesApi = {
  /** G3 research search: exact identifier first + facet counts. */
  async search(params: Record<string, string | number | boolean>): Promise<CourtCaseSearchResponse> {
    try { const r = await api.get<CourtCaseSearchResponse>('/court-cases/search', { params }); return r.data }
    catch (e) { throw new Error(err(e)) }
  },
  async detail(canonicalKey: string): Promise<CourtCaseDetail> {
    try {
      const r = await api.get<CourtCaseDetail>(`/court-cases/${encodeURIComponent(canonicalKey)}`)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** DB-first lookup; sync_state fresh | stale | needs_manual. */
  async lookup(body: CourtLookupInput): Promise<CourtCaseDetail> {
    try { const r = await api.post<CourtCaseDetail>('/court-cases/lookup', body); return r.data }
    catch (e) { throw new Error(err(e)) }
  },
  /** Structured import after checking the official portal yourself. */
  async importManual(canonicalKey: string, body: CourtImportInput): Promise<CourtCaseDetail> {
    try {
      const r = await api.post<CourtCaseDetail>(
        `/court-cases/${encodeURIComponent(canonicalKey)}/import`, body)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** G4: duplicate canonical check + prefill for a Space. */
  async workspaceCheck(
    canonicalKey: string, spaceId: string,
  ): Promise<import('./types').CourtWorkspaceCheck> {
    try {
      const r = await api.post(
        `/court-cases/${encodeURIComponent(canonicalKey)}/workspace-check`,
        { space_id: spaceId })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** G4: add to a chosen/new Space or existing workspace;
   *  receipt lists imported/skipped/needs-confirm. A shell case
   *  becomes a tracked stub with sync watch on. */
  async addToWorkspace(
    canonicalKey: string,
    body: {
      space_id?: string; new_space_name?: string; matter_id?: string
      title?: string; client?: string
    },
  ): Promise<import('../lib/courtPrefill').CourtAddReceipt> {
    try {
      const r = await api.post(
        `/court-cases/${encodeURIComponent(canonicalKey)}/add-to-workspace`, body)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async linkMatter(
    matterId: string, canonicalKey: string,
    relations?: { relation: string; case_key: string }[],
  ): Promise<void> {
    try {
      await api.post(`/matters/${matterId}/court-case-link`,
        { canonical_key: canonicalKey, relations: relations ?? [] })
    }
    catch (e) { throw new Error(err(e)) }
  },
  async unlinkMatter(matterId: string, canonicalKey: string): Promise<void> {
    try {
      await api.delete(`/matters/${matterId}/court-case-link`, { data: { canonical_key: canonicalKey } })
    } catch (e) { throw new Error(err(e)) }
  },
  /** Phase D: manual refresh (rate-limited server-side). */
  async refresh(canonicalKey: string): Promise<CourtCaseDetail> {
    try {
      const r = await api.post<CourtCaseDetail>(
        `/court-cases/${encodeURIComponent(canonicalKey)}/refresh`)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async alerts(): Promise<{ count: number; alerts: CourtAlert[] }> {
    try { const r = await api.get('/court-cases/alerts'); return r.data }
    catch (e) { throw new Error(err(e)) }
  },
  async proposals(canonicalKey: string): Promise<CourtHearingProposal[]> {
    try {
      const r = await api.get<CourtHearingProposal[]>(
        `/court-cases/${encodeURIComponent(canonicalKey)}/proposals`)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async decideProposal(id: string, action: 'confirm' | 'discard'): Promise<void> {
    try { await api.post(`/court-cases/proposals/${id}/${action}`) }
    catch (e) { throw new Error(err(e)) }
  },
  /** Phase E: cached summary/headnote; null when none generated. */
  async getSummary(canonicalKey: string): Promise<CourtCaseAnalysis | null> {
    try {
      const r = await api.get<CourtCaseAnalysis>(
        `/court-cases/${encodeURIComponent(canonicalKey)}/summary`)
      return r.data
    } catch (e) {
      if (axios.isAxiosError(e) && e.response?.status === 404) return null
      throw new Error(err(e))
    }
  },
  /** Generate (cache-aware server-side; force regenerates). */
  async generateSummary(canonicalKey: string, force = false): Promise<CourtCaseAnalysis> {
    try {
      const r = await api.post<CourtCaseAnalysis>(
        `/court-cases/${encodeURIComponent(canonicalKey)}/summary`, { force })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** G5: cached whole-case analysis; null when none generated. */
  async getAnalysis(canonicalKey: string) {
    try {
      const r = await api.get<import('./types').CourtWholeCaseAnalysis>(
        `/court-cases/${encodeURIComponent(canonicalKey)}/analysis`)
      return r.data
    } catch (e) {
      if (axios.isAxiosError(e) && e.response?.status === 404) return null
      throw new Error(err(e))
    }
  },
  /** Generate whole-case analysis (cached by latest-order hash +
   *  order count server-side; force regenerates). */
  async generateAnalysis(canonicalKey: string, force = false) {
    try {
      const r = await api.post<import('./types').CourtWholeCaseAnalysis>(
        `/court-cases/${encodeURIComponent(canonicalKey)}/analysis`, { force })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** G5 coverage dashboard counts (our records only). */
  async coverage() {
    try {
      const r = await api.get<import('./types').CourtCoverage>('/court-cases/coverage')
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
}

/** Space audit (client/membership): members only. */
export const spaceActivityApi = {
  async list(spaceId: string): Promise<SpaceActivity[]> {
    try {
      const r = await api.get<SpaceActivity[]>(`/spaces/${spaceId}/activity`)
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
}

export interface FeeEntryPatch {
  expected_updated_at?: string
  kind?: string // fee | expense | time
  /** Exact paise; omit for time entries (server derives it). */
  amount_paise?: number
  description?: string
  entry_date?: string
  billable?: boolean
  minutes?: number | null
  rate_paise_per_hour?: number | null
}

export interface InvoicePatch {
  expected_updated_at?: string
  client_id?: string
  number?: string
  fee_entry_ids?: string[]
  tax_bps?: number
  status?: string // draft | sent | paid | void (overdue derived)
  issued_on?: string | null
  due_on?: string | null
}

/** Fees/invoices (Phase 3): owner or granted editor only, read
 *  and write — viewer/ungranted get the server's plain 403.
 *  Money is exact paise; err(e) wrapping like casesApi. */
export const feesApi = {
  async list(matterId: string): Promise<FeeEntry[]> {
    try {
      const r = await api.get<FeeEntry[]>(`/matters/${matterId}/fees`); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async create(matterId: string, body: FeeEntryPatch): Promise<FeeEntry> {
    try {
      const r = await api.post<FeeEntry>(`/matters/${matterId}/fees`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async update(id: string, body: FeeEntryPatch & { expected_updated_at: string }): Promise<FeeEntry> {
    try {
      const r = await api.patch<FeeEntry>(`/fees/${id}`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async remove(id: string, expected_updated_at: string): Promise<void> {
    try {
      await api.delete(`/fees/${id}`, { params: { expected_updated_at } })
    } catch (e) { throw new Error(err(e)) }
  },
  async invoices(matterId: string): Promise<InvoiceView[]> {
    try {
      const r = await api.get<InvoiceView[]>(`/matters/${matterId}/invoices`); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async createInvoice(matterId: string, body: InvoicePatch): Promise<InvoiceView> {
    try {
      const r = await api.post<InvoiceView>(`/matters/${matterId}/invoices`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async updateInvoice(id: string, body: InvoicePatch & { expected_updated_at: string }): Promise<InvoiceView> {
    try {
      const r = await api.patch<InvoiceView>(`/invoices/${id}`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async removeInvoice(id: string, expected_updated_at: string): Promise<void> {
    try {
      await api.delete(`/invoices/${id}`, { params: { expected_updated_at } })
    } catch (e) { throw new Error(err(e)) }
  },
  async recordPayment(invoiceId: string, body: {
    expected_updated_at: string
    amount_paise: number
    paid_on?: string
    method?: string
    reference?: string | null
  }): Promise<InvoiceView> {
    try {
      const r = await api.post<InvoiceView>(`/invoices/${invoiceId}/payments`, body); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async removePayment(id: string, expected_updated_at: string): Promise<InvoiceView> {
    try {
      const r = await api.delete<InvoiceView>(`/payments/${id}`, {
        params: { expected_updated_at },
      }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Practice-wide outstanding (sent/overdue with a balance) in
   *  Spaces where the caller has fee access; none elsewhere. */
  async outstanding(spaceId?: string): Promise<OutstandingView> {
    try {
      const r = await api.get<OutstandingView>('/cases/outstanding', {
        params: spaceId ? { space_id: spaceId } : undefined,
      }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Invoice PDF/CSV download — fee-gated server endpoint,
   *  authed-blob flow like downloadExport. A refusal arrives as
   *  a JSON blob; surface its plain reason, not axios text. */
  async downloadInvoice(id: string, format: 'pdf' | 'csv'): Promise<void> {
    try {
      const r = await api.get<Blob>(`/invoices/${id}/export`, {
        params: { format }, responseType: 'blob',
      })
      const disposition = (r.headers?.['content-disposition'] as string | undefined) ?? ''
      const name = /filename="([^"]+)"/.exec(disposition)?.[1] ?? `invoice.${format}`
      const url = URL.createObjectURL(r.data)
      const a = document.createElement('a')
      a.href = url
      a.download = name
      a.click()
      window.setTimeout(() => URL.revokeObjectURL(url), 60_000)
    } catch (e) {
      if (axios.isAxiosError(e) && e.response?.data instanceof Blob) {
        try {
          const parsed = JSON.parse(await e.response.data.text()) as { error?: string }
          if (parsed.error) throw new Error(parsed.error)
        } catch (inner) {
          if (inner instanceof Error && inner.message) throw inner
        }
      }
      throw new Error(err(e))
    }
  },
}

export const spacesApi = {
  async list(): Promise<Space[]> {
    const r = await api.get<Space[]>('/spaces'); return r.data
  },
  async create(name: string): Promise<Space> {
    try {
      const r = await api.post<Space>('/spaces', { name }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async rename(id: string, name: string): Promise<Space> {
    try {
      const r = await api.patch<Space>(`/spaces/${id}`, { name }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async remove(id: string): Promise<void> {
    try { await api.delete(`/spaces/${id}`) }
    catch (e) { throw new Error(err(e)) }
  },
  async addMember(id: string, email: string, role: string): Promise<Space> {
    try {
      const r = await api.post<Space>(`/spaces/${id}/members`, { email, role }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async removeMember(id: string, user_id: string): Promise<Space> {
    try {
      const r = await api.delete<Space>(`/spaces/${id}/members/${user_id}`); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  /** Grant/revoke an editor's fee access (Space owner only,
   *  server-enforced; viewers cannot be granted). */
  async setFeeAccess(id: string, user_id: string, granted: boolean): Promise<Space> {
    try {
      const r = await api.patch<Space>(`/spaces/${id}/members/${user_id}/fee-access`, { granted })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
}

/** Prompt library (Piece 63): one library entry as the API returns it —
 *  the prompt fields flattened with the caller's `mine` / `starred`. */
export interface PromptItem {
  id: string
  title: string
  body: string
  category: string
  owner_email: string | null
  shared: boolean
  suggested: boolean
  created_at: string
  updated_at: string
  mine: boolean
  starred: boolean
}

export const promptsApi = {
  async list(): Promise<{ prompts: PromptItem[]; categories: string[] }> {
    const r = await api.get<{ prompts: PromptItem[]; categories: string[] }>('/prompts')
    return r.data
  },
  async create(title: string, body: string, category: string): Promise<PromptItem> {
    try {
      const r = await api.post<PromptItem>('/prompts', { title, body, category })
      return { ...r.data, mine: true, starred: false }
    } catch (e) { throw new Error(err(e)) }
  },
  async update(id: string, patch: { title?: string; body?: string; category?: string }): Promise<PromptItem> {
    try {
      const r = await api.patch<PromptItem>(`/prompts/${id}`, patch)
      return { ...r.data, mine: true, starred: false }
    } catch (e) { throw new Error(err(e)) }
  },
  async remove(id: string): Promise<void> {
    try { await api.delete(`/prompts/${id}`) }
    catch (e) { throw new Error(err(e)) }
  },
  async star(id: string): Promise<boolean> {
    const r = await api.post<{ active: boolean }>(`/prompts/${id}/star`)
    return r.data.active
  },
  async share(id: string): Promise<boolean> {
    try {
      const r = await api.post<{ active: boolean }>(`/prompts/${id}/share`)
      return r.data.active
    } catch (e) { throw new Error(err(e)) }
  },
}

/** Template library (Piece 68): the prompt library's shape, for
 *  drafting templates — picked from Draft only. */
export interface TemplateItem {
  id: string
  title: string
  body: string
  category: string
  owner_email: string | null
  shared: boolean
  suggested: boolean
  created_at: string
  updated_at: string
  mine: boolean
  starred: boolean
}

export const alertsApi = {
  async list(matterId: string): Promise<{ watches: WatchView[] }> {
    const r = await api.get<{ watches: WatchView[] }>(`/matters/${matterId}/alerts`); return r.data
  },
  async create(matterId: string, kind: string, text: string): Promise<WatchView> {
    try {
      const r = await api.post<WatchView>(`/matters/${matterId}/alerts`, { kind, text }); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async remove(id: string): Promise<{ deleted: boolean }> {
    try {
      const r = await api.delete<{ deleted: boolean }>(`/alerts/${id}`); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async check(id: string): Promise<AlertCheckResult> {
    try {
      const r = await api.post<AlertCheckResult>(`/alerts/${id}/check`, {}); return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async read(id: string): Promise<{ read: boolean }> {
    const r = await api.post<{ read: boolean }>(`/alerts/${id}/read`, {}); return r.data
  },
}

export const templatesApi = {
  async list(): Promise<{ templates: TemplateItem[]; categories: string[] }> {
    const r = await api.get<{ templates: TemplateItem[]; categories: string[] }>('/templates')
    return r.data
  },
  async create(title: string, body: string, category: string): Promise<TemplateItem> {
    try {
      const r = await api.post<TemplateItem>('/templates', { title, body, category })
      return { ...r.data, mine: true, starred: false }
    } catch (e) { throw new Error(err(e)) }
  },
  async update(id: string, patch: { title?: string; body?: string; category?: string }): Promise<TemplateItem> {
    try {
      const r = await api.patch<TemplateItem>(`/templates/${id}`, patch)
      return { ...r.data, mine: true, starred: false }
    } catch (e) { throw new Error(err(e)) }
  },
  async remove(id: string): Promise<void> {
    try { await api.delete(`/templates/${id}`) }
    catch (e) { throw new Error(err(e)) }
  },
  async star(id: string): Promise<boolean> {
    const r = await api.post<{ active: boolean }>(`/templates/${id}/star`)
    return r.data.active
  },
  async share(id: string): Promise<boolean> {
    try {
      const r = await api.post<{ active: boolean }>(`/templates/${id}/share`)
      return r.data.active
    } catch (e) { throw new Error(err(e)) }
  },
  /** Piece 73: convert an uploaded document into a format-only
   *  template draft (server extracts + strips specifics into
   *  placeholders). The document is not stored or ingested. */
  async fromDocument(file: File): Promise<{ title: string; body: string; skeletonized: boolean }> {
    try {
      const content_base64 = await blobToBase64(file)
      const r = await api.post<{ title: string; body: string; skeletonized: boolean }>(
        '/templates/from-document',
        { file_name: file.name, content_base64 },
      )
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
}

/** Document-source connectors (Piece 70). */
export interface ConnectorStatus {
  id: string
  name: string
  blurb: string
  configured: boolean
  connected: boolean
  account_email: string | null
  note: string | null
}

export interface RemoteFile {
  id: string
  name: string
  mime_type: string | null
  size: number | null
  modified: string | null
}

export const connectorsApi = {
  async list(): Promise<ConnectorStatus[]> {
    const r = await api.get<ConnectorStatus[]>('/connectors')
    return r.data
  },
  async authUrl(provider: string): Promise<string> {
    try {
      const r = await api.get<{ url: string }>(`/connectors/${provider}/auth-url`)
      return r.data.url
    } catch (e) { throw new Error(err(e)) }
  },
  async disconnect(provider: string): Promise<void> {
    await api.post(`/connectors/${provider}/disconnect`, {})
  },
  async files(provider: string, q: string): Promise<RemoteFile[]> {
    const r = await api.get<RemoteFile[]>(`/connectors/${provider}/files`, { params: q ? { q } : {} })
    return r.data
  },
  async importFile(provider: string, file: RemoteFile, matter_id?: string): Promise<{ doc_id: string | null; chunks: number }> {
    try {
      const r = await api.post<{ doc_id: string | null; chunks: number }>(`/connectors/${provider}/import`, {
        file_id: file.id, name: file.name, mime_type: file.mime_type ?? undefined,
        size: file.size ?? undefined, matter_id,
      })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
}

export type { Citation }

export interface StreamHandlers {
  onStatus?: (message: string) => void
  onSources?: (citations: Citation[], mode: QueryMode, verified: boolean) => void
  onDelta?: (text: string) => void
  onDone?: (answer: string, audit?: CitationAudit | null, expansions?: string[]) => void
  onError?: (message: string) => void
}

/**
 * Streaming query over SSE: status → sources → delta… → done.
 * Uses fetch + ReadableStream (axios can't stream in the browser).
 */
export async function queryStream(
  payload: { query: string; mode: QueryMode; top_k: number; web: boolean; web_results?: number; matter_id?: string; private?: boolean; brief_vault?: boolean; as_of?: string; jurisdiction?: string; refine_terms?: string[] },
  handlers: StreamHandlers,
  signal?: AbortSignal,
): Promise<void> {
  if (demoMode) return simulateQueryStream(payload, handlers, signal)
  async function attempt(isRetry: boolean): Promise<void> {
    const res = await fetch('/api/v1/knowledge/query/stream', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        ...(tokens.access ? { Authorization: `Bearer ${tokens.access}` } : {}),
      },
      body: JSON.stringify(payload),
      signal,
    })
    if (res.status === 401 && !isRetry && tokens.refresh) {
      const r = await axios.post('/api/v1/auth/refresh', { refresh_token: tokens.refresh })
      tokens.save(r.data)
      return attempt(true)
    }
    if (!res.ok || !res.body) {
      const text = await res.text().catch(() => '')
      throw new Error(text || `stream failed (${res.status})`)
    }
    const reader = res.body.getReader()
    const decoder = new TextDecoder()
    let buffer = ''
    let sawDone = false
    let sawError = false
    for (;;) {
      const { value, done } = await reader.read()
      if (done) break
      buffer += decoder.decode(value, { stream: true })
      let idx
      while ((idx = buffer.indexOf('\n\n')) >= 0) {
        const rawEvent = buffer.slice(0, idx)
        buffer = buffer.slice(idx + 2)
        let event = 'message'
        let data = ''
        for (const line of rawEvent.split('\n')) {
          if (line.startsWith('event:')) event = line.slice(6).trim()
          else if (line.startsWith('data:')) data += line.slice(5).trim()
        }
        if (!data) continue
        let parsed: Record<string, unknown>
        try { parsed = JSON.parse(data) } catch { continue }
        if (event === 'status') {
          const msg = String(parsed.message ?? '')
          if (msg.startsWith('error:')) { sawError = true; handlers.onError?.(msg.slice(6).trim()) }
          else handlers.onStatus?.(msg)
        } else if (event === 'sources') {
          handlers.onSources?.((parsed.citations as Citation[]) ?? [], (parsed.mode as QueryMode) ?? payload.mode, parsed.verified === true)
        } else if (event === 'delta') {
          handlers.onDelta?.(String(parsed.text ?? ''))
        } else if (event === 'done') {
          sawDone = true
          handlers.onDone?.(
            String(parsed.answer ?? ''),
            (parsed.audit as CitationAudit) ?? null,
            (parsed.expansions as string[]) ?? [],
          )
        }
      }
    }
    // A stream that already delivered a real error must not throw for
    // the missing Done — the caller would retry the whole (slow) query
    // as a "transport failure" and double the user's wait.
    if (!sawDone && !sawError) throw new Error('stream ended unexpectedly')
  }
  return attempt(false)
}

export interface InteractStreamHandlers {
  onStatus?: (message: string) => void
  onSources?: (citations: Citation[]) => void
  onDelta?: (text: string) => void
  onDone?: (response: InteractResponse) => void
  onError?: (message: string) => void
}

/**
 * Streaming Interact over SSE (Piece 81): sources → delta… → done,
 * where done carries the full InteractResponse. Mirrors queryStream's
 * transport, including the 401 refresh retry and the rule that a
 * stream which delivered a real error does not throw for the
 * missing Done.
 */
export async function interactStream(
  payload: { document_ids: string[]; action: string; question?: string; refine_terms?: string[]; source: InteractSource },
  handlers: InteractStreamHandlers,
  signal?: AbortSignal,
): Promise<void> {
  if (demoMode) return simulateInteractStream(payload, handlers, signal)
  async function attempt(isRetry: boolean): Promise<void> {
    const res = await fetch('/api/v1/knowledge/interact/stream', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        ...(tokens.access ? { Authorization: `Bearer ${tokens.access}` } : {}),
      },
      body: JSON.stringify({
        document_id: payload.document_ids[0],
        document_ids: payload.document_ids,
        action: payload.action,
        question: payload.question,
        refine_terms: payload.refine_terms?.length ? payload.refine_terms : undefined,
        source: payload.source,
      }),
      signal,
    })
    if (res.status === 401 && !isRetry && tokens.refresh) {
      const r = await axios.post('/api/v1/auth/refresh', { refresh_token: tokens.refresh })
      tokens.save(r.data)
      return attempt(true)
    }
    if (!res.ok || !res.body) {
      const text = await res.text().catch(() => '')
      throw new Error(text || `stream failed (${res.status})`)
    }
    const reader = res.body.getReader()
    const decoder = new TextDecoder()
    let buffer = ''
    let sawDone = false
    let sawError = false
    for (;;) {
      const { value, done } = await reader.read()
      if (done) break
      buffer += decoder.decode(value, { stream: true })
      let idx
      while ((idx = buffer.indexOf('\n\n')) >= 0) {
        const rawEvent = buffer.slice(0, idx)
        buffer = buffer.slice(idx + 2)
        let event = 'message'
        let data = ''
        for (const line of rawEvent.split('\n')) {
          if (line.startsWith('event:')) event = line.slice(6).trim()
          else if (line.startsWith('data:')) data += line.slice(5).trim()
        }
        if (!data) continue
        let parsed: Record<string, unknown>
        try { parsed = JSON.parse(data) } catch { continue }
        if (event === 'status') {
          const msg = String(parsed.message ?? '')
          if (msg.startsWith('error:')) { sawError = true; handlers.onError?.(msg.slice(6).trim()) }
          else handlers.onStatus?.(msg)
        } else if (event === 'sources') {
          handlers.onSources?.((parsed.citations as Citation[]) ?? [])
        } else if (event === 'delta') {
          handlers.onDelta?.(String(parsed.text ?? ''))
        } else if (event === 'done') {
          sawDone = true
          handlers.onDone?.(parsed.response as InteractResponse)
        }
      }
    }
    if (!sawDone && !sawError) throw new Error('stream ended unexpectedly')
  }
  return attempt(false)
}

export interface AgentChatStreamHandlers {
  onStatus?: (message: string) => void
  onToolCall?: (n: number, tool: string, argsDigest: string) => void
  onToolResult?: (n: number, tool: string, status: string, summary: string) => void
  onSubAgent?: (phase: string, n: number, goal?: string, stopped?: string, steps?: number, tokens?: number) => void
  onApprovalRequired?: (approval: AgentApproval) => void
  onExportCreated?: (exp: ExportInfo) => void
  onSources?: (citations: Citation[]) => void
  onDelta?: (text: string) => void
  /** Piece 98: one thinking trace from the run (Thinking on). */
  onThinking?: (text: string) => void
  onDone?: (done: { thread_id: string; run_id: string; tokens: number; stopped: string; edit_ids: string[]; exports: ExportInfo[] }) => void
  onError?: (message: string, partial: boolean) => void
}

/**
 * Streaming Agent Chat turn over SSE (Piece 86): status → tool_call /
 * tool_result / subagent / approval_required → sources → delta… →
 * done. Same transport contract as queryStream: fetch + reader, the
 * 401 refresh retry, and a stream that delivered a real error does
 * not throw for the missing Done.
 */
export async function agentChatStream(
  payload: { message: string; thread_id?: string; matter_id?: string; matter_ids?: string[]; doc_ids?: string[]; profile?: string; web?: boolean; thinking?: boolean },
  handlers: AgentChatStreamHandlers,
  signal?: AbortSignal,
): Promise<void> {
  if (demoMode) return simulateAgentChatStream(payload, handlers, signal)
  async function attempt(isRetry: boolean): Promise<void> {
    const res = await fetch('/api/v1/agent/chat/stream', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        ...(tokens.access ? { Authorization: `Bearer ${tokens.access}` } : {}),
      },
      body: JSON.stringify({
        message: payload.message,
        thread_id: payload.thread_id ?? null,
        matter_id: payload.matter_id ?? null,
        matter_ids: payload.matter_ids ?? [],
        doc_ids: payload.doc_ids ?? [],
        profile: payload.profile ?? null,
        web: payload.web ?? false,
        thinking: payload.thinking ?? false,
      }),
      signal,
    })
    if (res.status === 401 && !isRetry && tokens.refresh) {
      const r = await axios.post('/api/v1/auth/refresh', { refresh_token: tokens.refresh })
      tokens.save(r.data)
      return attempt(true)
    }
    if (!res.ok || !res.body) {
      const text = await res.text().catch(() => '')
      throw new Error(text || `stream failed (${res.status})`)
    }
    const reader = res.body.getReader()
    const decoder = new TextDecoder()
    let buffer = ''
    let sawDone = false
    let sawError = false
    for (;;) {
      const { value, done } = await reader.read()
      if (done) break
      buffer += decoder.decode(value, { stream: true })
      let idx
      while ((idx = buffer.indexOf('\n\n')) >= 0) {
        const rawEvent = buffer.slice(0, idx)
        buffer = buffer.slice(idx + 2)
        let event = 'message'
        let data = ''
        for (const line of rawEvent.split('\n')) {
          if (line.startsWith('event:')) event = line.slice(6).trim()
          else if (line.startsWith('data:')) data += line.slice(5).trim()
        }
        if (!data) continue
        let parsed: Record<string, unknown>
        try { parsed = JSON.parse(data) } catch { continue }
        if (event === 'status') {
          handlers.onStatus?.(String(parsed.message ?? ''))
        } else if (event === 'tool_call') {
          handlers.onToolCall?.(Number(parsed.n ?? 0), String(parsed.tool ?? ''), String(parsed.args_digest ?? ''))
        } else if (event === 'tool_result') {
          handlers.onToolResult?.(Number(parsed.n ?? 0), String(parsed.tool ?? ''), String(parsed.status ?? ''), String(parsed.summary ?? ''))
        } else if (event === 'subagent') {
          handlers.onSubAgent?.(
            String(parsed.phase ?? ''),
            Number(parsed.n ?? 0),
            parsed.goal != null ? String(parsed.goal) : undefined,
            parsed.stopped != null ? String(parsed.stopped) : undefined,
            Number(parsed.steps ?? 0),
            Number(parsed.tokens_estimate ?? 0),
          )
        } else if (event === 'approval_required') {
          handlers.onApprovalRequired?.({
            edit_id: String(parsed.edit_id ?? ''),
            doc_id: String(parsed.doc_id ?? ''),
            doc_title: String(parsed.doc_title ?? ''),
            instruction: String(parsed.instruction ?? ''),
            diff: (parsed.diff as PassageDiff) ?? { added: [], removed: [] },
            kind: String(parsed.kind ?? 'edit'),
            chunk_count: Number(parsed.chunk_count ?? 0),
            content_preview: String(parsed.content_preview ?? ''),
            auto_applied: parsed.auto_applied != null ? String(parsed.auto_applied) : null,
          })
        } else if (event === 'export_created') {
          handlers.onExportCreated?.(parsed.export as ExportInfo)
        } else if (event === 'sources') {
          handlers.onSources?.((parsed.citations as Citation[]) ?? [])
        } else if (event === 'thinking') {
          handlers.onThinking?.(String(parsed.text ?? ''))
        } else if (event === 'delta') {
          handlers.onDelta?.(String(parsed.text ?? ''))
        } else if (event === 'done') {
          sawDone = true
          handlers.onDone?.({
            thread_id: String(parsed.thread_id ?? ''),
            run_id: String(parsed.run_id ?? ''),
            tokens: Number(parsed.tokens ?? 0),
            stopped: String(parsed.stopped ?? ''),
            edit_ids: (parsed.edit_ids as string[]) ?? [],
            exports: (parsed.exports as ExportInfo[]) ?? [],
          })
        } else if (event === 'error') {
          sawError = true
          handlers.onError?.(String(parsed.message ?? 'the agent run failed'), parsed.partial === true)
        }
      }
    }
    if (!sawDone && !sawError) throw new Error('stream ended unexpectedly')
  }
  return attempt(false)
}

export interface TranslateJob {
  id: string
  filename: string
  status: 'queued' | 'splitting' | 'translating' | 'rebuilding' | 'merging' | 'done' | 'failed'
  message: string
  source: string
  target: string
  total_pages: number
  pages_done?: number
  progress_pct?: number
  progress_unit?: string
  chunks_total: number
  chunks_done: number
  current_chunk: string
  error: string | null
  created_at: string
  updated_at?: string
  input_format?: string
  output_format?: string
  source_kind?: string
  output_choice?: string
  pages_state?: string[]
  workers?: number
  queue_position?: number
  pages_per_min?: number
}

export interface TranslateSourceDoc {
  id: string
  title: string
  filename: string
  format: string
  has_original: boolean
  chars: number
}

export interface TranslateSources {
  vault: TranslateSourceDoc[]
  private: TranslateSourceDoc[]
  private_locked: boolean
}

export interface TranslateRuntime {
  ready: boolean
  missing: string[]
}

export const translateApi = {
  async status(): Promise<TranslateRuntime> {
    const r = await api.get<TranslateRuntime>('/translate/status')
    return r.data
  },
  async create(file: File, source: string, target: string, onProgress?: (pct: number) => void, format: string = 'exact'): Promise<{ id: string }> {
    const form = new FormData()
    form.append('file', file)
    form.append('source', source)
    form.append('target', target)
    try {
      const r = await api.post<{ id: string }>('/translate/jobs', form, {
        onUploadProgress: (e) => {
          if (onProgress && e.total) onProgress(Math.round((e.loaded / e.total) * 100))
        },
      })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async sources(): Promise<TranslateSources> {
    const r = await api.get<TranslateSources>('/translate/sources')
    return r.data
  },
  async createFromVault(vault: 'vault' | 'private', docId: string, source: string, target: string, format: string = 'exact'): Promise<{ id: string }> {
    try {
      const r = await api.post<{ id: string }>('/translate/jobs/from-vault', {
        vault, doc_id: docId, source, target, format,
      })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async remove(id: string): Promise<void> {
    try { await api.delete(`/translate/jobs/${id}`) } catch (e) { throw new Error(err(e)) }
  },
  async rerun(id: string, target: string, format: string): Promise<{ id: string }> {
    try {
      const r = await api.post<{ id: string }>(`/translate/jobs/${id}/rerun`, { target, format })
      return r.data
    } catch (e) { throw new Error(err(e)) }
  },
  async list(): Promise<TranslateJob[]> {
    const r = await api.get<TranslateJob[]>('/translate/jobs')
    return r.data
  },
  async get(id: string): Promise<TranslateJob> {
    const r = await api.get<TranslateJob>(`/translate/jobs/${id}`)
    return r.data
  },
  async download(id: string): Promise<void> {
    const r = await api.get<Blob>(`/translate/jobs/${id}/download`, { responseType: 'blob' })
    const disposition = (r.headers?.['content-disposition'] as string | undefined) ?? ''
    const name = /filename="([^"]+)"/.exec(disposition)?.[1] ?? 'translated.pdf'
    const url = URL.createObjectURL(r.data)
    const a = document.createElement('a')
    a.href = url
    a.download = name
    a.click()
    window.setTimeout(() => URL.revokeObjectURL(url), 60_000)
  },
  async openView(id: string): Promise<void> {
    const r = await api.get<Blob>(`/translate/jobs/${id}/view`, { responseType: 'blob' })
    const url = URL.createObjectURL(r.data)
    window.open(url, '_blank', 'noopener')
    window.setTimeout(() => URL.revokeObjectURL(url), 60_000)
  },
}
