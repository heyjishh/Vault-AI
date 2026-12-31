# Ponytail review — Case Management Phases 2–4

Branch `feat/case-management-phases-2-4` (HEAD `935c079`) vs `origin/main`
(merge-base diff, 34 files, +7,420/−110; branch is also 10 commits behind
`origin/main`, all deploy/docs merges — rebase before merge). Read-only
review; no code changed. Load assumed: one server process (the in-memory
stores and the case mutation lock only work inside one process), one
practice with a few Spaces. Frontend tests pass (23/23); no cargo
toolchain in this VM, so Rust tests were read, not run.

What this change does: it adds Space-scoped clients linked to matters,
per-member workload, fee entries / invoices / payments in exact integer
paise behind an owner-or-granted-editor fee gate, invoice PDF/CSV export
and an Outstanding view, a propose-next-date-from-order flow (human
confirms), CNR shape-check + manual eCourts status import, a client-update
draft, and practice reports. The money core is sound: amounts are derived
server-side, time/tax rounding is exact half-up integer math, overpayment
and void-after-payment are refused, invoice+fee-link and payment+status
land in one acked DB batch, and the fee/client permission gates (including
no admin bypass and revoke-vs-write locking) hold up on reading.

## Must fix

1. **Confirming a proposal hides the next hearing** (`frontend/src/components/CaseTabs.tsx:L540-545`, `L554-560`)
   - **What this is:** Confirm/Edit creates a hearing at the proposed next date and puts the order's outcome on that future hearing.
   - **Problem:** Every "next hearing" reader treats a hearing with an outcome as already held: practice list (`crates/server/src/routes/cases.rs:L2034`), calendar (`L2144`), workload (`L2524`), reminders (`crates/server/src/alerts.rs:L334`). So the confirmed hearing never shows as next, gets no reminder, and is missing from the calendar — the exact failure this feature exists to prevent.
   - **Fix:** Create the future hearing with `outcome: null` (keep the outcome only in the proposal display, or attach it to a past hearing record for the order date). Add a test: confirm a proposal, then assert the case list shows it as `next_hearing_at`.
   - **If we skip it:** Users confirm, see a success toast, and still miss the hearing.

2. **Order-text scan panics on non-ASCII text** (`crates/server/src/routes/cases.rs:L909`, `L978-979`)
   - **What this is:** The deterministic date scan slices strings by byte offsets: a 90-byte window before each date, and the first 3 bytes of every word to test for a month name.
   - **Problem:** Order text is untrusted. A word like `éé` (or Hindi text, common in Indian orders) makes `&t[..3]` cut a multi-byte character in half, and the 90-byte window can do the same. Both panic the request instead of returning a proposal.
   - **Fix:** Slice on character boundaries only (`floor_char_boundary`, or compare `t.get(..3)`), and search the keyword window in the original text with boundary-safe offsets. Add a test with Hindi/é text before a date.
   - **If we skip it:** Propose-from-order crashes on exactly the regional-language orders it will meet in production.

3. **An invoice is "overdue" from the first minute of its due date** (`frontend/src/components/FeesTab.tsx:L139`, `crates/server/src/cases.rs:L1193-1197`, `L1460-1462`)
   - **What this is:** The due date picked in the UI is stored as IST midnight at the *start* of that day, and overdue is derived as `due_on < now`.
   - **Problem:** Due 12 Mar means overdue at 00:01 IST on 12 Mar, a full day early, in Outstanding, reports and the Fees tab. Related: sending a draft whose due date already passed stamps `issued_on = now` after the due date, because the due-before-issued check runs before that stamp is applied — the invoice is born overdue with issued after due.
   - **Fix:** Compare IST calendar days in `effective_status` (overdue only when today's IST date is after the due IST date), and re-check due ≥ issued after stamping `issued_on` on send. Add a due-day boundary test.
   - **If we skip it:** Clients get chased a day early and the overdue figures are wrong every due date.

4. **Fee-only cases vanish from the practice list, workload and reports** (`crates/server/src/routes/cases.rs:L2023-2025`, `L2352-2360`, `L2507-2516`)
   - **What this is:** These three views decide "is this a case" from case fields or party/hearing/task records only. The store's own `has_records` also counts fee entries and invoices, but the routes re-implemented a smaller version three times.
   - **Problem:** A matter with only fee entries (no client link, no case fields — easy via the Fees tab on a plain workspace) plus a sent invoice is invisible in Cases and Workload, excluded from report case counts, and its invoice is excluded from billed/collected — while Outstanding shows the same invoice as owed. Reports and Outstanding disagree on money owed. The Reports tab also hides the fees block entirely when `total_cases` is 0.
   - **Fix:** Use one shared definition (the store's, including fees/invoices) in all three routes. Add a fee-only-matter test for reports vs outstanding.
   - **If we skip it:** Billed/collected understate by whole invoices, silently.

5. **CSV export allows spreadsheet formula injection** (`crates/server/src/routes/cases.rs:L1726-1734`, `L1782-1817`)
   - **What this is:** `csv_field` quotes commas/quotes/newlines but passes through cells starting with `=`, `+`, `-` or `@`.
   - **Problem:** A fee description, client name, payment method or reference like `=HYPERLINK("http://evil","click")` becomes a live formula when the exported CSV is opened in Excel/Sheets. Descriptions are typed by any fee-granted editor; the person opening the export is often the owner or an accountant.
   - **Fix:** Prefix a single quote (or tab) to any cell whose first character is one of `= + - @ \t \r`. One helper change plus a test.
   - **If we skip it:** A routine invoice export can run attacker-chosen formulas on the opener's machine.

6. **Money has no upper bound, and the sums overflow** (`crates/server/src/cases.rs:L1042-1044`, `L150-152`; `crates/server/src/routes/cases.rs:L1930-1935`, `L2385-2395`; `frontend/src/lib/fees.ts:L22-23`)
   - **What this is:** A fee/expense amount only has to be non-negative; time-entry rate is uncapped too. Invoice totals are checked, but outstanding/report totals are plain `i64` sums, and the frontend throws on any paise value that is not a safe JS integer.
   - **Problem:** One API-created fee of, say, 9×10¹⁸ paise makes the Fees tab crash on render (`formatPaise` throws), and two large sent invoices overflow the outstanding/report sums (panic in debug, wrap to a negative total in release).
   - **Fix:** Cap a single amount at a sane exact bound (e.g. ≤ 9×10¹⁵ paise, inside JS safe integers) in the store, and use checked/`i128` sums for the aggregates. Add a boundary test just above the cap.
   - **If we skip it:** One typo'd or hostile amount breaks the money screens and can flip totals negative.

7. **A sent invoice's exported document changes after the fact** (`crates/server/src/cases.rs:L1062-1075`; `crates/server/src/routes/cases.rs:L1345-1378`, `L1769-1770`)
   - **What this is:** Export renders fresh from live records: current client name, current matter title, current fee descriptions. An invoiced fee entry's description stays editable even after the invoice is sent/paid, and voiding releases the fee entries.
   - **Problem:** Rename the client or edit a line description after sending and the re-exported PDF/CSV no longer matches what the client was sent. Export a void invoice and it shows subtotal/tax/total with zero line items, because its fees were released.
   - **Fix:** Freeze what was sent: lock fee descriptions once the invoice leaves draft (draft edits stay free), snapshot client name (and line descriptions, or keep void's links readable) on send. At minimum, lock descriptions for sent/paid and label void exports with their released lines.
   - **If we skip it:** The invoice on file and the invoice the client holds can differ — an accounting and dispute problem.

8. **CNR import is two writes, and stamps "manual eCourts check" even with no CNR** (`crates/server/src/routes/cases.rs:L2194-2263`)
   - **What this is:** Import first updates the matter (stage + source/checked-at/by stamp), then creates the next-hearing record as a separate write. It never checks the matter actually has a CNR.
   - **Problem:** If the hearing write fails (storage error), the matter already claims a fresh manual eCourts check and a new stage, with no hearing — a half-import the user is told failed. Separately, importing on a matter with no CNR (the form is shown regardless) stamps `manual-ecourts` for a check that cannot have happened; a past "next hearing", a future "last order date", or next-before-last-order are all accepted, and re-importing the same day at a different time duplicates the hearing while an existing *held* hearing at that instant suppresses the new one.
   - **Fix:** Require a CNR on the matter, sanity-check the two dates against each other and today, dedupe by IST day, and write hearing first or both in one batch so a failure leaves no stamp. Add a partial-failure test.
   - **If we skip it:** The audit stamp — the whole point of manual import — can assert a check that never happened or half-landed.

## Should fix

9. **Another editor cannot edit a hearing that has an order attached** (`frontend/src/components/CaseTabs.tsx:L490`, `L623`; `crates/server/src/routes/cases.rs:L738-741`)
   - **What this is:** The edit form re-sends the existing `order_document_id`, and the server re-checks that the *editor* can see that document.
   - **Problem:** Editor A attaches their own uploaded order (not filed into the Space matter, so not shared). Editor B opens the hearing, changes only the purpose, saves — and gets "document not found", because the unchanged attachment is re-validated against B. B can never edit that hearing.
   - **Fix:** Only run `check_order_document` when the id actually changes (compare with the stored hearing first); the frontend can also omit an unchanged id.
   - **If we skip it:** Hearings become uneditable by the rest of the team, with a misleading error.

10. **Client link can be changed or removed under existing invoices; renames leave stale names** (`crates/server/src/routes/matters.rs:L774-793`; `crates/server/src/routes/cases.rs:L523-569`; `frontend/src/lib/clientUpdate.ts:L39`)
    - **What this is:** Matter PATCH validates the new client is in the Space, but not that existing invoices on the matter were billed to someone else. Renaming a client updates only the client record.
    - **Problem:** Bill client A, then relink the matter to client B (or unlink): old invoices still name A, new ones must name B, and nothing warns. Rename A and every linked matter's displayed `client` text — including the "Dear …" line of the client-update draft — keeps the old name until someone re-saves each Overview.
    - **Fix:** Refuse relink/unlink while the matter has invoices for a different client (or warn with the count), and sync `matter.client` on client rename for linked matters.
    - **If we skip it:** Wrong-client billing risk and client letters addressed to a stale name.

11. **Invoice-number uniqueness disagrees between app and database** (`crates/server/src/cases.rs:L1314-1329`; `migrations/006_invoice_tax_bps.sql`)
    - **What this is:** The app compares numbers ASCII-case-insensitively; the unique index uses Postgres `lower()`, which is Unicode-aware.
    - **Problem:** Create `Ä-1`, then `ä-1` in the same Space: the app allows it, the DB index rejects it, and the user gets a 500 storage error instead of the plain "already used" 400.
    - **Fix:** Compare with full Unicode lowercase in the store (match `lower()`), add a test with a non-ASCII pair.
    - **If we skip it:** A rare but real 500 on a routine create, with a scary message.

12. **Proposal answers are trusted too much, and read too little** (`crates/server/src/routes/cases.rs:L866-902`, `L904-938`)
    - **What this is:** The LLM path reads only the first 12,000 characters (operative part of a long order is at the end), and its outcome/date are accepted with no length or sanity check. The deterministic path will happily propose a past date at 20% "confidence", and the UI shows these invented scores as percentages.
    - **Problem:** An LLM date of 1899 or 9999, or a past deterministic date, is presented with a Confirm button; a long order's real next date past 12k chars is missed by the LLM and only the fallback can save it. "95% confidence" is a keyword score, not a measured probability.
    - **Fix:** Reject proposal dates outside a sane window (e.g. not before today, within ~5 years), cap outcome length like the hearing store does, send head+tail of the text to the LLM, and label the score as a match strength, not confidence.
    - **If we skip it:** A wrong-but-confident date gets confirmed into the diary (compounding finding 1).

13. **Reports, workload and Outstanding scale quadratically** (`crates/server/src/routes/cases.rs:L1345-1378`, `L1896-1940`, `L2352-2360`, `L2507-2516`)
    - **What this is:** `invoice_view` scans all fee entries and all payments per invoice (twice for payments, via `effective_status`); reports/workload scan all hearings+tasks+parties per matter. Everything is cloned out of the in-memory store per request.
    - **Problem:** At a few thousand cases/invoices these endpoints do tens of millions of comparisons per click, under no lock but on a request thread. Fine today, a wall later — and the practice list already shows the grouped one-pass pattern to copy.
    - **Fix:** Group fees/payments by invoice and records by matter in one pass (as `list_cases` does); reuse for all three endpoints.
    - **If we skip it:** Reports/Outstanding get slower with every case ever added, including closed ones.

14. **Deploy notes say migrations 001-006; the code needs 007** (`crates/server/src/main.rs:L67`; `crates/server/src/db.rs:L74-87`; `crates/server/src/bin/migrate-json-to-pg.rs:L10`, `L88`)
    - **What this is:** `SCHEMA_SQL` includes `007_cnr_status.sql` and `load_all` selects its columns, but the boot comment and the migrate binary still say 001-006.
    - **Problem:** An operator following the comment applies up to 006 and the server then fails to boot selecting `cnr_court_level` — or trusts the "001-006 applied" printout and never notices 007 was in the bundle.
    - **Fix:** Say 001-007 in all three places (and in the deploy checklist when this rebases onto `origin/main`).
    - **If we skip it:** A confusing failed deploy at exactly the moment of go-live.

15. **Lean: dead field and repeated blocks** (`crates/server/src/cases.rs:L139`; `crates/server/src/routes/cases.rs:L1338`, `L2023`, `L2352`, `L2507`; `frontend/src/components/CaseManagementPage.tsx` ClientsTab styles)
    - **What this is:** `pdf_document_id` is carried through schema, struct, DB load/save, API view and TS type but is never set or read (export renders fresh). The "has records" test is written three times, four near-identical `record_*_activity` helpers exist, `InvoiceView` carries both `subtotal_paise` and an identical `amount_paise`, and ClientsTab redefines card/input/label/icon classes that CaseTabs already exports.
    - **Problem:** Each copy must be fixed in every place (finding 4 is exactly that failure), and the dead field invites a future reader to build on a lie.
    - **Fix:** Delete `pdf_document_id` from the API/type/struct (leave the DB column), one shared has-records helper, one activity helper with kind/detail parameters, drop the duplicate amount field, import the shared classes.
    - **If we skip it:** More drift of the finding-4 kind.

## Nice to have

16. **Small UI traps in the Fees tab** (`frontend/src/components/FeesTab.tsx:L49-54`, `L472-482`)
    - **What this is:** `emptyFee`/`emptyPayment` capture "today" once at module load, and the Void button fires immediately with no confirmation (Delete has one).
    - **Problem:** A tab left open overnight pre-fills yesterday's entry/payment date; one misclick voids a sent invoice and releases its fee entries, with no undo.
    - **Fix:** Build the empty forms in a function called on open/reset; put Void behind the same ConfirmDialog as Delete.
    - **If we skip it:** Occasional wrong dates and one irreversible misclick.

17. **Workload week label shows Monday–Monday** (`frontend/src/components/CaseManagementPage.tsx` WorkloadTab `weekLabel`)
    - **What this is:** `week_end` is next Monday 00:00 IST (correct as an exclusive bound), and the label prints start – end.
    - **Problem:** The header reads "Mon … – Mon … (IST week, Mon–Sun)", which looks like an 8-day week.
    - **Fix:** Label with end-minus-one-day, or print only the start date.
    - **If we skip it:** Minor confusion about which hearings count.

Verdict: fix 1, 2, 3, 4, 5, 6, 7 and 8 first.
Lean: -90 lines possible.
Not checked: Rust tests not run (no cargo in this VM — frontend 23/23 pass); live Postgres migration apply and the merge onto the 10 newer `origin/main` deploy commits; eCourts portal/SMS details against the live portals (spike doc taken as given); LLM proposal quality against a real provider.
