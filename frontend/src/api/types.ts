/** API shapes — mirrors the legal-rag-server routes exactly. */

export interface UserView {
  id: string
  email: string
  role: string // 'user' | 'admin'
}

export interface TokenPair {
  access_token: string
  refresh_token: string
  token_type?: string
  expires_in?: number
}

export interface AuthResponse {
  user: UserView
  tokens: TokenPair
}

export type QueryMode = 'naive' | 'local' | 'global' | 'hybrid' | 'mix' | 'bypass'

/** Citator treatment status of a cited authority. A status is only
 *  ever asserted with a cited passage (`evidence_passage`); `unknown`
 *  carries no evidence and is never a guess. */
export type TreatmentStatus = 'overruled' | 'followed' | 'distinguished' | 'applied' | 'good_law' | 'unknown'

export interface CitationTreatment {
  status: TreatmentStatus
  evidence_source_title?: string | null
  evidence_passage?: string | null
  evidence_doc_id?: string | null
}

export interface Citation {
  doc_id: string
  doc_title?: string | null
  chunk_id: string
  ordinal: number
  score: number
  snippet: string
  /** Pinpoint: the single sentence in the passage that supports the citation. */
  sentence?: string | null
  /** Staleness note when the cited document has been superseded. */
  stale?: string | null
  /** Origin URL for web citations (authority card link). */
  source_url?: string | null
  /** Publication / judgment date (YYYY-MM-DD) for web citations. */
  source_date?: string | null
  /** Citator treatment status with provenance (absent on old cached answers). */
  treatment?: CitationTreatment | null
}

/** Full text behind one citation, for the in-app source viewer modal. */
export interface SourceDocument {
  title?: string | null
  url?: string | null
  date?: string | null
  text: string
  /** Resolved corpus document id (corpus sources only). */
  document_id?: string | null
}

/** Citation-integrity receipt: markers mechanically checked against
 *  the source each one cites. */
export interface CitationAudit {
  checked: number
  verified: number
  stripped: number
}

export interface QueryAnswer {
  answer: string
  citations: Citation[]
  mode: QueryMode
  scope_note?: string | null
  /** True when served from a human-verified annotation. */
  verified?: boolean
  citation_audit?: CitationAudit | null
  /** HyDE / multi-query expansions used for retrieval, when the
   *  question triggered expansion. */
  expansions?: string[]
}

/** One parent chunk with its index-time augmentation (Vault view). */
export interface ChunkAug {
  id: string
  ordinal: number
  text_preview: string
  aug_keywords?: string
  aug_questions?: string
  hyper_id?: string
}

/** One hit from the corpus document search. */
export interface DocSearchHit {
  doc_id: string
  title: string
  matches: number
  title_match: boolean
  snippets: string[]
}

/** A custom sidebar tab an admin added to the user panel. */
export interface UiTab {
  id: string
  label: string
  kind: 'link' | 'page'
  url?: string
  content?: string
  visible: boolean
}

/** Public panel settings (admin-customized): branding, tabs, default mode. */
export interface PublicSettings {
  brand: { product_name: string; tagline: string }
  default_mode: string
  tabs: UiTab[]
}

/** A sealed document in the user's confidential vault (titles decrypted owner-side only while unlocked). */
export interface PrivateDocMeta {
  id: string
  title: string
  sha256: string
  chunks: number
  created_at: string
}

/** A matter workspace (mirrors crates/server/src/matters.rs). */
export interface MatterFolder {
  id: string
  name: string
  created_at: string
}

export interface Matter {
  id: string
  title: string
  client: string
  kind: string
  status: string // Active | On hold | Closed
  notes: string
  document_ids: string[]
  folders: MatterFolder[]
  is_default: boolean
  /** Owning Space id; absent/null = no space boundary. */
  space_id?: string | null
  /** Linked client record (Phase 2); null/absent = free-text
   *  `client` above is all there is, until a client is picked. */
  client_id?: string | null
  /** Case fields (Phase 1); null/absent on non-case workspaces. */
  case_number?: string | null
  cnr?: string | null
  court?: string | null
  bench?: string | null
  case_type?: string | null
  stage?: string | null
  /** ISO timestamp (UTC); display Asia/Kolkata. */
  filing_date?: string | null
  responsible_user_id?: string | null
  /** CNR v1 (Phase 4): district | high_court portal, and the
   *  manual status import stamp (source/checked-at/by). */
  cnr_court_level?: string | null
  status_source?: string | null
  status_checked_at?: string | null
  status_checked_by?: string | null
  last_order_date?: string | null
  created_by: string
  created_at: string
  updated_at: string
}

export interface SpaceMember {
  user_id: string
  email: string
  role: string // owner | editor | viewer
  fee_access?: boolean // editor explicitly granted fee access (owner by default)
}

export interface Space {
  id: string
  name: string
  owner_id: string
  members: SpaceMember[]
  created_at: string
  updated_at: string
}

export interface MatterSummary extends Matter {
  document_count: number
  activity_count: number
}

export interface MatterDetail extends Matter {
  documents: DocumentInfo[]
}

/** A client record (Phase 2; mirrors crates/server/src/cases.rs).
 *  Scoped to one Space: viewer reads, editor writes, owner deletes.
 *  One client, many matters (Matter.client_id). */
export interface Client {
  id: string
  space_id: string
  name: string
  kind: string // individual | company
  email?: string | null
  phone?: string | null
  address?: string | null
  notes?: string | null
  created_by: string
  created_at: string
  updated_at: string
}

/** Case records (case management Phase 1; mirrors crates/server/src/cases.rs).
 *  Dates are UTC instants — display Asia/Kolkata with weekday. */
export interface Hearing {
  id: string
  matter_id: string
  space_id: string
  hearing_at: string
  court?: string | null
  bench?: string | null
  purpose: string
  outcome?: string | null
  next_date?: string | null
  /** Server-maintained link to the hearing next_date created. */
  next_hearing_id?: string | null
  order_document_id?: string | null
  /** "manual-ecourts" when a CNR import created/moved it. */
  source?: string | null
  created_by: string
  created_at: string
  updated_at: string
}

/** Phase 4: outcome/next date proposed from an uploaded order.
 *  Nothing is written server-side — the human confirms (creates
 *  the hearing), edits in the hearing form, or discards. */
export interface HearingProposal {
  outcome: string | null
  next_date: string | null
  confidence: number // 0..1
  source_document_id: string
  source_title: string | null
  method: string // llm | deterministic
}

export interface CaseTask {
  id: string
  matter_id: string
  space_id: string
  title: string
  due_at?: string | null
  assignee_user_id?: string | null
  status: string // open | done
  priority: string
  kind: string // task | deadline | limitation
  completed_at?: string | null
  completion_note?: string | null
  created_by: string
  created_at: string
  updated_at: string
}

/** One row of GET /cases: the matter's case fields flattened, plus the
 *  derived next hearing and open task count. */
export interface CaseSummary extends Matter {
  next_hearing_at: string | null
  next_hearing: Hearing | null
  open_task_count: number
}

/** One due in-app reminder (GET /cases/reminders). `at` is the hearing
 *  or task-due instant; `rule` says when the reminder fires. */
export interface CaseReminder {
  id: string
  kind: string // hearing | task
  /** task | deadline | limitation; null for hearings. */
  task_kind?: string | null
  record_id: string
  matter_id: string
  space_id: string
  title: string
  at: string
  rule: string // 7d | 1d | morning_of | overdue
  matter_title: string
}

export interface CaseCalendar {
  hearings: (Hearing & { matter_title: string })[]
  tasks: (CaseTask & { matter_title: string })[]
}

/** One member's workload row (GET /cases/workload). user_id null =
 *  unassigned work in that Space. Viewers get no row — they cannot
 *  be assignee/responsible. */
export interface WorkloadRow {
  space_id: string
  space_name: string
  user_id: string | null
  email: string | null
  role: string | null // owner | editor
  open_cases: number
  hearings_this_week: number
  overdue_tasks: number
}

/** Practice reports (GET /cases/reports): own Spaces only;
 *  fees null without fee access in any in-scope Space. */
export interface ReportsView {
  total_cases: number
  by_stage: { label: string | null; count: number }[]
  by_court: { label: string | null; count: number }[]
  hearings_by_month: { month: string; count: number }[]
  fees: {
    billed_paise: number
    collected_paise: number
    outstanding_paise: number
  } | null
}

export interface WorkloadView {
  /** Current IST week (Mon 00:00 – next Mon 00:00 Asia/Kolkata)
   *  as UTC instants, [week_start, week_end). */
  week_start: string
  week_end: string
  rows: WorkloadRow[]
}

/** Fees/invoices (Phase 3; mirrors routes/cases.rs). Money is
 *  exact integer paise; access is owner or granted editor only. */
export interface FeeEntry {
  id: string
  matter_id: string
  space_id: string
  kind: string // fee | expense | time
  amount_paise: number
  description: string
  entry_date: string
  billable: boolean
  invoice_id?: string | null
  minutes?: number | null
  rate_paise_per_hour?: number | null
  created_by: string
  created_at: string
  updated_at: string
}

export interface ClientPayment {
  id: string
  space_id: string
  invoice_id: string
  amount_paise: number
  paid_on: string
  method: string
  reference?: string | null
  created_by: string
  created_at: string
  updated_at: string
}

export interface InvoiceView {
  id: string
  space_id: string
  client_id: string
  client_name?: string | null
  matter_id?: string | null
  matter_title?: string | null
  number: string
  fee_entry_ids: string[]
  subtotal_paise: number
  tax_bps: number
  tax_paise: number
  total_paise: number
  paid_paise: number
  balance_paise: number
  status: string // draft | sent | overdue (derived) | paid | void
  issued_on?: string | null
  due_on?: string | null
  /** Fee lines frozen at send; void keeps them. */
  snapshot_lines?: {
    fee_entry_id: string
    description: string
    kind: string
    entry_date: string
    amount_paise: number
  }[]
  payments: ClientPayment[]
  created_by: string
  created_at: string
  updated_at: string
}

/** Space-level audit entry (client/membership changes). */
export interface SpaceActivity {
  id: string
  user_email: string
  kind: string
  title: string
  detail: string
  created_at: string
}

export interface OutstandingView {
  invoices: InvoiceView[]
  total_outstanding_paise: number
  overdue_paise: number
  overdue_count: number
}

export interface TimelineItem {
  at: string
  kind: string
  title: string
  detail: string
  excerpt: string
  citations: number
  tokens: number
  user_email: string
  /** Piece 33: backing activity entry id — present only on
   *  deletable history entries (absent on system timeline items). */
  id?: string
}

export interface MatterMemory {
  document_count: number
  chunk_count: number
  entities: { name: string; kind: string; mentions: number }[]
  activity_count: number
  last_activity_at: string | null
}

/** Legal-validity metadata for a document (all fields optional). */
export interface DocMeta {
  jurisdiction?: string | null
  effective_from?: string | null
  effective_to?: string | null
  superseded_by?: string | null
}

export interface DocumentInfo {
  id: string
  title: string
  source_uri: string
  chars: number
  chunks: number
  chunk_ids: string[]
  ingested_at: string
  meta?: DocMeta
}

export interface IngestReport {
  documents: number
  chunks: number
  entities: number
  relations: number
  modal_processed: number
  doc_id?: string | null
  matter_id?: string | null
}

export interface CorpusStats {
  documents: number
  chunks: number
  entities: number
  relations: number
}

export interface Entity {
  name: string
  kind: string
  description: string
  chunk_ids: string[]
}

export interface Relation {
  from: string
  to: string
  description: string
  chunk_ids: string[]
}

export interface GraphView {
  entities: Entity[]
  relations: Relation[]
}

export interface EvidenceNote {
  claim: string
  source: string
}

export interface Hypothesis {
  question: string
  prediction: string
  status: string // supported | refuted | inconclusive
  evidence: EvidenceNote[]
}

export interface Conflict {
  topic: string
  position_a: string
  position_b: string
}

export interface ResearchReport {
  question: string
  conclusion: string
  hypotheses: Hypothesis[]
  conflicts: Conflict[]
  open_points: string[]
  citations: Citation[]
}

export interface WorkflowStepDef {
  id: string
  name: string
  mode?: string
  top_k?: number
  focus?: string | null
  use_web?: boolean
}

export interface WorkflowDef {
  id: string
  name: string
  description: string
  input_label: string
  steps: WorkflowStepDef[]
}

export interface StepResult {
  step_id: string
  name: string
  findings: string
  citations: Citation[]
}

export interface WorkflowRun {
  workflow_id: string
  workflow_name: string
  input: string
  steps: StepResult[]
  final_report: string
  citations: Citation[]
  /** finished | budget_tokens (Piece 80 per-run budgets). */
  stopped: string
  tokens_estimate: number
}

/** One branch of a lead plan (Piece 80 plan approval). */
export interface PlanBranch {
  query: string
  why: string
}

/** Agent run history row (Piece 80). */
export interface RunSummary {
  id: string
  kind: string
  name: string
  input: string
  status: string
  steps: number
  tokens: number
  created_at: string
}

/** A recorded run in full, report included. */
export interface RunRecord extends RunSummary {
  report: string
  error: string | null
  /** Piece 84: tool-call trace (tool-agent runs only). */
  trace?: ToolTraceEntry[]
}

/** One step of a Piece 80 up-front plan (the tool agent's approval unit). */
export interface PlannedStep {
  action: string
  query: string
  reason: string
}

/** Piece 84: one recorded tool call in a tool-agent run. */
export interface ToolTraceEntry {
  n: number
  tool: string
  args_digest: string
  status: string
  error?: string | null
  result_chars: number
  tokens_estimate: number
  duration_ms: number
  child?: { goal: string; stopped: string; steps: number; tokens_estimate: number } | null
}

/** Piece 84: a tool-agent run — the model drove the tool loop. */
export interface ToolRun {
  goal: string
  trace: ToolTraceEntry[]
  final_report: string
  citations: Citation[]
  stopped: string
  tokens_estimate: number
  plan: PlannedStep[]
}

/** Piece 85: a passage-level diff between two document versions. */
export interface PassageDiff {
  added: string[]
  removed: string[]
}

/** Piece 85: a document edit proposal and its provenance receipt.
 *  Piece 90: the same store carries create/delete proposals —
 *  `kind` says which operation the record proposes. */
export interface EditRecord {
  id: string
  owner_email: string
  owner_id: string
  /** shared | private */
  source: string
  /** edit | create | delete */
  kind: string
  /** create: the Workspace the new document is filed into on approval. */
  matter_id?: string | null
  /** delete: the target's chunk count at proposal time. */
  chunk_count?: number
  /** create: the requested file format (md | txt). */
  format?: string | null
  doc_id: string
  root_doc_id: string
  doc_title: string
  instruction: string
  /** pending | approved | rejected */
  status: string
  /** Held only while pending. */
  edited_text: string
  diff: PassageDiff
  run_id?: string | null
  created_at: string
  decided_at?: string | null
  approver?: string | null
  result_doc_id?: string | null
  version?: number | null
  receipt?: string | null
}

/** Piece 85: one version in a document's lineage. */
export interface VersionView {
  version: number
  doc_id: string
  title: string
  current: boolean
  instruction?: string | null
  approver?: string | null
  receipt?: string | null
  decided_at?: string | null
}

/** Piece 86: a pending edit proposal as the agent loop reports it.
 *  Piece 90: generalized to file operations (kind + card fields). */
export interface EditProposalInfo {
  edit_id: string
  doc_id: string
  doc_title: string
  instruction: string
  diff: PassageDiff
  /** edit | create | delete */
  kind: string
  chunk_count: number
  content_preview: string
}

/** Piece 94: one document export the agent handed over — a
 *  record in the export store; the file itself downloads from
 *  the server when the button is clicked. */
export interface ExportInfo {
  id: string
  doc_id: string
  doc_title: string
  /** pdf | docx | rtf | original */
  format: string
  filename: string
}

/** Piece 86: one message in an Agent Chat thread. */
export interface AgentChatMessage {
  role: 'user' | 'assistant'
  text: string
  created_at: string
  run_id?: string | null
  tokens?: number
  stopped?: string | null
  trace?: ToolTraceEntry[]
  citations?: Citation[]
  edit_ids?: string[]
  /** Piece 94: export store ids of the files this turn handed over. */
  export_ids?: string[]
  doc_ids?: string[]
  /** Piece 98: the turn's thinking traces, in turn order
   *  (Thinking toggle on) — rendered as a collapsible section. */
  thinking?: string[]
}

/** Piece 86: a full Agent Chat thread. */
export interface AgentChatThread {
  id: string
  matter_id?: string | null
  /** Piece 97: the thread's multi-Workspace selection — the
   *  Workspaces checked in the composer. Empty/absent = whole
   *  vault (or the single `matter_id` for a pre-97 thread). */
  matter_ids?: string[]
  title: string
  messages: AgentChatMessage[]
  /** Piece 92: the thread's agent profile (full | research | drafting). */
  profile?: string
  /** Piece 93: the session event log (the panel reads the
   *  approval_grant / approval_grant_revoked events from it to
   *  show the thread's active approval grants). */
  events?: Array<{ type: string; class?: string }>
  created_at: string
  updated_at: string
}

/** Piece 86: the sidebar row for one Agent Chat thread. */
export interface AgentChatThreadSummary {
  id: string
  matter_id?: string | null
  title: string
  message_count: number
  /** Piece 92: the thread's agent profile. */
  profile?: string
  updated_at: string
}

/** Piece 86: the blocking chat turn's response. */
export interface AgentChatTurn {
  thread_id: string
  message: AgentChatMessage
  run_id: string
  tokens: number
  stopped: string
  citations: Citation[]
  proposals: EditProposalInfo[]
  /** Piece 94: the turn's document exports. */
  exports: ExportInfo[]
}

/** Piece 86: an approval_required stream event's payload.
 *  Piece 90: kind + the create/delete card fields ride along. */
export interface AgentApproval {
  edit_id: string
  doc_id: string
  doc_title: string
  instruction: string
  diff: PassageDiff
  /** edit | create | delete */
  kind: string
  chunk_count: number
  content_preview: string
  /** Piece 93: set when the proposal was auto-approved under a
   *  per-thread approval grant — the write's receipt. */
  auto_applied?: string | null
}

export interface AgentStepTrace {
  n: number
  action: string
  input: string
  reason: string
  findings: string
  citations: Citation[]
}

export interface SubAgentReceipt {
  role: string
  name: string
  input: string
  contribution: string
  citations: Citation[]
  tokens_used: number
  status: string
  elapsed_ms: number
}

export interface AutonomousRun {
  goal: string
  /** Legacy planner-executor steps; absent on orchestrated runs. */
  steps?: AgentStepTrace[]
  final_report: string
  citations: Citation[]
  stopped: string
  max_steps?: number
  /** Orchestrated runs only: one receipt per sub-agent. */
  sub_agents?: SubAgentReceipt[]
  /** Orchestrated runs only: unresolved conflicts, flagged not hidden. */
  conflicts?: string[]
  total_tokens?: number
  /** Legacy runs only: estimated tokens spent (Piece 80). */
  tokens_estimate?: number
}

export interface CacheStats {
  llm: { hits: number; misses: number; entries: number } | null
  embeddings: { hits: number; misses: number; entries: number } | null
}

/** Workspace alerts (Piece 79): a case/query watch on a Workspace. */
export interface AlertWatch {
  id: string
  owner_email: string
  matter_id: string
  kind: string // case | query
  text: string
  created_at: string
  last_checked_at?: string | null
  seen_keys: string[]
}

export interface AlertHit {
  id: string
  watch_id: string
  key: string
  title: string
  snippet: string
  url?: string | null
  source: string // corpus | web
  found_at: string
  read: boolean
}

export interface WatchView extends AlertWatch {
  hits: AlertHit[]
  unread: number
}

export interface AlertCheckResult {
  baseline: boolean
  new_hits: number
  legs_failed: string[]
  watch: WatchView
}

/** Court registry (Phase A): family → court → bench → case type. */
export interface CourtFamily {
  code: string
  name: string
  sort: number
  active: boolean
}

export interface IdentifierScheme {
  code: string
  label: string
  example: string | null
  alias: boolean // true = alias identifier, not canonical identity
}

export interface Court {
  code: string
  family: string
  name: string
  cnr_prefixes: string[]
  portal_url: string | null
  deep_link: string | null
  /** Phase F manual-check URL pattern with {placeholders}. */
  deep_link_template: string | null
  identifier_modes: string[]
  identifier_schemes: IdentifierScheme[]
  search_modes: string[]
  alias_of: string | null // legacy forum routed to successor (IPAB)
  adapter_note: string | null
  live_status: string // live | partial | not_live
  sort: number
  active: boolean
}

export interface CourtBench {
  code: string
  court: string
  name: string
  cnr_prefixes: string[]
  portal_url: string | null
  deep_link: string | null
  live_status: string
  sort: number
  active: boolean
}

export interface CourtCaseType {
  court: string
  bench: string | null // null = court-wide (tribunals)
  code: string
  label: string
  sort: number
  active: boolean
}

/** Court cases (Phase B): corpus-grouped case entity. */
export interface CourtCase {
  canonical_key: string
  court_code: string
  bench_code: string | null
  case_type: string | null
  case_number: string | null
  case_year: number | null
  cnr: string | null
  title: string | null
  petitioners: string[]
  respondents: string[]
  judges: string[]
  advocates: string[]
  status: string | null
  disposal_nature: string | null
  filing_number: string | null
  filing_date: string | null
  registration_number: string | null
  registration_date: string | null
  first_hearing_date: string | null
  next_hearing_date: string | null
  last_order_date: string | null
  last_synced_at: string | null
  source: string
  /** Phase F alias identifiers by scheme code. */
  aliases: Record<string, string>
  relations: { relation: string; case_key: string }[] // appeal_of | ia_of
  summary?: string | null
  headnote?: string | null
  /** G5 inferred facets: value + confidence + provenance. */
  practice_area?: import('../lib/courtResearch').InferredFacet | null
  precedent_value?: import('../lib/courtResearch').InferredFacet | null
}

export interface CourtCaseSummary extends CourtCase {
  orders_count: number
  official_deep_link: string | null
  official_deep_link_kind: string | null // portal_search_unverified | portal_home
  /** G3 research search: court type (registry family), labels,
   *  match reason, provenance/freshness chips. */
  court_type: string | null
  court_type_label: string | null
  court_label: string | null
  bench_label: string | null
  match_reason: string // exact_cnr | exact_diary | exact_case_number | exact_alias | title | party | ...
  exact: boolean
  latest_order: { title: string | null; order_date: string | null; order_type?: string } | null
  final_order_found?: boolean
  document_types: string[] // pdf | doc | docx | other | none
  summary_available: boolean
  provenance_label: string
  freshness: string // fresh | stale | not_synced
}

export interface CourtFacetCount {
  value: string
  label: string
  count: number
}

export interface CourtCaseSearchResponse {
  results: CourtCaseSummary[]
  total: number
  facets: Record<string, CourtFacetCount[]>
  /** Inferred facets no case carries yet (named, never faked). */
  unavailable_facets: string[]
}

export interface CourtCaseOrder {
  // Server never sends the raw S3 key; source_url is https-only.
  order_date: string | null
  title: string | null
  content_hash: string
  doc_id: string | null
  document_type: string // pdf | doc | docx | other
  source_url: string | null
  order_type?: string // final | interim | daily | unknown
  private?: boolean
}

export interface CourtCaseHearing {
  business_date: string | null
  hearing_date: string | null
  purpose: string | null
  judge: string | null
  cause_list_type: string | null
}

export interface CourtCaseDetail {
  case: CourtCase
  orders: CourtCaseOrder[]
  hearingHistory: CourtCaseHearing[]
  provenance: unknown
  official_deep_link: string | null
  official_deep_link_kind: string | null // portal_search_unverified | portal_home
  last_synced_at: string | null
  linked_matters: { matter_id: string; title: string; space_id: string | null }[]
  /** fresh | stale | needs_manual (Phase C) */
  sync_state: string
  sync_reason?: string
  identifier_schemes: IdentifierScheme[]
  adapter_note: string | null
  /** G4 prefill + G4b fallback chain (see lib/courtPrefill). */
  prefill: import('../lib/courtPrefill').CourtPrefill
  fallback: import('../lib/courtPrefill').CourtFallbackStep[]
  final_order_found?: boolean
  private_orders_visible?: boolean
}

export interface CourtWorkspaceCheck {
  duplicate: {
    matter_id: string; title: string; space_id: string; match_reason: string
  } | null
  prefill: import('../lib/courtPrefill').CourtPrefill
  fallback: import('../lib/courtPrefill').CourtFallbackStep[]
}

export interface CourtLookupInput {
  court?: string
  bench?: string
  case_type?: string
  number?: string
  year?: number
  cnr?: string
  aliases?: Record<string, string>
  relations?: { relation: string; case_key: string }[]
}

export interface CourtHearingProposal {
  id: string
  matter_id: string
  case_key: string
  proposed_date: string
  source: string
  status: string // pending | confirmed | discarded
  hearing_id: string | null
}

export interface CourtAlert {
  id: string
  case_key: string
  matter_id: string
  matter_title: string
  field: string // status | next_date | new_order | disposal
  old_value: string | null
  new_value: string | null
  detected_at: string
}

export interface CourtImportInput {
  source_url: string
  status?: string
  next_hearing_date?: string
  hearings: { hearing_date?: string; purpose?: string; judge?: string }[]
  orders: { order_date?: string; source_url?: string; title?: string; order_type?: string }[]
  aliases?: Record<string, string>
  relations?: { relation: string; case_key: string }[]
}

/** Phase E analysis: summary/headnote/key facts + citations.
 *  method extractive = labelled no-AI fallback, model null. */
export interface CourtCaseAnalysis {
  canonical_key: string
  summary: string
  headnote: string | null
  key_facts: string[]
  citations: {
    doc_id: string | null
    chunk_ids: string[]
    order_date: string | null
    title: string | null
  }[]
  generated_at: string | null
  model: string | null
  method: string // llm | extractive | none
  cached: boolean
  /** ready | insufficient_data (existing stub, no order text yet) */
  status?: string
  fallback?: import('../lib/courtPrefill').CourtFallbackStep[]
  final_order_found?: boolean
  includes_interim?: boolean
}

/** G5 whole-case analysis: sections + order citations +
 *  included/unavailable documents. method extractive = labelled
 *  no-AI fallback. */
export interface CourtWholeCaseAnalysis {
  procedural_history: string
  issues: string[]
  arguments: string[]
  orders: string[]
  status: string
  next_steps: string[]
  citations: CourtCaseAnalysis['citations']
  documents_included: {
    doc_id: string | null; order_date: string | null
    title: string | null; reason: string | null
  }[]
  documents_unavailable: {
    doc_id: string | null; order_date: string | null
    title: string | null; reason: string | null
  }[]
  generated_at: string | null
  model: string | null
  method: string // llm | extractive
  hash: string
  order_count: number
  incremental: boolean
  new_orders: number
  cached: boolean
  latest_order_hash: string | null
  final_order_found?: boolean
  includes_interim?: boolean
  status_label?: string
}

export interface CourtCoverageBucket {
  key: string; label: string; cases: number; orders: number
  documents: number; documents_unavailable: number
  summary_available: number; analysis_available: number
  needs_manual: number; stale: number; not_synced: number
  practice_area_inferred: number; precedent_inferred: number
  last_synced_at: string | null; latest_order_date: string | null
}

/** G5 coverage dashboard: counts over our records only. */
export type CourtCoverage = import('../lib/courtResearch').CoverageTotals & {
  practice_area_inferred: number
  precedent_inferred: number
  corpus_sourced: number
  manual_sourced: number
  other_sourced: number
  by_family: CourtCoverageBucket[]
  by_court: CourtCoverageBucket[]
  by_bench: CourtCoverageBucket[]
  notes: string[]
}

export interface CnrDetect {
  family: string
  court: string
  bench: string | null
}
