# Ponytail Audit — Juris Vault AI (whole repo, after Phases 2–4, `feat/case-management-phases-2-4`)

What this repo does: Juris Vault AI is a legal research product for Indian law — lawyers upload documents, ask questions, and get cited answers from a huge judgment corpus plus their own files. Phases 2–4 add Space-scoped clients, per-member workload, fee entries / invoices / payments (owner or granted-editor only), invoice PDF/CSV export, hearing-date proposals from uploaded orders, manual CNR status import, practice reports, and a client-update draft. One Rust server (Axum) serves the React app, keeps product state in Postgres (RDS) plus in-memory copies, vectors in SereneDB, and a separate corpus pipeline fills the corpus. Load assumed: solo and small-firm users on one backend instance — tens of users, thousands of cases/fees/invoices over years, open self-registration, real client money records once firms use Fees. Judged against that load: in-memory stores are fine; wrong money, leaked fees, and silent loss are not.

Scope read: the full Phase 2–4 diff since the Phase 1 merge (34 files, +7,420 lines) deep-read — `cases.rs` store, `routes/cases.rs`, fee gate in `spaces.rs`, matter/space delete and move guards, migrations 004–007, DB load/SQL builders, frontend fee/CNR/client-update libs and tab wiring — plus spot-checks of the prior audit's residuals across the rest of the repo. The money core is well built: integer paise everywhere, server-derived time/tax/total, overpayment refused, sent invoices frozen, fee gate with no admin bypass, acked transactional batches. No finding below is a fee-gate leak. The problems are at the edges: one crash, one unmetered LLM call, and money history that thins out exactly where it should be permanent.

## Must fix

1. **Proposing a hearing date crashes on non-English order text** (`crates/server/src/routes/cases.rs:909,979`)
   - **What this is:** "Propose from order" scans the uploaded order's text for dates, then optionally asks an LLM. Indian court orders routinely contain Hindi or accented names.
   - **Problem:** The scan slices strings at raw byte offsets (`&lower[pos-90..pos]`, `&t[..3]`). In Rust, slicing inside a multi-byte character panics. A date preceded by ~90 bytes of Hindi text, or a token like `abécd`, makes the request thread panic instead of returning a proposal.
   - **Fix:** Move the window start back to a character boundary (`lower.floor_char_boundary(...)` or `is_char_boundary` loop) and take the first 3 *chars* of a token, not bytes. Add one test with Hindi text before a date.
   - **If we skip it:** The feature fails on exactly the regional-language orders it will meet in practice, with a 500 and no proposal.

2. **The order-proposal LLM call is unmetered: no quota check, no usage charge** (`crates/server/src/routes/cases.rs:813-864`)
   - **What this is:** Every other AI endpoint calls `ensure_quota` first (knowledge, create, doc-edits, agent chat, connectors). This one calls the provider directly whenever one is configured.
   - **Problem:** Any editor on any case can loop this endpoint and spend provider tokens that never count against their plan — free accounts included. The LLM's answer is also trusted further than the deterministic scan: its date gets no sanity range (the scan limits years to 2020–2100; the LLM path accepts any parseable date, past included) and its outcome text has no length cap.
   - **Fix:** `ensure_quota` before the LLM call, charge usage like the other endpoints, and apply the same year range + a 300-char cap to the LLM outcome. A few lines, reusing existing billing calls.
   - **If we skip it:** One script on a free account burns paid LLM quota indefinitely, and plan limits mean nothing on this route.

3. **A voided invoice loses its line items — the exported PDF/CSV shows a total with no fees under it** (`crates/server/src/cases.rs:1463-1490,1540-1562`, `crates/server/src/routes/cases.rs:1362-1372,1778-1782`)
   - **What this is:** Voiding releases the fee entries so they can be re-invoiced (correct), and the invoice keeps its subtotal/tax/total snapshot (correct). But the invoice view and export rebuild the line items from the *currently linked* fees.
   - **Problem:** After void, `fee_entry_ids` is empty, so the PDF/CSV export of a voided ₹50,000 invoice lists zero fee lines above "Subtotal ₹50,000". The one document that proves what was billed and voided no longer says what it was for. Same thinning if fees are later edited or deleted after release.
   - **Fix:** Snapshot the line items (description, kind, date, amount) onto the invoice at send time — one JSON column — and render export/view from the snapshot once sent. Do not keep the link as the only record.
   - **If we skip it:** Voided-invoice history is a number without a story; a client dispute months later cannot be answered from the system.

4. **A case with only fees/invoices is invisible in the practice list, workload and reports — and its billed money is not counted** (`crates/server/src/routes/cases.rs:2016-2032,2387-2400,2450-2462,2580-2592`)
   - **What this is:** "Is this matter a case?" is answered three times as: case fields set, or parties/hearings/tasks exist. Fee entries and invoices are not in the list (the store's own `has_records` does include them).
   - **Problem:** Create a Space matter, add fees and a sent invoice, set no case fields and no party/hearing/task: the case vanishes from `/cases`, workload and reports, and reports' billed/collected totals skip its invoice entirely because reports only count invoices on matters that pass that same test. The money exists in Outstanding but not in Reports — two screens disagree.
   - **Fix:** One shared "is a case" check in the store that includes fee entries and invoices, used by all three routes (this also deletes two copied `has_records` closures — see finding 14).
   - **If we skip it:** Reports understate billed money for exactly the matters a firm bills without litigating, and nobody can tell why.

## Should fix

5. **Reports and workload rescan every record for every matter; practice views clone every tenant's records** (`crates/server/src/routes/cases.rs:1362-1395,1896-1950,2331-2470,2549-2592`)
   - **What this is:** `list_cases` was already fixed to group records in one pass. Reports and workload still run `hearings.iter().any(...) || tasks.iter().any(...) || parties.iter().any(...)` inside a per-matter closure, and `all_invoices()` / `all_payments()` / `all_hearings()` clone the whole system's records (all firms) before filtering to the caller. `invoice_view` then does four more full scans per invoice (paid sum, fee ids, payments, client).
   - **Problem:** At 5,000 matters and 50,000 hearings/tasks, one Reports click is ~250M comparisons plus cloning every firm's invoices and payments into memory. It works today and gets quadratically worse with the firm's own success; one firm's report also pays for every other firm's data.
   - **Fix:** Reuse the `list_cases` grouping pattern (one pass, hash map by matter) in reports/workload, and compute paid/fee-id/payment maps once per request instead of per invoice. No new indexes or tables needed at this scale.
   - **If we skip it:** The two screens partners open monthly become the slowest in the product, on the one small backend box that also serves prod.

6. **Invoice CSV export allows spreadsheet formula injection** (`crates/server/src/routes/cases.rs:1725-1732,1805-1850`)
   - **What this is:** CSV fields are quoted for commas/quotes/newlines, but a field starting with `=`, `+`, `-` or `@` is written as-is.
   - **Problem:** A fee description or client name like `=HYPERLINK(...)` or `=cmd|...` becomes a live formula when the CSV is opened in Excel/Sheets — by the client or the firm's accountant, who did not write it. Fee descriptions are free text an editor controls.
   - **Fix:** In `csv_field`, prefix a leading `= + - @` (after trimming spaces/tabs) with a single quote. Three lines.
   - **If we skip it:** The export meant for sharing carries an attack into the recipient's spreadsheet.

7. **Deleting a workspace silently deletes its fee entries and its whole audit trail** (`crates/server/src/routes/matters.rs:864-925`, `crates/server/src/db_sql.rs:484-491`, `crates/server/src/cases.rs:850-878`)
   - **What this is:** Matter deletion is owner-only and blocked while invoices exist — good. But uninvoiced fee entries cascade-delete with the matter, and `remove_for_matter` wipes the Activity history, including the `case_fee` audit entries for those fees.
   - **Problem:** An owner tidying up deletes a matter with two years of fee/time entries that were never invoiced; the entries and every audit record of them vanish in the same action, with no count shown and nothing left to reconstruct from. Invoices got money-history protection; fees did not.
   - **Fix:** Block matter deletion while fee entries exist (same 409 as invoices), or at minimum keep `case*` audit events when wiping history. The 409 is one check beside the invoice check.
   - **If we skip it:** The easiest way to lose billing history is a routine cleanup click, and the audit trail designed to catch it is deleted by the same click.

8. **Re-importing CNR status with a corrected next date leaves the wrong hearing in place** (`crates/server/src/routes/cases.rs:2194-2288`)
   - **What this is:** Manual eCourts import writes stage/stamp to the matter, then creates a hearing for the next date, de-duplicated only by exact instant. The two writes are separate commits.
   - **Problem:** Import "next hearing 10 Feb 10:30", then re-import the corrected "10 Feb 11:00" (or the portal shows a different date): both hearings now exist, and the practice list's next-hearing is the earlier, wrong one. If the hearing write fails after the matter write lands, the stamp says "checked" but no hearing exists until a manual retry. Import also stamps "manual-ecourts" on a matter with no CNR at all.
   - **Fix:** On re-import, replace the hearing the previous import created (mark it, e.g. purpose/source, or match the previous imported instant) instead of only de-duplicating exact instants; require a CNR on the matter before stamping. Keep the two writes, but make retry converge to one hearing.
   - **If we skip it:** Corrected dates accumulate as phantom hearings, and the diary shows the wrong date first — the worst failure for a case diary.

9. **One voided invoice locks the client, the matter and the Space against deletion forever** (`crates/server/src/cases.rs:966-988`, `crates/server/src/routes/matters.rs:885-895`, `crates/server/src/routes/spaces.rs:154-172`)
   - **What this is:** Any invoice — draft deletable, but sent/paid/void permanent — blocks client deletion, matter deletion and Space deletion. There is no archive/close path for any of the three.
   - **Problem:** A firm that once voided a mistaken invoice can never delete that client, that workspace, or the Space, even years after the practice ends. The only exits are keeping everything forever or editing the database by hand.
   - **Fix:** Decide the lifecycle now while it is cheap: an "archived" state that hides client/matter/Space but keeps money rows, instead of deletion being the only cleanup verb. Do not weaken the money-history block itself.
   - **If we skip it:** Every long-lived firm accumulates undeletable clutter, and someone eventually deletes rows in SQL — taking the audit trail with them.

10. **The audit trail now grows without bound in memory, and money audit is not atomic with the money write** (`crates/server/src/activity.rs:13-23,175-200`, `crates/server/src/db.rs:1316`, `crates/server/src/routes/cases.rs:180-240,430-458`)
    - **What this is:** Prior-audit finding 8 was fixed by exempting audit kinds from the 5,000-event cap. Boot loads the entire activity table with no LIMIT; every `record()` scans all events to find droppable normal ones and inserts at position 0.
    - **Problem:** Audit events (now including every fee/invoice/payment edit) accumulate forever in RAM and make every new activity record O(total history). Separately, fee/invoice audit is recorded *after* the money commit and a failure is only logged — the payment lands, the audit entry may not. Client audit events carry no matter/space, so other Space members can never see who changed a client.
    - **Fix:** Keep audit rows in Postgres but load only a bounded window into memory (query per matter on demand), and write the fee audit row in the same batch as the money write. Stamp client events with the Space so members can read them.
    - **If we skip it:** Boot memory and per-write cost grow with total firm history, and the audit trail has silent holes exactly around money.

11. **Fee amounts have no upper bound — one huge entry breaks the Fees tab and can overflow report totals** (`crates/server/src/cases.rs:1010-1062`, `crates/server/src/routes/cases.rs:2438-2450`, `frontend/src/lib/fees.ts:24-30`)
    - **What this is:** `amount_paise` accepts any non-negative i64 via the API (the UI parses exact paise but a raw API call need not). Invoice totals are checked with i128 math, but report sums are plain i64 addition, and the frontend `formatPaise` throws on non-safe integers.
    - **Problem:** One fee of 9×10¹⁸ paise makes the Fees tab throw during render for everyone with fee access, and two large invoices overflow `billed_paise` (panic in debug, silent wrap in release).
    - **Fix:** Cap `amount_paise` at a sane ceiling in the store (e.g. 10¹³ paise = ₹100 crore per entry) and use checked/saturating sums in reports. One constant, one test.
    - **If we skip it:** A typo with extra zeros — or one hostile editor — takes the money screens down for the whole Space.

12. **Migrations 004–007 and the new SQL have never run against a real Postgres in tests** (`migrations/004_clients_money.sql` … `007_cnr_status.sql`, `crates/server/src/db_sql.rs:344-491`, `crates/server/src/db.rs:1565-1660`)
    - **What this is:** The route/store tests are thorough but run on the JSON/in-memory store. There is no live-Postgres round-trip test (this is the prior audit's residual, now covering money tables). Deploy labels still say "migrations 001-006" in `main.rs` and the migrate binary, though `SCHEMA_SQL` includes 007.
    - **Problem:** A column-order or type slip in the new upserts/loaders (clients, fees, invoices, payments, CNR fields) would first surface on the prod deploy — as a boot failure or silent wrong data — not in CI. The stale "001-006" label invites an operator to hand-apply an incomplete set.
    - **Fix:** One integration test that applies `SCHEMA_SQL` to a scratch Postgres and round-trips one client/fee/invoice/payment; fix the two labels to 001-007.
    - **If we skip it:** The riskiest deploy in the product's life so far is also the least rehearsed.

## Nice to have

13. **Dead weight from Phases 2–4: `pdf_document_id` is never written, and the invoice view duplicates its subtotal** (`crates/server/src/cases.rs:139,1414`, `crates/server/src/routes/cases.rs:1333-1340`, `frontend/src/api/types.ts:381`)
    - **What this is:** Export renders the PDF fresh and stores nothing, so `pdf_document_id` is plumbed through struct, SQL, loader, view and frontend type but is always null. `InvoiceView` carries both `subtotal_paise` and `amount_paise` with the same value.
    - **Problem:** Every layer carries a field that does nothing; the next reader assumes stored PDFs exist. Two names for one number invite the frontend to use the wrong one someday.
    - **Fix:** Delete `pdf_document_id` from code now (drop the column in a later migration), and keep one subtotal field. ~40 lines across layers.
    - **If we skip it:** Nothing breaks; the schema just lies a little more each phase.

14. **`routes/cases.rs` is now 4,824 lines doing eight jobs, with the same logic copied three times** (`crates/server/src/routes/cases.rs` whole file)
    - **What this is:** Parties, clients, hearings, order-proposal parsing, tasks, fees, invoices/payments/export, practice list, calendar, CNR import, reports, workload, reminders — plus ~2,180 lines of tests — in one file. The "is a case" check, IST date formatting and fee/invoice audit helpers are each written more than once.
    - **Problem:** Finding 4 is this duplication already causing a bug. Every new phase makes the file harder to review, and review is where the fee gate gets checked.
    - **Fix:** Split by job when next touched (clients, fees/invoices, practice views, proposal parser), and move shared checks into the store. No behaviour change; do not split by line count alone.
    - **If we skip it:** Nothing breaks today; each future phase costs more review time and repeats finding 4 in a new shape.

15. **Optimistic locking on money edits is still opt-in** (`crates/server/src/routes/cases.rs:33-49`)
    - **What this is:** `expected_updated_at` is checked only when sent. The frontend always sends it; a raw API client need not. (Prior-audit residual, unchanged.)
    - **Problem:** Two editors patching the same fee/invoice without the version silently last-write-wins. Payments are safe regardless — the store re-checks balance under the mutation lock — so this is lost edits, not lost money.
    - **Fix:** Require `expected_updated_at` on fee/invoice PATCH once no older client exists, or leave as-is knowingly. One check in `check_expected` callers.
    - **If we skip it:** A rare silent overwrite of a fee edit; the audit trail (finding 10) is the only trace.

Left out: 5 smaller items (LLM excerpt is only the first 12k chars so a next date at the end of a long order is missed by the LLM path; invoice-number uniqueness is ASCII-insensitive in the app but Unicode `lower()` in Postgres, so an exotic duplicate 500s instead of 400s; future-dated payments/fee entries are accepted; `list_clients` clones all clients to filter one Space; tax label formatting duplicated in Rust and TypeScript).

## Prior audit (Phase 1) — residual status

Spot-checked against this branch; "fixed" means the fix is present in code, not re-run live.

| # | Prior finding | Status now |
|---|---|---|
| 1 | Cross-user document read/search/delete, MCP unscoped | Fixed in code (`doc_visible` gate; order-document attach reuses it) |
| 2 | Mock checkout free plans, unsigned webhook | Fixed (mock needs two explicit dev flags; webhook secret enforced) |
| 3 | Free quota self-resetting | Fixed (anchored free-period bounds) |
| 4 | JWT secret known default | Fixed (boot refuses unset/default; <32 chars warns only) |
| 5 | Fire-and-forget writes, queue flooding | Mostly fixed (critical writes acked; case/money writes targeted) — rag snapshot bulk writes remain guarded, not eliminated |
| 6 | Whole-table replaces, two-process wipe | Fixed for cases/matters/spaces; rag/graph/citator snapshots still whole-table (guarded) |
| 7 | Hostile upload disk/memory | Fixed in code (size checks, capped XML) — not re-tested here |
| 8 | Audit trail self-deleting at 5,000 | Fixed, but see finding 10: now unbounded in memory |
| 9 | Fleet defaults to us-east-1 | Fixed (Mumbai-only default) |
| 10 | DB connections without TLS | **Residual, by decision:** TLS opt-in only; prod parameter group `jv-pg16-nossl` requires NoTls default |
| 11 | JSON stores corrupt-to-empty | Hardened (quarantine + refuse empty) — **residual:** six stores still JSON, not Postgres; OAuth tokens still plaintext in connectors.json |
| 12 | Corpus-scale endpoints (graph/search/health) | Partial (caps/caching added; graph/vault scan still broad) |
| 13 | Vector upsert non-transactional, silent empty fallback | Partial (degraded gates/health 503 added) |
| 14 | No rate limiting; refresh tokens irrevocable | Partial: auth rate limiting + rotating refresh sessions exist, but refresh state is in-memory (**residual:** restart = everyone re-logs in) and tokens still live in localStorage |
| 15 | Money/auth paths untested; frontend zero tests | Fixed for billing; frontend now has 23 lib tests (fees/CNR/clients/client-update/dates) |
| 16 | Reminders only if app opened that day | Partial: catch-up window + overdue reminders added; **residual:** still in-app only, no email/push sender |
| 17 | Unused deps + speculative tables | Fixed (deps dropped; tables dropped then recreated properly in 004) |
| 18 | 13 stores copy persistence boilerplate | Partial (shared json_store/commit seams; stores still hand-written) |
| 19 | No-cache assets, fresh HTTP client per payment | Not re-checked in this pass |

Explicit residuals carried forward, unchanged by Phases 2–4: optimistic locking opt-in (finding 15), no live-Postgres round-trip test (finding 12), rag snapshots whole-table, DB TLS opt-in, JSON stores hardened-not-Postgres, graph/vault scan partial, no email reminders, refresh tokens in-memory.

Verdict: Phases 2–4 are sound at the core — fix finding 1 (crash), 2 (unmetered LLM) and 3–4 (money history and reports disagreeing with reality) before firms rely on Fees; the rest can ride the next phase.
Lean: -120 lines, -0 dependencies possible (dead `pdf_document_id` plumbing, duplicate subtotal field, merged `has_records` copies, stale migration labels).
Not checked: retrieval maths in `query.rs`, citator engines, corpus pipeline internals (`tools/phasec`, shard runner), translate feature, admin UI, frontend components line by line beyond fee/CNR wiring, live prod behaviour. No tests or builds were run — read-only audit, no code changed.
