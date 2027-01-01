# Court Case Auto-Fetch — Implementation Plan

Spec: `docs/superpowers/specs/2027-01-01-court-case-sync-design.md`
Mode: daily sync + manual refresh (JISHAN 2027-01-01). Ponytail mandatory,
Superpowers workflow, subagent-driven, test-first, exact-path commits.
Each phase: implement → ponytail review → fix → PR. Merge/deploy on his word.

## Phase 0 — Vendor pilot (gate, no code in prod)
1. Signup CourtMesh + eCourtsIndia free credits (JISHAN creates accounts /
   approves spend beyond free).
2. Pilot harness script (workspace only): 100 CNRs/keys — SC diary, ≥6 HCs/
   ≥10 benches, ≥5 district complexes, NCLT/ITAT/GSTAT samples.
   Measure hit rate, history/order completeness vs official portal spot-check,
   next-date accuracy, freshness lag, refresh latency, ₹/case-month at
   100/1k/10k.
3. Contract checklist to both vendors (display/cache/derived/attribution/
   deletion/DPDP/provenance/SLA/exit). Decision memo → JISHAN picks A or B.

## Phase 1 — Foundation (SC + HC + District via CNR)
4. Migration 010: court_registry, court_case_links, court_case_snapshots,
   court_change_events, provider_cost_ledger. Seed registry: SC, 25 HCs +
   benches, district hierarchy from provider catalog (cached, versioned).
5. Provider adapter interface + chosen vendor impl(s); keys via env,
   fail-closed when unset; cost ledger on every call; quota guard.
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
11. Provider search API + candidate disambiguation UI → confirm → link.
12. SC diary/case/party search; HC/district search modes per registry.

## Phase 3 — Daily sync + alerts
13. Watch registration on link; webhook receiver (signed, idempotent) or
    signal-driven poller job (adaptive cadence, disposed stop).
14. Change → in-app notification + dashboard widget; hearing proposal from
    next-date change (confirm/edit/discard, writes nothing until confirmed).
15. Order PDF fetch on demand → Workspace document + OCR/index; fee/quota
    gate; provenance stamped.
16. Stale/provider-down states; sync health in admin health.

## Phase 4 — Tribunals P1
17. Registry seed: NCLT benches, NCLAT (2), ITAT benches, GSTAT benches
    (+live flag). Canonical key forum+bench+type+no+year; aliases
    (filing/diary/ack, AY, GSTIN+ARN). Linked IA children (NCLT),
    appeal-of links (NCLAT).
18. Selector tribunal families + search modes; provider coverage verified
    per bench in pilot extension; manual-confirm fallback where provider
    has no coverage (deep-link + structured import, provenance official-manual).

## Phase 5 — Tribunals P2/P3
19. CESTAT (+OIO/OIA), DRT/DRAT (tier-first, OA/SA link), CAT, Consumer
    e-Jagriti (tier→commission, old↔new number alias).
20. SAT, APTEL (DFR key), TDSAT, AFT (bench in key), IPAB-legacy alias → HC IPD.

## Phase 6 — Hardening
21. Ponytail review + audit, fix-all. Live provider smoke (test CNRs),
    webhook replay test, cost-ledger reconciliation, anonymisation/deletion
    drill, DPDP retention job.
22. Docs: CHANGELOG/README, deploy checklist (provider keys env, webhook
    secret, migration 010 schema-only), client-facing help page.

## Acceptance
- User selects court (or pastes CNR), confirms case, sees status + full
  hearing history + orders, provenance-labelled.
- Daily sync alerts on status/next-date/new-order change; manual refresh works.
- Hearing changes only via confirmed proposal. Costs ledgered per Space.
- No scraping/CAPTCHA automation anywhere; official deep-link always present.
