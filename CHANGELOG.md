# Changelog — Juris Vault AI

All notable changes to Juris Vault AI are recorded here, newest first.
Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/);
versioning follows the workspace version in `Cargo.toml`.

**Owner:** Jishan — Juris Vault AI Team
**Maintained by:** Juris Vault AI Team. Every shipped change lands here in the
same commit/session as the change itself — features, fixes, benchmark results,
and verification status included. Entries state plainly what is **verified
live**, what is **built but unverified**, and what is **roadmap**.

---

## [Unreleased]

### Added — 2027-01-02: SC open-data fill on lookup/search miss (`feat/sc-open-data-fill`; built, not deployed)
- SC stub with 0 orders now scans AWS Open Data SC metadata
  (CC-BY-4.0, Dattam Labs) per decision year, newest first,
  cached in-process; a record whose own text carries the case
  citation merges as a final judgment with attribution and
  INSC alias. Interim gate unchanged. Kill switch
  `LEGAL_RAG_SC_OPEN_DATA_FILL=0`.

### Added — 2027-01-02: Header-text citation extraction (`feat/header-citation-extraction`; built, not deployed)
- First chunk/page text parsed for case type/number/year
  (Civil Appeal No. 1926 of 2010 and variants), diary, CNR and
  INSC; INSC identity aliases to the case-number case and any
  earlier INSC shell merges into it (links relinked).
- On-demand lookup/summary merges by extracted citation
  (bounded 500-doc header scan of case-year SC/HC candidates);
  backfill dry-run reports header_extracted / insc_aliased /
  header_candidates / header_scanned (bounded scan, no writes).
- Interim gate unchanged: only final orders enter corpus/global
  search; header extraction changes identity, not visibility.

### Added — 2027-01-01: Interim orders stay private, only final orders enter corpus (`feat/interim-order-corpus-gate`; built, not deployed)
- **Order classification** (`order_type`: final | interim | daily |
  unknown) on every court-case order, classified from an explicit
  type (manual import / open-data) or title/source signals
  (final/judgment/disposal vs interim/daily/procedural); missing or
  unrecognised is unknown and fail-closed — treated as interim.
- **Corpus gate:** fetched, manually imported and open-data orders
  enqueue corpus ingest only when final; interim/daily/unknown are
  retained on the case record with provenance, counted as
  `corpus_skipped` / `corpus_skipped_orders` in receipts, and never
  queued. Legacy grouped corpus orders classify on read.
- **Visibility:** global court-case search/detail/coverage show
  final orders only (counts, latest order, document types,
  summary/analysis availability); a case with only interim orders
  shows identity + "Final order not found". Interim orders show
  only to members of a Space whose matter is linked to the case
  (no admin bypass), labelled "Interim (private)" vs "Final";
  private view carries "Final order not found — interim shown only
  to you" when no final order exists.
- **Summary/analysis:** global generation and cached serving use
  final orders only (cached interim-derived summaries are not
  served globally); private linked generation may include interim
  orders, labelled `includes_interim`. Interim-only + not linked =
  `insufficient_data` with no interim citations.
- Manual import form gains one order row (date/title/type/URL;
  default interim/private). Verified: server + frontend tests
  (counts in PR), not deployed.

### Added — 2027-01-01: Fetch-everything v2 G1–G6 (`feat/fetch-everything-v2`; built, not deployed)
- **G1 — Open-data HC+SC index.** Operator-run, admin-only ingest
  (`POST /court-cases/open-data/ingest`, dry-run by default) merges the
  AWS Open Data Indian HC/SC judgments index (Dattam Labs, CC-BY-4.0;
  attribution in the response and in case provenance, preserved across
  later deltas) into `court_cases` by CNR. JSON/JSONL records posted or
  fetched rate-limited from `LEGAL_RAG_OPEN_DATA_INDEX_URL`; no parquet
  dependency — the operator converts a parquet shard to JSONL first
  (DuckDB/pyarrow) and a raw parquet payload is rejected with that step.
  Withheld identifiers (CNR / canonical key / pdf url / pdf key /
  basename) block incoming records and remove stored cases/documents.
  Orders dedupe by source URI / (order date, hash).
- **G2 — Cause-list ingest (P1 forums).** Admin-only, dry-run by default:
  8 adapters (SC, Bombay/Delhi/Allahabad/Madras/Telangana HC, NCLT, ITAT)
  with forum/bench, URL template labelled `url_verified=false`, terms
  note and per-adapter rate limit. Operator posts extracted cause-list
  text (preferred) or the host-pinned HTTPS fetch runs once per window,
  size-capped, stopping on a captcha/login wall. Matches by
  CNR/canonical/number+year+party; ambiguous ties and party-only/fuzzy
  matches are review-only, never guessed. Applied matches record a
  hearing with cause-list provenance; a next-date change writes a
  change-event alert and a PENDING hearing proposal per linked matter —
  never a silent calendar write.
- **G3 — Research workspace.** Case research beside Ask: facet rail
  (court type/court/bench/case type/status/year/judge/advocate/document
  type/summary available, each counted over the set filtered by the
  others), exact-identifier-first results with match reason, preview with
  provenance/freshness, two-lane hearings/orders timeline and an order
  viewer (official https embed, corpus text, open original).
- **G4/G4b — Add to Workspace + fallback chain.** Detail/lookup carry a
  prefill (dropdown codes+labels, parties/advocates/judges, CNR, dates,
  orders provenance, per-field source/missing labels, stub flag) and a
  6-step fallback chain (our records → open data → cause lists →
  secondary public link-outs only, never scraped, with near-match
  suggestions → user-assisted official import → tracked stub).
  `workspace-check` duplicate-checks inside one Space;
  `add-to-workspace` creates/imports with empty-field prefill only,
  parties deduped, corpus orders linked never copied into the Vault,
  next hearing as a pending proposal, link = sync watch; receipt lists
  imported/skipped/needs-confirm. Space editor gate, no admin bypass.
  New Case auto-lookup fills empty fields only; duplicate-in-Space
  blocks create.
- **G5 — Whole-case analysis, inferred facets, coverage.**
  `GET/POST /court-cases/{key}/analysis`: procedural history, issues,
  arguments, orders (citing order date + doc id), status, next steps;
  documents included/unavailable listed with reasons; cached by
  latest-order hash + order count + status/next/hearings; incremental
  regenerate from the previous analysis + new orders; LLM quota/usage
  counted like the summary, labelled extractive fallback.
  Practice-area/precedent facets are inferred from title/order text with
  confidence + provenance + evidence, labelled inferred everywhere.
  `GET /court-cases/coverage`: counts over our records only, by
  family/court/bench, with honest scope notes.
- **G6 — Ponytail review+audit fix-all.** Operator fetch paths reject
  SSRF shapes (userinfo, non-443 port, private/loopback/link-local/
  localhost hosts) and never follow redirects; cause-list source URLs
  must be on the adapter host even when text is posted; dataset
  `pdf_url`s that are not public https are never stored or linked out
  (detail re-validates stored rows; viewer iframe sandboxed); withheld
  honoured by canonical key and either pdf identifier; party-only
  cause-list matches are review-only; cause-list dry-run counts dedupe
  like the real run; CC-BY attribution survives later deltas; summary +
  analysis share one quota lock; analysis cache invalidates on
  status/next change; open-data CNR merge is indexed (not O(records ×
  cases)); ingest bodies capped at 64 MB (admin-only) instead of
  axum's 2 MB default. Not deployed; no prod writes from this branch.

### Added — 2027-01-01: Court case sync Phases A–F (`feat/court-case-sync`; built, not deployed)
- **Phase A — Court registry + dropdowns.** Families (Supreme Court / High
  Court / Tribunal) → courts → benches → case types as checked-in config
  (`scripts/seed_court_registry.py` → embedded seed; counts after Phase F:
  3 families, 42 courts — SC + 25 HC + 16 tribunal rows incl. IPAB legacy —
  285 benches, 6,058 case types). Searchable cascade UI (court type → court
  → bench → case type; the user selects, never types a court name), CNR
  paste detection from verified prefixes only.
- **Phase B — `court_cases` grouping.** Corpus documents grouped into one
  case entity per real case (canonical key = CNR, else
  COURT:BENCH:TYPE:NUMBER:YEAR), deduped parties, orders timeline +
  hearingHistory detail, search API, admin dry-run counts. Grouping is
  idempotent (regroups only when the corpus count changes); cases live in
  the `court_cases.json` JSON store.
- **Phase C — DB-first lookup.** Hit returns instantly; stale/miss attempts
  a genuinely public no-captcha delta and merges with no duplicates;
  captcha/login/no-public-data returns `needs_manual` with the official
  deep-link plus structured manual import (provenance `official-manual`).
  No vendor, no captcha automation anywhere. Matter linking is Space
  editor/owner only, no admin bypass, audited.
- **Phase D — Daily sync, alerts, hearing proposals.** 6-hour in-app tick
  with adaptive cadence (daily near a hearing, weekly otherwise, disposed
  stops), change events as in-app alerts for linked cases, and synced
  next-date changes as hearing proposals a human confirms/discards
  (confirm creates the hearing; discard writes nothing). Manual refresh is
  rate-limited per user+case.
- **Phase E — Summary/headnote.** `GET/POST /court-cases/{key}/summary`
  generated from the latest orders' chunk text via the configured LLM
  (quota/usage counted like the order proposal), cached by latest-order
  hash (regenerate on hash change or force), with summary/headnote/
  key_facts, order+chunk citations, generated-at and model label. No LLM
  configured (or unusable answer) = labelled extractive fallback from the
  latest order text — never presented as AI.
- **Phase F — Tribunal adapters.** Per-tribunal adapter config in the seed
  generator + regenerated seed: deep-link templates (manual official-portal
  check; never fetched by the public adapter), identifier schemes
  (NCLT bench+type/no/year+filing, NCLAT appeal-of, ITAT ack/AY, GSTAT
  GSTIN/ARN, CESTAT OIO/OIA, DRT tier OA/SA, CAT, consumer old/new
  e-Jagriti numbers, SAT/APTEL DFR/TDSAT/AFT bench-in-key, IPAB-legacy
  alias routing to HC IPD with explanation), alias identifiers stored on
  the case and searchable (alias-first lookup), and linked-case relations
  (`appeal_of`/`ia_of`) on lookup/import/link. Canonical keys verified by
  tests for every P1 tribunal + P2/P3 samples. Seed delta vs Phase A:
  courts 41→42 (IPAB), case types 6,056→6,058, benches unchanged.
- **Migrations 010–014** (additive, idempotent): 010 registry, 011
  court_cases/documents/hearings/links/snapshots/change-events, 012 ingest
  queue, 013 hearing proposals, 014 summary cache + aliases/relations +
  adapter columns. `SCHEMA_SQL` covers 001–014. The 011–014 tables are
  reserved schema (JSON store is the truth; no PG read/write path).
  Deploy checklist in DEPLOY.md (schema-only apply, seed upsert at boot,
  admin dry-run counts before enabling, sync job). Not deployed;
  no prod writes made from this branch.
- **Review+audit fix-all (2027-01-01).** Shared-fact writes require editor
  of every linked Space (unlinked audited + importer in provenance);
  exact-identity-first lookup with scheme-exact, unambiguous alias match
  (assessment_year/GSTIN never resolve; no silent alias overwrite);
  public delta only from order-PDF links naming the case (no homepage
  status/next labels), SSRF-hardened redirect hops; lookup validation
  (registry case type, bench required across benches, CNR conflicts);
  sync pacing/backoff/single-flight/batch cap; summary-force gate +
  rate limit, hash over all summarised orders, extractive never
  overwrites LLM; claim-first idempotent proposal confirm; caps +
  snapshot/event pruning; search/detail strip aliases/provenance/S3
  keys; standby grouping no-op + promotion reload of the JSON store.
  Verified: server 321 passed (baseline 309), frontend 34 lib tests
  (baseline 33) + production build. Not deployed.

### Added — 2026-12-31/2027-01-01: Case Management Phases 2–4 + ponytail review/audit fix-all (`feat/case-management-phases-2-4`; not yet claimed live on prod)
- **Phase 2 — Clients + Workload.** Space-scoped clients store + API with a
  `client_id` link on the matter, Clients tab, and an Overview client picker
  replacing free text (viewer reads, editor writes, owner deletes; deleting
  a linked client is refused). Per-member workload for the IST week with a
  Workload tab; assignee/responsible must be Space members, locked by tests.
- **Phase 3 — Fees.** Fee entries (fee / expense / time — time derives its
  amount from minutes × hourly rate in exact half-up integer arithmetic),
  invoices + payments API, and an Outstanding view. All money is integer
  paise, derived server-side (invoice tax entered as basis points, e.g.
  1800 = 18% GST); overpayment and void-after-payment are refused, invoice
  numbers are unique per Space (case-insensitive), and a sent invoice
  freezes a snapshot of what it billed so PDF/CSV export cannot change
  after a rename/edit/void. Fees tab + Outstanding UI, fee-access grants UI
  (money is owner-or-granted-editor only — no admin bypass), invoice
  PDF/CSV export (formula-injection-safe CSV).
- **Phase 4 — Order proposals, CNR v1, client updates, reports.** Propose
  the next hearing date from an uploaded order; a human confirms, edits or
  discards (confirming creates a future hearing with no outcome, so it
  shows as next and gets reminders). CNR v1 is a manual eCourts check:
  CNR shape-check, official district/High Court portal deep link, and
  manual status import typed back by the user — the server makes no
  external eCourts call (source spike: no official API for private use;
  see `docs/superpowers/specs/cnr-source-spike.md`). Client-update draft
  from the latest outcome/next date, and practice Reports.
- **Migrations 004–009** (additive, idempotent): 004 clients + money tables
  and `matters.client_id`; 005 fee time-entry columns; 006 invoice tax bps
  + per-Space invoice-number uniqueness; 007 CNR court level + manual
  status stamps; 008 invoice send snapshot + CNR-imported hearing marker;
  009 Space-stamped audit. Deploy note: apply schema before restart with
  `migrate-json-to-pg --schema-only` (migrations **001–009**), never a full
  re-migrate; blue-green is now lock-aware (standby warm-up + promotion
  after lock acquisition and state reload when prod holds the writer lock,
  automatic legacy kill-first when it does not). See the deploy checklist
  in README.md.
- **Ponytail review + audit fix-all.** Read-only review (17 findings) and
  whole-repo audit (15 findings) after Phases 2–4
  (`.superpowers/sdd/2026-12-31-case-management/ponytail-{review,audit}-p234.md`),
  then two fix waves addressing R1–R17 / A1–A15: proposal-confirm next
  hearing, non-ASCII order-scan panic, metered order-proposal LLM call,
  IST-day overdue boundary, fee-only cases visible in list/workload/
  reports, CSV formula injection, money caps/overflow, frozen sent-invoice
  export, atomic CNR import + corrected re-import, client relink guards,
  grouped (non-quadratic) report/workload/outstanding scans, bounded
  Space-stamped audit, and locking around grants/relinks.
- Verification (this branch, rebased onto `origin/main`): server
  (`cargo test -p legal-rag-server`) 285 passed / 0 failed; frontend 25/25
  lib tests + production build (`tsc -b && vite build`). The live-PostgreSQL
  case-money round-trip test exists but is gated on `TEST_DATABASE_URL`
  (scratch DB) and was not run here. Residuals carried forward: optimistic
  locking opt-in for raw API callers, rag snapshots whole-table
  (guarded/bulk), DB TLS opt-in only (prod nossl), JSON stores hardened
  not PostgreSQL, graph/vault scan partial, no email reminders (no mail
  sender), refresh tokens in-memory (restart = re-login). Deploy + prod
  smoke still owed before this is claimed live.

### Added — 2026-12-31: Case Management Phase 1 + audit fix-all (PR #15, merged to `main` at `578a51d`; not yet claimed live on prod)
- **Case Management Phase 1 — case core inside Workspace.** Case fields on
  Workspace/matter, parties, hearings and tasks, Cases / Calendar / Tasks UI,
  dashboard practice widget, New case flow, server-linked next hearing,
  closed-case handling, and optimistic locking (opt-in for raw API callers).
  Case data requires Space membership (viewer read-only, no admin bypass,
  owner-only membership changes); 14 gated API routes under `/api/v1/cases`.
- **In-app case reminders (IST).** Hearing/limitation reminders at 7 days,
  1 day and morning-of, with a 7-day catch-up window and overdue items shown
  up to 7 days past; tomorrow's hearings surfaced. In-app only — there is no
  mail sender in this codebase, so no email reminders are sent.

### Security — 2026-12-31
- Cross-user document access closed across Ask / Vault / MCP / agent /
  exports, dedup re-share and tombstone recovery; S3 ingest is admin-only.
- Fail-closed defaults: mock checkout off unless both
  `LEGAL_RAG_ALLOW_MOCK_CHECKOUT=1` and `LEGAL_RAG_USE_MOCK_PROVIDERS=1`
  (dev only — both must be off in production); YouPI webhook rejected while
  its secret is unset; boot refuses an unset/blank `LEGAL_RAG_JWT_SECRET`
  or the public dev default (dev/test opt-in:
  `LEGAL_RAG_ALLOW_DEV_JWT_SECRET=<redacted> a secret shorter than 32
  characters boots with a loud warning — use at least 32 random characters
  in production. Free quota is now a real IST-month period.
- Upload caps: per-file size (default 100 MB), chunked-session parts and
  concurrent sessions per user, Office/spreadsheet zip-bomb decompression
  caps enforced on actual bytes, connector/translate bounds, and auth rate
  limiting. Refresh tokens rotate single-use with revocation (in-memory:
  a restart logs refresh sessions out).
- Connector OAuth tokens are sealed at rest when
  `LEGAL_RAG_CONNECTOR_TOKEN_KEY` (≥32 characters) is set; `connectors.json`
  must be mode 600 either way.

### Changed — 2026-12-31
- **Persistence:** acked critical write lane + coalesced bulk lane with
  health counters, targeted single-row writes, snapshot generation guard,
  manifest batching, audit-cap exemption, JSON quarantine + atomic fsync
  writes, graph paging, health cache. JSON stores remain (hardened, not yet
  fully PostgreSQL); rag snapshots are still whole-table (guarded/bulk).
- **Blue-green deploy:** single-writer lock, standby is read-only, promotion
  reloads state before serving writes, degraded chunk-store gates on
  retrieval surfaces. First deploy of this release is legacy kill-first
  (`JV_DEPLOY_BLUEGREEN=0`) because prod holds no writer lock yet — see the
  deploy checklist in README.md.
- **Mumbai-only fleet default:** corpus fleet tooling defaults to
  `ap-south-1` only; other regions require an explicit opt-out flag.
- **DB TLS opt-in:** `LEGAL_RAG_DB_TLS` unset = NoTls (prod RDS uses the
  `jv-pg16-nossl` parameter group — do not enable until that group allows
  SSL); `LEGAL_RAG_DB_TLS=1` forces `sslmode=require` with certificate
  verification against the OS trust store (`SSL_CERT_FILE` for the RDS CA).
- Dead Phase 2/3 schema and unused dependencies removed.
- Verification at merge: server 246 pass + 1 pre-existing environment fail
  (worktree data stub), auth+common 16, frontend 6/6 date tests + production
  build. No live-PostgreSQL case round-trip yet; deploy + prod smoke still
  owed before this is claimed live.

### Fixed
- **Blue-green backend deploy removes the state-load 502 window (2 Dec 2026, built but unverified until the next deploy).** `scripts/ci/deploy-backend.sh` previously killed prod before starting the new binary, so every deploy carried the new process's full state-load (~12 min measured 2026-12-02) as a public 502. The new binary now warms up on the idle port (3000 ↔ 3002 ping-pong, live port in `/tmp/jv-prod-live-port`) while the old prod keeps serving; `scripts/ci/deploy.sh` flips the micro's nginx upstream only after the new process is healthy, verifies `https://jurisvault.ai/api/v1/health`, then stops the old process and proves a single listener remains. Guardrails: a memory preflight (MemAvailable ≥ old RSS × 1.3 + 1 GiB) falls back to the legacy kill-first restart rather than dual-loading into an OOM (the 2026-12-02 overlapping-restart failure mode); a failed warmup leaves the old prod untouched; a failed flip restores the backed-up nginx conf; both ports occupied aborts instead of guessing. Verified so far: `bash -n` clean on both scripts, listener-discovery and memory-guard logic exercised locally. First live deploy is the proof — check for `BLUEGREEN_READY`, the flip line, and a single listener on the new port.
- **citator-v2 vendored into the repo (30 Nov 2026).** `crates/rag` depended on `citator-v2` via a path outside the repo (`../../../citator-v2`), so a fresh GitHub clone could not build (`failed to load manifest for workspace member .../crates/rag`) — this blocked the AWS backend deploy. The crate is now vendored at `crates/citator-v2/` (from `~/workspace/citator-v2`, commit f1019a9) and wired as an in-repo path dependency and workspace member. Verified: `cargo metadata --no-deps` resolves and `cargo check -p citator-v2` passes on a tree with no sibling present.

### Added
- **Prompts + Templates pills, Web, and Thinking mode in Agent chat (12 Nov 2026, Piece 98).**
  Three additions, all in the one-box Agent composer. (1) The composer
  gains the shared **Prompts** and **Templates** pills
  (`withTemplates=true`), wired through the same `promptInsert` as
  Draft/Interact — re-pick overwrites the previous pick, hand-typed
  text is never overwritten, and templates take format/layout only.
  (2) A **Web** toggle (default off, per-run) lets a run use the web
  leg; when off, `web_research` refuses fast and `deep_research`
  treats web as off, so answers stay corpus-only. `GET
  /api/v1/agent/chat/web` reports whether the sidecar is available,
  and the toggle says "Web unavailable" when it is not. (3) A
  **Thinking** toggle (beside the profile select, default off,
  per-run) adds deep-reasoning instructions; the model's per-turn
  thinking is captured, streamed live as `thinking` SSE events, and
  persisted on the assistant message, shown as a collapsible
  "Thinking" section above the answer. Off behaviour is unchanged.
  The web leg itself was rebuilt on JISHAN's direction: the old
  urllib Bing parser and the invisible_playwright fetcher are gone,
  replaced by a real headless Chromium (microsoft/playwright) with
  playwright_stealth, in `tools/web` — `pwcommon.py` (loopback
  forwarder to the IPv6-only egress proxy, `ignore_https_errors`
  for the proxy's MITM CA), `websearch.py` (the r.jina.ai reader
  renders the engine pages, the browser parses them — direct engine
  queries are all blocked from this egress, stealth or not),
  `webfetch.py` (direct navigation first, reader fallback for
  Cloudflare-guarded pages and PDFs). Browsers install via
  `tools/web/install-browser.sh` (curl-based — `playwright install`
  fails through this proxy) into `~/.cache/ms-playwright`, which
  survives VM replacements; no system packages are needed. The Rust
  contract is unchanged: the sidecar dir stays `tools/web`, the
  failure-isolated rule holds (a dead web leg means corpus-only with
  the "Live web search was unavailable" note), and web results are
  cited as `[web:N]`. Verified: workspace suite **382 passed / 0
  failed** (379 baseline + 3 new tests), frontend typecheck + build
  pass, pill/toggle strings in the shipped bundle and in the bundle
  served by :3001, and live :3001 — web status `available: true,
  name: "stealth-playwright"`; sidecar direct: search 8 merged
  results in 9.5 s, Kanoon judgment fetched whole (20,000 chars);
  Web on: `web_research` ran (ok, 91 s) with citations `web:0–4`
  and an answer whose substance came from the web; Web off: no web
  call, corpus-only citations; Thinking on: a 3-entry thinking
  trace persisted on the message, 2 live `thinking` SSE events,
  and a correct step-by-step comparison ($95.00 − $2.40 =
  $92.60/kg); Thinking off: no thinking field on the message.
  Honest gaps: the Web-on answer carried no inline `[web:N]`
  markers in its text (the citations live in the run's citation
  list), and the model misattributed the Delhi High Court Vedanta
  judgment to the Supreme Court — both model behaviour, not leg
  failures. The pills' visual click-through still needs a browser
  check. `uv.lock` still pins the removed invisible-playwright
  (not regenerated — `uv` is not on this box; the runtime uses the
  pip-installed venv). Built, not yet deployed — awaiting JISHAN's
  tap.
- **Multi-vault selection in Agent chat (12 Nov 2026, Piece 97).**
  JISHAN asked why picking a Workspace in the Agent composer did
  not narrow the reference documents: the composer had a single
  Workspace dropdown and the Reference picker always listed the
  whole vault. The composer now has a **Workspaces** control with
  a **Whole vault** checkbox plus one checkbox per Workspace, and
  the Reference picker shows only the checked Workspaces'
  documents (their union); Whole vault — the default — still
  shows everything. A reference picked in one Workspace drops
  automatically when the selection no longer includes it. The
  server confines the turn's retrieval to the union (404 on an
  unknown Workspace id), validates referenced documents against
  that union, stamps the selected Workspace names into the run's
  scope note, and persists the selection on the thread so
  reopening or forking a thread restores the same Workspaces.
  Filing rule, stated in code: the FIRST selected Workspace is
  the filing Workspace — a multi-Workspace run files its
  new/edited documents there, never into several Workspaces at
  once. The Confidential Vault stays unexposed to agents and the
  Knowledge/Draft vault pills are untouched. Verified: workspace
  suite **379 passed / 0 failed** (378 baseline + the new
  `matter_ids` thread-store test), frontend typecheck + build
  pass, new strings in the shipped bundle, and live :3001:
  single-Workspace answers cite only that Workspace's documents,
  the two-Workspace union cites both, Whole vault answers from
  the whole vault, an out-of-scope reference is dropped (never
  widens the scope), and a document created in a multi-Workspace
  run files into the first selected Workspace only
  (doc-27b63ab15631 landed in P97 Alpha, not P97 Beta). The
  per-Workspace Reference listing was verified through the list
  API (each Workspace returns only its own documents) — the
  visual picker click-through still needs a browser check. One
  direction is unproven: a Beta question asked inside the Alpha
  scope never completed — the turn ran past 25 minutes and its
  run was abandoned when the client disconnected, so no answer
  was recorded. Built, not yet deployed — awaiting JISHAN's tap.
- **Vault controls come to Draft (9 Nov 2026, Piece 96).** JISHAN
  asked why Draft had no vault; it had only the full-vault
  grounding checkbox, while Knowledge and Intelligence carried the
  vault controls. Draft now has both, wired end-to-end with Ask's
  exact semantics: the **Workspace vault** pill (enabled when a
  workspace is in scope; the server resolves the request's matter
  or the default workspace, hard-scopes grounding to its documents
  with no full-vault fallback, and stamps the workspace label; an
  explainer strip above the composer discloses the mode) and the
  **Private** pill (offered only while the Confidential Vault is
  unlocked; the owner's top private hits join the grounding as
  `[private:N]` sources with Ask's citation shape, generation goes
  through the dedicated private LLM handle when configured, and —
  as on Ask — a privately-grounded draft is never written into the
  plaintext activity log or history payload). Locked vault + flag
  on is an explicit error, never a silent skip. The agent's
  `draft_document` path keeps its existing semantics and the
  Confidential Vault stays unexposed to agents. Verified: backend
  compiles, workspace suite **378 passed / 0 failed** (Piece 94's
  baseline, no regressions), frontend typecheck + build pass, new
  strings verified in the shipped bundle. Built, not yet deployed —
  awaiting JISHAN's tap.
- **History filters + prompt re-pick overwrites (9 Nov 2026,
  Piece 95).** The Dashboard history ("Pick up where you left off")
  gains a filter row: free-text search over entry titles plus type
  chips (Knowledge / Research / Agents / Intelligence / Draft /
  Uploads, with per-type counts, shown only for types present),
  composing with the existing date-range chips; a dedicated empty
  state distinguishes "no matches for your filters" from "nothing
  in this period". Separately, picking a second prompt or template
  from a composer's library now OVERWRITES the previous pick when
  the input still holds it (wholesale, or as the tail after the
  user's own text) instead of appending — the previous append
  behaviour stacked prompts in the box. Text the user typed
  themselves is never overwritten; a pick after manual typing still
  appends. Applies to every composer using the shared library pills
  (Knowledge, Intelligence, Draft, Research). Frontend-only;
  typecheck + production build pass and the filter strings are
  verified in the shipped bundle. Built, not yet deployed —
  awaiting JISHAN's tap.
- **The agent hands over files: `export_document` (8 Nov 2026,
  Piece 94).** Asked in the Agent Chat for “the PDF of the tenancy
  note”, the agent previously answered — truthfully, at the time —
  that no PDF or download link existed: none of its sixteen tools
  could produce a file; downloads lived only on UI buttons. The
  registry gains a seventeenth plugin, `export_document`
  (doc_id + format — pdf / docx / rtf / original, default pdf),
  gated on a new `DocumentExporter` seam exactly like the other
  server-backed tools: offered only to top-level chat runs that
  carry the seam, never to sub-agents, never over MCP. It is a
  read-class action — no approval, nothing written — so the
  Research profile keeps it alongside the other read tools. The
  seam validates server-side (Confidential Vault documents are
  refused outright, Spaces visibility applies, and an `original`
  export of a document with no retained file is refused at
  creation with the established not-retained message), then
  records the hand-over in a new export store (`data/exports.json`
  — id, owner, document, format, filename; **no bytes are
  stored**). The turn's answer carries a real download button per
  export — live, via an `export_created` stream event and the
  done event's export list, and in thread history, where the
  message's export ids resolve against the owner's export list
  exactly like edit ids resolve against the edit store. Clicking
  downloads from `GET /api/v1/agent/exports/{id}/download`
  (auth + owner-scoped): pdf / docx / rtf are rendered at click
  time from the document's **current** full text through the
  Piece 85 converters (`text_to_pdf` / `text_to_docx` /
  `text_to_rtf`) under a slugged filename, and `original` serves
  the retained uploaded file byte-for-byte (404 with the
  not-retained message if it is gone) — an export can therefore
  never serve a stale copy. Exports are durable session facts: a
  `DocumentExported` event joins the thread's session log, the
  follow-up context projection states the file was handed over,
  and the compaction summary preserves the hand-over list. The
  model is instructed to say the file is attached below its
  answer and never to invent or print a URL. Tests: rag-crate
  schema/registry/admission tests (seam gating, scope refusal,
  pdf default, Research-profile admission, MCP exclusion) and a
  full-run test proving the export lands on the run and the live
  event fires; server tests for the owner-scoped store, the
  filename slug, and the stream/session-event mapping. **Built
  and unit-verified; live verification on the test instance is
  the main agent's pass after deploy.**
- **Approval as policy, the edit-loop fix, and proposal
  downloads (7 Nov 2026, Piece 93).** Approval is no longer
  per-action nagging: an approval card gains **“Approve & don't
  ask again in this thread”**, which records a per-class grant
  (edit / create / delete are separate) as a session event in
  the thread's log. Enforcement is server-side: a later proposal
  of a granted class in that thread is applied immediately
  through the normal write path, its receipt recorded, the card
  rendered as already applied, and a `ProposalAutoApplied` event
  logged; the thread header lists active grants with a Revoke
  control (revocation is itself a log event; applied writes stay
  applied). Grants are thread-scoped, never inferred, and a
  fresh thread always asks. A message carrying several pending
  proposals offers **Approve all / Reject all**. The production
  edit loop (one run proposing the same edit 11 times; approvals
  claiming Versions 2–11 while one document was created) is
  fixed at four levels: a per-run proposal guard in the tool
  loop (one pending proposal per run+document, at most 3 per
  run, refusals fed back — the run finishes its answer instead
  of dying on budget); store-level dedupe on the resulting-text
  hash (owner + lineage + hash against pending/approved records,
  so the same change is never proposed twice); moot detection
  at propose time (an edit pass that changes nothing is refused)
  and at approve time (a proposal whose text the current version
  already has is marked **superseded** — nothing ingested, no
  version claimed, the receipt says so); and honest write-backs:
  a 0-chunk ingest fails loudly with the proposal left pending
  (root cause: the pipeline content-dedupes by document id and
  returned `chunks: 0` as success, while the version counter
  counted approvals — receipts and versions now derive only
  from documents actually created). A pending proposal's card
  also downloads the proposed document before deciding —
  **Original** (the document's own format, Piece 85's rules),
  **Word** (a real OOXML .docx), **RTF**, and **PDF** (minimal
  hand-rolled writer, standard font) — from an owner-scoped
  endpoint; downloads live only while a proposal is pending,
  since decided proposals drop their held text.
- **DeepSeek Harness parity: fork, cancellation, profiles,
  attempt records (7 Nov 2026, Piece 92).** Inventory first:
  thread fork did not exist; the chat's Stop only aborted the
  browser fetch (the server run continued to completion — no
  server-side cancel path existed anywhere); profiles did not
  exist; failed tool calls were logged as tool results but
  there was no durable attempt record type. Built: **(1)
  Thread fork** — `POST /agent/chat/threads/{id}/fork` creates
  a new thread inheriting the messages and the session log up
  to a chosen message (event cut is turn-aligned: through the
  TurnEnd of the last inherited assistant message), so the
  fork's context projection derives from the copied log; a
  "Fork from here" action sits on every assistant message.
  **(2) Run cancellation** — Stop now also calls
  `POST /agent/chat/threads/{id}/cancel`: the turn's
  cancellation flag (registered before the turn starts) is set,
  the tool loop halts between steps, the run is recorded as
  `cancelled` (not completed/error), the session log's TurnEnd
  records the cancellation, and a cancelled run commits no
  synthesized report — proposals only ever exist whole, from
  completed calls, so nothing is left half-applied. **(3)
  Agent profiles** — named composition layers over the harness
  registry (`full` / `research` / `drafting`), selectable next
  to the Workspace selector and persisted on the thread: a
  profile is an admission filter that only narrows — Research
  removes every write plugin at the registry level, and the
  loop now enforces admission at execution (a call to a
  non-admitted tool is refused and fed back, never executed),
  so a profile can never grant a sub-agent a seam plugin.
  **(4) Attempt records** — failed tool calls and failed runs
  are written to the session log as `SessionEvent::Attempt`
  entries, durable but excluded from the context projection.
- **Harness completeness: context compaction + MCP rewiring
  (7 Nov 2026, Piece 91).** (1) **Context compaction** — an
  Agent Chat thread's projected context is now budgeted
  (`LEGAL_RAG_CONTEXT_BUDGET_CHARS`, default 24,000, clamped
  2,000–200,000): when the session log's projection exceeds the
  budget, older turns fold in place into a
  `SessionEvent::Compaction` whose deterministic extractive
  summary preserves the original request, documents read, every
  decided approval / file operation verbatim, proposals still
  pending, and the latest conclusion; the projection afterwards
  is the summary plus the most recent turns verbatim, and the
  folded log is persisted. Summarization is extractive by
  design: `derive_context` is a pure synchronous projection
  with no LLM seam in the store layer, so the summary is
  reproducible and unit-proven to keep the facts that matter
  (a decided edit/create/delete can never be lost to
  compaction — the Piece 86 lesson). (2) **MCP rewiring** —
  `/mcp` no longer serves three hand-written tools
  (`search_vault` / `list_documents` / `ask` are retired);
  `tools/list` is generated from the harness registry and every
  `tools/call` executes through the same registry admission +
  hook pipeline as the agent loop (`ToolAgent::execute_single`).
  Exposed subset: `vault_search`, `read_document`,
  `list_workspace`, `graph_query`, `web_research` (the last two
  qualify because their arms run on the shared QueryService).
  Write/generative plugins and `spawn_subagent` are
  deliberately NOT exposed over MCP — admission is refused at
  execution level inside the executor, not just omitted from
  the list. Calls are quota-checked and trace-logged.
- **Complete file operations in the harness (7 Nov 2026,
  Piece 90).** JISHAN asked whether the harness could read, edit,
  AND create files; read and edit were live-proven, create was
  not — `draft_document` returned text in chat but filed nothing.
  Four plugins close the gap, all registered in the Piece 88
  harness as seam plugins (top-level hooked chat runs only;
  sub-agents are registry-excluded): **`create_document`** parks
  a proposal (title + full content, capped at the Piece 85
  120k-char edit limit) on an approval card with a content
  preview; approval ingests it through the upload pipeline as a
  brand-new document (original retained, owner stamped, filed
  into the chat's Workspace when scoped) and the decided create
  enters the session log as a fact. **`delete_document`** parks
  a proposal naming the document and its chunk count; approval
  removes it through the user single-delete machinery — the
  Vault page delete's own path (`remove_document` + unfile
  everywhere + original removal), NOT the admin user-data purge.
  Only the uploader's own documents can be proposed, ownership
  is re-verified at decision time, and Confidential Vault
  documents are refused outright. **`rename_document`** and
  **`file_document`** are direct, traced metadata operations
  (title-only rename via a new pipeline primitive; filing via
  the existing Workspace filing machinery, with a scoped run
  confined to filing its own documents into its own Workspace).
  Implementation reused the Piece 85 store rather than forking
  one: the edit store is now kind-tagged (`edit | create |
  delete`) with one lifecycle and the same decide endpoints
  dispatching on kind, and the chat's approval cards render all
  three kinds (diff / content preview / delete warning). The
  Agents page gains a "Create a file" suggestion chip.

### Fixed
- **Agent stops burning a run's budget searching the vault for greetings (24 Nov 2026).**
  A greeting ("say hi to me in punjabi") ran 12 vault searches and ~55,383
  tokens. Greetings, small-talk, and general questions now skip the tool loop
  via a deterministic classifier and get one direct model call with zero vault
  searches; after 2 consecutive empty vault_search results further searches
  are refused at execution, with a system-prompt backstop. Verified: rag
  suite 284/284, server 87/87, and live on :3001 — the greeting answered
  with 0 tool calls and 183 tokens, while a document search still runs
  vault_search. Pushed to GitHub 30 Nov 2026; deploy pending.

### Changed
- **The Agents page is now THE one agent box (7 Nov 2026,
  Piece 89).** The page JISHAN screenshotted carried three
  separate inputs (a workflow form, an autonomous-research form,
  a tool-agent form) plus a fourth in the sidebar (Agent Chat).
  It is now a single chat: `AgentsPage` renders the Piece 86
  one-box chat panel (extracted as `AgentChatPanel` — no third
  chat implementation; the shared trace/diff renderers moved to
  `AgentShared.tsx`) with one composer, thread list, Workspace
  selector, document-reference panel, live tool/sub-agent cards,
  and inline Piece 85 diff-approval cards. The three forms are
  **deleted as inputs**; their engines were already tools inside
  the one loop (`run_workflow`, `team_research`, the tool set),
  and the workflow cards became **suggestion chips** (Contract
  risk review, Due diligence, Legal memo, Counter-argument
  brief, Deep research, Draft a document, Research team) that
  put a pre-steered prompt into the one composer. The separate
  Document-edits form went with them — edits are proposed in the
  chat and approved on its cards. **Run history stays** below
  the chat as a read-only section (status, kind, tokens, trace,
  full report; dashboard workflow restores reopen there as
  read-only reports). The sidebar's separate chat entry is
  removed — Agents opens this page, and the old chat route
  renders the same page as an alias so nothing breaks. **No
  other tab was touched**: Dashboard, Workspaces, Knowledge,
  Intelligence, Draft, Research, Prompts, Templates, Vault,
  Connectors, Search documents, and Private Vault are
  byte-for-byte as they were (frontend diff: AgentsPage,
  AgentChatPage, AgentShared, AppShell only). Bundle-verified:
  exactly one composer textarea across the agent surfaces, the
  old form ids and form headings (`agents-workflow-input`,
  `agents-goal-input`, `agents-tool-goal-input`, “Run autonomous
  agent”, “Run tool agent”) occur **0 times** in the shipped
  bundle. Verified live on the test instance together with
  Piece 88 (see its entry).

### Added
- **A Rust agent harness under the tool loop (7 Nov 2026,
  Piece 88).** The DeepSeek Harness architecture (plugin context,
  guarded tool pipeline, append-only session log — patterns
  ported to Rust, no TypeScript code; the similarly named
  harness/harness repo is a Go CI/CD platform and was not used)
  now sits under the Piece 84 loop in `crates/rag/src/harness.rs`,
  re-expressing what existed rather than rebuilding it: every
  tool registers as a **plugin manifest** (id, description,
  schema, admission class, scope behaviour) in a `HarnessRegistry`
  that is the single place a run's tool set is computed — the
  Piece 84 default set, the Piece 86/87 seam gates, and the
  sub-agent subset are now registry data, proven identical to the
  historic sets by unit tests. Every call executes through a
  **hook pipeline**: pre-execute hooks for schema validation (the
  existing validator, wired in), budget guard, and the
  Workspace-scope guard (the confinement rules, with their exact
  messages, lifted into one gate — the execution arms keep their
  own checks as a second line), and post-execute hooks recording
  the trace and capturing citations; a hook rejection is fed back
  to the model as a tool error, never a crash (unit-proven with a
  rejecting hook the loop recovers from). Chat threads gain an
  append-only **session event log** (`SessionEvent`: turn/step,
  messages, tool calls/results, approval required/decided) stored
  in `agent_chats.json` beside the messages — pre-88 threads load
  with an empty log (backfilled from their messages on the next
  turn), and the follow-up model context is now **projected from
  the log** via `derive_context`, which emits decided edits as
  `[Update: …]` facts in the exact Piece 86 wording, so the
  stale-pending-turn failure mode cannot return. The system
  prompt is assembled from named, ordered sections (base /
  admitted plugin schemas / scope / plan / standing) — a
  non-admitted plugin contributes no schema. New plugin:
  **`team_research`** wraps the orchestrated research team
  (lead → specialist researchers → drafter → checker, the
  autonomous route's own engine) behind a `TeamResearcher` seam,
  offered only to hooked top-level chat runs, with the run's
  Workspace scope passed through unchanged; the Confidential
  Vault stays unexposed. Suite: **344 passed / 0 failed** (rag
  254, server 75, auth 4, ingest 11; baseline 332 + 12 new).
  Verified live on the test instance together with Piece 89 (see
  its entry).
- **The Agent can now do everything the tabs do — inside the
  agent only (7 Nov 2026, Piece 87).** No existing tab or input was
  removed: Ask (Knowledge), Draft, Interact (Intelligence),
  Research, and every other sidebar section keep their own pages,
  routes, and composers, exactly as before. What changed is the
  Piece 86 Agent Chat: its tool set was extended so the one agent
  box can also draft and deep-research — merging all capabilities
  inside the agent only. Four new tools join the Piece 84 registry
  (same schema validator, budgets, billing, and run traces; no
  parallel engine): **`deep_research`** wraps the Research page's
  pipeline (`QueryService::research` — frame → evidence →
  adjudicate, verdict-first), refusing Workspace-scoped runs
  outright because the pipeline retrieves unscoped, so the hard
  Workspace boundary wins and the refusal is fed back to the model;
  **`draft_document`** wraps the Draft route's generation core
  (extracted into `generate_draft`, which the Draft handler now
  also calls) through a `DraftGenerator` seam — drafts are attached
  verbatim below the agent's answer (the model introduces, never
  re-types), in the five existing kinds plus a new `custom` kind
  shaped by free-form instructions such as a pasted template;
  **`analyze_documents`** wraps the Interact core
  (`run_interact_analysis` over `prepare_interact`, shared-vault
  source only — the Confidential Vault is never read) for
  summary / chronology / clauses / risks / chat over a named
  document set, with the run's Workspace scope enforced
  server-side; **`run_workflow`** wraps the fixed workflow engine
  (contract_review, due_diligence, memo_draft, counter_argument)
  through a `WorkflowRunner` seam. The three seam tools
  (draft / analyze / workflow) are offered only to hooked
  top-level chat runs — sub-agents can neither draft, analyse, nor
  run workflows — and `edit_document`'s approval gate is unchanged.
  Chat requests accept `refine_terms`, threaded into the run
  context and the draft/analysis grounding. Tool-system routing
  guidance keeps the set Cursor-tight: lightest tool that fits,
  drafting never by hand, deep research only for research /
  contested questions, named fixed jobs through run_workflow.
  Honest limits: private-source Ask and private/both-source
  Interact still have no agent equivalent (the Confidential Vault
  stays out of the agent by design); tool *choice* remains the
  model's — `deep_research` itself was not picked live (research
  messages chose web_research / vault tools and still returned
  sourced verdicts), and one workflow run's final summary line
  was a test-model hallucination even though the workflow itself
  completed and its citations flowed through. Verified: suite
  332 passed / 0 failed (11 new tests across the registry, seams,
  scope refusal, verbatim draft attachment, custom draft kind,
  and chat refine terms); live on :3001 through the agent box —
  document QA traced list_workspace → vault_search →
  read_document and answered "two months" with citations
  (run 4d91c9b2); a research message chose web_research and
  returned a sourced verdict (8c6b3c9d); a draft request chose
  draft_document first and carried the verbatim draft in-thread
  (dba019ba); a chronology request chose analyze_documents and
  produced the dated event table (4005dfeb); a named-job request
  chose run_workflow, which completed with its citations absorbed
  (6b24f52c); a plain chat message used no tools (510a8c79); an
  edit instruction produced a pending approval with the exact
  two-months → six-weeks diff and wrote nothing (d96f29c9, edit
  fa58c799 left pending). Frontend untouched (verified: no
  frontend file differs from Piece 86). Prod untouched by hand;
  not pushed.
- **One-box Agent Chat: one textbox, the model picks its tools
  (7 Nov 2026, Piece 86).** A first-class Agent Chat page with a
  single composer: the user types a message and the model itself
  decides whether to answer from the vault, research the web, query
  the graph, delegate to sub-agents, or propose a document edit —
  no mode picker, no separate Agents-page flow as the front door.
  Backend: `POST /api/v1/agent/chat/stream` (SSE: status, tool_call,
  tool_result, subagent, approval_required, sources, delta, done,
  error — the Ask/Interact envelope conventions) plus a blocking
  `POST /api/v1/agent/chat` fallback, running the Piece 84 loop via
  a new `ToolAgent::run_hooked` with two hooks: a live event sink
  (`ToolLoopEvent`, projected from the same points that build the
  persisted trace) and an `EditProposer` seam. The registry gains
  an `edit_document` tool offered ONLY to hooked runs: it runs the
  Piece 85 propose core (extracted as `create_edit_proposal`,
  shared with the propose route — visibility/edit-access checks,
  edit pass, parked proposal) and the loop can do nothing else with
  it; approval/write-back stays with the Piece 85 decide endpoints,
  and the write gating is execution-level (no proposer or a
  sub-agent = a clean tool error fed back to the model). Threads
  persist in a new owner-scoped store (`agent_chats.json`) holding
  messages, tool-trace summaries, citations, run ids and edit ids,
  so a thread survives reload and an approval decided later still
  resolves against the live edit record; runs land in run history
  (kind `autonomous_tools`, name "Agent chat") and bill through the
  existing quota/settle path. Frontend: the new page reuses the
  existing markdown/citation rendering, the Piece 84 trace list and
  the Piece 85 diff view (both now exported from the Agents page),
  with inline diff approval cards (Approve / Reject wired to the
  decide endpoints, receipt in place after approval), sub-agent
  cards, and a full-width layout. Tests: +7 in the rag crate
  (proposal creation with no write path, proposer-absent feedback,
  Workspace confinement at the proposer seam, sub-agents cannot
  propose, web routing, event ordering with delta concatenation,
  EditProposed projection) and +4 in the server crate (thread store
  lifecycle/owner scoping, SSE event mapping and payload shapes).
  Suite: 321 passed / 0 failed (310 baseline + 11). Verified live
  on :3001 (see the verification note in the Piece 86 session
  report): a plain tenancy question answered with citations and no
  edit activity; a research message drove web research; an edit
  message produced an approval card with the exact diff, approval
  filed version 3 of the tenancy note, and a follow-up in the same
  thread answered with the new text. Thread goals carry
  decided-edit updates (approved/rejected, with the new version
  number) plus a verify-current-text note, so a follow-up never
  answers from a stale turn — caught in the first live follow-up,
  which reasoned from the earlier "pending" turn, and fixed before
  this piece closed. The Agents page keeps plan approval and
  orchestration; the Confidential Vault is untouched (chat
  proposes edits to shared documents only).
- **Vault file editing: propose an edit, approve the diff, get a new
  version — originals always preserved (7 Nov 2026, Piece 85).**
  A document + a natural-language instruction produce an LLM edit
  pass (`crates/rag/src/edits.rs`: the pass itself, a paragraph-level
  LCS diff the approver reads as added/removed passages, and a
  minimal RTF writer) parked as a pending proposal in a new edit
  store (`crates/server/src/edits.rs`, `document_edits.json`) — the
  Piece 80 approval pattern applied to documents; nothing is written
  back before approval, and rejection discards the held text while
  recording the outcome. On approval the edited text becomes a NEW
  VERSION through the existing machinery end to end: the shared path
  re-ingests via the upload pipeline's own `process_document_complete`,
  retains the version's file via Piece 29 originals, files it into the
  source's Workspaces in place of the previous version (which stays in
  the vault, downloadable, in the version list), and carries the
  source's legal-validity metadata over; the confidential path chunks
  with the private embeddings provider and seals a new encrypted
  document via `PrivateVault::add_doc` — gated on the vault being
  unlocked at propose time (new `PrivateVault::doc_text`) and again at
  write-back, with no plaintext ever entering the shared corpus.
  Formats: txt/md native, RTF regenerated from the edited text,
  PDF/DOCX stored as a text version — the receipt on the document and
  in run history (kind `document_edit`) says which, with the
  instruction, editor run id, approver, timestamps and diff summary.
  New API: `POST /knowledge/agents/edits/propose`,
  `GET /knowledge/agents/edits[/{id}]`, `POST …/edits/{id}/approve|reject`,
  `GET /vault/documents/{id}/versions`; the Agents page gains a
  Document edits panel (propose, pending approvals with the diff,
  versions list). **Verified live on the test instance:** an edit to
  the tenancy note (notice period fifteen days → three months) was
  proposed with an exact 1-removed/1-added diff, approved into
  version 2 (`doc-1ee945e76d8a`), filed in place of v1 in the
  workspace; a scoped Knowledge query then answered "three months"
  citing v2's chunk, v1 still downloaded intact (HTTP 200), and the
  versions endpoint shows the full lineage with receipts; a second
  proposal was rejected live (text discarded, no version created).
  Suite: 310 passed / 0 failed (9 new tests: diff add/remove/identity,
  RTF escaping, edit-pass failure-page rejection, store lineage and
  rejection, private-vault locked gate). Also corrects Piece 84's
  suite figure below to the reproducible 301 (293 baseline + 8).
- **Tool-use agent runtime: the agent drives a schema-checked tool
  loop, with sub-agents, inside the Piece 80 guardrails (7 Nov 2026,
  Piece 84).** A new `crates/rag/src/tools.rs` adds (1) a canonical
  tool registry — `vault_search`, `read_document`, `list_workspace`,
  `web_research`, `graph_query`, `spawn_subagent` — whose definitions
  the loop renders for the model and validates every call against
  (a small JSON-schema checker: required fields, types, enums,
  bounds); a rejected call is fed back as the tool result and the run
  corrects itself, the planner-drift pattern, never a crash. (2) The
  tools wrap the existing legs unchanged — `query_opts` (strict when
  Workspace-scoped, so the confidentiality boundary is hard),
  `query_with_web` (the due-diligence web leg), the LightRAG graph
  modes, and `RagAnything::document_text` behind a `DocCatalog` seam;
  `read_document` refuses any document outside the run's Workspace.
  (3) `spawn_subagent` runs a child loop with a scoped tool subset
  (no sub-sub-agents) and a step/token budget carved from the
  parent's remaining budget, children in one batch in parallel, spend
  merged into the parent through the child-usage-scope pattern.
  (4) An optional user-approved Piece 80 plan is carried into the
  loop as standing direction (draft endpoint reuses `plan_upfront`).
  Every call is recorded in a trace (name, args digest, result size,
  tokens, duration, child summary) persisted on the run record; the
  Agents page gains a Tool agent panel (goal, Workspace, budgets,
  plan draft/approve) and renders the trace in the live result and in
  Run history. New API: `POST /api/v1/knowledge/agents/tools/plan`,
  `POST /api/v1/knowledge/agents/tools/run`. **Verified live on the
  test instance:** a Workspace-scoped run listed the workspace, read
  the tenancy note in full, spawned a sub-agent for the renewal
  search (child: 4 trace entries, ~3,006 est. tokens), and finished
  with a cited report; the trace persisted on the run record
  (kind `autonomous_tools`, 3 calls, 10,556 billed tokens), including
  one model protocol slip that was fed back and self-corrected.
  Suite: 301 passed / 0 failed at this commit (8 new tool tests: schema rejection,
  budget stops mid-loop with a partial report, sub-agent budget
  carving, Workspace confinement at the execution seam). The MCP
  server keeps its existing three tools this piece; the registry is
  the canonical definition set it can serve later.
- **Citator V2 completed: cached answers get full V2 treatment, and
  the flag is durable and on in prod (3 Nov 2026, Piece 83).**
  The semantic-cache-hit path (`refresh_treatments` in
  `crates/rag/src/query.rs`) previously ran its V2 half over empty
  metadata maps — cached citations carry only positional `doc:N`
  ids — so cached answers got title-inferred treatment only and
  kept whatever governing line had been baked into the cached
  text. It now recovers real document ids from each citation's
  chunk id through the chunk store and runs the same V2
  resolution core as the fresh path; citation order still never
  moves (the cached text's `[doc:N]` markers fix it). A new
  `reconcile_governing_line` step drops any stale trailing
  "Governing authority (V2):" paragraph from the cached answer
  and appends the fresh resolution's line (or none) — unit-tested
  for replace / remove / append / no-op. Flag durability:
  `LEGAL_RAG_CITATOR_V2=1` is now set in both launch paths
  (`run-test-instance.sh` for :3001 and the prod launch line in
  `restore-stack.sh`), so restores no longer wipe it, and prod
  runs with V2 on from this piece. **Verified live on :3001**:
  both instances restarted on the new binary with the flag
  present in each process environment; a fresh Ask returned 4
  citations each carrying a treatment object, and an immediate
  repeat (semantic-cache hit, byte-identical answer) returned
  the same 4 citations with treatments refreshed through the new
  path. Honest limit: the test corpus has no real citator edges,
  so treatments there resolve to "unknown" and no governing line
  arises — the reconciliation branches are covered by unit
  tests. Full workspace suite: **293 passed / 0 failed**.
- **Connectors: full code-path audit + wiring proof + nonce
  hardening (3 Nov 2026, Piece 82).** Every connector path was
  audited end to end (provider defs, app config from env or
  `connector_apps.json`, consent URL, callback, token exchange
  and refresh, account-email fetch, file list/search per
  provider, download with Google Workspace → PDF export, and
  import through the normal upload pipeline) and the wiring was
  then proven live on :3001 with dummy credentials: config was
  picked up from `connector_apps.json` with no restart; the
  generated Google consent URL is exact (client id, scope
  `drive.readonly openid email`, `access_type=offline` +
  `prompt=consent` so a refresh token is issued, and the
  redirect URI
  `https://legal-rag-relay.jurisvault.workers.dev/api/v1/connectors/google/callback`);
  a callback with a bogus code consumed its nonce and landed
  on the app's `?connector_error=1` redirect rather than a 500;
  a replayed nonce was refused (single-use); file listing with
  no connection is a clean 400. Hardening: OAuth state nonces
  now expire after 10 minutes (they previously lived until
  used). **Two blockers remain, neither of them code**: the
  operator's Google Cloud OAuth app (client id/secret) has not
  been created yet, and this VM's egress proxy does not allow
  `*.googleapis.com` at all (verified: token, userinfo, and
  Drive endpoints all time out while Cloudflare and other
  upstreams work) — so a real round-trip additionally needs
  the stack on hosting with open egress, the same hosting
  decision already pending. On such hosting, the moment
  credentials land in `connector_apps.json` (or env), Connect
  works with no further code change.
- **Interact streaming + automated feedback → golden loop
  (3 Nov 2026, Piece 81).** The two manual/partial loops named
  in the 3 Nov patchwork inventory are closed. **Interact
  streams**: `POST /knowledge/interact/stream` shares one
  preparation with the blocking handler (same prompt,
  citations, LLM choice, billing scope, and Confidential Vault
  redaction — the handler was refactored into
  prepare/finish halves so the two paths cannot drift), then
  streams sources → deltas → a Done event carrying the full
  structured response. Generation uses Piece 23's
  `generate_with_fallback`, so providers that cannot stream
  (the Gemini bridge) reveal a blocking completion in word
  chunks instead of dying. Preparation errors (quota, locked
  vault, missing document) stay real HTTP errors before the
  stream opens. The Intelligence page consumes the stream with
  live output and a blocking fallback when the stream never
  gets going. **Feedback loop automated**: a downvote on an Ask
  answer now auto-captures a golden rule (source `feedback`,
  deduped on the normalized question) — expected terms are
  the statutory provisions the question itself names
  ("section 106", "article 21"), expected sources are
  pre-filled from the asker's own activity record for that
  question, and the note tells the admin to refine it.
  **Ruleset auto-run**: a background loop re-runs the full
  golden ruleset whenever the last run is over 6 hours old
  (30-minute tick, unbilled system evaluation like the alert
  checks, bounded by the ruleset's size), storing per-rule
  results and the run summary; the admin endpoint and the
  loop share one `run_ruleset`. **Verified live** on :3001:
  a streamed chat run delivered sources → 189 deltas → done,
  with the deltas concatenating exactly to the final output;
  a downvote on a Section 106 answer created the rule with
  `expected_terms: ["section 106"]` and the three cited
  document titles as expected sources; the auto-run fired at
  boot against the stale (26 Oct) ruleset without any manual
  trigger. Suite: 292 passed / 0 failed.
- **Agents orchestration: run history, per-run budgets, plan
  approval, drift fix (3 Nov 2026, Piece 80).** The
  orchestration gaps named in the 3 Nov patchwork inventory
  are closed. **Run history**: every workflow and autonomous
  run (JSON and streaming) is recorded — kind, input, status,
  steps, billed tokens, and the full report — in a new
  `agent_runs.json` store with owner-scoped `GET
  /knowledge/agents/runs` and `/runs/{id}`; the Agents page
  gains a Run history section with expandable reports, and
  failed runs are recorded too, with their error. **Per-run
  budgets**: workflows and both autonomous modes accept
  `max_tokens`; enforcement happens between steps (a run
  always completes at least one step), and a budget-stopped
  run synthesizes a partial report that says plainly it
  covers only the completed steps — status `budget_tokens`,
  never a bare error. Orchestrated runs keep their existing
  per-run cap, now tightened by the caller's budget.
  **Plan approval**: `POST /knowledge/agents/autonomous/plan`
  drafts the lead's research branches without running
  anything (unbilled, quota-gated); the Agents page shows the
  draft for edit/add/remove, and "Approve & run" executes
  exactly that list — the run's receipts carry an honest
  `lead-plan-approved` entry instead of a lead call.
  **Drift fix**: the lead now plans from a corpus scoping
  pass (retrieval-only, brief-scoped, no LLM call) instead of
  decomposing the goal blind; plan parsing in both planners
  dedupes on normalized text and drops branches that merely
  restate the goal; the legacy autonomous agent was rewritten
  plan-first (one grounded plan up front, executed without
  re-planning). **Verified live** on :3001: plan drafted 2
  grounded branches; the approved run completed with the
  `lead-plan-approved` receipt and a 3,296-character report;
  a workflow run with `max_tokens: 50` stopped after 1 of 4
  steps with a partial report; both runs appear in history
  with correct statuses and reports. Suite: 290 passed / 0
  failed.
- **Workspace case/query alerts (3 Nov 2026, Piece 79).**
  From Prism's Case/Query Alerts, at JISHAN's direction: a
  watch anchored to a Workspace re-runs its question through
  the same retrieval as Knowledge (corpus leg) plus a web
  leg; citations it has never seen become hits in the
  Workspace's new Alerts tab (unread badge, Check now, mark
  read, two-step delete). The first check only sets the
  baseline — a new watch never floods with what already
  exists. Checks are deliberately unbilled (monitoring, like
  the health watch), and a background loop re-checks each
  watch every 6 hours. **Verified live** on :3001, twice
  end-to-end: create → first check baselined (0 hits, both
  legs ran) → a matching upload produced 3 new hits (the
  corpus hit was the uploaded document itself) → mark-read
  returned `{"read": true}` with the list showing unread 0
  and all hits read → delete → list empty. The alerts route
  is live on prod (auth-gated 401). Workspace suite 284
  passed / 0 failed, including 3 new alerts-store tests.
  Honest limit: the web leg inherits the reader proxy's
  Cloudflare-challenge noise — 2 of the 3 hits in each run
  were "Just a moment..." pages; the diff mechanism is
  exact, the web source is the weak leg.
- **Counter-argument brief workflow (3 Nov 2026,
  Piece 78).** A fourth builtin Agents workflow, taken from
  Prism's Counter Argument Generator at JISHAN's direction:
  four corpus-only steps (Their strongest case / Where our
  position is exposed / Authorities they will cite / Our
  rebuttal) feeding a five-section report (those four plus
  a preparation checklist), instructed to argue the other
  side at full strength — a strawman helps no one. The
  Agents page lists it automatically from the API, with its
  own blurb. **Verified live** on :3001: a run on a tenancy /
  Section 106 TPA position completed HTTP 200 with 4 steps
  (2 citations each) and a 4,536-character report covering
  all five sections; agent tests 13 passed including a new
  end-to-end workflow test. Note: a run takes ~6 minutes
  against the test instance's Gemini bridge; the three
  earlier attempts failed on the bridge and on VM
  replacements, not on the workflow.
- **Template Library: the full 157-type catalogue, as
  originals (3 Nov 2026, Piece 77).** The Prism (India
  Kanoon) DocHub catalogue was enumerated read-only at
  157 document types in 14 groups, and JISHAN chose to
  mirror all 157 types. Every type now has a curated
  template — **169 in total**, the 12 originals untouched,
  exactly 4 Suggested as before. The new templates are
  ORIGINAL drafting briefs in the library's house style
  (structure and sections spelled out, [BRACKETED
  PLACEHOLDERS] for every fact, India-specific anchors —
  CPC Orders, NI Act s.138, BNSS 2023 bail/quashing,
  Companies Act 2013 forms DIR-2/SH-4/MGT-7); the
  catalogue names are facts, Prism's drafted wording was
  not copied (Purple Cow: completeness, never identity).
  Eight new categories join the rail in a set order:
  Applications & Petitions, Property, Estate & Wills,
  Family, Intellectual Property, Business, Miscellaneous,
  Custom. Curated templates ship in code, so no data
  migration — they appear for every user on deploy, and
  Piece 73's format-only rule applies to them at use like
  every template. **Verified live** on :3001: 169
  templates, 15 rail categories in order, per-category
  counts reconciled against the catalogue, ids unique;
  workspace suite 280 passed / 0 failed including a new
  catalogue-completeness test; prod restarted on the same
  binary, public 200, corpus unchanged (6 documents,
  0 hollow).
- **Templates pill in Interact, same as Draft (1 Nov 2026,
  Piece 74).** JISHAN: "want template option in interact also
  same as draft". The Interact composer now carries the
  **Templates** pill beside Prompts, opening the same Template
  Library modal; a picked template is inserted into the
  Interact input highlighted, wrapped in the Piece 73
  format-only instruction (structure and layout only, no
  template content used as facts). Ask, Research and Agents
  remain Prompts-only.
- **Create a template from a document + templates are
  format-only (1 Nov 2026, Piece 73).** JISHAN: template
  creation needs a document-upload option, and whoever uses a
  template (Draft) must take ONLY its format and layout — no
  template content may flow into the work. (1) The New Template
  form gains **Upload a document**: the server extracts it with
  the ingest pipeline's own parsers (PDF/DOCX/RTF/Office/text)
  and converts it with the LLM into a format-only skeleton —
  names, dates, amounts and facts replaced with [bracketed
  placeholders] — which lands in the form for review before
  saving; the document is never stored or ingested, and if the
  conversion is unavailable the raw text loads with an explicit
  warning to strip specifics manually. (2) Every template Use
  (picker + library page) now wraps the body in a format-only
  instruction: follow the structure, headings, clause order and
  placeholders; never reuse its wording, names or figures as
  facts; write fresh from the user's matter.

### Fixed
- **Uploads orphaned by a restart no longer sit at
  "processing" forever (2 Nov 2026, Piece 75).** Ingest runs
  inside the server process, so when the process died
  mid-upload (VM replacement / memory pressure), the upload's
  status record stayed at "processing" permanently — the
  stalled "57Th meeting of The GST Council.pdf" sat that way
  from 1 Nov, one of 7 such ghosts on prod. At boot, before any
  new upload can start, the server now sweeps every record
  still marked processing/pending to **failed** with the error
  "interrupted — the server restarted during this upload;
  please re-upload the file". Documents themselves are
  untouched. Verified live: the test instance's 6 ghost records
  and all 7 prod ghosts (GST Council PDF and the Section 2 RTF
  included) flipped on the new binary's first boot; workspace
  suite green incl. a new unit test
  (`sweep_interrupted_uploads_flips_only_stale_states`).
- **Large uploads no longer die with 504 at the last step
  (1 Nov 2026, Piece 72).** JISHAN's
  `income-tax-act-1961-section-2.rtf` uploaded, then failed
  with "Request failed with status code 504" and never landed.
  Root cause: the public tunnel relay answers 504 to any
  request whose first response frame takes over 55 seconds,
  and the upload completion ran the whole ingest (extraction +
  chunking + embeddings + augmentation — minutes for a big
  file) before sending a single byte. Fix: every upload
  completion (single-shot vault, chunked vault, single-shot +
  chunked Private Vault) now STREAMS its response — first
  frame immediately, a whitespace heartbeat every 10 s while
  the ingest runs, then the JSON report; an ingest failure
  arrives as an `error` body the client unwraps back into the
  progress list's failure state. Ingest duration through the
  tunnel is now bounded by the relay's 300 s idle window,
  re-armed by every heartbeat, instead of the 55 s first-frame
  deadline.

### Changed
- **New dashboard wording + surface renames: Brief →
  Workspace, Ask → Knowledge, Interact → Intelligence
  (3 Nov 2026, Piece 76).** JISHAN supplied the dashboard
  hero wording verbatim and renamed three surfaces; **Draft
  keeps its name**. Dashboard hero now reads: greeting with
  "!" and 👋 ("Good morning, Admin! 👋" — the greeting stays
  time-of-day aware and the name sentence-cased), "I'm
  **Clause**, your intelligent legal research companion.",
  "From case laws and legal precedents to workspaces,
  documents, and your research vault — I'm here to help you
  find answers, uncover insights, and navigate complex legal
  questions with ease.", and "Every question deserves a
  well-researched answer. Every answer deserves a citation."
  The renames sweep every visible surface in both apps:
  sidebar nav, dashboard action cards, the workspace list and
  detail pages (tabs, toasts, delete dialogs, empty states),
  the "Working in" switcher, Vault and Private Vault copy,
  Prompts page, search/source "Open in Intelligence", the
  Clause pet's page names, tips and actions, admin
  Command Center labels, the README surface table, and the
  server strings shown verbatim in the UI (scope notes now
  say "Workspace vault: …", "Brief vault mode needs an active
  workspace" → "Workspace vault mode …", timeline titles
  "Workspace opened: …", activity details, error messages).
  To avoid a duplicate nav label, the graph surface —
  already titled "Knowledge Graph" on its page — is now
  labelled **Knowledge Graph** in the sidebar. Only labels
  changed: routes, view ids, API fields, storage keys and
  internal code names (`matter`, `brief_vault`, `interact`)
  are untouched, activity verbs stay verbs ("Asked",
  "Interacted"), and legal idioms stay ("Brief answer" in
  IRAC memos, "facts in brief" in a prompt seed). Verified:
  workspace suite 279 passed / 0 failed; both frontend
  bundles rebuilt and grepped — new hero wording, "Workspace
  vault", "Your workspaces", "Open in Intelligence" present,
  "Brief vault" / "Your briefs" / "Open in Interact" at zero;
  the release binary was strings-checked for "Workspace
  vault" (3 hits, "Brief vault" 0) before the restart — the
  first restart attempt ran on the stale binary because
  three orphaned cargo builds from backgrounded shells were
  still running concurrently and clobbering the link step;
  after killing them by PID, one clean build linked in 36s;
  prod :3000 and test :3001 restarted on the new binary,
  local health ok, public URL 200 with 6 documents, 0 hollow.
- **No more + button — library pills like Refine (1 Nov 2026,
  Piece 71).** JISHAN: "remove the plus button, and put prompt
  and template should be look like refine button". Every chat
  composer (Ask, Interact, Research, both Agents boxes) now
  carries a **Prompts** pill styled exactly like the Refine
  pill, opening the prompt library directly; **Draft** carries
  both **Prompts** and **Templates** pills. The + button and
  its menu (Pieces 65–66) are gone.

### Added
- **Document-source connectors (1 Nov 2026, Piece 70).**
  JISHAN, pointing at Harvey's "Connected to everything that
  matters": connectors like SharePoint, Google Drive, OneDrive.
  New **Connectors** sidebar tab: Google Drive, OneDrive
  (Microsoft) and Dropbox connect via OAuth (per-user tokens in
  `data/connectors.json`, refreshed transparently), then a file
  browser with search imports any file into the Vault through
  the exact upload pipeline (indexing, original retention,
  filing, billing); Google Workspace files export as PDF on
  import. Each provider needs an OAuth app registered by the
  operator — credentials come from the environment / `.env`
  (`GOOGLE_CLIENT_ID`/`_SECRET`, `MICROSOFT_*`, `DROPBOX_*`) or
  `data/connector_apps.json`, redirect URI
  `{LEGAL_RAG_PUBLIC_URL}/api/v1/connectors/{provider}/callback`;
  unconfigured providers say "setup required" in the UI.
  SharePoint rides the Microsoft connection (Graph) — noted on
  its card, site picker next. NetDocuments is partner-only: its
  API requires a NetDocuments partnership, so its card says so
  instead of faking a connect button.
- **Brief history parity with the Dashboard (1 Nov 2026,
  Piece 69).** JISHAN: a brief's History tab had no pagination,
  no multi-delete and no filters. It now has the Dashboard's
  full treatment: date-range chips (All time / Today / This
  week / This month), a type filter, 5-per-page pagination with
  the same "Showing X–Y of Z" pager, and a Select mode with
  checkboxes, Select-this-page, and Delete selected behind the
  typed-DELETE consent — reusing the bulk-delete endpoint; only
  the user's own activity entries are selectable (system items
  like "Document filed" and other members' entries stay
  untouchable, as before). The Overview's "Recent history"
  preview remains the simple 6-item list.
- **Template Library — Draft only (1 Nov 2026, Piece 68).**
  JISHAN: add a Templates section the same as Prompts — a new
  sidebar tab — and templates should exist only in Draft.
  Shipped as the prompt library's twin: a **Templates page** in
  the sidebar (Juris Vault Collection of 12 curated drafting
  templates — legal notices, NDA, services agreement, plaint and
  written-statement skeletons, affidavit of evidence, board
  resolution, offer and termination letters — by category, plus
  My Templates with Created By Me / Starred / Shared With Me,
  search, Preview, create/edit/share, typed-DELETE delete) backed
  by its own store and `/api/v1/templates` endpoints with the
  same ownership rules. In the app, templates appear **only in
  Draft**: its + menu gains a Templates item (Ask, Interact,
  Research and Agents keep Prompts only), and picking one — or
  "Use" on the Templates page — loads the template into the
  Draft instructions, highlighted, ready to fill and generate.
- **Dashboard hero tidy-up (1 Nov 2026, Piece 67).** Per
  JISHAN's screenshot: the prompt + button is removed from the
  Dashboard hero box (it stays in the actual chat inputs — Ask,
  Interact, Draft, Research, Agents), and the Clause avatar is
  vertically centred against the greeting column instead of
  pinned to the top, which left an odd empty space beneath it.
- **The + button opens a menu first (1 Nov 2026, Piece 66).**
  JISHAN: clicking + should not open the Prompt Library
  directly — the + opens a small menu listing **Prompts**
  (with more items to come inside the + button later), and
  only choosing Prompts opens the library modal. The menu uses
  the composers' existing popover pattern and appears above
  the + in every chat input; the insert-and-highlight behaviour
  is unchanged.
- **Prompt + button in every chat input (1 Nov 2026, Piece 65).**
  JISHAN: prompt selection was not appearing in the sections —
  Ask, Draft, Interact, Agents — and it should come from a plus
  button in the input box, with the chosen prompt highlighted in
  the input. (Piece 63 shipped the library, the sidebar page and
  the picker modal, but the composer wiring never actually
  landed.) Now every chat input carries a round **+ button** in
  its toolbar — Ask, Interact, Draft, Research, both Agents boxes
  (workflow input and autonomous goal) and the Dashboard hero —
  opening the same Prompt Library modal; picking a prompt appends
  it to the input's text and the inserted text is **highlighted
  (selected) in the input**, so it's obvious what was inserted
  and typing replaces it. "Use" on the Prompts page now also
  works as intended: Ask opens with the prompt filled in and
  highlighted. The sidebar library is unchanged. Also at his
  direction, the duplicated stats line under the Dashboard
  greeting ("…tokens left this period · N documents in your
  vault · N briefs") is removed — the same figures are shown in
  the cards below it; and the greeting name is sentence-cased
  ("Good afternoon, Admin", not "admin").
- **History pagination fix + multi-select delete (1 Nov 2026,
  Piece 64).** JISHAN: the history pager's "Showing 26–30 of 60"
  was not the correct history number, and history needs a
  multi-select delete. Root cause of the number: the dashboard
  API returned `recent_activity` as a separate **60-entry window**
  while the section's counts were computed over 500 — so "of 60"
  was the cap, not his history, older entries were unreachable,
  and deleting rows made hidden ones pop in. The API now returns
  the same list the counts are computed from, so the pager's
  total is the real history count. Multi-select: the history
  section gains a **Select** mode — a checkbox on every row
  (clicking a row toggles it), a selection bar with the count,
  Select-this-page and Clear, and **Delete selected** behind the
  shared typed-DELETE consent dialog. Backed by a new bulk
  endpoint (`POST /api/v1/dashboard/activity/delete-many`) with
  the store's usual ownership rules: only the caller's own
  entries are removed, system purge records never, foreign or
  unknown ids skipped; the response reports how many went.
  Billing/token-usage records are untouched, as with the
  single-entry delete. One new store test; the full workspace
  suite is green (274 tests); verified live.
- **Prompt Library (1 Nov 2026, Piece 63).** JISHAN pointed at a
  reference product's prompt library (photos: a library modal with
  a curated collection by category + My Prompts, and a Prompts
  button inside the chat input) and asked for "a prompt section on
  sidebar and in input box of every chat". Shipped: (a) a new
  **Prompts page** in the sidebar — a Juris Vault Collection of 14
  curated prompts by category (Contracts, Drafting, Dispute
  Resolution, Corporate, Banking & Finance, Research, Inhouse
  Teams; four flagged Suggested: Redline Issues, Deviation
  analysis from playbook, insolvency rights, dispute escalation),
  plus My Prompts — Created By Me, Starred, Shared With Me — with
  search, Preview, and Use; (b) a **Prompts button in the Ask and
  Interact composers** opening the same library as a picker; "Use"
  drops the prompt text into the composer (from the page, Ask
  opens prefilled), with [bracketed placeholders] left for the
  user to fill. Users can create, edit, star, delete (typed-DELETE
  consent, as everywhere) and share their own prompts — shared
  prompts appear in colleagues' libraries. Backend: `prompts.json`
  store + `/api/v1/prompts` CRUD/star/share (owner-only mutation,
  verified live incl. cross-user sharing and a forbidden-edit
  check); curated seeds live in code so they survive data wipes.
  Two new store tests; suite 249 green.
- **Standalone fields get the app surface (1 Nov 2026,
  Piece 62).** JISHAN's Vault screenshot showed the remaining
  difference: the "Title (optional)" and "Prefix" fields rendered
  as dark purple-grey slabs — they (and 13 like them) carried a
  border but **no background class at all**, so the browser's own
  dark form-control fill showed through instead of the app's
  surface. All 15 standalone fields now carry
  `bg-white dark:bg-[#0a1a12]`, the same surface as every other
  field in the app: Vault title + prefix, the Brief paste title +
  text (Matter page), the new-Brief form (3 fields), the
  composer's As-of date + jurisdiction inputs, the Agents Max
  steps counter, and admin's Annotations (3), Corpus and System
  Settings fields. Verified: builds clean, surfaces present in
  both shipped bundles, live on test + public incl. /admin/.
- **One input-box design everywhere (1 Nov 2026, Piece 61).**
  JISHAN: "why draft, ask input box is not same as agent or
  research or vault" — the prompt boxes had grown four different
  shapes: Ask/Interact are full composers, Research was a padded
  box, Draft and Agents were bare bordered textareas, and the
  Vault paste box was a plain form field. All of them now share
  the Ask composer's anatomy exactly: a `running-border`
  container (rounded-lex-lg, same surface), a transparent
  textarea inside (same padding, 15px), and a toolbar row inside
  the box's bottom holding the page's controls with the primary
  action (brand button) at the right — Draft (Generate inside,
  with its Ground-in-vault toggle + Refine), Agents workflow and
  autonomous boxes (steps/Refine/Run and select/Max-steps/Run
  inside), Research (aligned padding/toolbar), and the Vault
  paste box (Index button inside, now the brand button). The
  Vault title field stays a field above its box. Verified: build
  clean (JSX structure checked by tsc), all nine running-border
  boxes in the shipped bundle, live on test + public.
- **Root-cause pass: color-scheme + Vault dropzone (1 Nov 2026,
  Piece 60).** JISHAN named the remaining spots — Vault upload
  section, the Agents counter button, the Research and Vault
  input boxes — and asked why the fixes kept coming "a small
  small part" at a time. The shared root cause: neither app ever
  declared `color-scheme`, so every **native** form control
  rendered light-theme parts in dark mode — the Agents "Max
  steps" number stepper (the counter button), date pickers,
  select dropdown lists, checkboxes, scrollbars, in every input
  box on every page. Both apps now declare `color-scheme: light`
  / `dark` on the root, fixing the whole class at once. Also:
  the Vault upload dropzone was `bg-white/60` with no dark
  variant (a 60%-white panel in dark mode) — now
  `dark:bg-white/5`. A scripted sweep of every input/textarea/
  select in both apps found no other unpaired control surfaces.
  Verified: builds clean, `color-scheme` + dropzone variant in
  the shipped bundles, live on test + public incl. /admin/.
- **Dashboard suggestion chips darkened + stale-tab note
  (1 Nov 2026, Piece 59).** JISHAN reported the dark issues
  "still not fixed" on Dashboard/Research/Agents/Vault after
  Piece 58. A re-audit of those four pages found exactly one
  remaining real defect — the Dashboard suggestion chips
  (`bg-white/70`, no dark variant) — now `dark:bg-white/10`.
  Everything else he flagged maps to defects already fixed in
  Pieces 55–58, and the serving side checks out: the public URL
  and both instances send `Cache-Control: no-cache` and serve
  the current bundle — but an already-open app tab keeps running
  the build it loaded with, so the fixes only appear after a
  page reload. Verified: build clean, chip variant in the
  shipped bundle, live on test + public.
- **Dark-mode sweep — fix everywhere (1 Nov 2026, Piece 58).**
  JISHAN: "fix everywhere" — a full audit of both apps for the
  light-surface family Pieces 55–57 kept hitting one spot at a
  time. Central dark tints (CSS) now cover: error boxes
  (`#feeaea`/`#a02c2c` → deep red tint + light red text) and
  amber note boxes (`#fdf6e3`/`#7a5b12` → deep amber tint) in the
  user app; in admin also the status pills (success
  `#e7f4e4`/`#2f6b2f`, initiated `#fdf3d7`/`#8a6d1a`, draft
  `#fdf0e0`/`#9a6212`), the Users banner (`#fdf3f3`/`#e5c4c4`)
  and the Corpus green tint box. Per-file dark variants added
  where a class was the only copy: `text-stone-700` body/status
  text (Agents, Ask, Private Vault, Research, both StatusBadges,
  Custom Tab content incl. its heading/link/code colours), the
  Vault dialog that had no dark background at all, a Vault card
  footer strip, and the upload progress tracks. Verified: builds
  clean, overrides + variants present in both shipped bundles,
  live on test + public incl. /admin/.
- **Composer footer strip darkened (1 Nov 2026, Piece 57).**
  JISHAN: "still grey color of below input box is there" — the
  strip under the Ask/Interact composers ("Enter to ask · …")
  used `bg-stone-100/60` with no dark variant, so a light grey
  band sat under the dark box. Both composers now use
  `dark:bg-white/5`. Verified: build clean, variant present in
  the shipped bundle, live on test + public.
- **Sources panel dark-mode visuals fixed (1 Nov 2026,
  Piece 56).** JISHAN's screenshot: the Ask Sources panel
  rendered on a white shell in dark mode, its question echo
  invisible (near-white text on white), and the highlighted
  words inside passages showed as blank cream bars. Causes: the
  panel's `bg-[#fbfaf8]` had no dark variant, and every `<mark>`
  in the app pairs the pale cream `#fdf3d7` background with
  near-white dark-mode text. Fixes: the panel is now
  `dark:bg-[#061a12]`; one central rule (`html.dark mark`) turns
  marks into a translucent brand-green in dark mode, covering
  the Sources panel, Search results and the Source modal at
  once; the Source modal also gained its missing dark variants
  (body text `dark:text-stone-200`, inner panel `dark:bg-white/5`)
  — its document text was stone-700 on near-black. Verified:
  build clean, panel class + mark rule in the shipped bundle,
  live on test + public.
- **Dark-mode hover + selection repair (1 Nov 2026, Piece 55).**
  JISHAN: "in darkmode the hover text is not visible and
  highlitted text also" — `hover:text-ink` (64 uses in the user
  app, 9 in admin) has no dark counterpart anywhere in the
  codebase, and ink is near-black, so hovered text vanished on
  dark surfaces; `group-hover:text-ink` (Dashboard cards) same.
  Light hover backgrounds (stone-100/ivory family) also flashed
  near-white under light text where no `dark:hover:` pair was
  written. Fixed centrally in CSS, both apps: in dark mode
  `hover:text-ink` / `group-hover:text-ink` resolve to the light
  ink `#f4f2ee`, the light hover backgrounds resolve to a white
  8% tint (visually identical to the `dark:hover:bg-white/10`
  pairs where they exist), and text selection gets a stronger
  brand-green background with white text. Verified: builds
  clean, overrides present in both shipped bundles, live on
  test + public incl. /admin/.
- **Running border everywhere (1 Nov 2026, Piece 54).** JISHAN:
  the green inline border was still on the Dashboard and the
  running border wasn't there — "do same everywhere". The
  Dashboard hero "Ask Clause" box had neither treatment (its
  input still took the global green `:focus-visible` outline).
  `.running-border` now also wraps: the Dashboard hero ask box,
  the Search page query box, the Research question box, the
  Draft instructions box, and both Agents boxes (workflow input +
  autonomous goal) — eight prompt boxes in total with Ask +
  Interact. The Piece 51 outline-kill gained self-variants for
  boxes that ARE the textarea (Draft, Agents). Form fields inside
  modals/panels and the Brief notes editor keep standard focus
  styling. Verified: build clean, all eight boxes present in the
  shipped bundle, live on test + public.
- **Card shadow toned down + sidebar raised + admin parity
  (1 Nov 2026, Piece 53).** JISHAN on Piece 52: "its too much
  shadow, make a little bit low, and do same visual effect in
  sidebar, and make admin also compatible same" — (1) the card
  elevation is roughly halved in both apps (light: 8px/20px at
  .12 alpha; dark: 8px/22px at .45). (2) Both sidebars (user
  AppShell + admin Shell) were transparent wash with a hairline;
  they are now raised panels in the same treatment
  (`.sidebar-raise`: white / dark card-surface, soft shadow cast
  right). (3) Admin verified byte-for-byte equivalent rules.
  Verified: builds clean, toned shadow + sidebar-raise in both
  shipped bundles, live on test + public incl. /admin/.
- **White cards made prominent (1 Nov 2026, Piece 52).** JISHAN:
  "make all white cards more prominent and more knownable" —
  flat white cards on a near-white page were washing out. Two
  moves, both apps: (1) every card-pattern surface
  (`rounded-lex-lg` + `bg-white` — the pattern all pages' cards
  share) now carries a real resting elevation (soft 1px contact
  shadow + a 34px drop shadow); dark-mode cards get a stronger
  edge (white/16) plus a deep shadow. Dialogs, menus and popovers
  (shadow-lex carriers) and the chat composers are excluded.
  (2) The light page wash no longer starts at pure white
  (`#f6f7f5 → #eff2ec → #e7f0e9`), so white cards read as bright
  raised surfaces against it. Verified: builds clean, the
  elevation rule + new wash present in both shipped bundles,
  live on test + public incl. /admin/.
- **The real inner ring found + removed (1 Nov 2026, Piece 51).**
  JISHAN pasted the composer HTML: "still coming the green, when
  hotting on input box" — the green ring on the input was the
  global `:focus-visible` outline (2px solid `var(--bronze)`,
  brand green since Piece 42) drawn around the **textarea
  inside** the box; unlayered CSS beats the textarea's
  `outline-none` utility, so it showed on every click. Piece 50
  had removed the container's halo ring; this piece removes the
  textarea's own outline inside both composers. Keyboard focus
  rings remain everywhere else. Verified: build clean, the
  override present in the shipped bundle, live on test + public.
- **No inner ring on composer focus (1 Nov 2026, Piece 50).**
  JISHAN clarified Piece 49: "remove the inner ring when do
  focus or click on input, not outer running border" — the hard
  3px ring that hugged the Ask/Interact box on focus is removed.
  The outer running border is untouched and still speeds up on
  focus (2.4s) with only a soft diffuse outer glow. Verified:
  build clean, ring gone from the shipped bundle, live on test +
  public.
- **Typed confirmation for permanent deletes (1 Nov 2026,
  Piece 47).** JISHAN: "in the permanent delete comformation box
  require input so user will give input confirmation of delete" —
  the shared ConfirmDialog now keeps its delete button disabled
  until the user types **DELETE** into an input in the dialog
  (Enter submits once armed). Covers every permanent delete the
  dialog gates: Vault + Private Vault documents, Brief deletion,
  history entries, and sidebar recent-research clears. No delete
  can fire on a stray click anymore. Verified: build clean, the
  typed gate present in the shipped bundle, live on test + public.
- **Composer focus goes full spectrum (1 Nov 2026, Piece 48) —
  REVERTED same night (Piece 49).** JISHAN: "remove the click
  green border highlight, it looks odd in input box, show
  something crazy" — clicking into the Ask/Interact box swapped
  its running border to a full rainbow spectrum spinning at 1.4s
  with a breathing multi-colour glow. JISHAN then asked to revert
  it ("make it same what it is before"), so Piece 49 removes the
  rainbow focus entirely: focus is back to Piece 46's behaviour —
  the brand-green run speeds up (2.4s) with the soft green halo.
  Verified for the revert: build clean, no `rbGlow` in the
  shipped bundle, live on test + public.
- **Running border on the chat composers (1 Nov 2026, Piece 46).**
  JISHAN: "want a running border in chat section of input box,
  that cover all white box" — the Ask and Interact composer boxes
  now carry a brand-green conic gradient that travels the full
  perimeter of the box (`.running-border`: registered `--rb-angle`
  rotating a border-box conic over the surface; one bright chase
  segment + one softer segment, 4.5s loop). While the box has
  focus it runs faster (2.4s) with a soft green halo. (Piece 48's
  rainbow focus briefly replaced this, then Piece 49 reverted to
  it.) Dark surface
  follows the theme; reduced-motion stills it; browsers without
  `@property` show it statically. Verified: build clean, keyframes
  + class in the shipped bundle, live on test and public.
- **Animation + transition layer, both apps (1 Nov 2026,
  Piece 45).** JISHAN: "add some animation, and transition
  effect" — one CSS motion system shared by both apps (the
  admin has no framer-motion): a global .18s easing rule for
  every interactive element's colour states (transform
  deliberately excluded, so the pet and framer elements keep
  control); entrances — `.view-enter` page rise (the admin
  shell now wraps pages in a view-keyed wrapper; both sign-in
  cards rise with it), `.dialog-pop` on the ConfirmDialog /
  SourceModal / DocInsight / Vault validity panels, `.menu-pop`
  on the Ask menus and response Download dropdown; `.skeleton`
  shimmer placeholders (keyframe ported from jurisvault.ai);
  `.card-hover` 2px lift + soft shadow on StatCards, plan
  cards, Vault cards and the admin Corpus/Insights cards; and
  an `active:scale-[.98]` press on sidebar nav in both shells.
  All of it stills under `prefers-reduced-motion`. Verified:
  both builds clean; the keyframes and classes are in both
  shipped bundles, `view-enter` in the admin JS.
- **Deeper jurisvault.ai adoption — brand buttons, auth orbits +
  floating nodes, rotating backdrop, both apps (1 Nov 2026,
  Piece 44).** JISHAN: "make more enhancement ad running
  gradiant, and adopt more thing from main website, so it look
  aloike same" — Piece 42 took the site's palette, type and auth
  background; this piece takes its component language. (1) Every
  primary action in both apps (37 buttons: sign-in submits, Ask /
  Interact / hero sends, run buttons, uploads, saves, creates,
  Plans subscribe + pay, Private Vault actions, pet-menu actions,
  admin saves / ingest / golden / annotations, error reload) now
  wears `.btn-brand`, the site's `.auth-btn-primary` recipe
  (180° `#2ad06f → #21c063`, 12px radius, soft green shadow,
  hover brighten, press-down); destructive confirms, nav, tab
  pills, toggles and badges deliberately stay as they are. (2)
  The auth scene's conic rings are replaced by the site's orbit
  system (dashed green orbit 46s + inner orbit 68s reverse) with
  five floating labelled nodes bobbing on the site's 7s float at
  its own positions — the site's five labels in the user app,
  admin-flavoured labels in the Command Center. (3) The app
  backdrop gains a slow rotating conic sheen (70s) and a
  breathing glow (9s) behind every screen. (4) Radii step up to
  the site's scale (lex 10px, lex-lg 14px) and Archivo display
  headings take weight 700. (5) The Dashboard greeting band gains
  the grid-and-glow hero field, masked to fade downward.
  Verified: both builds clean; `btn-brand`, `auth-orbit` and
  `backdrop-spin` present in both shipped bundles, node labels
  present per app.
- **The jurisvault.ai logo everywhere (1 Nov 2026, Piece 43).**
  JISHAN: "use same logo what we have in main website" — the main
  website's header logo (its `/toplogo.png`: the green shield-and-
  scales emblem, byte-identical copy) now ships in both apps as
  `logo.png`. `BrandMark` in both apps renders it in the site's own
  treatment — a white rounded chip with a soft shadow — in the
  sidebar lockup, the sign-in nameplate, and the admin equivalents;
  Piece 37's drawn medallion is retired. Both browser-tab favicons
  are the emblem too (the data-URI "J" tile is gone). Verified:
  both builds clean; `/logo.png` and `/admin/logo.png` serve the
  exact bytes (md5-matched to the site's file) on test and public.
- **jurisvault.ai theme — brand green, Archivo/Inter, running
  emerald auth scene, both apps (31 Oct 2026, Piece 42).** JISHAN:
  "does it is a running background? of gradiant?
  https://jurisvault.ai/ use this theme of mine" — the theme of
  his own brand site is ported 1:1 into both apps, superseding
  the taste-skill palette of Pieces 36–40. Accents are the site's
  green pair `#2ad06f` → `#21c063` in both themes (its auth-button
  gradient); `--bronze` now carries the brand green with the same
  reserved uses, the favicon tile is re-greened, and the focus /
  selection tints follow the green. Type: Archivo (700/800/900)
  for display and Inter for UI, loaded from Google Fonts in both
  apps — Georgia is retired from display and prose headings.
  Light ground: `#ffffff → #f7f7f7 → #eef5f0` at 155° with a soft
  green glow, still flowing on the Piece 40 `washRun` loop. Dark
  ground: the site's auth emerald stack (`#04100b → #061a12 →
  #04100b` under its two green radial fields); dark surfaces
  swept mechanically to `#0a1a12` (card) / `#122419` (raised) in
  both src trees. Both sign-in screens gain the site's RUNNING
  auth scene — emerald base, masked 1px grid, two counter-rotating
  rings (46s / 68s reverse), a pulsing core (5.5s) and 14
  twinkling sparks — via a new `AuthScene` component in each
  app's ui.tsx; the auth roots carry a local `dark` class, so the
  scene is always dark while the app theme is untouched, and
  ThemeToggle stays. Presentation only — no logic, copy or
  behaviour changes (one clarity fix inside the treatment: the
  Auth feature list gained its missing `dark:` text variant so it
  reads on the scene). Both builds clean; the old palette hexes
  verified zero in both dists, the scene keyframes and Archivo
  verified present in both bundles.
- **Lighter still, a running gradient, professional finish — both
  apps (31 Oct 2026, Piece 40).** JISHAN: "make more light and
  running gradiant, etc.. but do more light, make professional".
  The light page wash is lightened a second time in both apps
  (`#fefcf8 → #fcfaf6 → #f9faf3 → #f4f7ec`, same 155° direction)
  and the glow softens with it; the dark-theme colours are
  byte-identical to Pieces 36–39. The architecture changed so
  the wash itself flows: the `DualToneBackdrop` layer now carries
  both the glow (held at position `0 0`) and the wash painted at
  175% size, panned diagonally by a 34s ease-in-out alternate
  `washRun` loop — a slow, continuous running gradient in both
  themes, stilled by `prefers-reduced-motion`. Roots now paint
  only the solid end-stop fallback (no double gradient paint).
  Professional finish: one bronze `:focus-visible` ring app-wide
  and a branded bronze selection tint replacing the flat grey.
  CSS + docs only — no component, text or behaviour changes.
  Both builds clean; the new stops and `washRun` verified present
  in both built bundles and the Piece 38 stops verified gone.
- **Admin Command Center on the same design system (31 Oct 2026,
  Piece 39).** JISHAN: "do make admin same" — the admin app, which
  still wore the old Harvey look (flat ivory, always-dark ink
  sidebar, no dark mode), now runs the user app's system 1:1. The
  token layer is ported into `frontend/admin/src/index.css` (the
  Piece 38 lightened light wash/glow; dark values unchanged),
  `darkMode: 'class'` is on, and the identical pre-paint script
  shares the `jurisvault.theme` key, so one theme choice governs
  both apps on the origin. The sidebar is transparent over the
  wash with the medallion lockup, "Command Center" second line,
  bronze rule and bronze active-nav bar; the sign-in gate mirrors
  the user Auth nameplate; ThemeToggle sits top-right on the gate
  and in the shell footer. The dark sweep and ledger tells were
  applied across all admin pages (313 `dark:` variants in admin
  src; no resting shadows, no uppercase labels, chrome buttons at
  `rounded-lex`). Presentation only — no routes, text, logic or
  API behaviour changed. Admin build clean; every distinct `dark:`
  utility used in src verified compiled in the served CSS. Known
  leftovers (same class as the user app's): tinted data pills and
  the ErrorBanner keep their light tints in dark mode.
- **Lighter light-theme background (31 Oct 2026, Piece 38).**
  JISHAN: "make it more light background" — dark mode approved
  as-is and left untouched. The light page wash keeps its 155°
  dual-tone direction and stop positions but lightens toward
  white: `#fcf9f1 → #f9f7f0 → #f4f6ec → #ecf1e0` (was the
  reference's `#f7eedd → #f3efe0 → #e9ecda → #dde5cd`), and the
  light glow softens to peach `.36` / sage `.32`. The `body`
  fallback end-stop follows (`#ecf1e0`). The dark wash, glow,
  accents and bronze are byte-identical — the dark theme remains
  1:1 with the taste-skill reference. `frontend/src/index.css`
  only, plus docs.
- **Legal identity: bronze, scales medallion, serif lockup
  (31 Oct 2026, Piece 37).** JISHAN's verdict on the aligned theme:
  it "does not seem like a legal business — make more prominent";
  dark mode approved as it stands. An identity fix, not a theme
  change — the Piece 36 wash, glow, dual-tone data accents and all
  dark-mode work are untouched. (1) **A real brand mark**:
  `BrandMark`, the scales of justice centred in a 1.5px bronze
  medallion ring, replacing the black-square serif "L" monogram — a
  retired LexAgent-era remnant — in the sidebar and both Auth
  lockups. (2) **Bronze as a theme variable**: `--bronze` is
  `#593d3a` on light (the original palette's dark bronze) and
  `#c8b184` on dark, reserved for the mark, the 44px brand rules,
  and the active-nav indicator (a 2px inset bronze bar on the
  active sidebar pill). (3) **Serif presence restored where it
  counts**: the sidebar lockup is medallion + serif name at 21px +
  tagline with the bronze rule beneath; the Auth wordmark is an ink
  serif nameplate (no longer gradient text) with bronze feature
  icons; the Dashboard greeting returns to the display serif at
  30px with the bronze rule above it. (4) **Favicon**: bronze
  square with an ivory serif "J" (was a black square with "L").
  Frontend-only, presentation-only.
- **Theme aligned 1:1 to the taste-skill page (31 Oct 2026,
  Piece 36).** Piece 35's brand layer used approximated values and
  confined the wash to two screens; JISHAN compared the two side by
  side and called it — the colours were not the reference's. The
  theme tokens are now taken **1:1 from the taste-skill page's own
  CSS variables** (verified against its source). (1) **The whole app
  background is the dual-tone page wash**, both themes — light
  `linear-gradient(155deg,#f7eedd,#f3efe0,#e9ecda,#dde5cd)`, dark
  `linear-gradient(155deg,#221a12,#191a13,#12150d,#0d120a)` —
  painted viewport-fixed on the AppShell and Auth roots and on
  `body`, with the sidebar transparent over it. (2) **The moving
  background is the reference's glow recipe** (`--grad-glow`: peach
  and sage radial fields), one layer fixed behind the whole app on
  the same 26s drift (Dashboard's local copy removed);
  `prefers-reduced-motion` stills it. (3) **Accents are the
  reference's variables** — terracotta `#b4552d` → sage `#5c7350`
  in light, flipping to `#e08a5f` → `#9db488` in dark — driving the
  usage bars, the Dashboard ring (SVG stops read the variables) and
  the Auth wordmark through the shared `linear-gradient(120deg,…)`
  recipe. (4) **Dark surfaces match the reference exactly**: cards
  `#1d1f19`, raised/chip surfaces `#26281f`. Piece 35's `#c4664a` /
  `#8fa382` and its invented backdrop fields are gone (zero
  occurrences). Frontend-only; no behaviour, text, or API change.
- **Dual-tone brand layer, moving backdrop, and dark mode (31 Oct 2026,
  Piece 35).** At JISHAN's direction, the brand treatment he chose for
  the taste-skill page now sits on top of Piece 34's achromatic-ledger
  system in the user app. (1) **Dual tone** — terracotta `#c4664a` →
  sage `#8fa382`, kept soft: it fills the token-usage bars (sidebar
  plan block, Plans page) and the Dashboard usage ring as a gradient,
  and sets the product name on the Auth page as the app's one gradient
  wordmark; the ≥90%/quota-exhausted state still turns usage fills red
  — the data signal beats the brand. (2) **Moving background** — two
  large blurred radial fields in the dual tone drift slowly (26s loop,
  stilled by `prefers-reduced-motion`) behind the Auth card and inside
  the Dashboard greeting hero; nowhere else. (3) **Dark mode** — a real
  class-based theme: a pre-paint script in `index.html` applies the
  stored choice (`jurisvault.theme`) or the system preference before
  first paint, and a sun/moon toggle in the sidebar footer and on the
  Auth page flips and persists it. Dark surfaces are a warm ink
  (`#14120f` ground, `#1e1c19` cards, white/10 hairlines) under one
  fixed class mapping applied across every screen, with the prose and
  citation-chip CSS carrying matching `.dark` overrides. This
  deliberately overrides the taste skill's no-gradients house rule as
  a recorded brand exception (see `frontend/DESIGN.md`); every other
  Piece 34 rule — flat, shadowless, sentence-case, tabular — holds in
  both themes. Frontend-only; no behaviour, text, or API change.
  Verified by a clean production build and bundle checks (dual-tone
  values, the drift keyframes, and the theme key all present in the
  shipped assets).
- **Delete on history, with consent (31 Oct 2026, Piece 33).** Every
  history surface now has a per-entry delete: the Dashboard's "Pick up
  where you left off", a brief's History timeline (own entries only),
  and the sidebar's Recent research list (per item + clear-all). New
  endpoint `DELETE /api/v1/dashboard/activity/{id}` removes exactly
  one of the caller's own entries from the activity store — another
  user's entry, a system purge record, and an unknown id all return
  the same 404; billing and token-usage records live in other stores
  and are never touched. Brief timeline items now carry their backing
  activity id so the timeline can offer the same delete. Per JISHAN's
  direction, NO permanent delete in the app fires on a bare click any
  more: all of them — history entries, Vault documents, Private Vault
  documents, sidebar history — open one shared consent dialog
  ("Delete … permanently? … This cannot be undone") and delete only
  on its explicit confirm click; the Vault and Private Vault's native
  `confirm()` prompts were replaced by it. Verified live on the test
  instance through the API (delete → 200 and the entry gone, repeat →
  404, fabricated id → 404, unauthenticated → 401) and the endpoint
  confirmed live on prod. Workspace suite 271 green — the run also
  exposed and fixed a latent flake: the activity tests shared one
  pid-named temp file across parallel test threads; the helper now
  allocates a unique file per test.

### Changed
- **Minimalist redesign — achromatic ledger (31 Oct 2026, Piece 34).**
  The user app was restyled with the design-taste-frontend skill
  (tasteskill v2, app-screen run; direction *achromatic-ledger*, seed
  1210974860) over the existing Harvey-derived palette and type, which
  are unchanged. The chrome now holds no colour at all: the primary
  action is a near-black ink fill, secondaries are grey, and the one
  hue — ledger blue `#1d5fbf` — appears only on the token-usage bars
  (sidebar plan block, Dashboard usage ring, Plans usage bar), turning
  red at ≥90% used as the quota signal. Everything that used to be a
  tinted pill or badge (citation status, Superseded, citator
  treatments, brief status, payment status, plan markers) is now a
  small coloured dot beside a sentence-case word. Surfaces are flat —
  no shadows on anything at rest, hairlines and tone steps only;
  corner radii are the tight pair 6px/8px; labels are sentence case;
  KPI figures are tabular sans in one hairline-divided strip instead
  of tiled cards; the sidebar keeps its labelled 256px form (the
  dealt icon-rail/no-sidebar shells don't fit a 12-destination
  product) with the wordmark as the serif name alone and the active
  item a plain grey fill. The ground stays legal-paper ivory and the
  product's signature — verdict-first answers with citation chips —
  stays, quieter. Presentation only: no behaviour, API, routing,
  copy or data changed; the consent dialogs, Insight buttons,
  downloads, Clause pet, pagination and streaming UI all work as
  before. Frontend-only; bundle rebuilt.
- **Full-width pages everywhere (31 Oct 2026, Piece 32).** Every page
  sat in a centred, max-width column (3xl–5xl), leaving large empty
  margins on both sides on a wide screen — the Dashboard screenshot
  made it obvious. All fourteen user-app page frames (Dashboard,
  Briefs, Brief workspace, Ask, Interact, Draft, Research, Agents,
  Vault, Search documents, Private Vault, Knowledge, Plans & Billing,
  custom tabs) and all nine Command Center page frames now span the
  full width of the content area (`w-full`, same 24px side padding —
  no centred column, no auto margins). The Dashboard hero's
  "Ask Clause" input stretches with its card too. Component-level
  widths are unchanged (modals, form fields, table cells, the Ask
  Sources panel at 350px, the sidebar at 256px). Frontend-only;
  both bundles rebuilt and verified served on test, prod, and the
  public site, with no old centred frame left in either bundle.

### Added
- **Insight button on document sources (31 Oct 2026, Piece 31).**
  Every vault-document source now carries an **Insight** button that
  summarises the source document itself: the Ask Sources panel cards,
  the source viewer (SourceModal) footer, and the shared citation
  cards used by Research, Agents, and Draft. Clicking it resolves the
  citation's chunk to its document (the Piece 29 source-document
  path) and runs the Interact analyst over the document's full text.
  The Insight modal opens on **Summary** (Parties & Subject, Key
  Terms / Obligations, Important Dates, Outcomes or Demands,
  Anything Unusual) and offers **Key clauses**, **Risks**, and
  **Chronology** as tabs over the same document, with Copy and the
  Piece 28/30 Download (PDF / RTF, with or without citations) for
  the open view. Results are cached per document + view for the
  page session, so reopening an Insight never re-runs or re-bills
  the model. Scope is deliberate: vault documents only — web sources
  have no vault document to analyse, and Confidential Vault text is
  never fetched into this view, so web and Private sources show no
  Insight button. Frontend-only over the existing Interact endpoint;
  the shared dist serves prod and test immediately. Verified live
  on :3001 through the button's exact call path: Ask → citation
  chunk → resolved to the Kankar Mines Lease document → Summary
  returned its parties, the Rs 310/tonne quarterly royalty, and the
  20-year term from 2018; the Risks tab returned a severity-ranked
  review; the served bundle is the new build on test, prod, and
  the public site.
- **Download with or without citations (31 Oct 2026, Piece 30).**
  The response Download menu (Piece 28) now asks the citation
  question as well as the format question: four choices grouped as
  **With citations** (PDF / RTF) and **Without citations**
  (PDF / RTF). With citations is the Piece 28 document unchanged —
  inline `[doc:N]` / `[web:N]` / `[private:N]` markers plus the
  Sources list. Without citations is a clean copy for sharing:
  `stripCitations` removes every inline marker (single, combined
  `[doc:0, web:1]`, and the doubled `[[doc:0]]` form the Research
  export builds), tidies the gaps (no space before punctuation, no
  doubled spaces), omits the Sources section entirely, and the
  file is named with a `-no-citations` suffix so the two versions
  never get confused. A response with no citations shows a note
  that both versions are identical. Frontend-only; the shared dist
  means prod and test serve it immediately. Verified: frontend
  build clean; the export module compiled standalone — 6/6 strip
  cases pass, the with-citations PDF (pdftotext) carries markers +
  Sources, the without-citations PDF/RTF carry neither (0 markers,
  0 Sources), punctuation clean; the served bundle on prod, test,
  and the public site is the new build.
- **Open the original source document (31 Oct 2026, Piece 29).**
  Clicking a source could only ever show extracted text: the
  uploaded file itself was never retained. Now `run_upload` (the
  single funnel for direct and chunked uploads) keeps the raw
  bytes under `<data_dir>/originals/` with the original filename,
  and `GET /vault/documents/{id}/original` serves it inline
  (auth + document-visibility checked; single-doc delete and the
  admin purge remove it too). The source viewer, the Ask
  Sources panel, and Vault rows gained "Open original document";
  documents uploaded before this fix have no retained original —
  the open returns a clear "original file not retained" and the
  UI falls back to the full-text view instead of dead-ending.
  Pasted text is kept as a `.txt` original. S3-batch ingest does
  not retain originals yet (same clear 404). The Confidential
  Vault is unchanged by design: no plaintext originals are ever
  stored for sealed documents. Verified live on :3001: fresh
  upload's original returned byte-for-byte identical; a
  pre-existing document 404s with the named message; deleting a
  document removes its original.
- **Download any response as PDF or RTF (31 Oct 2026, Piece 28).**
  Every completed Ask turn, Interact turn, and Research report
  has a Download button with a format chooser. Both files are
  generated in the browser (dependency-free): product header,
  the user's exact question, the response with its headings,
  lists, and bold structure kept, a Sources list, and a dated
  footer. The PDF is a hand-written valid PDF 1.4 (verified with
  pdfinfo/pdftotext); the RTF opens in Word/LibreOffice with
  styled headings and bold runs.
- **Universal upload intake — multi-file and folder pickers on
  every surface (30 Oct 2026)**: the user's directive was
  explicit — multi-file AND folder selection everywhere (through
  a Brief, direct, Vault, Private Vault), not only where earlier
  pieces happened to land them. Two gaps remained after
  Piece 18: the Vault page had a multi-file picker but folder
  intake only via drag-and-drop traversal (no folder picker),
  and the Confidential Vault's seal flow was still single-file.
  Now: the Vault page gains an "Upload a folder" picker
  (`webkitdirectory`) beside the dropzone, wired through the
  shared intake (the same caps of 20 files / 10 folders per
  batch, batch labelling, skipped-with-reason overflow) into its
  per-file staged queue — drop behavior unchanged. The
  Confidential Vault's seal section gains "Choose files…"
  (`multiple`) and "Choose folder…" (`webkitdirectory`) pickers
  (accept filter unchanged) feeding ONE sequential seal queue:
  per item, Uploading (the file is read into memory) → Sealing
  (the per-document seal POST; the shared progress list gains an
  honest 'sealing' stage for it) → Ready only on the server's
  confirmation ("N chunks sealed"), or Failed with the server's
  actual error plus Retry/Dismiss. Pasted text joins the same
  queue as a one-item job. Title rule: batch files are titled by
  their own names; a lone file picked while the Title field is
  filled uses that title (the field's long-standing role).
  Locked gating is exact: the queue can only start from the seal
  section, which renders only while the vault is unlocked, and
  if the vault is locked mid-queue each remaining item fails
  inline with the server's locked error — never a silent stop.
  A final sweep re-verified that the admin frontend has no file
  inputs at all, so no single-pick upload surface remains.
  Frontend-only — no backend change; the shared frontend dist
  means prod serves the new pickers immediately. Verified:
  workspace tests 238 passed / 0 failed, frontend build clean,
  the served bundle carries `webkitdirectory` for all four
  folder pickers (Interact, Brief, Vault, Confidential Vault)
  and `multiple` on all four file pickers, and on the test
  instance two files sealed back-to-back through the exact
  per-file seal call both landed in the Confidential Vault's
  document list (an ordinary vault ingest also returns 200).
- **Multiple-file selection on the Brief and Vault pages
  (30 Oct 2026)**: the Brief page's and the Vault page's file
  pickers only ever took a single file (`files?.[0]`, no
  `multiple`) — Interact's pickers were the only multi-file intake
  (user report, 30 Oct). Now: the Brief page's "Upload files"
  input takes many files at once and gains an "Upload folder"
  picker (`webkitdirectory`) beside it, every selected file
  enqueueing into the panel's staged queue with its own name as
  its title; the Vault page's picker takes many files, its drop
  takes every dropped file (traversing dropped folders instead of
  only the first file), and its single-upload state is replaced by
  the same per-file staged queue. The batch intake helpers (caps
  of 20 files / 10 folders per batch, overflow kept as
  skipped-with-reason rows, batch labelling, drop flattening) now
  live in the shared upload module, so all three surfaces apply
  one implementation — no divergent copies. A lone Vault file with
  the Title field filled keeps using that title; otherwise files
  are titled by their own names. Frontend-only — no backend
  change; the shared frontend dist means prod serves the fix
  immediately. Verified: workspace tests 238 passed / 0 failed,
  frontend build clean, the built bundle carries `multiple` on
  all three pickers and `webkitdirectory` on both folder pickers,
  and two files ingested back-to-back into a probe brief on the
  test instance both filed with confirmed reports.
- **Staged upload/indexing progress on every ingest surface
  (29 Oct 2026)**: the Brief page's Add-documents panel no longer
  sits on a bare "Indexing…" button label for the whole ingest
  (user report, 29 Oct). Piece 10's staged progress — Uploading
  with byte progress → Indexing → Ready/Failed, per-item bars — now
  lives in one shared component (`UploadProgressList`, extracted
  from Interact, which renders through it too) and drives: the
  Brief page's file-upload and pasted-text flows (queued items,
  an elapsed timer while pending, Ready only on the server's
  ingest confirmation, failures inline with the server's error
  plus Retry/Dismiss), the Vault page's pasted-text flow (same
  staged row), the Vault dropzone (already staged; gained the
  elapsed readout and a persistent inline failure row with
  Retry/Dismiss), the Vault S3/R2 ingest button (elapsed readout;
  a bulk server-side pull has no client stages to show), and the
  Confidential Vault's Seal flow (staged row, Ready = sealed and
  confirmed). Frontend-only over the existing ingest endpoints —
  no backend change. The frontend dist is shared between prod and
  test, so prod shows the new panel immediately; it needs no
  backend deploy. Verified: workspace tests 238 passed / 0 failed,
  frontend build clean, the built bundle carries the shared
  progress UI, and a live ingest into a test brief on the test
  instance returned the confirmed report the UI keys "Ready" on
  (a headless visual check was not feasible in the sandbox — the
  only Chrome present is the harness-managed browser, which
  refuses direct launches — so the Brief panel relies on parity
  with the same shared component Interact already uses live).
- **Interact: Ask-style UI + Vault / Private / Both source selector
  (29 Oct 2026)**: Interact's chat surface adopts the Ask experience —
  a message thread (question headings, live status line with elapsed
  time, inline errors with Retry), an Ask-style composer (Enter to
  send, Refine control kept from Piece 13, terms folding as the
  focus line), and citation cards. A prominent **source selector**
  governs every run, enforced server-side by a `source` field on the
  Interact endpoint: **Vault** (default — the active brief's
  documents, unchanged behaviour), **Private** (ONLY the user's
  Confidential Vault, via Ask's existing private retrieval path —
  owner-only chunks decrypted in memory per request, `[private:N]`
  citations; the brief's documents are never loaded), and **Both**
  (brief documents + private retrieval in one answer, citations
  labelled `[doc:N]` / `[private:N]`). Interact never uses web or
  system data in any mode. Document actions (summary, chronology,
  clauses, risks) operate on vault documents: in Private mode they
  are refused with a plain message (UI disables them with the same
  note); in Both mode they apply to the vault side only. A locked
  vault in Private/Both is the private path's explicit 400, surfaced
  in the UI as an unlock state linking to the Private Vault page —
  never a silent fallback to Vault. **Privacy invariants**: runs
  that read the Confidential Vault generate through the dedicated
  private LLM when configured, else an undecorated client handle —
  never the shared `CachedLlm` — so private prompts/completions
  never enter the shared completion cache; their activity records
  are redacted exactly like Ask's private path (no output, no
  restorable payload); private text never enters the regular
  corpus. Streaming parity is partial by plumbing: Interact's
  endpoint is blocking, so the thread shows Ask's status
  presentation without token streaming. Upload flows and the
  document picker are unchanged (Vault/Both modes).
- **Stack health watch (29 Oct 2026)**: `health-check.sh` checks
  SereneDB, the four sidecars, prod, test, and the Cloudflare tunnel
  agent; a cron runs it every 10 minutes and, if anything is down,
  restores it via the idempotent `restore-stack.sh` and reports —
  silent while everything is healthy. First night: caught and
  restored a full stack outage after a sandbox replacement.
- **Refine prompt in every chat surface (29 Oct 2026)**: Ask,
  Interact's document chat, Research, Draft, and the Agents inputs
  (workflow + autonomous) gain one shared **Refine** control — the
  hybrid the user asked for ("refine them what our system understand
  better, or make it vectorize, or hybrid mix"). One click on
  `POST /api/v1/knowledge/refine` returns a **visible rewrite** plus
  **retrieval terms**: the rewrite replaces the input text in place
  (still editable, never auto-sent) with **"Refined — Undo"**
  restoring the byte-identical original, and a subtle "Searching
  also for: …" line shows the terms the send will carry. The
  refinement contract is enforced in the prompt: intent and every
  fact preserved exactly (names, dates, amounts, sections verbatim),
  no new facts or legal conclusions, the user's language kept
  (Hindi/Hinglish stays, lightly cleaned). On send, the terms ride
  as `refine_terms` and fold into the **existing** HyDE/multi-query
  expansion pool as one pooled query — Ask (blocking + streaming),
  Research (every hypothesis's retrieval), Draft's grounding query,
  and the agent engines' steps/researcher legs. Interact has no
  retrieval leg (the selected documents are the evidence), so there
  the terms fold in server-side as an explicit focus line in the
  chat instruction. Refine failure (provider down, failure page,
  unparseable reply) is an honest error and leaves the original
  untouched and sendable — the endpoint keys off Piece 14's
  failure-page contract. Empty prompts and prompts over 4,000
  characters are clean 400s. Identical inputs are served by the
  shared LLM response cache (no second cache); the call is metered
  through the standard usage scope and deliberately not written to
  activity history (the send that follows is). **Verified live on
  :3001**: a messy Hinglish royalty question refined faithfully
  (language and intent kept; terms incl. a Hindi equivalent), the
  send answered from the document (Rs 310/tonne) with the pooled
  terms query visible in the answer's expansions — confirmed on
  fresh scoped and unscoped asks (a send whose question matches an
  already-cached answer is served that answer, as with every
  expansion); Interact refine + send verified the same way; bridge
  stopped → refine returns an honest 502 with no fabricated rewrite.
  Workspace tests 219 → 226 for this piece.
- **Ask: "Brief vault" mode (29 Oct 2026)**: Ask gains a toggle beside
  Web / Private. Off (default) is exactly today's behavior — Ask draws
  on the whole corpus, preferring the active brief and widening to the
  full vault with a disclosed scope note when the brief has no hits.
  On, the corpus leg is **hard-scoped to the active brief's filed
  documents, server-enforced, with no fallback**: a question the brief
  cannot answer gets a grounded refusal whose scope note states the
  restriction ("Brief vault: no documents in <Brief> matched —
  nothing outside this brief was searched"), and every answer in the
  mode carries the note naming the brief. Web stays an independent
  toggle (web citations remain allowed alongside brief-only corpus
  citations); Private is unchanged. The mode is part of the semantic
  answer-cache key, so hard- and soft-scoped answers to the same
  question over the same brief never cross-serve (regression-tested
  both orders); streaming carries the note via the existing Status
  scope mechanism, including on verified/cache replays. The Ask
  banner reconciles the standing mode with the one-off "Search full
  vault instead" escape: while Brief vault is on, the escape reads
  "Turn off Brief vault & search full vault" and visibly switches the
  toggle off (with a toast) as it widens — it never silently defeats
  the mode. New `brief_vault` flag on `POST /knowledge/query` and
  `/knowledge/query/stream`; with no matter named, the mode binds to
  the default brief (a brief is always active after the brief-only
  vault change). **Verified live on :3001** (see the verification
  record in this changelog's arc notes): cross-brief question ON →
  refusal with the explicit note; OFF → answered via the disclosed
  fallback; in-brief question ON → answered, brief citations only.
  Workspace tests 214 → 219 for this piece.
- **Upload + indexing progress UI (29 Oct 2026)**: uploads now show
  real stage progress instead of a spinner. Per file: **Uploading**
  with a determinate byte-progress bar (the transport's upload
  progress events; indeterminate pulse when the transport cannot
  measure), then **Indexing** once the bytes are sent, and **Ready**
  only when the server's ingest response confirms the document is
  indexed — a file is never shown ready on send alone. The batch
  header adds an aggregate bar (files done / total with a ready
  count). The Vault page's dropzone carries the same
  Uploading → Indexing stages and bar via the shared upload client
  (`vaultApi.uploadFile` gained an optional progress callback; no
  new dependencies, existing ivory/ink styling).
- **Interact: brief-wide working set by default (29 Oct 2026)**: with
  a brief active, Interact's working set is now **all documents
  filed in that brief** — an explicit "All documents in this brief
  (N)" state in the picker, on both the brief page's Interact tab
  and the standalone view in brief scope. The set re-derives when
  the brief or its documents change (including uploads filed into
  the brief); any manual checkbox change narrows it into a manual
  selection, and the row re-enters brief-wide mode. If a brief
  holds more than the 20-document cap, Interact covers the first 20
  and the picker says so plainly ("N documents are not covered") —
  no silent truncation. Cross-document questions run across the
  brief set; single-document and manual-selection behaviour is
  unchanged. This also firms up the brief as the vault boundary in
  Interact: brief scope shows only the brief's own filed documents
  (the standalone full-vault listing remains available only through
  the explicit This brief / Full vault toggle — removed again by the
  brief-only vault change later in this cycle, see Changed).
- **Interact + upload caps raised (29 Oct 2026)**: the Interact
  multi-document cap rises 5 → **20 documents at a time**
  (server-enforced `MAX_INTERACT_DOCS`, same clean 400 over the cap;
  UI copy derives from the same number). The analysis budget now
  scales with the selection instead of splitting a fixed pot: a
  document keeps its full legacy 24,000-char share until the total
  would pass a **120,000-char ceiling**, which then splits evenly
  (20 documents → 6,000 chars each); per-document truncation flags
  stay exact, and single-document runs are byte-identical to before.
  Upload batches gain intake caps — **20 files and 10 folders per
  batch** — applied in arrival order across file picks, folder picks
  and drag-and-drop: items beyond a cap stay in the batch list as
  "Skipped — batch limit of N files/folders reached", never silently
  dropped. Auto-select after upload rises to the 20 cap with it.
  Server cap/budget tests updated to the new numbers (workspace
  tests unchanged at 202). Live verification on :3001 recorded with
  the arc's final entry below.
- **Verification — caps / brief-wide / progress arc (29 Oct 2026)**:
  verified live on :3001 (release build of this arc; workspace
  tests **202 green**, count unchanged). Interact with 21 documents
  → clean 400 "interact supports at most 20 documents at once";
  a 20-document chat over the General brief's own first 20 filed
  documents → 200 in 58s, 20 per-document entries with exact
  truncation flags, output attributed per document. The General
  brief files 30 documents, so the brief-wide picker state covers
  20 and states 10 not covered. The served bundle contains the
  brief-wide row, the batch-cap skip reasons ("batch limit of 20
  files / 10 folders reached") and the Uploading/Indexing progress
  labels. Upload through the shared ingest route re-verified
  (txt → 200 with doc_id; probe document deleted afterwards).
  Batch caps and progress bars are client-side UI, verified from
  the served bundle and code path; the ingest route itself is
  unchanged. Note: a sandbox VM replacement during verification
  killed the whole stack; the standard restore brought both
  instances back, so :3000 also runs this build (infrastructure
  recovery, not a separate deploy decision).
- **Interact: upload files and folders in place (29 Oct 2026)**: the
  Interact page gains Upload files / Upload folder controls plus
  drag-and-drop of files and folders (dropped folders are traversed
  recursively). Everything goes through the existing vault ingest
  route — same accepted types (.pdf incl. scanned/password, .txt,
  .md, .doc, .docx) and limits, no second pipeline — so uploads are
  normal vault documents (owned by the uploader, Brief-fileable;
  in brief scope they file into the active brief). The queue runs
  sequentially with per-file states (queued / indexing / ready /
  failed with the server's reason — one bad file never fails the
  batch) under a batch label ("Folder: Smith-case (12 files)").
  Each successful upload is auto-selected into the Interact
  selection up to the 5-document cap; beyond the cap the file is
  labelled "uploaded, not auto-selected" rather than dropped.
  Live-verified on :3001 in the UI's per-file pattern (PDF fixture
  + txt ingested and immediately interacted over as a set; an
  unsupported .xyz rejected with a clean per-file 400; a
  folder-shaped pair ingested). Pipeline test added for mixed-batch
  failure isolation. Workspace tests 201 → 202.
- **Admin: permanent delete of a user's uploaded documents + history
  (29 Oct 2026)** — Command Center → Users → "Delete data": shows the
  pre-delete counts, requires typing the user's email to confirm,
  and returns a deletion receipt. Scope is deliberately narrow and
  is the feature's contract. DELETED: (1) documents the user
  uploaded — uploads now stamp `uploaded_by` (first uploader wins on
  content-deduped re-uploads; legacy unowned documents are never
  attributed) — removed through the whole retrieval stack (record,
  chunks, vectors in SereneDB + in-memory, graph nodes/edges,
  citator treatments) and unfiled from every Brief holding them
  (this also fixed the single-document delete route, which unfiled
  only the first brief); (2) the user's history (activity entries).
  PRESERVED, always: the account (login keeps working), feedback,
  Private Vault (byte-identical), payment + usage/metering records,
  system data — including the `admin_purge` activity record the
  purge itself writes — briefs as records, and all other users'
  data. Idempotent (second run removes nothing). Live-verified on
  :3001 with a second user (2 docs, one filed in their brief, an
  Ask, a feedback vote, a Private Vault doc): receipt 2 documents /
  10 chunks / 2 filings / 4 history entries; post-purge the docs are
  unretrievable and uncitable, history is empty, login works, and
  feedback / private_vault / users files are byte-identical.
  Workspace tests 198 → 201.
- **Interact: multi-document selection + brief scoping (29 Oct 2026)**:
  the Interact picker is now a multi-select (checkboxes, selected
  count shown, cap of 5 stated in the UI and enforced by the API —
  the 24k-char analysis budget is split across the selection, so a
  single document keeps the full historical budget and prompt
  format). The API accepts `document_ids` (legacy `document_id`
  still works); the analysis prompt presents each document as a
  labelled section with an attribution instruction, so
  cross-document questions answer per document, and the response
  carries a per-document `documents[]` (title, truncation, citator
  treatment resolved per document, never merged). Empty selection →
  400 "no documents selected"; over-cap → 400. Also fixed: the
  standalone Interact view ignored the active brief (AppShell never
  passed it) and always listed the whole vault — it now receives the
  "Working in" brief like Ask/Draft, defaults the picker to the
  brief's filed documents, and offers a This brief / Full vault
  toggle (switching keeps only selected documents present in the new
  list; the toggle itself was removed by the brief-only vault change
  later in this cycle — see Changed). Live-verified on :3001: 2-document chat across the citator
  briefs (200, both documents covered), legacy single-doc summary
  (200), brief-scoped list returns only the brief's document vs 31
  in the full vault. Workspace tests 190 → 198.
- **Citator V2 — appellate chains, ladders, governing authority**
  (27 Oct 2026, standalone crate + integration, kill switch defaults to
  V1). New crate `~/workspace/citator-v2/` (own git repo, zero deps,
  deterministic only): Reversed kind with appellate-reversal detection
  (appeal allowed / impugned judgment set aside / reversed / quashed,
  linked by appeal number, CNR, party match incl. appeal swap, or
  impugned date); ladder registry as data tables (civil, criminal,
  tax ITAT + AAR→AAAR tracks, company, competition, securities,
  consumer, service, environment); jurisdiction model (chains never
  cross known-different states; SC binds all; HC binds its own state
  only); conclusion policy — never drop, latest-in-chain governs the
  case, highest binding forum governs across cases, persuasive
  authorities never govern, AAR/AAAR applicant-only, SLP dismissal
  without reasons is not affirmance. Wired into the RAG as a path
  dependency behind `LEGAL_RAG_CITATOR_V2=1` (default OFF — V1 behavior
  untouched when off); when on, V2 feeds Ask citation statuses
  (incl. Reversed/Persuasive), rank-down ordering, the verdict's
  governing-authority line + system hint, and treatment notes, in
  blocking and streaming paths. Standalone suite 44 green; workspace
  152 green (was 146). Verified on test :3001 only (see below);
  production untouched. NO version bump, NO push.
  - **Live verification on :3001 (27 Oct, V2 on):** fixture chain
    District → Allahabad HC → SC, Ask "current status of Kumar v.
    State": district Reversed (evidence: the HC reversal sentence),
    HC GoodLaw (evidence: "We affirm Kumar v. State."), governing
    line naming the SC with the full 3-step chain ("latest in
    chain"), treatment note present, dead district ranked last,
    nothing dropped; fixtures deleted afterwards. Round 1 showed HC
    Unknown — V1's name-based self-guard drops same-caption
    affirmances at ingest — fixed by snippet treatment detection +
    nearest-below resolution (adapter only, V1 untouched); round 2
    confirms the fix. `citator.json` held no V1 Kumar edge, so the
    HC status came purely from the snippet path.
  - **Adapter limits fixed (27 Oct, FIX 1–4, workspace 173 green,
    standalone still 44):** (1) Stored forum/state/date/applicant at
    ingest — deterministic inference from title + judgment header,
    explicit upload fields win on merge, admin meta endpoint, and a
    V2 backfill endpoint filling empty legacy fields (idempotent, no
    re-embedding, no LLM); the adapter prefers stored metadata, title
    inference is last-resort only. (2) Full-text V2 detection at
    ingest into a separate `V2EdgeStore` (never V1's store — zero V1
    regression risk), persisted as `citator_v2.json`, with a self-only
    guard so same-caption affirmances land on the step below and can
    never self-affirm; snippet detection is now fallback only.
    (3) Per-request `state` + `applicant` on the Ask API, threaded
    into governing selection (unknown state codes → None, never a
    crash); the semantic answer cache key includes the context.
    (4) Live multi-step verification on :3001 (V2 on): civil chain
    District → Allahabad HC → SC fully green — district Reversed,
    HC GoodLaw (the round-1 same-caption Unknown gap is closed for
    good), SC governs as latest in chain, reversed step ranked last,
    nothing dropped. Tax chain AAR → AAAR → HC → SC green on
    verdict narrative, SC governing, and no-drop, but its
    intermediate steps stayed Unknown — engine recall gaps, not
    adapter bugs (see Deferred). Backfill reproduced across a VM
    restart: first run {meta_updated 8, v2_edges_added 8, v2_total
    12}, second run {0, 0, 12}; the 8 added edges all came from
    legacy corpus docs, none from the new fixtures (ingest already
    covered those). NO version bump, NO push.
  - **Phase 2 — citator on Research, Draft, Interact, autonomous
    (27 Oct, workspace 177 green, standalone still 44):**
    Research citations now carry V2 treatments (stored edges +
    stored metadata) with live-first rank-down and a new
    `ResearchReport.governing_line` field (absent when nothing
    governs); `ResearchRequest` accepts optional `state` +
    `applicant`. Draft grounds through a real citator context
    (scoped + unscoped). Autonomous runs thread the context into
    every researcher leg/retry/re-query and append the governing
    line from the researchers' treated evidence to the final report
    (both construction paths; never when inconclusive); the legacy
    planner-executor path stays on default context. Interact takes
    no state/applicant fields (it never calls `query()` — they
    would be dead) and instead reports the document's own V2
    treatment in `InteractResponse`. Shared normalization in
    `routes::citator_context`; kill switch still defaults OFF, V1
    behavior untouched when off. Two adapter bugs found and fixed
    with regression tests: stored JudgmentId edges carry real ids
    that could never match positional citations (Phase 1's live
    Chain A had succeeded via the snippet fallback, masking it) —
    `resolve_v2` now takes a real→positional map and remaps targets
    + evidence; and duplicate judgments of one document tied in
    `resolve_below` as false ambiguity (both copies Unknown) —
    `resolve_v2` now dedupes by identity to a canonical judgment
    and expands treatments/rank back to copies. Live on :3001 (V2
    on): Ask re-verified (SC governs, HC GoodLaw, district Reversed
    last, nothing dropped; V2-off Ask re-verified clean);
    research shows HC GoodLaw + governing line; draft (state UP)
    shows HC GoodLaw + district Reversed last; interact on the
    overruled district doc returns Reversed with the HC passage.
    NOT live-proven, stated plainly: research rank-down with dead
    law present (no research run retrieved the district doc —
    retrieval outcome); autonomous positive append (both attempts
    degraded to `partial` with zero citations as every researcher
    leg timed out at 120s under sustained bridge load — the
    no-invention half is proven live twice). NO version bump,
    NO push.
  - **Deferred with reasons:** HTTP `good_law_only` parameter (engine
    flag exists and is tested; threading it through the query entry
    points is a bigger API change than this integration warrants);
    web verification + public corpus (as V1); engine detection-recall
    follow-up — name extraction truncates multi-party company names
    and misses "In re:" forms, and reversal outcomes miss
    writ-petition constructions ("writ petition is allowed … ruling
    set aside"), which is why the live tax chain's HC/AAAR/AAR steps
    stayed Unknown (honestly Unknown — never asserted without a
    passage).
- **Citator — "is this case still good law?"** (V1, 26 Oct 2026).
  Every cited authority in an Ask answer now carries a treatment status
  with provenance — Overruled / Followed / Distinguished / Applied /
  Good law / Unknown — on the citation card, and an overruled or
  distinguished authority additionally gets a deterministic
  treatment-note line in the answer. A citation is NEVER dropped for
  its status. The governing rule is absolute: a status is never
  asserted without a cited passage; with no evidence the status is
  Unknown, never a guess and never an assumed good law.
  - **Detection** (`crates/rag/src/citator.rs`): deterministic pattern
    matching over judgment text at ingest — no LLM call, no extra
    embedding. Covers `A v. B` names near a treatment verb (12-word
    window), Indian `(supra)` short forms (`ADM Jabalpur (supra)`,
    `M.P. Sharma (supra)`), verb-following phrases (`which followed
    ADM Jabalpur`), and the operative sentence-initial formula
    (`ADM Jabalpur must be and is accordingly overruled`). Negation
    (`do not follow`, `declined to overrule`, noun-ish `the
    overruling`) and evaluative language without a verb (`are
    seriously flawed`) create no edge. A document cannot treat
    itself (self-edge guard; backfill prunes such edges) — found
    live on :3001, where a fixture judgment describing its own
    holding had first surfaced as an `applied` self-edge. Kill switch
    `LEGAL_RAG_CITATOR=0`.
  - **Backfill — BUILT, not deferred**: `POST
    /api/v1/admin/citator/backfill` re-scans stored parent chunks only
    (no re-embedding, no LLM calls), idempotent; the existing corpus
    is small (69 parent/legacy chunks on :3001), so backfill is a
    seconds-long text scan, verified live (see below).
  - **Resolution at Ask time**: only treatment edges whose source
    document is visible in the current scope count (brief docs when
    brief-scoped, full vault otherwise; a brief→vault fallback widens
    evidence exactly as it widens the answer). Name matching is
    normalized token-subset with alias expansion (`ADM` = Additional
    District Magistrate) and merged initials (`M P` = `M.P.`).
    Precedence: Overruled > Distinguished > Good law (affirmed) >
    Followed > Applied. Web and private citations are always Unknown.
    Cache hits re-resolve statuses against the current edge set.
  - **Surface**: status badges + evidence passage on Ask citation
    cards; treatment-note line in blocking and streaming answers
    (appended after the citation audit, so the quoted passage is
    never mistaken for a marker). Fixed workflows untouched.
  - **Verified**: 17 new unit/integration tests incl. synthetic
    fixtures for every verb and every guard, a brief-boundary test
    (out-of-scope edge does not leak; in-scope edge does show), and
    a real-pair eval on genuine Puttaswamy judgment text (see
    Architecture §5). Live-verified on :3001: synthetic uploads,
    backfill (2 corpus edges + 2 fixture edges, then 4→3 after the
    self-edge prune), brief-boundary Ask (cited-only brief:
    Unknown, no note; both-docs brief: Overruled + note; unscoped:
    Overruled + note), streaming Ask (Sources event + Done note),
    and golden (below). Full suite 129 → 146 green.
  - **Golden**: 15/20 before, **16/20 after** on :3001 — no
    regression (floor 14/20). The one flip (Kesavananda Bharati)
    is live re-generation wording variance, NOT a citator effect:
    the baseline run was cache-served in 79 ms, while the after-run
    regenerated live after the fixture uploads changed the corpus
    fingerprint; the passing answer contains no treatment note.
    Remaining fails are the same wording-only fails. Known honest limits: adjective `overruling`
    uses are excluded by the `the`-guard but other noun-ish uses can
    still misfire; multi-verb sentences attach by nearest verb within
    the window; dates are not yet used to order conflicting edges
    (precedence stands in). **Stretch deferred**: on-demand web
    verification for authorities with no corpus evidence — the web
    leg exists, but wiring it under the same provenance + scope rules
    needs its own verification pass and is follow-up, not V1.
- **True sub-agent orchestration, P1 + P2** (26 Oct 2026, LIVE-VERIFIED on
  :3001). `POST /api/v1/knowledge/agents/autonomous` now defaults to a
  lead → researchers → drafter → checker → reconciler pipeline
  (`crates/rag/src/subagents.rs`); `orchestrated: false` keeps the legacy
  planner-executor loop (live-verified: 72s, finished, correct verdict),
  and `stream: true` streams SSE status per sub-agent plus an extended
  Done event carrying every sub-agent's receipt (live-verified: Done
  carried all 6 receipts + audit 5 checked / 5 verified). Lead plans up
  to 3 branches; researchers run concurrently (tokio tasks) over the
  corpus + web legs with STRICT brief scoping (no full-vault fallback);
  drafter writes from findings + sources only; checker receives draft +
  cited sources ONLY (never the drafter's rationale) and runs the
  citation-integrity audit + a verdict-consistency check; on conflict
  the lead runs one narrowed re-query and FLAGS anything unresolved in
  the answer — it never invents a resolution. Defaults: max 3 parallel
  researchers, 25,000 tokens/sub-agent, 100,000 tokens/run (admin knob:
  `settings.orchestration_run_cap_tokens`, clamped 10k–1M), 120s per
  sub-agent (timeout aborts that specialist; run continues as
  `partial`). Metered through `usage.rs` child scopes — receipt token
  sums matched billing deltas exactly in every live run. Fixed
  workflows untouched. Agents page renders receipts + conflict flags
  (no P3 UI: no plan approval, per-run budget display, or run history).
  - **Measured, honestly**: 20-rule golden did NOT regress — **15/20**
    after (floor 14/20; all 5 fails wording-only, zero source misses).
    Unit tests 122 → **129** (7 new sub-agent tests).
  - **New multi-hop brief eval** (one Brief, 3 docs: IT Act s.79,
    2021 Rules r.3, Shreya Singhal; questions needing 2–3 sources):
    single-agent baseline 3/3 content hits (~5.3k tokens, 104–417s, 2/3
    ending `planner_error`). Orchestration: MH1 5,806 tokens / 530s
    (36h verdict hit, researcher-1 timed out twice, audit strip
    flagged + reconciler ran); MH2 refusal MISS (sole researcher timed
    out twice — drafter honestly refused rather than hallucinate);
    MH3 10,972 tokens / 571s (all 3 elements hit, checker flagged a
    Shreya claim + 16 audit strips, reconciler re-query timed out so
    the conflict stands flagged). SSE MH1: 36h hit, checker 5/5
    verified. Conflict probe (30-day vs 90-day Sharma clauses, one
    Brief): finished 106s, checker 8/8 verified, draft correctly hedged
    both periods + "which version governs not established" — conflict
    surfaced, nothing invented.
  - **Verdict: not a 3× failed trade, not a quality win either.**
    Orchestration costs ~1.1–2.1× single-agent tokens for the same
    content hits on this eval — because one Mix query already retrieves
    all three one-chunk docs, the single agent has nothing to beat
    here. What orchestration measurably adds is provenance (receipts),
    independent checking + flagging, and graceful degradation. Its
    liability on this stack is the anonymous Gemini bridge: one leg
    call takes ~80–90s, so three in parallel routinely blow the 120s
    deadline (web leg exonerated by probe: 79s with web vs 92s
    without) — the bounded sequential retry for timed-out researchers
    and lenient checker-JSON parsing were both added because live
    eval proved them necessary. Judge quality again on a fast
    provider before claiming a hit-rate gain; do not ship this as
    "better answers" on bridge evidence alone.
- **Password-protected PDF uploads (P1) + S3 encrypted-object skip (P2)**
  (26 Oct 2026). Both upload endpoints — corpus
  `POST /api/v1/vault/documents` and private-vault upload — accept an
  optional `file_password`. The file is decrypted in memory before
  extraction, so a scanned encrypted PDF flows through the unchanged
  render → Surya OCR path; the password is zeroized once decryption
  returns, never stored, never logged, and for private-vault uploads
  not even the fact one was supplied is logged. Wrong password →
  distinct HTTP 400 `wrong file password` (not the generic extraction
  failure); encrypted file without a password → HTTP 400 naming the
  protection; unprotected file + password → password ignored, normal
  path. Mechanism settled by measurement on real fixtures (plain +
  RC4 / AES-128 / AES-256 PDFs, one test-only password, committed under
  `crates/ingest/tests/fixtures/`): pure-Rust `lopdf` 0.34 covers RC4
  only (AES-128 "scheme not supported", AES-256 "unsupported key
  length"); `lopdf` 0.46 decrypts AES but loads only the `/Encrypt`
  object (1 object, 0 pages) from xref-stream files and re-saves an
  empty document, so it was rejected. The implementation therefore
  tries `lopdf` first and falls through to a `pypdf` helper
  (`tools/pdf_decrypt_sidecar.py`, password on stdin, never argv,
  exit 42 = wrong password, stderr discarded). S3 ingest pre-skips
  encrypted PDFs into `IngestReport.skipped_encrypted` and surfaces
  download + batch failures in `IngestReport.failed` instead of
  swallowing them — batch continues, per-file errors reported.
  **Live-verified on the :3001 test instance** (26 Oct): AES-256 and
  RC4 uploads with the correct password returned 200 with chunk text
  identical to the unprotected original (same entities/relations);
  wrong password 400 `wrong file password` on both endpoints;
  no-password 400 protected-file error; unprotected + password 200;
  private-vault AES-128 upload 200 with 1 chunk; all live docs deleted
  afterwards and the private vault re-locked. **Not live-verified by
  design:** the S3 skip path is unit-tested only — no S3/R2
  credentials exist in this environment. Out of v1 per spec:
  Office-encrypted documents, and per-file at-rest passwords (the
  Confidential Vault already owns at-rest encryption). Honest limit
  carried over: decrypted text still reaches the embedding/LLM
  provider exactly as today's vault limits state; and the `pypdf`
  helper (with `cryptography` for AES-256) must be present for AES
  files — RC4 works with no runtime dependency. **Durability fix same
  day:** a VM restart wiped the system-wide pip install and the AES
  path failed outright (rag suite caught it: 95/96 until fixed), so
  `pypdf`/`cryptography` are now vendored under
  `tools/pdf-decrypt-pylibs/` (gitignored, 22 MB), the helper
  bootstraps that path itself, and `restore-stack.sh` reinstalls the
  vendored libs when missing. Re-verified live after the restart
  (AES-256 corpus 200 with identical text, wrong-password 400,
  no-password 400, private AES-128 200) and the full rag suite is
  96/96.

### Changed
- **Brief-only vault — no full-vault view (29 Oct 2026, user
  decision)**: documents are only ever worked within a Brief. The
  "Working in" switcher loses its "Full vault (all briefs)" option
  and only chooses WHICH brief: an active brief always exists —
  with nothing chosen (or a stored pick that no longer exists) the
  active brief is the default brief, the same fallback uploads
  already used server-side. The Vault page now shows ONLY the
  active brief's documents (via the brief-scoped list endpoint);
  the standalone Interact view loses the Piece 5/9 This brief /
  Full vault toggle, so its document universe is exactly the
  active brief (Piece 9's brief-wide default is now the only
  scope). Uploads keep filing into the active brief; S3 bulk
  ingest still files into the default brief and now says so.
  No document can become unreachable: the boot migration's
  adoption runs through a counted `adopt_unfiled` (count logged),
  and deleting a brief or detaching a document from its only
  brief re-files the orphaned documents into the default brief
  immediately — the vault has no unfiled state. Deliberately NOT
  changed: Ask/Draft retrieval internals (incl. the zero-hit
  full-vault fallback and Ask's in-session "Search full vault
  instead" widening), Search, Graph, Dashboard, the in-brief
  "file an existing document" picker, and every Admin Command
  Center surface. **Verified live on :3001** (release build of
  this change; workspace tests 202 → **204 green**): fixture
  briefs A/B holding disjoint documents — the vault data path
  returned each brief's set only; a document orphaned by detach
  under the previous build sat in NO brief before the restart
  (38 total / 37 filed) and was adopted into the default brief
  at boot (38 / 38 after; General 30 → 31); detach on the new
  build re-homes instantly; the served bundle contains no
  "Full vault (all briefs)" option and no scope-toggle copy.
  Fixtures were removed after verification (corpus back to
  35 / 35). Note: the adopted count is logged via `tracing::info`
  beside the existing "matters ready" line — the test instance
  runs under the default log filter (RUST_LOG unset), so the
  adoption here is proven by the counts, not by the log line.
  Also fixed in passing: the matters store test helper now uses
  a unique temp file per test — parallel tests sharing one
  backing file could wipe each other's matters from disk, which
  surfaced as a flaky failure in the Piece 4 regression test.

### Fixed
- **Deleting a Brief now deletes its history (31 Oct 2026,
  Piece 27).** A deleted Brief's Ask / Interact / research /
  draft history stayed in the activity store — still listed on
  the dashboard and still reopenable — after the Brief itself
  was gone. `delete_matter` now removes every activity entry
  tagged to the Brief (system purge records excepted) and
  returns a receipt (`history_removed`, `documents_rehomed`);
  the Briefs-page confirmation states the policy up front.
  Documents still re-file into the default brief, unchanged.
  **Payment and token-usage records are a separate store and
  are never touched** — verified live on :3001: history_removed
  1, documents_rehomed 1, dashboard entries for the Brief = 0,
  tokens_used identical before and after.
- **Uploads rebuilt: no more 413 wall, 100 MB per file, every
  document/spreadsheet/image format (30 Oct 2026, Piece 25).**
  Uploads silently capped out at ~1.5 MB: no body limit was
  configured anywhere, so the framework's 2 MB default request
  limit rejected every real-world file with a bare "413" on every
  surface, and only PDF/text files were accepted at all. Now:
  (a) **the per-file limit is 100 MB**, stated in the UI next to
  every picker/dropzone, with a client-side pre-check that fails
  fast ("<name> is X MB — the limit is 100 MB per file") and the
  same check server-side. Large files travel as chunked-upload
  sessions (4 MiB parts, assembled server-side into the unchanged
  ingest/seal completions) because a single request cannot carry
  them on the public path — measured live: the edge caps one
  request body at 100 MB and the tunnel's framing drops single
  messages above ~32 MB (~24 MB of body), while a 100 MB file is
  ~133 MB as one base64 JSON request; (b) **formats**: PDF;
  DOC/DOCX/DOCM/ODT/RTF and legacy DOC; XLS/XLSX/XLSM/XLSB/ODS
  plus CSV/TSV (spreadsheets extract sheet-by-sheet); TXT/MD/RST;
  and **images PNG/JPG/JPEG/WebP/BMP/TIFF/GIF via the Surya OCR
  stage** (first frame for GIF/TIFF), so phone photos and scans
  upload like any other document. Embedded images inside Office
  files are extracted as documents' text only — they are not
  OCR'd. HEIC/HEIF is not supported (no decoder in the OCR
  stack) and gets the standard unsupported-type error; (c) the
  OCR stage itself is repaired in this deployment: the OCR
  command now runs through an environment wrapper
  (`tools/ocr/surya_sidecar.sh`) that wires the local Surya
  install (the bare command could not run here at all — this
  also revives the scanned-PDF OCR fallback), strips the
  sandbox's proxy variables for the OCR subprocess (their
  IPv6 entries break the HTTP client's URL parsing, which
  silently failed Surya's health probe for its local
  llama.cpp backend — every OCR died at the 600 s startup
  timeout without ever starting), and raises Surya's
  per-request inference timeout for this slow CPU host.
  Honest limit: OCR on this host is slow (many minutes for a
  dense page/photo) — the upload completes when recognition
  finishes.
- **Refine now writes a detailed legal research brief instead of
  a near-copy of the input (30 Oct 2026, Piece 26).** Live probes
  showed the old clarity-pass contract returning short prompts
  byte-identical (only the retrieval terms did any work). The
  refine instruction now directs a legally structured expansion —
  Legal issue / Context / Law or document to examine / numbered
  Research questions / Required output — at roughly 120–220
  words: facts, names, amounts, sections and quoted phrases stay
  verbatim and nothing may be invented, but abbreviations are
  expanded, hidden sub-questions are separated, and the brief
  states exactly what the answer must extract (operative wording,
  figures, periods, conditions, provisos, exceptions). A unit
  test pins the new contract so Refine cannot silently regress
  to a direct polish.
- **Document search is now a term search, as its own UI promises
  (30 Oct 2026, Piece 24).** The Search documents endpoint treated
  the whole query as one literal phrase, so "incomes 86" returned
  no matches — in the very document headed "Other incomes / 86.
  Income-tax shall not be payable…" the words sit a punctuation
  mark apart, and number-plus-word searches failed generally.
  Queries now split into terms and a document matches when every
  term appears somewhere in its title or text, in any order;
  ranking (title first, then match count) and snippets are
  unchanged in shape. Verified live on the test instance:
  "incomes 86" → Section 86 IT Act, "royalty 310" → Kankar Mines
  Lease, single-term behaviour unchanged. 4 new unit tests
  (253 total, all green).
- **Ask streaming can no longer die at generation time: a
  non-streaming fallback guarantees answer text (30 Oct 2026,
  Piece 23).** Diagnosis (raw-socket probe against the test
  instance): statuses and sources streamed correctly, then the
  provider's streaming call returned "llm stream returned no
  content" and the stream closed — zero deltas, no Done —
  because the Gemini bridge answers a plain completion but
  cannot serve the OpenAI-style streaming call. The same
  failure family left prod Ask sitting on "Searching the vault
  and the web…" with no text ever generated. Now generation in
  the streaming path tries the stream first — real
  token-by-token streaming where the provider supports it —
  and if the stream errors or yields no text, it falls back to
  the provider's non-streaming completion with the same prompt
  and reveals the answer in word chunks (one shared chunker,
  also adopted by the cache-replay paths), converging on the
  same failure-page guard, citation audit, treatment note and
  Done as the streamed path. Only if both calls fail does the
  turn end in the client's (already visible) error state. Web
  mode also reports its own progress now — "Searching the
  web…", then "Reading N web sources…" — so the status line
  advances through the web phase instead of sitting on the
  opening label for the leg's whole budget. Three unit tests
  pin the fallback branches: stream error → chunked fallback;
  empty stream → fallback; healthy stream → fallback never
  called. Honest naming: on a provider that cannot stream, the
  reveal is a chunked replay of a completed answer, not live
  token generation — but it is never a dead stream.
- **Ask now streams through the public tunnel instead of sitting
  on "Connecting…" until the answer is complete (30 Oct 2026,
  Piece 22 + 22b — DEPLOYED and live-verified 30 Oct 2026;
  streaming is live on the public site).** The app itself always
  streamed (SSE Status → Sources → Deltas → Done), but both ends
  of the public relay buffered whole responses: the VM agent
  collected the entire app body before sending one WebSocket
  message, the Worker awaited that single message before
  returning anything, and the agent killed any app response
  taking over 50 seconds. Through the public URL the browser
  therefore received zero bytes until generation finished (or
  the 50s kill). Now the agent sends a head frame the moment the
  app returns headers, one frame per response chunk, and an end
  frame; the Worker resolves the response on the head frame and
  pipes chunks through a TransformStream; the 50s total deadline
  is replaced by a 300s idle timeout on both ends (long
  generations survive while bytes keep flowing). The Worker
  still accepts the previous agent's whole-body messages, so the
  rollout order is: deploy Worker, then restart the agent —
  never the reverse. Dress-rehearsal verified locally (wrangler
  dev + both agent builds against a timed SSE source): chunks
  arrived at the client every ~400ms as produced, not batched,
  and a legacy agent answered correctly through the new Worker.
  Deployed the same day — and the first live swap of the new
  agent exposed a production-only failure the rehearsal could
  not: responses came back 200 with empty bodies. Piece 22b
  root-caused it with frame-level live probes: the agent emitted
  head/chunk/end correctly and in order over the live proxy/TLS
  path, but body frames reaching the Durable Object in the same
  burst as the head frame were discarded — the Object resolves
  the client Response from the head, but the runtime has not yet
  wired the response stream through to the client, and chunk
  writes landing in that window are dropped (wrangler dev
  buffers such early writes, which is why the rehearsal passed);
  the end frame then closed an empty body. The agent now holds
  the first body frame for a 200ms settle window after the head
  and serializes body frames through a per-request promise chain
  (gates of 100ms and 400ms were both live-verified before the
  value was chosen); later frames stream with no added delay.
  Live verification of the deployed fix: /health returns its
  full JSON body, the 777,931-byte SPA bundle downloads
  byte-identical (SHA-256 match) with first byte at ~0.6s of a
  ~1.7s transfer, an unauthenticated stream POST returns its
  401 promptly, the tunnel socket stays up with no reconnect
  cycles, and health-check reports HEALTHY. The canonical
  public address is now
  https://legal-rag-relay.jurisvault.workers.dev (the account
  subdomain was renamed at the owner's request; the previous
  jishan-legal-rag address is retired).
- **SereneDB restore path can no longer empty the corpus
  (30 Oct 2026, Piece 21).** The second half of the Piece 20
  incident: executing that recovery exposed a worse bug in the
  restore path itself. The SereneDB snapshot dump
  (`SereneDbVectorStore::all_chunks`) used a text-only projection
  with **no embedding column**, so every snapshot written while
  SereneDB was the active store held embedding-less records — and
  the boot restore's upsert deleted every snapshot id from
  `legal_chunks` *first*, then failed its single insert
  (`VARCHAR '[]' can't be cast to FLOAT[1024]`) on those empty
  embeddings, turning a heal into a total corpus loss (prod was
  healed manually the same night; until this fix deployed, any
  prod restart would have re-run the destructive restore). Fixes:
  (1) `all_chunks` is now a true backup projection — it selects
  the embedding column and decodes it (tokio-postgres exposes the
  returned `FLOAT[N]` value as an `f32` array; the bracketed text
  form the writer emits is parsed as a fallback), while the
  genuinely text-only projections (`search`, `get_by_ids`,
  `chunks_of_doc`) stay as they are — no caller of those consumes
  record embeddings; (2) upsert validates **before any DELETE**:
  the store now carries its configured dimensions, records whose
  embedding length differs (empty included) are skipped with a
  loud WARN naming count, ids and reasons, and a skipped id never
  enters a delete batch — an existing row for it is left
  untouched; (3) valid records upsert in batches of at most 25
  with each batch's delete + insert kept together, so a mid-way
  failure strands at most one small batch. Regression coverage:
  pure unit tests for the partition/batch plan (mixed valid,
  empty and wrong-dimension records; skipped ids never batched),
  plus a `SERENEDB_URL`-gated live integration test against a
  unique scratch table proving a seeded row targeted by an
  empty-embedding record survives byte-identical, a
  wrong-dimension record never lands, and 26 new valid records
  land across batches — verified against the local SereneDB.
  Full workspace suite: **246 passed / 0 failed**; the test
  instance restarted on this build passes Ask + Interact smoke
  with `/health` sane (42 documents, 0 hollow).
- **Corpus durability: restarts can no longer silently erase indexed
  documents, and chunk loss is now detected and recoverable
  (30 Oct 2026, Piece 20).** The data-loss class, plainly: chunks
  live in the vector store and are mirrored to `chunks.json` on every
  snapshot save, and the snapshot is upserted back into the store at
  boot. When the database died uncleanly (sandbox replacements kill
  it hard — 49 starts in its log) it came back missing committed
  chunks; the next snapshot save then dumped the *thinned* store over
  `chunks.json`, propagating the loss into the only backup instead of
  healing from it. On prod this hollowed out 4 of 5 registered
  documents (Section 86 IT Act, Gazette of India 1947, the Hindi Act
  scan, and a Section 1 document): their registry metadata survived,
  but their chunk text and embeddings were gone — Interact failed
  with "document has no extractable text" and Ask silently could not
  cite them. What now prevents and detects it: (1) the chunk snapshot
  is **monotonic** — every save unions the active chunk set with the
  snapshot on disk, the store's record winning per chunk id, and
  disk-only records survive only while their document is still in the
  registry, so deletions still shrink the corpus and deleted chunks
  never resurrect; (2) **hollow detection** — after boot restore and
  on every snapshot save, registered documents the store holds no
  chunks for are recomputed and logged as loud `HOLLOW DOCUMENT`
  warnings naming the document with expected vs found counts, and
  `/health` reports `documents_total` / `documents_hollow` (the
  health watch prints an alert-only `HOLLOW <n>` line — a restart
  cannot heal hollowness, so it never triggers one); (3) recovery is
  staged in **`recover-chunks.py`**, which imports registry-named
  chunk records from a donor snapshot (dry-run against a copy of prod
  data with `data-test/chunks.json` as donor recovers 10 of the 11
  lost chunks — Section 86 ×2, Gazette ×7, Hindi scan ×1, embeddings
  intact; the Section 1 document's chunk is in no surviving snapshot
  and must be re-ingested from source). Regression tests cover the
  merge union, the registry filter, boot-restore healing, and exact
  hollow flagging. The prod recovery itself is executed separately
  with the deploy restart; this entry records the mechanism.
- **Brief-vault and soft Asks no longer share one cached completion
  (29 Oct 2026, Piece 15, defect 2).** Piece 12 partitioned the
  semantic ANSWER cache by mode, but the completion cache below it
  (`CachedLlm`, the production wiring in `main.rs`) keys only on
  (system, prompt) — and the brief-vault mode never entered the
  prompt: it lived only in the scope note and the answer-cache key.
  A hard ask and a soft ask over the same brief retrieve the same
  context, so their prompts were byte-identical and the second mode
  was silently served the first mode's generated text in 0s, with
  its own mode's annotations stamped on top (observed live on :3001:
  a soft ask replayed the hard ask's cached completion, scope note
  None). Piece 12's unit test missed it because its service used a
  bare mock LLM — the completion cache was not in its path. Fix:
  brief-vault generations now carry a system-prompt addendum naming
  the brief and the boundary (also a real instruction to the model),
  so the modes' prompts — and therefore their completion-cache
  entries — are distinct in both directions. Regression coverage is
  at the handler's own composition: the query service wired exactly
  as `main.rs` builds it (`CachedLlm` over a scripted provider),
  driven through `query_opts`, asserting per-mode provider calls,
  per-mode answers in both orders, and scope notes surviving cache
  serves (the fallback disclosure for soft serves, the brief-vault
  note for hard serves); the cross-serve test fails if the addendum
  is removed.
- **Second Gemini failure page recognised and purged (29 Oct 2026,
  Piece 15, defect 1).** The bridge has more than one failure page:
  "I seem to be encountering an error. Can I try something else for
  you?" — Gemini's could-not-generate text — did not open with the
  Piece 14 prefix, so it was served as a genuine Ask answer (with the
  scoped brief's citation attached) and cached, then re-served in 0s.
  `is_failure_output` now covers both observed pages plus the same
  UI's other failure phrasings, each a full opening phrase (the
  trouble page is keyed on its connection-specific opening — a bare
  "I'm having trouble…" is deliberately NOT matched, because a
  genuine short answer can open that way; the ≤200-char whole-output
  cap remains the second guard, and long answers that quote a
  failure page inside an analysis stay safe). With the extended
  detector, the standing purge-on-read machinery in both caches
  evicts the stored poison on first touch, and the Ask generation
  exits (blocking + streaming) error on the variant instead of
  polishing it into an answer. **Verified live on :3001**: the exact
  incident input (Brief vault ON, the probe brief, the royalty
  question) regenerated an honest grounded result in place of the
  error text; a control unscoped Ask answered normally (no
  false-positive on real content).
- **Provider failure pages are never cached as answers (29 Oct 2026,
  Piece 14).** A web-backed LLM bridge returns its failure page as an
  ordinary HTTP 200 completion ("Sorry, something went wrong. Please
  try your request again."), so one transient bridge failure during
  an Interact chat was written into the shared LLM cache and then
  re-served in 0s forever for that exact (documents, action,
  question) input — a 200 carrying error text, indistinguishable from
  an answer. Fixed at three layers. (1) Provider boundary:
  `is_failure_output` (whole-output, short, known-prefix match) makes
  `OpenAiLlm` — blocking and streaming — return an upstream error for
  a failure page instead of a completion, so Interact / Draft /
  Research / Agents surface an honest error status and a retry
  reaches the provider. (2) `CachedLlm` never writes a failure page
  and purges one on read (entries stored by older builds self-heal);
  the semantic answer cache refuses failure answers at `store` and
  purges them at `lookup`. (3) Ask guards both generation exits
  (blocking + streaming) before the citation audit and the answer
  cache, so a failure can never be polished into — or stored as — a
  grounded-looking response on any client configuration. Successful
  answers still cache exactly as before. Regression tests: scripted
  fail-then-recover LLM at the cache layer (no write, purge-on-read,
  retry reaches the provider, success still cached, blocking +
  streaming), answer-cache refusal/purge, and query-level
  fail-then-succeed on both the blocking and streaming Ask paths.
- **Citator misattribution — a named reversal no longer lands on an
  unmatched sole candidate (27 Oct 2026, engine fix + tests).** A live
  orchestrated run showed "Section 86 IT Act" as **reversed** with Mehta
  evidence. Root cause was NOT the merge (ruled out: `incorporate_branch`
  clones treatments, it never resolves them) but the engine's
  `detect_reversals` signal 1 ("sole-candidate-impugned"): a bare
  "impugned" sentence linked the reversal to the only cited judgment
  below the source forum, even when the sentence NAMED a different case
  — researcher-2's answer cited only the HC judgment + the tax section,
  so the tax section inherited the Mehta reversal. Signal 1 now fires
  only when the sentence names no case at all; when it names a case, the
  impugned judgment is the named case and only the name-based fallback
  (CaseName, resolved on a real match) may link it. The unnamed-sentence
  cases keep working (existing appeal-number, CNR, party-swap tests
  green). Regression tests at engine level, adapter level (exact live
  shape: stored HC→district edge inert, district not cited, s.86 must
  stay Unknown), and merge level (overlapping positional ids never
  cross-wire; shared chunk dedupes to one treatment). Standalone suite
  41 green (was 40); workspace 181 green (was 177). V1 untouched when
  the switch is off. **Live-verified on :3001 after the fix (V2 on):**
  Ask "current status of Mehta v. Desai?" (mix, top_k 10) — governing
  line present, HC good_law, district reversed ranked LAST, and
  Section 86 IT Act **unknown** (was reversed pre-fix); fresh
  orchestrated run on the same goal — stopped finished, HC good_law,
  verbatim V2 governing line, verdict follows the chain (SC affirmed
  the HC set-aside), district correctly reversed, and no unrelated
  citation carrying a chain treatment (s.86 absent from that run's
  citations, so the direct s.86 live proof is the Ask run above).
  No push, no version bump. Residual known
  weakness, by design: a sentence naming NO case + a single candidate
  still links (existing tests endorse it for single-case answers); a
  multi-topic answer with a bare "impugned" sentence could still
  mislink — the mitigation is that real chains carry party-match or
  stored edges, which outrank signal 1.
- **Web search leg rebuilt + failure-isolated; Research mode hardened
  (29 Oct 2026).** Ask with Web on ("tell me in detail about
  agriculture income") met a bare 502 and, when it succeeded, answered
  silently from the vault alone. Diagnosis, all verified live from
  this sandbox: the search sidecar returned `[]` after 62s — DDG HTML
  anomaly-blocks the egress IP (HTTP 202; the stealth Firefox gets
  the same block page), Bing's SERP for this IP degenerated into
  location/dictionary junk (an electoral-bonds query returned US
  Electoral College entries), Brave 429s, Mojeek captchas, and Indian
  Kanoon is Cloudflare-walled (HTTP connection reset; Firefox stops
  at "Just a moment…"). The 502 itself never came from the web leg —
  `gather_web` always swallowed its errors; the bare 502 is
  `Error::Upstream` → HTTP 502 from a later stage (embeddings/LLM)
  after the dead leg had burned 60–150s, and a successful corpus-only
  answer carried no hint that web had failed (mechanism pinned in a
  `gather_web` doc comment). Fixes:
  - `websearch.py` rewritten: sources run concurrently under a 40s
    deadline — Indian Kanoon's own search and DDG HTML, both read
    through the r.jina.ai reader proxy (which fetches from its own
    infrastructure, bypassing per-site egress blocks), plus `site:`
    probes (sci.gov.in / indiacode / legislative / incometaxindia)
    through the same DDG path, plus one fast direct DDG/Brave attempt
    each. Bing and the Firefox search fallback dropped. Tier ranking
    kept; a per-engine diversity cap stops one engine's tier-1 sweep
    crowding official explainer pages out of the fetch window. Every
    source logs count or failure reason to stderr. Agriculture query:
    62s/`[]` → ~8s with Kanoon case law + India Code Acts +
    incometaxindia.gov.in official pages; electoral-bonds query
    returns the actual SCI judgment PDF. `webfetch.py`: reader proxy
    is now the universal second path (HTTP → proxy → Firefox) and
    leads for Kanoon.
  - `gather_web` returns an outcome (Delivered / NoResults / Failed)
    under strict budgets (search 60s cap; fetch waves 40s/35s/60s);
    every failure logs stage + reason. Ask (blocking + streaming) and
    Research surface a non-delivered leg as an explicit "web search
    unavailable / no usable sources — based only on your vault" note.
    The web leg can still never fail a request; `LEGAL_RAG_WEB_SEARCH=0`
    remains the kill switch.
  - Research (`research.rs`, the clearai-dsh epistemic loop): frame,
    per-hypothesis retrieval, and adjudication failures now degrade
    the report instead of erroring the whole request (the 2026-10-25
    BNS 502 shape). Verdicts are enforced against delivered evidence
    in code — claims may only cite delivered citation ids, a
    hypothesis with no delivered evidence is forced inconclusive,
    and with zero delivered evidence the conclusion is replaced by an
    insufficiency statement. Refuted hypotheses stay (test-pinned).
    Report gains the fourth answer part, `decisions` (adjudicator's
    plus one per conflict), a `web_note`, and a
    predictions-don't-discriminate open point. Workspace 190 green
    (was 181; +9 tests: web outcome taxonomy, corpus-only-with-note,
    frame/adjudicate degradation, evidence enforcement, refuted
    retention, web noting, discrimination flag). Production :3000
    untouched. Live-verified on :3001 (29 Oct): Ask web=true on the
    agriculture-income question → HTTP 200 with Indian Kanoon +
    incometaxindia.gov.in citations and a Section 10(1)-grounded
    answer; Ask with the kill switch on → HTTP 200 in 15s, corpus-only,
    scope_note "Live web search was unavailable (configuration error:
    web search not configured)"; Research web=true → HTTP 200,
    hypotheses adjudicated with decisions + open points and 6 web
    citations; Research with web broken → HTTP 200 corpus-only with
    web_note and inconclusive verdicts.
- **Brief status change "5xx" — investigated, no code defect found
  (29 Oct 2026)**: the full path was re-verified live on :3001 against
  the real 26-document General brief — PATCH through Active / On hold
  / Closed and the UI's refetches (detail, list, memory, timeline)
  all returned 200, and both instances serve the current frontend
  bundle whose StatusSelect sends exactly those values. The report
  coincided with the day's repeated sandbox restarts (stack down);
  with the backend unreachable, the serving layer returns the 502 the
  user saw — the same surface as the Ask 502. No production code
  change was made; a store-level regression test now locks all three
  transitions on a brief with a filed document, including persistence
  across reload.

## [1.8.0] — 2026-10-25

### Added
- **R2 / S3-compatible endpoint option for the S3 vault import**
  (25 Oct 2026). `S3Config` gains `endpoint_url`
  (`LEGAL_RAG_S3_ENDPOINT_URL`); `S3Source::connect_with_endpoint`
  builds the SDK client with that endpoint and path-style addressing
  forced (`<endpoint>/<bucket>/<key>`), which is what R2-style
  stores expect, instead of virtual-hosted AWS addressing. Region is
  still required for signing (R2 users set it to `auto`). Unset, the
  client is stock AWS, unchanged. **Not live-verified by design**:
  no R2/S3 credentials exist in this environment, so verification is
  a unit test (endpoint and AWS-default construction, accessors,
  hermetic dummy credentials, 0.05s, no network touched) — a live
  R2 round-trip still needs real credentials.
- **Verdict-first format for corpus Ask answers** (25 Oct 2026).
  The verdict-first shape that web-augmented answers already used
  (a `## Verdict` section with the direct answer in 2–4 sentences,
  then `## Analysis`, then `## Caveats` only when sources conflict or
  a source is dated) now applies to corpus (non-web) answers too, via
  a new `CORPUS_FORMAT_ADDENDUM` in `crates/rag/src/query.rs` that
  cites `[doc:N]` only — it never mentions `[web:N]`, so a corpus
  answer is never invited to invent a web citation. Web answers keep
  their existing addendum byte-for-byte; Bypass (own-knowledge)
  answers are untouched, and the citation-integrity audit is
  format-agnostic, so it keeps checking every marker either way.
  **Verified live 25 Oct** on the :3001 test instance: a fresh corpus
  question answered starting with `## Verdict` plus `## Analysis`,
  3 citations, audit 15 checked / 14 verified / 1 stripped, zero
  `[web:N]` markers; a web-augmented question also opened with
  `## Verdict` with the web leg running (web:0, web:1 in citations)
  and audit 11 checked / 10 verified / 1 stripped.
- **Thumbs up/down feedback loop** (25 Oct 2026). Ask answers now
  carry Helpful / Not helpful buttons; votes are stored server-side
  (`feedback.json`) with the question and an excerpt of the judged
  answer, one vote per user per answer (re-voting updates instead of
  duplicating). Votes are retrievable at the documented read endpoint
  `GET /api/v1/admin/feedback` (votes newest-first with up/down
  counts); no admin UI page was added for it. Invalid votes are
  rejected (400) and voting requires login (401 without a token).
  **Verified live 25 Oct** on the :3001 test instance: vote up, then
  re-vote down on the same answer (same vote id, counts flipped
  1/0 to 0/1), with the probe vote cleaned from test data after.
- **Golden-rule edit endpoint** (25 Oct 2026). Admins can now edit an
  existing golden rule in place via `PUT /api/v1/admin/golden/rules/{id}`
  (only the fields present in the body change; id, source, created_at,
  and run history are never touched), with a pencil button on each row
  of the admin Golden Ruleset page. Editing no longer means deleting
  the rule and re-adding it. Empty questions are rejected (400) and
  unknown ids return 404. **Verified live 25 Oct** on the :3001 test
  instance: a temp rule was added, partially edited (terms + notes
  changed, question preserved), confirmed via GET, then deleted,
  leaving the 20-rule set intact.
- **Reranker token cache** (25 Oct 2026; txtai-style). The
  cross-encoder sidecar (`tools/rerank/bge_reranker_sidecar.py`, :8081)
  now caches tokenized (query, document) pairs server-side, keyed by
  SHA-256 over the full pair text, so repeat pairs skip tokenization
  and go straight to the model forward. Kill switch
  `RERANK_TOKEN_CACHE=0` (default enabled; disabled mode falls back
  to the original `CrossEncoder.predict` path unchanged); cap
  `RERANK_TOKEN_CACHE_MAX_ENTRIES` (default 10000, oldest evicted
  first); cache stats (`enabled`, `hits`, `misses`, `entries`) are
  reported additively in `GET /health` and in the new `GET /stats`.
  The `/rerank` request/response contract is unchanged. **Verified
  live 25 Oct** with the repeatable probe
  `tools/rerank/test_token_cache.py` (no Rust dependency): a repeat
  identical 3-document call went from 3 misses to 3 hits, and sidecar
  scores matched a fresh `CrossEncoder.predict` computation to a max
  abs diff of 7.5e-09 (tolerance 1e-4); the disable knob was verified
  by restart (`enabled: false`, 0 hits on repeat calls) and the
  sidecar was left running cache-enabled.
- **Tier-2 retrieval arc — augmentation, hyperedges, HyDE, late
  interaction, Tantivy, MCP** (24 Oct 2026; ADR-0021). Directed by the
  owner as the complete remaining take-list from the RAG landscape
  evaluation, with frontend integration.
  (a) **Index-time chunk augmentation** (RAGFlow pattern): one batched
  LLM call per document at ingest generates keywords (incl. Hindi
  equivalents) + questions per chunk; embedded as auxiliary match
  units (`pc=aug`) that retrieval canonicalizes back to the source
  chunk — the keyword leg also indexes aux text under the source id.
  Kill switch `LEGAL_RAG_AUGMENT=0`. Vault gains an "Indexing" view
  per document showing the generated keywords/questions.
  (b) **Statute hyperedges** (Hyper-RAG pattern): one retrievable unit
  per (Act, section) per document binding its member chunks; a hit on
  the unit canonicalizes to the first member and pulls siblings into
  context. Kill switch `LEGAL_RAG_HYPEREDGES=0`.
  (c) **HyDE / multi-query expansion**: short (≤8 words) or
  citation-style questions trigger one LLM expansion call (hypothetical
  answer passage + up to 3 variants); each variant gets its own search
  pool, merged by rank interleave. Expansions ride the answer/stream
  (`expansions` field; Ask shows "also searched as" chips). Kill
  switch `LEGAL_RAG_HYDE=0`.
  (d) **ColBERT late interaction** (Spice ships it; txtai pattern): a
  MaxSim sidecar (`tools/colbert/colbert_sidecar.py`, colbertv2.0,
  MIT) behind `LEGAL_RAG_COLBERT_URL`; scores blend (normalized,
  `LEGAL_RAG_COLBERT_WEIGHT`, default 0.5) with the cross-encoder
  after reranking, failures degrade to the reranker order. New
  hit-test stage `late-interaction` when active. **Bench verdict
  (24 Oct, `~/workspace/colbert-bench/REPORT.md`): DEFAULT OFF on
  evidence.** On full-passage candidates every scorer saturates
  (MRR 1.0); on production-realistic short chunks MaxSim is the
  weakest standalone scorer (MRR 0.709 vs cosine 1.0, cross-encoder
  0.913) — it saturates on shared legal vocabulary and misses both
  section-collision queries it was meant to fix, and blending dilutes
  the stronger scorers at 50/50. The stage ships as an experimental
  opt-in (a low weight may still earn its place on a larger golden
  set; unproven either way).
  (e) **Tantivy BM25 engine** behind `LEGAL_RAG_BM25_ENGINE=tantivy`
  (native in-house engine stays the default), same build/search
  contract. Bench (`bm25_engine_bench`, 24 Oct, re-measured on an
  idle box after an early contended run inverted the result —
  correction): at 324 chunks native builds 6.1 ms / queries 0.123 ms
  vs Tantivy 13.2 ms / 0.052 ms; at 50,000 chunks native 828 ms /
  63.4 ms vs Tantivy 313 ms / 2.25 ms (Tantivy ≈28× faster per query;
  the native linear scan collapses at scale). Top-10 overlap is
  9.3–9.5/10 — rankings are near-equivalent (the residual gap is
  Tantivy's fixed k1=1.2 vs native 1.5). Native stays the default at
  today's corpus sizes (zero extra dependency, exact scoring
  parity); Tantivy is the measured scale path when corpora grow.
  (f) **MCP server**: `POST /mcp` (streamable-HTTP style, JSON-RPC
  2.0, protocol 2024-11-05) with tools `search_vault`,
  `list_documents`, `ask`; auth is the caller's normal bearer token
  (quota enforced on `ask`). Admin Command Center shows live
  retrieval-stack status (new `GET /api/v1/admin/retrieval-status`),
  the MCP panel with a copyable client config, and the new hit-test
  stage. Kill switch `LEGAL_RAG_MCP=0`.
  Verification status: **live-verified on the test instance**
  (24 Oct): 110 workspace tests + both frontend builds green;
  augmentation, hyperedges (after a cross-pairing bug found in
  verification was fixed via nearest-Act pairing), HyDE expansions,
  MCP round-trips, retrieval-status and the late-interaction
  hit-test stage all exercised end-to-end (receipts in ADR-0021).
  Production (:3000) runs the build with default gates (ColBERT off,
  per the bench verdict). S3 Vectors live round-trip remains gated
  on AWS credentials (unchanged from ADR-0020).
- **Spice.ai vector engines, taken natively** (23 Oct 2026; ADR-0020).
  Spice's "vector engine" is a lineup, not a library, so each engine
  was implemented behind the existing `VectorStore` trait and selected
  with `LEGAL_RAG_VECTOR_STORE` (`memory` | `serenedb` | `hnsw` |
  `s3vectors`; unset keeps the legacy SERENEDB_URL behavior, so
  production is unchanged). (a) **`hnsw`** — the DuckDB-VSS engine
  design (in-process HNSW, Spice's own parameter defaults M=16 /
  ef_construction=128 / ef_search=64) as a pure-Rust store with JSON
  persistence and unlink-on-delete; exact brute-force on small
  graphs. (b) **`s3vectors`** — Spice's external engine, AWS S3
  Vectors: a hand-rolled SigV4 JSON client (no AWS SDK dependency),
  `doc_id` as filterable metadata (the pushdown pattern), bucket +
  index auto-created on connect, available in ap-south-1 (the
  ADR-0016 target region). **Benched** (20,000 × 1024-dim clustered
  vectors, 100 queries, `examples/vector_bench.rs`): brute force
  131 ms mean / recall 1.000; SereneDB IVF 67 ms / 1.000; HNSW
  ef_search=64 → 3.1 ms / 0.899, ef_search=128 → 6.4 ms / 0.981 —
  HNSW is 10–40× faster per query at a recall price, with a slow
  first build (186 s at 20k in this implementation). Production
  default stays SereneDB (exact at current corpus scale); HNSW is
  the embedded/Docker-tier engine, S3 Vectors the AWS-target engine.
  **Verification**: HNSW live-tested (unit + bench + persistence
  round-trip); S3 Vectors is docs-verified + unit-tested (SigV4
  matches AWS's published signing vector) with the live round-trip
  gated behind real AWS credentials (`S3VECTORS_LIVE_TEST=1`) — the
  sandbox holds none, stated plainly rather than implied.

### Fixed
- **Stack restore now self-heals the ColBERT sidecar** (24 Oct 2026):
  `restore-stack.sh` predated the Tier-2 sidecar, so `:8084` had to be
  started manually after every sandbox restart; it now launches with
  the other sidecars and joins the health-check loop. Verified: all
  seven ports up from a bare restore with no manual step.

### Added
- **Retrieval fusion suite + leg-merge fix + retrieval cache** (23 Oct
  2026, **verified live**; Spice.ai-grade search patterns rewritten
  natively in Rust — no sidecar runtime). (a) *Fusion suite*: the
  vector↔BM25 fusion is now selectable — plain RRF, weighted RRF
  (per-leg weights, tunable k, identifier boost), or DBSF distribution
  normalization — plus two in-fusion terms: a **statute term** (when a
  query names an Act, that Act's chunks are lifted inside fusion before
  the cut; aliases match abbreviated titles like "Section 86 IT Act")
  and an optional **recency-decay** term. (b) *Leg-merge fix*: Mix
  mode's vector/local/global legs merged by raw score, but the legs'
  scales are incommensurable (cosines ~0.4–0.6 vs the graph legs' flat
  0.85), so graph-neighborhood chunks flooded the rerank pool and
  truncated the vector leg's best hits — the Section 86 question's
  rank-1 answer never reached the context and the model refused. Legs
  now merge by **rank interleave**. (c) *Retrieval cache* (Spice's
  results-caching pattern): fresh window + stale-while-revalidate,
  keyed by question + mode + scope + corpus fingerprint. (d) Autocut
  score-gap cutoff after reranking and lost-in-the-middle prompt
  ordering (both env-gated). (e) Admin per-stage golden metrics
  (`POST /admin/golden/stages`). **Measured** on the 20-rule golden set
  (test instance): stage-level retrieval is saturated (recall 1.000 at
  k=5/k=10 in every configuration — fusion variants are stage-neutral);
  end-to-end, the leg-merge fix moved the golden score **12/20 →
  15/20** (control run without it, same day: 11/20), flipping Section
  86, Evidence Act s.101, CPC s.11 (res judicata) and the Puttaswamy
  three-fold test to PASS; all remaining failures are answer-wording
  only, zero source-attribution misses. Production defaults: RRF +
  statute term 1.35; weighted RRF measured stage-neutral-to-harmful
  (its identifier boost feeds the Act-blind BM25 leg) and ships opt-in.

### Changed
- **Rename completed + limitations corrected** (23 Oct 2026, **verified
  live**) — every remaining legacy pre-rename product string removed
  repo-wide:
  login/admin wordmarks, error-boundary button, the server's frontend
  fallback page, browser storage keys (`jurisvault.access` /
  `jurisvault.refresh` / `jurisvault.history` — existing sessions sign in
  once more), npm package names, Dockerfile/compose/deploy.sh/DEPLOY.md
  wording, and the stale scaffold `frontend/README.md` rewritten. Docs
  v1.4: README's limitations list and ARCHITECTURE §15 now state the
  single standing limitation — the Cloudflare Workers AI free-tier cap of
  10,000 neurons/day — and §15 no longer lists shipped features
  (sentence-level citations, jurisdiction scoping, Spaces, autonomous
  agents) as limitations.

### Added
- **Sentence-level citations** (23 Oct 2026, **verified live**) — citations now
  carry a pinpoint sentence: the exact sentence in the cited passage that
  supports the claim, chosen by distinct query-term coverage over flowing
  (de-wrapped) sentence segmentation, English and Hindi (danda) aware; a
  candidate must be a complete sentence (terminal punctuation, 40–700 chars)
  or no pinpoint is emitted. Citation cards display the pinpoint; the source
  viewer highlights that exact sentence in the full document. Unit tests:
  English, Hindi, hard-wrapped statute lines, no-match. Live check on
  production returned complete-sentence pinpoints from the corpus.
- **Jurisdiction & time awareness** (23 Oct 2026, **verified live**) — documents
  carry legal-validity metadata (jurisdiction, effective-from/to,
  superseded-by), settable at upload or via
  `PATCH /api/v1/vault/documents/{id}/metadata`. Ask gained an "As of"
  control (date + jurisdiction): matching filters are a **hard boundary**
  (no full-vault fallback, unlike brief scoping); documents not yet in force
  or out of jurisdiction are excluded, and superseded sources are flagged
  with an amber "Superseded" chip on their citations. Verified live:
  `as_of` before a document's effective date excludes it, a foreign
  jurisdiction excludes marked documents, superseded flags round-trip.
- **Multi-tenant Spaces** (23 Oct 2026, **verified live, 17/17 checks**) —
  Spaces group briefs and members with owner/editor/viewer roles
  (`crates/server/src/spaces.rs`, persisted to `data/spaces.json`). Briefs
  optionally belong to a space; access is enforced across brief lists,
  detail, scoped queries, vault document lists and the source viewer —
  non-members get 404 (existence is confidential), viewers read but cannot
  upload or edit (403). Admins bypass membership. Frontend: Spaces panel on
  the Briefs page (create, invite by email, roles, remove, delete), space
  filter chips, space picker on brief creation. Verification ran three real
  accounts on production; fixtures were removed afterwards.
- **Autonomous agent orchestration** (23 Oct 2026, **verified live**) — a
  planner–executor loop (`crates/rag/src/orchestrator.rs`): given a goal,
  the model plans one step at a time — search the vault (brief-scoped,
  space-checked) or search the web — up to a step budget (1–10, default 6),
  then synthesizes a verdict-first, cited report from its findings only.
  `POST /api/v1/knowledge/agents/autonomous`, billed like a workflow run;
  the Agents page gained an "Autonomous research" card with goal, brief
  scope, step budget and a step trace. Live run: 3 planned steps, 9
  citations, finished within budget. Honest limit: the planner is the same
  single LLM (no separate sub-agent models); quality inherits the main
  provider.
- **Confidential Vault local routing** (23 Oct 2026, **verified live** on the
  test instance) — `LEGAL_RAG_PRIVATE_EMBEDDING_URL` / `LEGAL_RAG_PRIVATE_LLM_URL`
  (with key/model/dims companions) route vault uploads, private question
  embeddings and private answer generation to dedicated — typically local —
  endpoints, so confidential text need never reach the main providers.
  Private clients are never wrapped in the shared semantic cache. The vault
  status API and page now state where private traffic goes ("local
  endpoint" vs "main provider"). Verified both directions: with local
  endpoints configured, a sealed document round-tripped (upload → private
  question → cited answer); with a deliberately invalid private-LLM model,
  private queries failed at the private endpoint while normal queries
  still succeeded. Production currently runs with routing unset (provider),
  and the vault page says so plainly. Caveat: switching the private
  embedder to a different model/dimension requires re-uploading sealed
  documents.
- **SereneDB is now the production vector store** (23 Oct 2026, **verified
  live**) — SereneDB 26.10.3 (official image, statically-linked `serened`
  run natively; no Docker in this sandbox) on :7890, production launched
  with `SERENEDB_URL`. The gated store test initially failed against the
  real server (distance column decode) — fixed by casting `<=>` results to
  `float8`; the full upsert/search/get/remove contract then passed.
  **Bug found and fixed by the switch**: snapshot restore/save only knew
  the in-memory store, so an externally-backed store booted empty;
  `restore_snapshots` now upserts into the active store and the periodic
  saver dumps the active store. Verified at the table level: the shared
  `legal_chunks` table holds exactly the production corpus (3 documents,
  10 chunks) and production answers cite it. Open decision ADR-0006
  (SereneDB vs pgvector for the AWS target) now has live evidence.
- **Web leg hardening** (23 Oct 2026, measured; report
  `~/workspace/web-leg/REPORT.md`) — search gained cross-process DDG
  pacing with jitter, retry/backoff on 202/429/503, and Brave as a third
  always-on backend (Mojeek and Startpage rejected empirically). Fetch
  gained a LiveLaw chain (canonical → AMP → Firefox → reader proxy);
  a test article went from FAIL/26.6s to OK, 5,895 chars, 2.7s. Measured
  under active DDG throttling: 8/8 searches returned 10 results with zero
  Firefox rescues (baseline: 2), worst-case latency 39.6s → 23.6s.
  Residuals, honestly: DDG still blocks under bursts (tolerated, not
  prevented); Indian Kanoon serves a Cloudflare challenge page; India
  Code bitstream URLs stall from this network.
- **Evaluation corpus expansion** (23 Oct 2026, test instance only; report
  `~/workspace/eval-expansion/REPORT.md`) — corpus grew 4 → 16 documents
  (324 chunks) with 12 public-domain Indian legal texts (Constitution
  articles, Contract/IPC/Evidence/CPC excerpts, Kesavananda, Puttaswamy,
  Maneka Gandhi); golden ruleset grew 1 → 20 rules. **Measured result:
  10/20** — and the baseline Section 86 rule regressed under dilution
  (missed at top_k=5 in the larger corpus). Classification of the 10
  failures: 5 were substantively correct answers failed by brittle
  exact-phrase expected terms, 4 were genuine retrieval misses (including
  a CPC s.11 vs Contract Act s.11 section-number collision), 2 answered
  correctly from an overlapping document. Hindi cross-lingual probes:
  1/5 hit at this corpus size (all misses refused honestly in Hindi).
  Follow-ups identified, not yet done: evaluator term matching
  (case/morphology-tolerant), dilution mitigation (higher default top_k
  or per-document caps).

### Changed
- **Documentation set v1.3** (23 Oct 2026) — README, `docs/ARCHITECTURE.md`
  and `docs/ADR.md` synced to the day's landed work: the README's
  limitations list no longer names sentence citations, jurisdiction/time
  awareness, multi-tenant Spaces or autonomous orchestration (all live);
  ARCHITECTURE records Spaces enforcement, legal-validity scoping,
  private-vault routing, SereneDB as the production store, and the
  autonomous agent; ADR-0006 is marked LIVE-VERIFIED in production with
  its open question narrowed to the AWS-target store choice. PDF
  regenerated (v1.3).
- **Golden evaluator + retrieval-depth experiments** (23 Oct 2026, measured
  on the test instance; production defaults unchanged) — the golden
  evaluator's term check is now substance-based instead of exact-substring:
  punctuation-normalized, order-insensitive token containment (stopwords
  dropped). Morphology is deliberately NOT bridged ("arose" still does not
  match "arising"). Two env-gated retrieval knobs were added for the
  dilution investigation: `LEGAL_RAG_DEFAULT_TOP_K` (request default when
  `top_k` is unspecified, default 5) and `LEGAL_RAG_PER_DOC_CAP` (max
  chunks per document in the answer context, default off). Three full
  20-rule runs on the expanded corpus, all with zero infrastructure
  failures: baseline evaluator/top_k 5 = **10/20**; evaluator fix alone =
  **12/20** (Contract s.73 + s.74 flipped); top_k 9 = **11/20**;
  top_k 9 + per-doc cap 3 = **11/20**. Conclusion, measured: neither
  pool depth nor per-doc caps rescue the persistent misses (Section 86
  source attribution, Kesavananda, Puttaswamy, the CPC s.11 vs Contract
  Act s.11 collision) — the target documents lose earlier, in fusion /
  the rerank pool, not at the context cutoff. ±1 rule between runs is
  live-model answer variance (Contract s.74 and Article 14 each flipped
  once on wording alone). The test instance was returned to the
  best-measured configuration (defaults); the knobs remain available.
  Next lever, identified but not yet built: rerank-pool depth and
  fusion weighting. Run data: `~/workspace/eval-expansion/golden-run-*.json`.

### Added
- **Source viewer modal on all pages** (21 Oct 2026) — the Ask page's full-source
  modal (complete document text, cited passage highlighted, source provenance)
  was extracted to a shared component (`frontend/src/components/SourceModal.tsx`)
  and rolled out to Draft, Research, and Agents: shared citation cards open it,
  markdown answers linkify `[doc:N]`/`[web:N]` markers into clickable chips, and
  Research evidence labels resolve to sources. Browser-verified PASS on all
  four surfaces (Draft card, Research card, Agents card + report chip, Ask chip
  regression).
- **Documentation set v1.0** (21 Oct 2026) — `docs/ARCHITECTURE.md` (full system
  architecture + AWS target topology), `docs/ADR.md` (ADR-0001…0018),
  rewritten `README.md`, and this changelog. Owner attribution: Jishan /
  Juris Vault AI Team.

### Added (documentation)
- **AWS WAF added to the shared estimate** (23 Oct 2026, owner direction) —
  the §12.6 estimate priced no WAF; line 14 now adds a Web ACL on the ALB
  (AWS Managed Core, Known Bad Inputs, Amazon IP Reputation, SQL Database
  rule sets, Bot Control Common, rate-based rule for the auth endpoints,
  20M requests/mo planning figure) at **$43.00/mo**, taking the estimate to
  **$2,058.78/mo · $24,705.36/12 mo**. Recorded in `docs/ARCHITECTURE.md`
  §12.6 and ADR-0016. Docs version bumped to 1.2; PDF regenerated. An
  updated shareable calculator estimate with the WAF line was also produced
  (link in §12.6); its WAF line shows $24.00/mo because the calculator
  cannot model Bot Control's subscription/request charges — the doc set
  keeps $43.00 as canonical (owner decision, 23 Oct 2026).
- **Shared AWS estimate recorded as a deployment alternative** (21 Oct 2026) —
  the AWS Pricing Calculator estimate shared with the AWS team on 19 Oct 2026
  ("My Estimate", Asia Pacific (Mumbai), **$2,015.78/mo · $24,189.36/12 mo**,
  EC2-centric: m7i-flex.4xlarge API · 2× Spot g4dn.xlarge GPU ingest ·
  t3a.xlarge SereneDB · Single-AZ db.t4g.small · 16 TB S3 corpus) is now
  documented in full in `docs/ARCHITECTURE.md` §12.6 (all 13 line items,
  verified to sum to the stated total) and referenced from ADR-0016 as an
  alternative under AWS-team verification — recorded whether or not it is
  adopted. Docs version bumped to 1.1; PDF regenerated.

### Fixed
- **Briefs listing page crash** (22 Oct 2026, JISHAN's report) — the Briefs
  page died instantly with "Cannot access '_' before initialization":
  `MattersPage` computed its search filter from `briefQuery` before that
  state was declared (use-before-declaration, introduced with the Oct 21
  search + pagination change). Backend and brief detail view were unaffected.
  Fixed by moving the declaration above the filter; audited the other
  paginated pages (Vault, Dashboard, Plans — all correctly ordered).
  Browser-verified PASS after rebuild: listing loads, search filters,
  General opens.
- **Chunk-id resolution in the source-document endpoint** (21 Oct 2026) —
  `Citation.chunk_id` is a vector-record UUID, not a document id; the endpoint
  now resolves chunk → record → document, which also repaired the older
  "Open in Interact" handoff that had silently passed the UUID.

---

## [0.1.0] — 2026-10-21

The first assembled, live-verified system. Built 19–21 Oct 2026: Rust backend
(RAG-Anything architecture port), React user app + admin Command Center,
billing, briefs, confidential vault, web research, and the full retrieval
stack. 70 workspace tests green; complete product sweep verified live.

### Added — product surfaces
- **Ask** with real SSE streaming (Status → Sources → Deltas → Done), live
  markdown, Stop, elapsed timer, citation cards before text, blocking fallback.
- **Source viewer modal** (Ask first) — full source document in-app with the
  cited passage highlighted (whitespace-normalized passage location with
  best-overlap fallback), served by `POST /api/v1/knowledge/source-document`
  with a per-URL fetch cache (SCI judgment PDF: 10.5s cold / 0.0s cached).
- **Clickable, legitimate web sources** — primary-source probes
  (`site:sci.gov.in`, `site:indiankanoon.org`, `site:indiacode.nic.in`,
  `site:legislative.gov.in`), authority tiers, two-wave fetching. Verified:
  electoral-bonds question returns the actual SC judgment PDF as source #1.
- **Briefs / Living Brief** — matter workspaces with hard-scoped retrieval
  (verified: no cross-brief leakage; grounded refusal on empty scope).
- **Interact** (summary/chronology/clauses/risks/chat per document) and
  **Draft** (notice, agreement, IRAC memo, petition, letter).
- **Research mode** — hypotheses → evidence → adjudication → verdict-first
  report, with per-hypothesis evidence and IN FAVOUR/AGAINST/OPEN verdicts.
- **Agents** — contract review (5 steps), due diligence (4), IRAC memo (4).
- **Confidential Vault** — Argon2id → AES-256-GCM encrypted documents,
  ciphertext-only at rest, in-memory key while unlocked, `[private:N]`
  citations, activity-log redaction. Verified: owner reads, other users get
  nothing, on-disk grep finds zero plaintext.
- **Clause, the assistant persona** — named AI presence with a living avatar,
  plus **Clause the glass pet**: a draggable floating companion (SVG
  expressions, blink loop, sleepy idle, page-aware greetings, sidebar toggle,
  persisted position, minimal size slider 60–184px). Faceless crystal body —
  the expression overlay is the only face (double-face fix, 21 Oct).
- **Admin Command Center** (`/admin`) — user management, corpus/vault,
  retrieval & models, billing, insights (14-day charts, plan mix, top
  questions), golden ruleset evaluation, hit-testing debugger, Verified
  Answers management.
- **Admin customization** — per-surface prompt editors (Ask, Interact, Draft,
  Research frame/adjudicate, Agents) prefilled with the real built-in prompts,
  default query mode, model selection, brand, custom sidebar tabs. Verified
  live (Hindi prompt override → Devanagari answer; bad model → 502 → revert).
- **Billing & subscriptions** — Free 50k · Basic ₹2,999/2M · Premium ₹9,999/10M
  tokens per 30-day period; real provider-usage metering; quota → HTTP 402;
  mock payments + YouPI-PG UPI (HMAC-SHA256 webhook). Verified end to end.
  *Caveat: YouPI-PG is self-described experimental software — compliance
  review required before real money (ADR-0013).*
- **Pagination + date filters** across Dashboard history, Vault, Briefs, and
  payment history. **History restore** everywhere (Ask threads with sources
  sidebar, drafts, research reports, workflow runs, interact sessions).
- **Docker deployment** — 4-stage Dockerfile, compose (+ optional SereneDB
  profile), `deploy.sh`, `DEPLOY.md`. *Authored and validated; first build on
  a Docker host still pending.*

### Added — retrieval & intelligence
- **Parent-child chunking** — ~220-char children matched, parent sections
  answered from; children in all retrieval stages, citations point at parents.
  Bench: dilution MRR 0.833 (child) vs 0.639 (parent-only).
- **BM25 hybrid leg + RRF fusion** — fused MRR 0.833 vs 0.815 vector-only,
  recall@3 1.0, no query regressed.
- **Parallel retrieval** — the three mode legs run concurrently (`tokio::join!`).
- **Semantic answer cache** — cosine ≥0.97, scope-keyed, corpus-fingerprint
  invalidation; verified live (repeat question answered in 0.45s).
- **Verified Answers (annotations)** — human-curated replies served before the
  cache at cosine ≥0.95 under identical scope/fingerprint rails; verified with
  paraphrase match and zero LLM calls.
- **Citation-integrity audit** — every cited marker checked against the exact
  excerpt shown to the model; unsupported markers stripped, receipt exposed
  (prod: 12 checked / 9 verified / 3 stripped).
- **Verdict-first web answers** — Verdict / Analysis / Caveats structure when
  web sources are blended; web Ask latency 159s → ~36s (concurrent fetch
  window, best-passage extraction).
- **Web leg rebuild** — DDG+Bing HTML search over plain HTTP (~3s), stealth
  Firefox fallback, pypdf judgment extraction, legal-authority tiering.
- **Gemini test bridge + isolated test instance (:3001)** — anonymous
  gemini-web2api (no user cookie; advised against and accepted), copied data
  dir, golden run 1/1 PASS; local bge-m3 embeddings sidecar removed the last
  Cloudflare dependency from the test stack.

### Changed
- **Reranker decision layer**: bge-reranker-v2-m3 local sidecar is the default
  (MRR 0.944 vs 0.815 no-rerank; LLM listwise judge kept optional). Qwen3 is
  the upgrade path; Jina weights rejected (CC BY-NC). Round-2 benches closed:
  mxbai (0.889) does not dethrone it; gte-multilingual and PaddleOCR entries
  unbenchable due to vendor-code crashes — recorded, not retried.
- **OCR is Surya-only** — Tesseract removed after the head-to-head (Surya tied
  or won everywhere, decisive on Hindi + tables); Docling fallback then also
  removed at the owner's direction.
- **Embeddings stay bge-m3** (1024-dim); improvement comes from the decision
  layer, not an embedding swap.
- **Frontend rebuilt** from the basic scaffold to the Harvey-derived design
  system (ivory `#fafaf9`, ink `#0f0e0d`, warm greys) as two Vite apps;
  "Assistant" renamed **Ask**; corpus counts removed from the Dashboard in
  favour of a plan/usage card.
- **Server runs the release binary** (debug→release swap completed 21 Oct).
- **Mode picker removed** from Ask (admin-set default `mix`); users never see
  the six LightRAG modes.

### Fixed
- **Cloudflare quota failure mode diagnosed** — free tier 10,000 neurons/day
  (reset 05:30 IST) surfaces as embedding 429s / LLM code 4006 and ~28s of
  heartbeats; streams now emit 1.6s heartbeat statuses (never a frozen line),
  429s surface a friendly retry message, and rerank discipline caps pool=12
  with 500-char excerpts and a 12s timeout.
- **Pet double-face** — baked-in face + SVG overlay rendered two faces; body
  regenerated faceless, cache-busted asset.
- **Sidebar source handoffs** — web cards now open the real document; private
  cards route to the Private Vault; doc cards resolve the true document id.

### Evaluated, not adopted
- **Dify** — license forbids multi-tenant SaaS operation without a commercial
  license; ideas mined instead (parent-child chunking, annotated replies,
  hit-testing — all three built natively). Zero code reuse.
- **Lexlegis MIRA IA** — functionality adopted, identity never (Purple Cow);
  their captured answer format showed polluted citations (an unrelated
  Karnataka case cited for the central holding) — the gap our citation audit
  closes.

---

## [0.0.1] — 2026-10-19/20 (pre-release build history)

- REA of harvey.ai (design system + IA) and lexlegis.ai (authenticated app);
  rea repo (morluto/rea v6.7.0) set up as the REA toolchain.
- Rust workspace created (common/auth/ingest/rag/server); RAG-Anything port
  with LightRAG's six query modes; SereneDB vector backend (docs-verified,
  live test gated on Docker availability).
- Auth (Argon2 + JWT + OIDC client), S3 ingest, first end-to-end query path,
  Hindi scanned-PDF OCR verification.

---

*Changelog discipline: entries are added when work ships, with verification
status stated. Roadmap items live in docs/ADR.md (Proposed records) — not
here. Nothing is recorded as done before it is verified.*
