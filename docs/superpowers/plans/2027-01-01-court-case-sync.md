# Court Case Auto-Fetch — Implementation Plan

Spec: `docs/superpowers/specs/2027-01-01-court-case-sync-design.md`
Mode: daily sync + manual refresh (JISHAN 2027-01-01). Ponytail mandatory,
Superpowers workflow, subagent-driven, test-first, exact-path commits.
Each phase: implement → ponytail review → fix → PR. Merge/deploy on his word.

## Phase 0 — Own-engine route audit (gate)
1. Per forum (SC, 25 HC, district, P1 tribunals): verify live which routes
   exist — public cause list, public orders, no-CAPTCHA status, deep-link
   shape, terms/robots, rate limits. Route matrix doc, evidence per cell.
2. Match test: 100 sample cases, can cause-list+orders+corpus reconstruct
   status/next-date/history? Measure coverage % per forum.
3. Draft data-sharing request letters (e-Committee/NIC, SCI, HC + tribunal
   registrars) for JISHAN to send.

## Phase 1 — Foundation (SC + HC + District via CNR)
4. Migration 010: court_registry, court_case_links, court_case_snapshots,
   court_change_events, provider_cost_ledger. Seed registry: SC, 25 HCs +
   benches, district hierarchy from official catalog (cached, versioned).
5. Own adapter interface + SC/HC/district adapters;
   fetch ledger + per-portal rate limit + adapter health.
6. Link flow API: CNR paste → detect → fetch → confirm parties → link to
   matter (Space-gated, no admin bypass, audit). Unlink, re-link guards.
7. Snapshot store + diff engine + change events; case header read-only
   court facts with provenance + official deep-link.
8. UI: "Link court case" (CNR-first), Court tab on case: status, stage,
   next date, hearing history timeline, orders list, last synced, Refresh.
9. Manual refresh endpoint (rate-limited, async pending, cost-guarded).

## Phase 2 — Search + selector (no CNR)
10. Selector component: family tabs → court → bench → mode tabs
    (case no / filing-diary-stamp / party / advocate / FIR), per-court
    case types + identifier labels from registry.
11. Own search (registry+corpus+cause-list index) + candidate UI → confirm → link.
12. SC diary/case/party search; HC/district search modes per registry.

## Phase 3 — Daily sync + alerts
13. Daily sync job in sweep fleet: cause lists + orders ingest, match linked
    cases, diff, alert. Adaptive cadence, disposed stop.
14. Change → in-app notification + dashboard widget; hearing proposal from
    next-date change (confirm/edit/discard, writes nothing until confirmed).
15. Order PDF fetch on demand → Workspace document + OCR/index; fee/quota
    gate; provenance stamped.
16. Stale/adapter-down states; sync health in admin health.

## Phase 4 — Tribunals P1
17. Registry seed: NCLT benches, NCLAT (2), ITAT benches, GSTAT benches
    (+live flag). Canonical key forum+bench+type+no+year; aliases
    (filing/diary/ack, AY, GSTIN+ARN). Linked IA children (NCLT),
    appeal-of links (NCLAT).
18. Selector tribunal families + search modes; route coverage verified per bench;
    manual-confirm fallback where only CAPTCHA route exists (deep-link + structured import, provenance official-manual).

## Phase 5 — Tribunals P2/P3
19. CESTAT (+OIO/OIA), DRT/DRAT (tier-first, OA/SA link), CAT, Consumer
    e-Jagriti (tier→commission, old↔new number alias).
20. SAT, APTEL (DFR key), TDSAT, AFT (bench in key), IPAB-legacy alias → HC IPD.

## Phase 6 — Hardening
21. Ponytail review + audit, fix-all. Live adapter smoke (test cases),
    sync replay test, fetch-ledger reconciliation, anonymisation/deletion
    drill, DPDP retention job.
22. Docs: CHANGELOG/README, deploy checklist (provider keys env, webhook
    secret, migration 010 schema-only), client-facing help page.

## Acceptance
- User selects court (or pastes CNR), confirms case, sees status + full
  hearing history + orders, provenance-labelled.
- Daily sync alerts on status/next-date/new-order change; manual refresh works.
- Hearing changes only via confirmed proposal. Costs ledgered per Space.
- No scraping/CAPTCHA automation anywhere; official deep-link always present.

## Plan v2 order (JISHAN 2027-01-01: implement first, dropdowns, DB-first)

Phase A — Registry + dropdowns: migration 010 (court_families, courts,
court_benches, court_case_types), seed from hc-upstream CSV +
tribunals_structure + corrections (GSTAT/NCLT/DRT), registry API,
UI cascade court type → court → bench → case type (searchable).
Phase B — court_cases grouping: parse S3 keys + HC CNR keys → case
entity + documents[]; backfill job idempotent by canonical key;
search/detail API competitor-shaped, deduped parties/judges.
Phase C — Lookup flow: DB-first, stale/missing delta fetch via public
cause-list/order routes + user-assisted official check, merge no-dup
rules, fetched orders into corpus pipeline.
Phase D — Daily sync + alerts + hearing proposals (as Phase 3 above).
Phase E — Summary/headnote on demand + analysis citations.
Phase F — Tribunals P1/P2/P3 adapters, hardening, review+audit, PR.
