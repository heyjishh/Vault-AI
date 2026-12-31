# Task 7 report: Case tabs inside Workspace

Status: DONE. One commit on `feat/case-management-phase1`
("feat(cases): case tabs inside Workspace — Overview fields, Hearings, Tasks, Parties"),
3 files, exact paths only.

## What was built

- `frontend/src/components/CaseTabs.tsx` (new): case UI in the existing
  visual language (MatterPage cards/inputs, `ui.tsx` EmptyState/Spinner/
  ConfirmDialog, `fmtIst` imported from CaseManagementPage — no new
  design system).
  - **Overview case-details form** (inside the existing Overview tab,
    under the KPI strip): case number, CNR, court, bench, case type,
    stage, filing date, responsible (Space-member select). Saved via
    matter PATCH with case fields only (null clears); never combined
    with a Space move.
  - **Hearings tab**: list (IST + weekday, purpose, court/bench,
    outcome, next date, Past tag), add/edit (date & time, purpose,
    court/bench override, outcome, next date), delete behind the
    shared typed-DELETE ConfirmDialog.
  - **Tasks tab**: list (kind dot/label — limitation red, deadline
    amber; overdue flagged; assignee email; completed stamp + note),
    add/edit (title, kind, due, priority, assignee), complete with an
    inline note (required for limitation, refused in UI with the
    server's wording; server remains authority), reopen. Limitation
    tasks show no delete button and their kind cannot be reclassified
    in the edit form.
  - **Parties tab**: list (name, role, advocate, contact), add/edit
    (role select: petitioner/respondent/accused/complainant/other),
    delete behind ConfirmDialog.
  - **Legacy spaceless matter**: Overview and all three tabs show the
    assign-a-Space prompt instead of forms (pick a Space you can edit,
    or create one; assignment is its own PATCH, case fields after).
    No case API calls are made for a spaceless matter.
  - **Viewer**: view-only note, Overview inputs disabled with no save
    button, no add/edit/delete/complete controls anywhere. Role is
    read from Space membership; the API gate stays the authority.
  - **Dates**: datetime-local/date inputs are read as IST wall time
    and stored UTC; every date input shows its weekday (and IST time)
    live under the field, and save toasts repeat the weekday
    ("Hearing saved — Tue, 5 Jan, 2027, 10:30 am IST"). Lists render
    IST with weekday via `fmtIst`.
- `frontend/src/components/MatterPage.tsx`: tabs become Overview,
  Hearings, Tasks, Parties, Documents, …; Overview receives the matter
  and renders `CaseOverview` (keyed by `updated_at` so the form
  re-seeds after save).
- `frontend/src/api/client.ts`: `casesApi` gains parties/hearings/tasks
  CRUD under `/matters/{id}/...` (+ `/parties|hearings|tasks/{id}`);
  `Party`/patch types live here (types.ts outside the task file list,
  same precedent as `PromptItem`); `mattersApi.update` patch type gains
  the case fields. Every casesApi call (including the Task 6
  list/reminders/calendar) now wraps `err(e)`, so server plain-reason
  errors (viewer 403, legacy 403, limitation 400) reach the user
  instead of generic axios text. Mutations invalidate matter, matters,
  cases, reminders, the three case lists and the timeline.

## Verification

- `cd frontend && npm run build` PASS (tsc + vite; only pre-existing
  chunk-size/config warnings).
- Rendered check DONE, not build-only: throwaway Postgres 16 in /tmp +
  migrations 001/002 + debug backend (mock providers) serving the
  production build; seeded via API (owner + viewer in a Space, case
  with fields, limitation task, legacy spaceless matter). Headless
  Chromium (CDP) drove the real UI — **21/21 checks passed**:
  case-details form prefilled with filing-weekday hint (Monday,
  5 Jan 2026); create hearing with live weekday hint + weekday toast,
  listed "Tue, 5 Jan, 2027, 10:30 am IST"; edit date (prefills IST
  wall time) to 12 Jan; add party; limitation task has no delete,
  completion without note refused, completion with note shown;
  legacy matter shows assign prompt on Overview and Hearings with no
  forms, assigning the Space unlocks Hearings; viewer sees case
  details disabled with view-only note and read-only
  Hearings/Tasks/Parties. Screenshots were taken during the run
  (/tmp, removed with the test rig).
- Test server/Chromium/Postgres stopped and /tmp data removed.

## Concerns

- Demo mode (`VITE_DEMO_MODE`) has no case-endpoint adapter (same as
  Task 6): tabs show the plain error empty-state there; demo.ts was
  outside Task 7's file list.
- `client_id` is not exposed in the form (client records are Phase 2);
  hearing `order_document_id` has no picker yet (order extraction is
  Phase 4) — both fields remain API-only for now.
- Task priority vocabulary (low/normal/high) is a UI choice; the
  backend stores it as a free string.
- The assign-a-Space prompt is shown to any signed-in user who can
  open a legacy matter, matching the pre-existing legacy
  visible/editable-to-all-authenticated behaviour; the server gate
  decides. Closing that hole is a backend policy call, not this task.

## Fix round 1 (review findings)

Status: DONE. Fixes on top of 50711d3, 2 files, exact paths only.

1. **Hearing next_date dead end** (`CaseTabs.tsx` HearingsTab save):
   after the hearing saves, a future `next_date` now creates the
   corresponding hearing record (purpose carried, default "Hearing";
   court/bench carried) unless a fresh hearings list already has a
   record at that instant — re-editing/re-saving does not duplicate.
   Toast: "Hearing saved — next hearing added Tue, 12 Jan, 2027,
   10:30 am IST". If the follow-up creation fails, the mutation
   throws: error toast only, form stays open, lists invalidated, no
   success claimed.
2. **Viewer write control** (`MatterPage.tsx` StatusSelect): role
   resolved via the existing `useCaseAccess` (now exported from
   CaseTabs); select disabled for Space viewers with a view-only
   title. Owner/editor and legacy spaceless behaviour unchanged.
3. **Task reopen** (`CaseTabs.tsx` TasksTab): reopen patches only
   `{status:'open'}` — `completion_note` omitted, so the server
   leaves the limitation evidence untouched. The note stays visible
   on the reopened task as "Previously completed — …".

Verification:
- `cd frontend && npm run build` PASS (only pre-existing warnings).
- Rendered check: throwaway Postgres 16 (/tmp, migrations 001/002) +
  debug backend (mock providers) + production build + headless
  Chromium (CDP), seeded owner + viewer in a Space, past hearing,
  completed limitation task. **13/13 checks passed**: owner status
  select enabled; record outcome + next date 2027-01-12 10:30 IST →
  weekday hint, toast "next hearing added Tue, 12 Jan, 2027,
  10:30 am IST", API hearings = 2 with purpose carried; re-edit +
  re-save → still 2 (no duplicate); limitation note visible before
  and after reopen ("Previously completed"), API task open with note
  preserved; viewer Overview has no enabled write control in the
  matter page (status select disabled; the only enabled select on
  screen is the sidebar "Working in" workspace switcher, which is
  navigation), viewer Hearings has no add/edit/delete.
- Test rig stopped and /tmp data removed.

Concerns:
- Next-hearing creation failure path is code-reviewed (mutation
  onError → error toast, no success toast, form stays open for
  retry; dedup check makes retry safe) but was not fault-injected
  in the rendered run.
- Duplicate guard is instant-equality against a fresh list; two
  simultaneous saves from different clients could still race — same
  exposure as every other create in this UI, server has no unique
  constraint on (matter_id, hearing_at).
- Viewer scope is the finding's control (status select) plus the
  already-read-only case tabs; pre-existing non-case tabs
  (Documents/Notes/Alerts) were not touched.

## Fix round 2 — hearing-save retry duplicate

Finding: adding a hearing with a future `next_date` whose follow-up
next-hearing create failed left the form in add mode; retrying
re-created the original hearing (dedup guard covered only the
`next_date` instant).

Fix (`CaseTabs.tsx` HearingsTab save): the next-hearing block is
wrapped in try/catch. On failure it calls `setEditing(saved.id)` +
`setAdding(false)` before throwing, so the form flips add → edit and
a retry PATCHes the already-persisted hearing instead of POSTing a
duplicate; the thrown message reads "Hearing saved, but the next
hearing could not be added: … — press Save again to retry." Edit
path unchanged in behaviour (saved.id is already the editing id;
same clearer toast).

Verification:
- `cd frontend && npm run build` PASS (only pre-existing warnings).
- Rendered fault injection: throwaway harness mounting HearingsTab
  alone against a mock API (headless Chromium, CDP) that 500s the
  next-hearing POST once. Add hearing 2027-02-01 + next date
  2027-03-01 → error toast "Hearing saved, but the next hearing
  could not be added: … press Save again to retry.", form title
  flipped to "Edit hearing"; retry → success toast "next hearing
  added Mon, 1 Mar, 2027, 10:30 am IST", form closed. Request log:
  POST original, POST next (500), PATCH /hearings/h1 (retry),
  POST next (201) — final state exactly 2 hearings, 1 at the
  original instant, no duplicate. Harness and /tmp data removed.

Concerns:
- None new. The injected 500 surfaced as axios's generic "Request
  failed with status code 500" in the toast (pre-existing `err()`
  behaviour for all API errors, untouched).
