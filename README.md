# Juris Vault AI

**Legal document intelligence for Indian law practice** — a retrieval-augmented
generation (RAG) system that answers questions, drafts documents, runs
structured research, and executes agentic legal workflows over a firm's own
document vault, with every answer grounded in cited, verifiable sources.

- **Owner:** Jishan — Juris Vault AI Team
- **Status:** v0.1.0 — feature-complete development system, live-verified end to end (21 Oct 2026)
- **Audience for this repo:** engineering, infrastructure, and AWS platform teams
- **Deep documentation:** [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) · [docs/ADR.md](docs/ADR.md) · [CHANGELOG.md](CHANGELOG.md) · [DEPLOY.md](DEPLOY.md) · [Architecture & ADR as PDF](docs/Juris-Vault-AI-Architecture-and-ADR.pdf)

---

## What it does

| Surface | Capability |
|---|---|
| **Knowledge** | Grounded Q&A over the vault (plus optional live web blending), streamed token-by-token, with sentence-level citation pinpoints, a citation-integrity audit, an in-app source viewer that highlights the exact cited sentence, and an "As of" control — ask as of a date and jurisdiction, applied as a hard legal-validity boundary. Every cited authority also carries a Citator treatment status with its passage as provenance (Overruled / Followed / Distinguished / Applied / Good law / Unknown — never asserted without a cited passage, never a silent drop), detected deterministically from judgments in the vault at ingest. Retrieval runs a Spice-grade fusion suite rewritten natively in Rust (RRF / weighted RRF / DBSF, an in-fusion statute term, rank-interleave leg merging, and a stale-while-revalidate retrieval cache) — no sidecar search runtime. |
| **Vault** | Document ingestion: PDF (text layer + Surya OCR for scans, incl. Hindi/Devanagari), pasted text, S3 import. Parent-child chunking, knowledge-graph extraction, per-document status, and legal-validity metadata (jurisdiction, in-force dates, superseded-by) per document. Password-protected PDFs accepted via an optional `file_password` (decrypted in memory; wrong password is a distinct error; encrypted S3 objects are skipped per-file, never batch-halting). |
| **Workspaces** ("Living Workspace") | Matter workspaces. Retrieval is hard-scoped to the workspace's documents — a confidentiality boundary, not a filter hint. Workspaces can be grouped into multi-tenant **Spaces** with owner/editor/viewer roles; non-members cannot even see that a space's workspaces exist. |
| **Case Management** (Phase 1 merged 31 Dec 2026; Phases 2–4 in `feat/case-management-phases-2-4`, not yet claimed live) | Case core inside Workspace: case fields, parties, hearings, tasks, Cases / Calendar / Tasks views, dashboard practice widget, New case flow, server-linked next hearing, closed-case handling, optimistic locking. Phase 2: Space-scoped Clients linked to matters (Clients tab, Overview client picker) and per-member Workload (IST week). Phase 3: Fees — fee/expense/time entries, invoices and payments in exact integer paise (tax in basis points), Outstanding view, invoice PDF/CSV export; money is owner-or-granted-editor only, no admin bypass. Phase 4: propose next hearing date from an uploaded order (human confirms/edits/discards), CNR v1 manual eCourts check (official-portal deep link + manual status import; the server makes no external eCourts call), client-update draft, and practice Reports. Case data requires Space membership (viewer read-only, no admin bypass). In-app IST reminders at 7 days / 1 day / morning-of with a 7-day catch-up window and overdue up to 7 days past — in-app only, no email reminders (no mail sender). |
| **Court case sync + fetch-everything v2** (Phases A–F and G1–G6 in `feat/fetch-everything-v2`, built, not yet deployed) | Select court type → court → bench → case type from the server registry (SC + 25 High Courts + tribunals; or paste a CNR) and look a case up DB-first: corpus-grouped case with orders timeline, hearing history, status/next date and provenance. Stale/missing cases attempt a genuinely public no-captcha delta; a captcha/login wall returns `needs_manual` with the official portal deep-link and structured manual import — no vendor, no captcha automation. Link a case to a Workspace matter (Space editor/owner, no admin bypass) for daily sync, change alerts, and hearing proposals a human confirms. Summary/headnote generated on demand from the latest orders (cached by latest-order hash, citations to order/chunk ids; labelled extractive fallback when no LLM is configured). Tribunal alias identifiers (filing/ack number, GSTIN, ARN, OIO/OIA, old consumer number, DFR) are stored and searchable; appeal/IA relations link tiers without overwriting each tier's number; IPAB legacy lookups route to the High Court IP Division. G1–G6 add: operator open-data HC/SC index merge by CNR (Dattam Labs, CC-BY-4.0, withheld list honoured), public cause-list ingest for SC/5 HCs/NCLT/ITAT (matched hearing + alert + pending proposal, never a silent calendar write), a faceted case-research workspace, Add-to-Workspace prefill with duplicate check and a 6-step fallback chain (secondary sites are link-out only, never scraped), whole-case analysis with cited orders, inferred practice-area/precedent facets (labelled, with confidence), and a coverage dashboard over our records only. |
| **Intelligence** | Per-document summary, chronology, key clauses, risks, and grounded chat. |
| **Draft** | Legal notice, agreement, IRAC memo, petition outline, advocate's letter — grounded in vault sources with citations. |
| **Research** | Hypothesis-driven research: framing → evidence gathering → adjudication → verdict-first report. |
| **Agent** | The all-in-one agent box (Piece 86, extended by Piece 87, harnessed by Piece 88): the user types a message — a question, a research commission, a drafting instruction, a document change, a named workflow — and the model picks its own tools from the canonical registry (`vault_search`, `read_document`, `list_workspace`, `web_research`, `graph_query`, `deep_research`, `draft_document`, `analyze_documents`, `run_workflow`, `team_research`, `edit_document`, `create_document`, `delete_document`, `rename_document`, `file_document`, `export_document`, `spawn_subagent`) inside budget/billing/run-history guardrails. File operations are complete (Piece 90): edits, creations, and deletions are proposals the user approves on inline cards before anything is written, created, or removed (deletions use the Vault's own single-delete path and refuse Confidential Vault documents outright); renames and Workspace filings are direct, traced metadata operations. Under the loop sits a Rust harness (Piece 88, the DeepSeek Harness architecture ported as patterns): tools register as plugin manifests whose admission the harness registry computes per run, every call passes a hook pipeline (schema → budget → Workspace-scope pre-hooks; trace + citation post-hooks, rejections fed back to the model), each chat thread keeps an append-only session event log from which the follow-up context is projected (decided edits enter as logged facts), long threads are compacted in place once the projection exceeds a character budget (`LEGAL_RAG_CONTEXT_BUDGET_CHARS`, default 24,000 — older turns fold into an extractive summary that always preserves decided file operations and pending proposals; Piece 91), threads can be forked from any message, a running turn can be stopped server-side (the run records as cancelled), each thread carries an agent profile (Full / Research / Drafting & files) that narrows the admitted plugin set at the registry level, and failed attempts are kept as durable log records outside the model's context (Piece 92). Approval is a policy, not per-action nagging (Piece 93): a card's “Approve & don't ask again in this thread” records a per-class grant (edit / create / delete) in the thread's session log, later proposals of that class in that thread apply immediately through the normal write path with auditable receipts and a Revoke control in the thread header, several pending proposals can be approved or rejected together, duplicate proposals of the same change are deduped (per-run guard + resulting-text hash), an approval whose change is already in the document resolves as superseded instead of a phantom version, a 0-chunk write-back fails loudly rather than reporting success, and a pending proposal's document can be downloaded from its card in the original format, Word, RTF, or PDF, and `team_research` hands a broad goal to the orchestrated research team for one reconciled report. The MCP server (`/mcp`) serves the harness's read-only plugins — `vault_search`, `read_document`, `list_workspace`, `graph_query`, `web_research` — through the same registry + hook pipeline (Piece 91); write plugins are deliberately not exposed over MCP. Live tool and sub-agent cards stream into the thread; document edits arrive as inline diff approvals and write back as new versions only on approval; drafts are generated by the drafting core and attached verbatim below the answer; and when the user asks for a file — a PDF, a Word document, an RTF, or the original upload — `export_document` (Piece 94) hands it over as a download button attached under the answer: the hand-over is recorded in an export store (no bytes stored), and the file is rendered fresh from the document's current text (or the retained original served byte-for-byte) when the button is clicked, so an export never serves a stale copy. Exports are read-class (the Research profile keeps them), top-level-chat only — never sub-agents, never MCP — and Confidential Vault documents are refused; `deep_research` runs the Research pipeline (and refuses Workspace-scoped runs rather than leak across the hard boundary); `analyze_documents` runs the Interact machinery over a named document set; `run_workflow` runs the fixed workflows. No existing tab or input was removed — Ask, Draft, Interact, and Research keep their own pages; the agent simply merges all of their capabilities into its one box as well. |
| **Agents** | Since Piece 89 the Agents page is the one agent box itself (the Piece 86 chat, on the Piece 88 harness): a single composer with threads, Workspace scoping, document references, live tool cards, and inline edit approvals; suggestion chips steer it to the fixed workflows (contract review, due diligence, IRAC memo, counter-argument), deep research, drafting, or the research team (`team_research`: a lead splits the goal across specialist researchers, a drafter, and an independent checker, then reconciles one cited report with per-sub-agent receipts). Run history sits below the chat, read-only. The fixed workflows and the orchestrated team also remain callable through the knowledge API (`orchestrated: false` selects the legacy planner-executor loop). |
| **Private Vault** | Client-confidential documents encrypted at rest (Argon2id → AES-256-GCM); searchable only while unlocked, never written to the shared corpus or logs. Optional dedicated (local) endpoints for private embeddings and answers, so sealed content need never reach the main providers. Password-protected PDF uploads accepted via `file_password` (decrypted in memory, password zeroized and never logged). |
| **Command Center** (`/admin`) | User management, corpus and vault operations, retrieval/model settings, per-surface prompt editing, Verified Answers (human-curated replies), golden-ruleset evaluation, hit-testing, billing and insights. |
| **Billing** | Token-metered plans — Free 50k tokens/mo · Basic ₹2,999/mo (2M) · Premium ₹9,999/mo (10M) — with quota enforcement (HTTP 402) and UPI checkout. |

Product differentiators: published-grade Indic OCR (Surya-only), Hindi↔English
cross-lingual retrieval (bge-m3), Living Workspace matter memory, provenance
receipts (citation-integrity audit), and primary-authority-first web research
(Supreme Court / Indian Kanoon / India Code sources are probed and ranked
ahead of news coverage).

## Architecture at a glance

```
┌──────────────────────────── Browser ────────────────────────────┐
│  User app (React 19 SPA)            Admin Command Center (SPA)  │
└──────────────┬───────────────────────────────┬──────────────────┘
               │  HTTPS / SSE                  │
┌──────────────▼───────────────────────────────▼──────────────────┐
│  legal-rag-server  (Rust · Axum · Tokio, single binary)         │
│  /api/v1/auth · /api/v1/vault · /api/v1/knowledge · /api/v1/    │
│  matters · /api/v1/billing · /api/v1/private-vault · /admin/*   │
├──────────────────────────────────────────────────────────────────┤
│  rag crate: ingest pipeline → parent-child chunks → hybrid      │
│  retrieval (vector + BM25 → RRF → reranker) → 6 LightRAG modes  │
│  → grounded generation → citation audit → caches                │
├──────────────┬───────────────┬────────────────┬─────────────────┤
│  LLM +       │  Vector store │  Sidecars      │  Persistence    │
│  embeddings  │  SereneDB     │  reranker :8081│  JSON stores +  │
│  (OpenAI-    │  :7890 (prod) │  OCR (Surya)   │  atomic         │
│  compatible) │  in-mem (dev) │  web search/   │  snapshots      │
│  Cloudflare  │               │  fetch         │  (LEGAL_RAG_    │
│  Workers AI  │               │                │  DATA_DIR)      │
└──────────────┴───────────────┴────────────────┴─────────────────┘
```

Full detail, data flows, and the AWS target topology: **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**.
Why each choice was made: **[docs/ADR.md](docs/ADR.md)**.

## Repository layout

```
crates/
  common/   Shared config (env-driven) and error types
  auth/     Argon2 password hashing, JWT access/refresh, AuthUser/AdminUser
            extractors, Auth0-compatible OIDC client
  ingest/   S3 vault source (list/download) feeding the pipeline
  rag/      RAG-Anything-faithful pipeline: parsers, typed content blocks,
            context extractor, modal processors, parent-child chunking,
            knowledge graph, hybrid retrieval, six query modes, research
            mode, agentic workflows, caches, citation audit, usage metering
  server/   Axum API (65 routes), both SPAs' static hosting, settings,
            billing, matters, private vault, admin services
frontend/
  src/      User app (Vite + React 19 + TypeScript + Tailwind)
  admin/    Admin Command Center (separate Vite app, served at /admin)
tools/
  web/      websearch.py / webfetch.py — search + fetch sidecars (Python)
  rerank/   bge-reranker-v2-m3 scoring sidecar (HTTP, :8081)
  embed/    local bge-m3 embeddings sidecar (OpenAI-compatible, :8083, test)
  ocr/      Surya OCR assets
  tunnel/   development relay agent (sandbox demos only — not production)
Dockerfile / docker-compose.yml / deploy.sh / DEPLOY.md
docs/       ARCHITECTURE.md, ADR.md, this documentation set
```

## Quick start

### Local (development)

```bash
cargo build --release -p legal-rag-server
cp .env.example .env        # fill in provider keys + a JWT secret
./target/release/legal-rag-server
# App:  http://localhost:3000/        Admin: http://localhost:3000/admin
```

Register the first account in the app. Any email listed in
`LEGAL_RAG_ADMIN_EMAILS` is promoted to admin at register/login.

Mock mode (no external providers):

```bash
LEGAL_RAG_USE_MOCK_PROVIDERS=1 ./target/release/legal-rag-server
```

### Docker

```bash
./deploy.sh                 # or: docker compose up -d --build
docker compose --profile serenedb up -d   # optional SereneDB vector store
```

See [DEPLOY.md](DEPLOY.md). **Note:** the Docker image is authored and
YAML-validated but has not yet had a first build on a Docker host — that is
tracked as an open go-live task in the ADR (ADR-0015).

## Configuration

All configuration is environment-driven (`.env`, see `.env.example` for the
annotated template). The load-bearing variables:

| Variable | Purpose |
|---|---|
| `LEGAL_RAG_ADDR` | Bind address (default `127.0.0.1:3000`) |
| `LEGAL_RAG_DATA_DIR` | JSON stores + snapshots directory |
| `LEGAL_RAG_JWT_SECRET` | JWT signing secret — **required, at least 32 random characters in production**. Boot refuses an unset/blank secret or the public dev default; a secret under 32 characters boots with a loud warning. Dev/test only: `LEGAL_RAG_ALLOW_DEV_JWT_SECRET=<redacted>
| `LEGAL_RAG_USE_MOCK_PROVIDERS` / `LEGAL_RAG_ALLOW_MOCK_CHECKOUT` | Mock providers / mock checkout. **Both must be off (unset or `0`) in production**; mock checkout needs both `=1` and is dev-only |
| `LEGAL_RAG_DB_TLS` | DB TLS opt-in. **Leave unset in prod** (NoTls; RDS parameter group `jv-pg16-nossl`). `=1` forces `sslmode=require` + certificate verification — only once the parameter group allows SSL |
| `LEGAL_RAG_CONNECTOR_TOKEN_KEY` | Seals connector OAuth tokens at rest in `connectors.json` (≥32 characters). Set it in production and keep `connectors.json` mode 600 |
| `LEGAL_RAG_YOUPI_WEBHOOK_SECRET` | YouPI webhook secret; webhooks are rejected (fail-closed) while unset |
| `LEGAL_RAG_MAX_UPLOAD_BYTES` | Per-file upload cap (default 100 MB; see `.env.example` for session/zip-bomb/translate caps) |
| `LEGAL_RAG_ADMIN_EMAILS` | Comma-separated emails promoted to admin |
| `LEGAL_RAG_LLM_URL` / `_API_KEY` / `_MODEL` | LLM endpoint (OpenAI-compatible) |
| `LEGAL_RAG_EMBEDDING_URL` / `_API_KEY` / `_MODEL` / `_DIMS` | Embeddings endpoint |
| `SERENEDB_URL` | SereneDB (Postgres wire, :7890); unset = in-memory vectors |
| `LEGAL_RAG_RERANKER` / `LEGAL_RAG_RERANK_URL` | `local` sidecar (default) or `llm` judge |
| `LEGAL_RAG_WEB_SIDECAR` | Path to `tools/web` (web blending on/off: `LEGAL_RAG_WEB_SEARCH`) |
| `LEGAL_RAG_OIDC_*` | Optional OIDC (Auth0-compatible) sign-in |
| `LEGAL_RAG_S3_BUCKET` / `_REGION` / `_PREFIX` | S3 vault import source |
| `LEGAL_RAG_S3_ENDPOINT_URL` | S3-compatible endpoint override (e.g. Cloudflare R2 `https://<account-id>.r2.cloudflarestorage.com`); enables path-style addressing; unset = stock AWS endpoints |
| `LEGAL_RAG_PAYMENT_PROVIDER` | `youpi` (UPI; see ADR-0013 caveat). `mock` checkout is off unless `LEGAL_RAG_ALLOW_MOCK_CHECKOUT=1` AND `LEGAL_RAG_USE_MOCK_PROVIDERS=1` (dev only) |
| `LEGAL_RAG_SEMANTIC_THRESHOLD` / `LEGAL_RAG_ANNOTATION_THRESHOLD` | Cache / verified-answer match thresholds |
| `LEGAL_RAG_CHILD_CHARS` / `LEGAL_RAG_PARENT_CHILD` | Parent-child chunking controls |
| `LEGAL_RAG_RERANK_POOL` / `LEGAL_RAG_RERANK_TIMEOUT_MS` | Retrieval tuning |

The complete variable inventory (40+) is catalogued in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#appendix-a--configuration-reference).

## API surface (summary)

Routes under `/api/v1`: `auth` (register/login/refresh/me/OIDC),
`vault` (documents, search, S3 ingest, document metadata), `knowledge`
(query, query/stream SSE, research, workflows, autonomous agent, interact,
draft, source-document, graph, stats, cache-stats), `matters` (workspaces,
documents, timeline, memory), `spaces` (multi-tenant spaces and members),
`cases` (case list/detail, parties, hearings, tasks, reminders, calendar,
clients, workload, fee entries, invoices/payments, outstanding, order-date
proposals, CNR manual status, client-update draft, reports — Space-gated,
money owner-or-granted-editor only), `billing` (plans, checkout, payments, webhook), `private-vault` (status,
password, unlock/lock, documents), `settings/public`, `dashboard/me`, and
`admin/*` (users, settings, prompts, billing, insights, golden ruleset,
annotations, hit-test). Full inventory: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#appendix-b--api-inventory).

## Deploy checklist (Case Management Phases 1–4)

Summary — full detail in [DEPLOY.md](DEPLOY.md), PR #15 (Phase 1) and the
Phases 2–4 PR. The deploy script runs the pre-restart checklist itself
(env sanity, schema, case-table verify) and aborts with the old prod still
serving on any failure:

1. RDS snapshot + data backup first.
2. Prod env: real `LEGAL_RAG_JWT_SECRET` (≥32 chars; the checklist
   auto-rotates and persists a missing/short/dev secret), mock flags off
   (`LEGAL_RAG_USE_MOCK_PROVIDERS`, `LEGAL_RAG_ALLOW_MOCK_CHECKOUT`),
   `LEGAL_RAG_YOUPI_WEBHOOK_SECRET` set, `LEGAL_RAG_DB_TLS` unset (nossl
   prod), `LEGAL_RAG_CONNECTOR_TOKEN_KEY` set, `connectors.json` mode 600.
3. Apply schema before restart: `migrate-json-to-pg --schema-only`
   (migrations **001–009**; Phases 2–4 add 004 clients/money, 005 fee time
   entries, 006 invoice tax bps, 007 CNR status, 008 invoice send snapshot
   + CNR-imported hearing marker, 009 Space-stamped audit — all additive
   and idempotent). Never a full re-migrate.
4. Blue-green is now lock-aware: if the running prod holds the writer lock,
   the new binary warms up standby (read-only) and promotes only after
   acquiring the lock and reloading state; if prod holds no writer lock
   (pre-Phase-1 binary), the script forces the legacy kill-first restart
   automatically. Refresh tokens are in-memory — restart logs them out.
5. Verify `/health` (`standby:false`, not degraded); smoke case create,
   client link, fee entry + invoice send/payment + Outstanding, order-date
   proposal confirm, CNR manual import, hearing correction, viewer
   read-only, fee access denied without grant, admin-denied, cross-user
   denial, mock checkout refused.
6. Rollback is clean only before case/money data exists; afterwards restore
   the snapshot.

## Court case sync (Phases A–F, G1–G6) — how it works

1. **Select, don't type.** Court type → court → bench → case type come from
   the registry dropdowns (bench matters: tribunal numbers repeat across
   benches). Pasting a CNR prefills the cascade when its prefix is verified.
2. **DB first.** Lookup checks our grouped corpus cases first (including by
   alias identifier — filing/ack number, GSTIN, ARN, OIO/OIA, old consumer
   number). A fresh hit returns instantly with orders + hearing history.
3. **Public delta or manual check.** Stale/missing cases try the official
   public route only. If the portal needs a captcha or login, you get
   `needs_manual`, the official deep-link, and a structured import form for
   what the portal showed you (provenance `official-manual`). We never solve
   captchas and use no vendor.
4. **Link + sync.** Link the case to a Workspace matter to get daily sync,
   change alerts (status / next date / new order / disposal), and hearing
   proposals — a synced next date becomes a hearing only when you confirm.
5. **Summary.** Generate a summary/headnote from the latest orders; it is
   cached until a newer order arrives and cites its source orders. With no
   AI model configured it falls back to a clearly labelled extractive
   summary. Always verify against the orders and the official portal.

6. **Fetch everything, honestly labelled.** An operator merges the
   open-data HC/SC index and public cause lists (both admin-only,
   dry-run first); research facets, whole-case analysis and coverage
   counts say what is inferred, unavailable, or only our records.
   Adding a found case to a Workspace prefills empty fields, links
   orders (never copies corpus documents into the Vault), and proposes
   the next hearing for human confirmation.

Court cases live in the JSON store (`court_cases.json` in the data dir);
the migration 011–014 Postgres tables are reserved schema only — nothing
reads or writes them yet. Deploy: see the court-sync checklist in
[DEPLOY.md](DEPLOY.md) (migrations 001–014 schema-only, seed upsert,
admin dry-run counts first).

## Testing & verification status

- Rust workspace test suite: **271 tests green** at last full run (31 Oct 2026).
- Case Management Phases 2–4 branch (1 Jan 2027, rebased onto `main`):
  server `cargo test -p legal-rag-server` **285 passed / 0 failed**,
  frontend **25/25** lib tests + production build. The live-PostgreSQL
  case-money round-trip test is gated on `TEST_DATABASE_URL` (scratch DB)
  and self-skips when unset — it was not run for that count.
- Retrieval benchmarks (offline, reproducible): hybrid BM25+vector fused
  MRR **0.833** vs 0.815 vector-only; reranker decision layer MRR **0.944**;
  Hindi↔English embedding cosine **0.89–0.92**.
- OCR head-to-head: Surya 0.22 beat Tesseract 5 decisively on Hindi and ruled
  tables — the basis for the Surya-only decision (ADR-0007).
- Golden-ruleset evaluation on an expanded 16-document corpus (23 Oct 2026):
  **15/20** with the substance-based evaluator, up from 12/20 — the gain came
  from fixing how Mix mode merges its retrieval legs (rank interleave
  instead of raw-score merge across incommensurable scales) plus an
  in-fusion statute term; remaining misses are answer-wording only, with
  zero source-attribution misses — full classification in
  [CHANGELOG.md](CHANGELOG.md).
- End-to-end product sweeps (21 + 23 Oct 2026): every user and admin flow
  verified live, including a 17-check multi-tenant isolation suite for
  Spaces — details in [CHANGELOG.md](CHANGELOG.md).

## Known limitation

- **Provider quota only.** The production LLM/embedding provider is
  Cloudflare Workers AI on its free tier, which caps usage at **10,000
  neurons/day** (resets 00:00 UTC / 05:30 IST). Hitting the cap surfaces
  as HTTP 429 on embeddings and error 4006 on the LLM until the reset.
  The Workers Paid plan (~$5/mo + usage) removes the cap (ADR-0008,
  decision pending).

## Ownership

© 2026 **Jishan** and the **Juris Vault AI Team**. All rights reserved.
Documentation set version 1.8 — 25 October 2026. This release: verdict-first format for corpus Ask answers, reranker token cache, golden-rule edit endpoint, thumbs up/down feedback loop, R2/S3-compatible endpoint option for the vault import. Tier-2 retrieval arc (ADR-0021): index-time augmentation, statute hyperedges, HyDE/multi-query, ColBERT late interaction (opt-in), Tantivy BM25 option, MCP server.
