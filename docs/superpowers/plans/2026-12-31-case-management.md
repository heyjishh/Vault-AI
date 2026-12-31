# Case Management Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Full practice management inside Workspace: cases, hearings, tasks/deadlines, clients, team, fees/invoices and calendar, phased so each phase ships alone.

**Architecture:** Extend the existing `Matter` (Workspace) with nullable case fields and child records in new Postgres tables, following the existing store pattern (in-memory store, Postgres writer, JSON fallback). Spaces roles govern all case data. Frontend adds one nav view, Case Management, over the same matters; a case opens into its Workspace with case tabs.

**Tech Stack:** Rust (axum, serde, chrono) in `crates/server`, Postgres (RDS) via existing `DbWriterHandle`, React + TypeScript + Vite in `frontend/`.

**Spec:** `docs/superpowers/specs/2026-12-31-case-management-design.md` (approved by JISHAN 2026-12-31)

## Global Constraints

- Ponytail mandatory: reuse Matter, Spaces, Alerts, Activity, Vault, exports. No new container, no new dependency without a named reason.
- Never `git add -A` in legal-rag. Stage by exact path only.
- No dummy/placeholder data stored, ever. Empty states are empty.
- Corpus documents never appear in a case or Vault; only user uploads.
- Money is integer paise. Dates stored UTC, displayed Asia/Kolkata with weekday.
- A hearing/deadline date is entered or confirmed by a human; AI may only propose.
- Case data requires a Space; legacy `space_id = None` matters get no case features until assigned.
- Schema changes additive only. No deploys during long admin backfills.
- Terminology: Workspace / Living Workspace, Knowledge, Intelligence, Draft, Knowledge Graph. Internal code keeps `matter`.
- Tests first per task (superpowers:test-driven-development). Backend: `cargo test -p legal-rag-server <name>`. Frontend gate: `cd frontend && npm run build`.

## Review Focus

- Hearing edited to a past date or across DST/timezone boundary: stored UTC, shown IST with weekday, change logged in Activity with old and new value.
- Legacy matter with `space_id = None`: case endpoints return 403 with a plain reason, never leak case data to all authenticated users.
- Limitation task deletion: refused; completion requires a note.
- Invoice totals: fee entries, tax and payments in paise; overpayment and void-after-payment are rejected, not silently absorbed.
- Order extraction proposing a wrong next date: proposal only, one-tap confirm, nothing written before confirm.

---

## Phase 1 — Case core

### Task 1: Case fields on Matter + schema

**Files:**
- Create: `migrations/002_case_management.sql`
- Modify: `crates/server/src/matters.rs`, `crates/server/src/db_sql.rs`, `crates/server/src/db_migrate.rs`
- Modify: `frontend/src/api/types.ts`
- Test: `crates/server/src/matters.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces: `Matter` gains `case_number: Option<String>`, `cnr: Option<String>`, `court: Option<String>`, `bench: Option<String>`, `case_type: Option<String>`, `stage: Option<String>`, `filing_date: Option<DateTime<Utc>>`, `client_id: Option<String>`, `responsible_user_id: Option<String>`, all `#[serde(default)]`. Old JSON and old rows load unchanged.

- [ ] Step 1: Write failing test `matter_without_case_fields_loads` (deserialize pre-change JSON, assert fields are `None`) and `matter_case_fields_round_trip`.
- [ ] Step 2: Run `cargo test -p legal-rag-server matter_` — expect FAIL (fields missing).
- [ ] Step 3: Add fields, additive `ALTER TABLE matters ADD COLUMN IF NOT EXISTS ...` plus child tables from the spec (`clients`, `case_parties`, `hearings`, `case_tasks`, `fee_entries`, `client_invoices`, `client_payments`) in migration 002 and the boot migrator; extend `upsert_matter`; mirror fields in `types.ts`.
- [ ] Step 4: Run the tests — expect PASS. Run `cd frontend && npm run build` — expect PASS.
- [ ] Step 5: Commit exact paths: `git add migrations/002_case_management.sql crates/server/src/matters.rs crates/server/src/db_sql.rs crates/server/src/db_migrate.rs frontend/src/api/types.ts && git commit -m "feat(case): case fields on matter + practice schema" -- <same paths>`

### Task 2: Case records store (parties, hearings, tasks)

**Files:**
- Create: `crates/server/src/cases.rs`
- Modify: `crates/server/src/lib.rs`, `crates/server/src/state.rs`, `crates/server/src/main.rs`, `crates/server/src/db_sql.rs`
- Test: `crates/server/src/cases.rs`

**Interfaces:**
- Produces: `Party`, `Hearing`, `CaseTask` structs per spec; `CaseStore` with `list_parties(matter_id)`, `upsert_party`, `delete_party`, same trio for hearings and tasks, and `next_hearing(matter_id, now) -> Option<Hearing>` (earliest future hearing). Persistence mirrors `MatterStore` (Postgres writer, JSON fallback).

- [ ] Step 1: Failing tests: `next_hearing_picks_earliest_future`, `limitation_task_delete_refused`, `task_completion_requires_note_for_limitation`.
- [ ] Step 2: Run `cargo test -p legal-rag-server cases::` — expect FAIL.
- [ ] Step 3: Implement store and rules; wire into `AppState` as `cases: Arc<CaseStore>`; load/restore/attach DB in `main.rs` beside matters.
- [ ] Step 4: Tests PASS.
- [ ] Step 5: Commit exact paths.

### Task 3: Permission gate for case data

**Files:**
- Modify: `crates/server/src/spaces.rs` (helper only), `crates/server/src/routes/matters.rs`
- Test: `crates/server/src/spaces.rs`

**Interfaces:**
- Produces: `case_access(spaces, matter, user_id) -> Result<Role, CaseAccessError>` where `None` space or non-member is an error, viewer is read-only, editor/owner may write.

- [ ] Step 1: Failing tests: `legacy_matter_without_space_denied`, `viewer_cannot_write_case`, `editor_can_write_case`.
- [ ] Step 2: Run tests — FAIL. Step 3: implement helper reusing `Space::role_of` and `role_can_edit`. Step 4: PASS. Step 5: Commit.

### Task 4: Case API routes

**Files:**
- Create: `crates/server/src/routes/cases.rs`
- Modify: `crates/server/src/routes/mod.rs`
- Test: route handler tests in `crates/server/src/routes/cases.rs`

**Interfaces:**
- Produces: `GET/POST /api/v1/matters/{id}/parties`, `PATCH/DELETE /api/v1/parties/{id}`, same shape for `hearings` and `tasks`; `GET /api/v1/cases` (practice list: matters with case fields, next hearing, open task count; filters `court`, `stage`, `responsible`, `due_before`); `GET /api/v1/cases/calendar?from=&to=` (hearings + due tasks). Every handler runs Task 3's gate and writes Activity on change.

- [ ] Step 1: Failing tests for gate denial, hearing create deriving next hearing, calendar range.
- [ ] Step 2: FAIL. Step 3: implement handlers following `routes/alerts.rs` shape; register routes beside matters routes. Step 4: PASS. Step 5: Commit.

### Task 5: Reminders

**Files:**
- Modify: `crates/server/src/alerts.rs`, `crates/server/src/routes/cases.rs`
- Test: `crates/server/src/alerts.rs`

**Interfaces:**
- Produces: `due_reminders(store, now) -> Vec<Reminder>` for hearings/tasks at 7d/1d/morning-of (IST), deduplicated per record per rule; `GET /api/v1/cases/reminders`.

- [ ] Step 1: Failing tests `reminder_fires_once_per_rule`, `morning_of_uses_ist`. Step 2: FAIL. Step 3: implement on the alerts pattern, in-app only. Step 4: PASS. Step 5: Commit.

### Task 6: Case Management nav + Cases list

**Files:**
- Create: `frontend/src/components/CaseManagementPage.tsx`
- Modify: `frontend/src/components/AppShell.tsx` (`View` union, `NAV`, render switch), `frontend/src/api/client.ts`, `frontend/src/api/types.ts`

**Interfaces:**
- Consumes: `GET /api/v1/cases`, `GET /api/v1/cases/reminders`.
- Produces: nav item "Case Management"; Cases tab table (case, court, stage, next hearing with weekday, open tasks, responsible) with filters; row opens the Workspace via existing `openMatter`.

- [ ] Step 1: Add API client methods and types. Step 2: Build page reusing `MattersPage` table patterns and `ui.tsx` primitives. Step 3: `npm run build` PASS; manual check on test instance: list, filter, open case, empty state. Step 4: Commit exact paths.

### Task 7: Case tabs inside Workspace

**Files:**
- Create: `frontend/src/components/CaseTabs.tsx`
- Modify: `frontend/src/components/MatterPage.tsx`, `frontend/src/api/client.ts`

**Interfaces:**
- Consumes: Task 4 endpoints. Produces: Overview (case fields form), Hearings (list + add/edit with outcome and next date), Tasks (list + add/complete), Parties (list + add/edit) tabs inside the Workspace; legacy matter without Space shows the assign-a-Space prompt instead of forms.

- [ ] Step 1: Build tabs against the API; date inputs show weekday on save. Step 2: `npm run build` PASS; manual matrix: create hearing, edit date, complete limitation task with note, viewer cannot edit. Step 3: Commit.

### Task 8: Calendar, Tasks view, dashboard widget

**Files:**
- Modify: `frontend/src/components/CaseManagementPage.tsx`, `frontend/src/components/DashboardPage.tsx`

**Interfaces:**
- Consumes: `GET /api/v1/cases/calendar`, reminders. Produces: Calendar tab (month + list), Tasks tab across cases (overdue first), Dashboard widget: today's hearings, overdue tasks, deadlines this week.

- [ ] Step 1: Build views. Step 2: Build PASS; manual check with seeded-by-hand test data on the test instance only. Step 3: Commit. **Phase 1 gate: full authenticated matrix on test instance, then deploy per standing rules.**

## Phase 2 — Clients and team

### Task 9: Clients store + API

**Files:**
- Modify: `crates/server/src/cases.rs`, `crates/server/src/routes/cases.rs`, `crates/server/src/routes/mod.rs`, `crates/server/src/db_sql.rs`
- Test: `crates/server/src/cases.rs`

**Interfaces:**
- Produces: `Client` struct per spec; `GET/POST /api/v1/clients`, `GET/PATCH/DELETE /api/v1/clients/{id}` (delete refused while matters link to it); matter `client_id` settable via existing matter PATCH.

- [ ] Failing tests first (`client_delete_refused_when_linked`), implement, PASS, commit.

### Task 10: Clients UI + matter linking

**Files:**
- Modify: `frontend/src/components/CaseManagementPage.tsx`, `frontend/src/components/CaseTabs.tsx`, `frontend/src/api/client.ts`, `frontend/src/api/types.ts`

- [ ] Clients tab (list, create, edit, linked cases); Overview tab client picker replaces free text on first edit, old text shown until then. Build PASS, manual check, commit.

### Task 11: Assignment and workload

**Files:**
- Modify: `crates/server/src/routes/cases.rs`, `frontend/src/components/CaseManagementPage.tsx`

**Interfaces:**
- Produces: `responsible_user_id` on matter and `assignee_user_id` on tasks settable from Space members only; `GET /api/v1/cases/workload` (per member: open cases, hearings this week, overdue tasks).

- [ ] Failing test `assignee_must_be_space_member` first; implement API + workload tab; build PASS; commit. **Phase 2 gate: authenticated matrix, deploy.**

## Phase 3 — Money

### Task 12: Fee entries API

**Files:**
- Modify: `crates/server/src/cases.rs`, `crates/server/src/routes/cases.rs`, `crates/server/src/db_sql.rs`
- Test: `crates/server/src/cases.rs`

**Interfaces:**
- Produces: `FeeEntry` (kind fee/expense/time, `amount_paise: i64`); CRUD under `/api/v1/matters/{id}/fees`; fee access = Space owner or editor with fee grant, checked in the Task 3 gate.

- [ ] Failing tests (`viewer_cannot_read_fees`, `negative_amount_rejected`); implement; PASS; commit.

### Task 13: Invoices and payments API

**Files:**
- Modify: `crates/server/src/cases.rs`, `crates/server/src/routes/cases.rs`
- Test: `crates/server/src/cases.rs`

**Interfaces:**
- Produces: `ClientInvoice`, `ClientPayment` per spec; invoice total derived from linked fee entries + tax; status transitions draft→sent→paid/overdue, void only before payment; `GET /api/v1/cases/outstanding`.

- [ ] Failing tests (`overpayment_rejected`, `void_after_payment_rejected`, `invoice_total_in_paise`); implement; PASS; commit.

### Task 14: Fees UI, invoice PDF, CSV export

**Files:**
- Modify: `frontend/src/components/CaseManagementPage.tsx`, `frontend/src/components/CaseTabs.tsx`, `frontend/src/api/client.ts`
- Reuse: existing exports path (`crates/server/src/exports.rs`) for PDF/CSV.

- [ ] Fees tab per case and practice-wide outstanding view; invoice create/send/record payment; PDF and CSV download. Build PASS; manual money matrix with exact paise totals; commit. **Phase 3 gate: authenticated matrix, deploy.**

## Phase 4 — Intelligence

### Task 15: Order upload proposes next date

**Files:**
- Modify: `crates/server/src/routes/cases.rs`, `frontend/src/components/CaseTabs.tsx`

**Interfaces:**
- Produces: `POST /api/v1/matters/{id}/hearings/propose-from-order` returning a proposal (outcome, next date, confidence, source document) and writing nothing; confirm uses the Task 4 hearing create.

- [ ] Failing test `proposal_writes_nothing`; implement extraction over the existing document pipeline; UI confirm/edit/discard; PASS; commit.

### Task 16: CNR lookup (spike-gated)

**Files:**
- Create: `docs/superpowers/specs/cnr-source-spike.md` first.

- [ ] Spike: identify a legitimate CNR/case-status source and its terms; report before building. Build only on JISHAN's go-ahead after the spike. No scraping route that breaks a portal's terms or a captcha wall.

### Task 17: Client updates and practice reports

**Files:**
- Modify: `crates/server/src/routes/cases.rs`, `frontend/src/components/CaseManagementPage.tsx`

- [ ] One-tap client update draft from hearing outcome (sent by the advocate, no client login); Reports tab: cases by stage/court, hearings per month, fees billed vs collected. Build PASS; commit.

### Task 18: Hardening and release verification

- [ ] Full backend test suite, frontend build, authenticated prod matrix per phase feature (case create, hearing, reminder, client, invoice, payment, permission denials), rendered-page check, counts-first receipt. Deploy only outside backfill windows, per standing prod rules.

## Execution notes

- Each phase is independently shippable; do not start a phase's UI before its API tests pass.
- Every task commits by exact path. Nothing is pushed or deployed without JISHAN's word.
- If a task grows beyond its file list, stop and re-plan that task before writing code.
