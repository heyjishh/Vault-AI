# Court Case Auto-Fetch (Status + History) — Design

Date: 2027-01-01. Status: awaiting JISHAN approval. Client ask: auto-fetch
case status, history and everything of his case, court-wise; user selects
court. Forums: Supreme Court, High Courts (+ District), Tribunals.
Sync mode chosen by JISHAN: **daily sync + manual refresh**, alert on change.

## Hard fact first

No official public API exists for any forum. sci.gov.in, eCourts HC/District
Services and tribunal portals are CAPTCHA-gated human lookup UIs. NJDG Open
API is government/institutional only.

**Decision (JISHAN 2027-01-01): NO vendor — Juris Vault is a straight
competitor of court-data vendors.** We build our own court-sync engine,
reusing the corpus fetcher fleet (168-family daily sweep, Mumbai fleet,
skip-and-resume, nothing-fails accounting). This becomes a moat asset:
our own court registry, adapters, snapshots and change feed.

## Own-engine data routes (per forum, in order)

1. **Public no-CAPTCHA publications:** daily/advance cause lists, order &
   judgment PDFs, display boards where public. Ingested daily by adapters;
   matched to linked cases by CNR / case no / diary no / party. This alone
   gives next-date, court/item, coram, new orders for most forums.
2. **Public status endpoints without CAPTCHA** where a portal genuinely
   offers them (verify per portal, terms/robots checked, rate-limited,
   identified user-agent, cache aggressively).
3. **User-assisted check:** where status is CAPTCHA-gated, deep-link to
   official portal prefilled; user solves CAPTCHA there, confirms/imports
   result (structured form / order PDF upload). Provenance official-manual.
   No CAPTCHA solving, no session replay, no proxying.
4. **Official permission track:** data-sharing requests to e-Committee/NIC,
   SCI, HC registrars, P1 tribunal registrars (NCLT/ITAT/GSTAT). Each grant
   converts that forum from routes 1+3 to true first-party auto-fetch.
5. **Our corpus as history:** orders/judgments already in S3 corpus matched
   to linked case = instant history backfill no vendor can beat on tribunals.

Adapter contract per forum: `cause_lists(date)`, `orders(date)`,
`status(key)` (only route 2/4), `deep_link(key)`, registry config
(bench list, case types, identifier labels). Health per adapter in sweep
triage; broken adapter = skip-and-resume, stale label shown to user.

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
  aliases, source route, watch state, last_synced_at, next sync due.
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
- Orders: fetch PDF on demand (quota-gated), store in Workspace as document,
  OCR/index like uploads. Never present as certified copy.
- Fetch ledger per Space/user: every fetch logged,
  quotas, manual-refresh rate limit.

## Sync engine

- Daily sync in sweep fleet: cause lists + orders ingest matched to linked
  cases; signal-driven extra checks near hearing dates.
- Manual Refresh button: cost-guarded, async pending state, no double charge.
- Adaptive cadence: weekly far from hearing, daily within 7 days,
  refresh on hearing day. Disposed → final order fetch → stop watching.
- Alerts: in-app notification + dashboard; email only when mail sender exists.
- Stale warning when next date passed without refresh; adapter-down shows
  last snapshot with age + official deep-link.

## Forum priority

P1: SC, HC (all 25), District, NCLT, NCLAT, ITAT, GSTAT.
P2: CESTAT, DRT/DRAT, CAT, Consumer (e-Jagriti, all tiers one adapter).
P3: SAT, APTEL, TDSAT, AFT, IPAB-legacy alias (routes to HC IPD).

## Compliance

Provenance label on every fetched field; anonymised/sensitive matters
(POCSO, family, service) honoured incl. deletion propagation; DPDP purpose
limitation; source attribution; tentative SC date ≠ confirmed listing
(cause list prevails); long-term: written data-sharing request to
e-Committee/NIC + P1 tribunal registrars.

## Out of scope

Scraping/CAPTCHA automation, NJDG key borrowing, e-filing, certified copies,
auto-creating hearings without confirmation, training on provider data
beyond licence.

## Corpus audit (2027-01-01) — what we have

We have documents, not cases. No case entity table exists.
- S3: tribunal/HC/SC buckets; tribunal keys parseable
  `<Tribunal>/<Bench>/<Year>/<CaseNo>__<App>_vs_<Resp>__<OrderDate>__<id>`;
  HC keys CNR-based; CESTAT ID-based; SC 43,658 PDFs.
- Prod: documents + chunk_manifest + SereneDB legal_chunks (~10.4M),
  36,687 docs verified 2026-12-30. Citator 48,462 edges.
- Have: court, bench, CNR (HC), case no/type/year + parties (key, renamed
  families), order dates, s3 keys, order count (derivable by grouping).
- Gaps: judges/advocates structured, filing/registration, status,
  disposal, next hearing, hearing history, summary/headnote.
- OCR/embed tail incomplete (72 embed shards, ~385k OCR docs) — text
  extraction inherits that gap; key-parsing does not.

## Competitor schema (sample 2027-01-01) — mapping

Case doc + relatedDocuments[] (orders) + timeline[] + hearingHistory[] +
analysis{summary,headnote,keyFacts,citations}. Their data is dirty:
duplicate judges/parties variants, advocates in wrong side, "Final
Judgment" label on adjournment. We match shape, beat on dedupe:
canonical party/judge normalisation, one row per order date+hash,
status derived from latest hearing/order, provenance per field.
Our response: same fields + last_synced_at, source, official deep-link,
hearing proposal state. Summary/headnote generated on demand from chunks,
cached by latest-order hash, citations to chunk ids.

## Lookup flow (DB first, online delta, no dup / no missing)

1. User selects dropdowns: court type → court → bench → case type,
   enters case number/year (or CNR/diary/party).
2. Lookup in our DB (court_cases grouped from corpus). Hit → return
   instantly with orders timeline.
3. Delta check: if last_synced_at stale or next hearing unknown/past,
   fetch missing from online routes (cause lists/orders public ingest,
   user-assisted official check). Merge by canonical key:
   CNR (SC/HC) or forum+bench+type+number+year (tribunal).
   Orders dedupe by (case_key, order_date, content_hash).
   Hearing history dedupe by (case_key, business_date, hearing_date, purpose).
4. Fetched orders enter corpus pipeline (S3 naming rule, chunk/embed
   queue) — fetched data becomes corpus, never a side silo.
5. No DB hit → online routes → create court_cases row + corpus ingest.
   No online hit → honest not-found with official deep-link.

## Registry seed assets already in codebase

- HC: 25 courts, 45 benches, 5,969 per-bench case-type rows
  (~/workspace/hc-upstream/ court-codes, bench-codes, dropdown CSV).
- Tribunals: tribunals_structure.json 34 families; fetcher portal values
  NCLT/ITAT(30)/CESTAT(9)/CAT(19)/AFT(11).
- Corrections before seed: GSTAT PB+31 state benches (structure stale),
  NCLT 16 benches, DRT 39 instances/25 cities.
- Totals ~40 courts, ~249 benches, ~6,100 case-type rows.
