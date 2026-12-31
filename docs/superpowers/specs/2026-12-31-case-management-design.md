# Case Management (Full Practice Management in Workspace) — Design

Date: 2026-12-31
Status: approved by JISHAN 2026-12-31
Decision recorded: full practice management, built inside Workspace
(approach A). No separate Case container.

## Intent

Advocates run their actual practice inside Juris Vault AI: cases,
hearings, deadlines, clients, team, fees and documents in one place,
with Knowledge, Intelligence, Draft and Vault already scoped to the
same Workspace. The diary/spreadsheet outside the product goes away.

## Current state (verified in repo, 2026-12-31)

- Workspace = `Matter` (`crates/server/src/matters.rs`): title, client
  (free text), kind, status, notes, document_ids, space_id, owner.
  Persisted via Postgres writer with JSON fallback.
- Spaces (`crates/server/src/spaces.rs`): owner/editor/viewer roles,
  membership enforced on matters, documents, scoped Ask and Draft.
  Legacy matters with `space_id = None` are visible to every
  authenticated user.
- Alerts (`crates/server/src/alerts.rs`): owner-scoped case/query
  watches with hits.
- Billing (`crates/server/src/billing.rs`) is Juris Vault's own
  subscription billing. It is not client invoicing and stays separate.
- Missing: case number/CNR, court/bench, parties, hearings, tasks,
  deadlines, client records, assignment, fees/invoices, calendar.

## Goals

1. One Workspace per case/matter holds everything: court details,
   parties, hearings, tasks, deadlines, documents, research, drafts,
   fees and activity.
2. Never miss a date: next hearing and limitation/deadline dates are
   first-class, listed across all cases, with reminders.
3. Practice view: today's hearings, overdue tasks, outstanding fees,
   per-client and per-team-member workload.
4. Ponytail rule: reuse Matter, Spaces, Alerts, Activity, Vault.
   New tables only for genuinely new records.

## Non-goals (v1)

- GST/accounting suite, payroll, trust accounting.
- Automatic e-filing or court-portal filing.
- Client-facing portal login (client updates are sent out, clients do
  not log in).
- Replacing subscription billing.

## Approaches considered

- A. Extend Workspace (chosen): case fields on Matter plus child
  records. Reuses documents, memory, alerts, permissions.
- B. Separate Case module linked to Workspace (rejected): two
  containers per matter, duplicate lists and permissions forever.
- C. Full practice management as a separate product area (rejected as
  a container; its feature set is adopted inside A, phased).

## Design

### Navigation

New nav item "Case Management" beside Workspaces. It is a practice
view over the same Workspaces, not a second copy: tabs for Cases,
Calendar, Tasks, Clients, Fees, Reports. Opening a case opens its
Workspace with new tabs: Overview, Hearings, Tasks, Parties,
Documents (existing), Fees, Activity (existing).

### Data model (Postgres, following existing store pattern)

Extend `matters` with nullable case fields (non-case workspaces keep
working unchanged): case_number, cnr, court, bench, case_type,
stage, filing_date, next_hearing_at (derived, see below),
client_id (nullable FK), responsible_user_id.

New child tables, each with id, matter_id, space_id denormalised for
permission checks, created_by, timestamps:

- `clients`: name, kind (individual/company), email, phone, address,
  notes. One client, many matters. Matter.client free text migrates
  to a client record on first edit; old text kept until then.
- `case_parties`: name, role (petitioner/respondent/accused/
  complainant/other), advocate, contact. 
- `hearings`: date/time (IST), court/bench override, purpose,
  outcome, next_date, order_document_id (nullable Vault doc).
  `matters.next_hearing_at` is derived from the earliest future
  hearing, never typed by hand.
- `case_tasks`: title, due_at, assignee_user_id, status
  (open/done), priority, kind (task/deadline/limitation). Limitation
  tasks are visually distinct and cannot be silently deleted, only
  completed with a note.
- `fee_entries`: kind (fee/expense/time), amount_paise, description,
  entry_date, billable, invoice_id nullable.
- `client_invoices`: number, client_id, matter_id nullable,
  amount_paise, tax_paise, status (draft/sent/paid/overdue/void),
  issued_on, due_on, pdf_document_id nullable.
- `client_payments`: invoice_id, amount_paise, paid_on, method,
  reference.

Money is integer paise everywhere. Dates stored UTC, displayed
Asia/Kolkata. No dummy/placeholder rows, ever (standing rule).

### Permissions

Space roles govern everything: viewer reads, editor writes case
records, owner manages members and deletes. A case with no Space
must be assigned one before case features unlock, closing the legacy
visible-to-everyone hole for case data (client, fees, parties are
never world-visible). Fees tab additionally requires owner or editor
role explicitly granted fee access (owner by default).

### Reminders and alerts

Reuse Alerts store pattern: reminder rules per hearing/task
(7d/1d/morning-of defaults), in-app notification list first,
email/WhatsApp as a later phase behind explicit opt-in. Existing
case/query watches link to the matter they watch.

### AI hooks (existing modules, case-scoped)

- Clause answers "what is listed tomorrow" from hearings/tasks.
- Order upload: extract outcome and next date, propose a hearing
  record for one-tap confirm. Never auto-write a date unconfirmed.
- Draft and Knowledge already scope to the Workspace; case fields
  (parties, court, stage) join the grounding context.

### Phases (each ships and is usable alone)

1. **Case core**: case fields, parties, hearings, tasks/deadlines,
   Cases list, Calendar, reminders in-app, search/filter by court,
   stage, next date, responsible person.
2. **Clients and team**: client records, contacts, assignment,
   workload view, activity on every case change.
3. **Money**: fee/expense/time entries, invoices (PDF via existing
   export path), payments, outstanding dashboard, CSV export.
4. **Intelligence**: CNR/case-number lookup and order sync where a
   legitimate source exists, order-to-next-date extraction, client
   update messages, practice reports.

### Risks and rules

- A wrong hearing date is the worst failure. Dates are entered or
  confirmed by a human, displayed with weekday, and every change is
  in Activity with old and new value.
- Confidentiality: case data inherits Space membership; no corpus
  document ever appears in a case (standing corpus/Vault boundary).
- Migration: existing Workspaces open unchanged; case fields empty
  until filled. No forced conversion.
- Prod safety: schema additions are additive only; no deploys during
  long admin backfills (standing rule).

## Success

An advocate's morning starts on Case Management: today's hearings,
overdue tasks, deadlines this week, fees outstanding — and every
case opens into the Workspace where its documents, research and
drafts already live.

## Defaults chosen (correct any of these)

- Solo advocate and small firm first; Space = firm/chamber.
- Indian courts first: CNR, court/bench, stage vocabulary Indian.
- In-app reminders in phase 1; email/WhatsApp later, opt-in.
- Invoice PDF and CSV in phase 3; no GST filing integration.
