# Fetch Everything v2 — Research Workspace (better than CourtMesh)

Goal: user puts case (new case, search, CNR) -> fetch everything:
status, parties, advocates, judges, registration/filing, hearing history,
orders timeline + PDFs, next hearing, summary/analysis, alerts.

## Best lawful data stack (researched web+GitHub 2027-01-01)
1. Own corpus court_cases (DB-first) — tribunal moat.
2. AWS Open Data CC-BY-4.0: HC judgments 19.4M/25 HC/45 benches
   (vanga/indian-high-court-judgments, daily sync, CNR parquet,
   withheld-orders honoured) + SC ~35k (vanga/indian-supreme-court).
   Archive delta ingest by CNR; attribution Dattam Labs.
3. Public cause lists daily per bench (SC/HC/tribunals) -> next date,
   purpose, coram, item; matched to linked cases, alerts.
4. Public orders sections where no CAPTCHA; else user-assisted official
   check + structured import, provenance-stamped, never re-ask.
5. Permission track e-Committee/NIC/registrars; govt clients NJDG own name.
Not usable: Vaquill licence (competitor), GPL/NC datasets, mobile-API
reverse engineering, CAPTCHA solvers.

## UX to build (from screenshots, our IA)
Knowledge research workspace 3-zone: facets | results | preview.
- One search: CNR/diary/case-no exact first; party/advocate/judge
  structured; keywords hybrid semantic; match reason shown.
- Facets with counts: court type/court/bench/case type/status/practice
  area/precedent/judge/advocate/years/document type/summary available.
- Result cards: title, court/bench, type/no/year, CNR, status, next
  hearing, latest order, judges, registered, order count, freshness,
  provenance chip.
- Preview: status+next hearing+last synced header, parties/advocates
  deduped, latest order summary, consolidated whole-case analysis with
  citations, two-lane hearings/orders timeline, orders rail PDF viewer.
- Actions: Add to Workspace (duplicate check, prefill dropdowns, import
  parties/orders, hearing proposal, sync on), Open full, View orders,
  Generate analysis, Verify official, Share snapshot.
- New Case: dropdown cascade + case number -> auto lookup -> prefill
  everything found, missing labelled needs_manual.

## Phases
G1 Open-data delta ingest (HC+SC parquet index by CNR, withheld list,
   attribution) + court_cases merge, backfill dry-run counts.
G2 Cause-list ingest adapters P1 benches (SC, Bombay/Delhi/Allahabad/
   Madras/Telangana HC, NCLT/ITAT) daily, match+alert.
G3 Research workspace UI (facets/results/preview/timeline/order viewer).
G4 Add-to-Workspace + New Case auto-prefill end-to-end.
G5 Consolidated analysis whole-case, facet extraction (practice area/
   precedent/judge) with confidence, coverage dashboard.
G6 Review+audit fix-all, PR. Merge/deploy on JISHAN word.
Acceptance: exact CNR first hit; no duplicate matter/order; every
status/next-date source+timestamp; analysis cites orders used;
hearing change never silent.
