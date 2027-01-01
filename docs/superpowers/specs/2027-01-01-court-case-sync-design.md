# Court Case Auto-Fetch (Status + History) — Design

Date: 2027-01-01. Status: awaiting JISHAN approval. Client ask: auto-fetch
case status, history and everything of his case, court-wise; user selects
court. Forums: Supreme Court, High Courts (+ District), Tribunals.
Sync mode chosen by JISHAN: **daily sync + manual refresh**, alert on change.

## Hard fact first

No official public API exists for any forum. sci.gov.in, eCourts HC/District
Services and every tribunal portal are CAPTCHA-gated human lookup UIs.
NJDG Open API is government/institutional litigants only. Therefore true
auto-fetch = **licensed commercial court-data API under contract**, with
official-portal deep-links for human verification. No scraping, no CAPTCHA
solving/proxying, no borrowed government keys. Ever.

## Approaches

- **A. Hybrid vendor (recommended):** CourtMesh for daily watch/alerts
  (watchlists + signed webhooks, ~₹0.10/case-check, 10 free watches) +
  eCourtsIndia for discovery search + full hearing history/orders
  (₹0.60 search, ₹1.50 detail, ₹0.20 refresh PAYG). Cheapest monitoring,
  deepest history. Two contracts, adapter interface hides both.
- **B. Single vendor eCourtsIndia:** simpler, polling economics —
  daily refresh+detail on 1,000 cases ≈ ₹1,700/day PAYG. Signal-driven
  refresh required.
- **C. Manual only (current CNR v1):** deep-link + import. Zero vendor cost,
  not auto-fetch. Client explicitly wants auto.

Pilot both on free credits (CourtMesh 2,500+500/mo; eCourtsIndia ₹200)
before signing: 100 real CNRs across SC/HC benches/districts/tribunals,
measure hit rate, history completeness, next-date accuracy, freshness,
cost/case-month. Contract must cover: display to end-users, cache retention,
derived data, attribution, anonymisation/deletion propagation, DPDP DPA,
provenance (how data obtained), price-change notice, exit export.

## Court selector (UX core, config-driven)

`Forum family → Court/Tribunal → Bench → Search mode → Identifier`

1. **Identifier-first:** paste CNR (16 char) → auto-detect court from prefix,
   skip selector, fetch, user confirms parties before linking. SC CNR
   derivable: `SCIN01` + 6-digit diary + year.
2. **No CNR → family tabs:** Supreme Court | High Court | District | Tribunal.
   - SC: diary no+year, case type/no/year, party, AOR, court-below details.
   - HC: 25 HCs → bench/seat/side → case no (per-court case types),
     filing/diary/stamp/FR no (label per court), party, advocate, FIR.
   - District: state → district → complex → establishment → same modes.
   - Tribunal: family (Company NCLT/NCLAT · Tax ITAT/GSTAT/CESTAT ·
     Banking DRT/DRAT · Service CAT/AFT · Consumer e-Jagriti ·
     Regulatory SAT/APTEL/TDSAT · IP legacy→HC IPD) → bench →
     type/no/year, diary/filing/DFR/ack no, linkage keys
     (CESTAT OIO/OIA, GSTAT GSTIN+ARN, ITAT AY, consumer old↔new no).
3. **Candidate disambiguation:** results show CNR/key, parties, court,
   status, next date; user explicitly picks. Name match ≠ identity.
4. **Court registry table** (server asset): level, state/district/complex/
   bench, cnr_prefixes, official_portal_url, search modes, identifier
   labels, provider codes. Selector + deep-links + provider filters read it.
   Bench/case-type lists are config, never hard-coded (GSTAT rollout,
   CAT/AFT/SAT migrations).

## Data model

- Canonical key: CNR where exists (SC/HC/district/IPD). Tribunals:
  `forum+bench+type+number+year` (bench mandatory — numbers repeat).
  Provider-derived tribunal "CNR" is never shown as official number.
- `court_case_links`: matter_id, forum, bench, canonical key, diary/filing
  aliases, provider, watch state, last_synced_at, next sync due.
- `court_case_snapshots`: immutable per fetch — raw JSON, normalized fields
  (parties, advocates, status/stage raw+normalized, filing/registration,
  last/next hearing, coram/judge, hearing history, IAs, orders list,
  disposal), source, fetched_at, source_modified_at, hash.
- Diff engine → change events: status, stage, next date, judge, new order,
  disposal. Read-only court facts auto-update case header with
  "Source · updated <date> · verify on official portal". Hearing/task/
  calendar creation from a diff = **proposal, human confirms** (existing rule).
- Linked-matter graph: NCLT CP↔IA↔NCLAT; DRT OA↔SA↔DRAT; consumer tiers;
  ITAT/CESTAT/GSTAT→HC→SC. Each tier own number, never overwrite.
- Orders: fetch PDF on demand (cost-gated), store in Workspace as document,
  OCR/index like uploads. Never present as certified copy.
- Cost ledger per Space/user: every provider call logged (credits = money),
  quotas, manual-refresh rate limit.

## Sync engine

- Daily watch (CourtMesh webhook/changes feed preferred; else signal-driven
  polling: pending + next date past/absent, cause-list batch hit).
- Manual Refresh button: cost-guarded, async pending state, no double charge.
- Adaptive cadence: weekly far from hearing, daily within 7 days,
  refresh on hearing day. Disposed → final order fetch → stop watching.
- Alerts: in-app notification + dashboard; email only when mail sender exists.
- Stale warning when next date passed without refresh; provider-down shows
  last snapshot with age + official deep-link.

## Forum priority

P1: SC, HC (all 25), District, NCLT, NCLAT, ITAT, GSTAT.
P2: CESTAT, DRT/DRAT, CAT, Consumer (e-Jagriti, all tiers one adapter).
P3: SAT, APTEL, TDSAT, AFT, IPAB-legacy alias (routes to HC IPD).

## Compliance

Provenance label on every fetched field; anonymised/sensitive matters
(POCSO, family, service) honoured incl. deletion propagation; DPDP purpose
limitation; attribution per contract; tentative SC date ≠ confirmed listing
(cause list prevails); long-term: written data-sharing request to
e-Committee/NIC + P1 tribunal registrars.

## Out of scope

Scraping/CAPTCHA automation, NJDG key borrowing, e-filing, certified copies,
auto-creating hearings without confirmation, training on provider data
beyond licence.
