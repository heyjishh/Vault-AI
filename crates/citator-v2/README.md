# Citator V2 — deterministic appellate-chain citator

A standalone Rust library (zero dependencies, no LLM calls, no network, no
embeddings) that answers "is this case still good law?" across the Indian
court hierarchy — and, crucially, says *which* authority the conclusion must
follow.

## Conclusion policy (user directive, do not alter)

- **Never drop any citation by default.** Dead law stays visible, marked.
  An opt-in `good_law_only` flag removes Reversed/Overruled citations only,
  and only when the caller explicitly sets it — never default, never silent.
- **Within one case's chain, the conclusion follows the LATEST judgment,**
  whatever the forum: AAR → AAAR → High Court → Supreme Court, District →
  High Court → Supreme Court, and so on.
- **Across different cases on the same proposition, the HIGHEST binding
  forum within the applicable jurisdiction governs.** An older Supreme Court
  ruling still binds over a newer High Court ruling.
- **Persuasive authorities NEVER govern** — foreign judgments, ICJ rulings,
  SIAC/ICC awards are marked persuasive, excluded from governing selection,
  and still shown.
- **AAR/AAAR rulings bind only their own applicant** and never govern for
  other taxpayers.
- **An SLP dismissed without reasons is NOT affirmance on the merits.**
  Only a dismissal with explicit endorsement produces an Affirmed edge.
- **A status is never asserted without a cited passage.** No evidence means
  Unknown, never a guess.

## Engine

Three stages, all deterministic:

1. **Detection** (`detect`): V1-style patterns (case name near a treatment
   verb in a 12-word window, `(supra)` short forms, verb-following phrases,
   sentence-initial operative formulas) plus V2 appellate-reversal patterns:
   "appeal allowed", "impugned judgment set aside", "reversed", "quashed".
   Reversals link to the impugned judgment by appeal number, CNR, party
   match (including the appellant/respondent swap on appeal), or
   "impugned judgment dated X". Negation ("appeal dismissed", "declined to
   overrule", noun-ish "the overruling") creates no edge. Ambiguous linkage
   creates no edge — the engine never guesses.
2. **Chains** (`chain`): a chain step is an appellate outcome only
   (Reversed / Affirmed edges). A step must go upward in the domain ladder
   and respect jurisdiction lineage: a chain never crosses jurisdictions
   except upward to the Supreme Court. A Maharashtra High Court cannot
   reverse a UP district judgment; the Supreme Court can reverse anything.
3. **Conclusion** (`conclude`): statuses resolve by kind precedence
   (Reversed = Overruled > Distinguished > Good law > Followed > Applied),
   the governing authority is selected (latest-in-chain, else highest
   forum), citations are ranked live-law-first (rank-down), and
   treatment-note lines are rendered for Reversed / Overruled /
   Distinguished citations.

## Ladder registry (data tables, not code)

`ladders::LADDERS` lists forums lowest-first per domain. Adding a domain
means adding a table row; resolution logic never branches on domain.

| Domain | Ladder (lowest → highest) |
|---|---|
| General civil | District Court → High Court → Supreme Court |
| Criminal | Magistrate → Sessions Court → High Court → Supreme Court |
| Tax (tribunal track) | ITAT → High Court → Supreme Court |
| Tax (advance-ruling track) | AAR → AAAR → High Court → Supreme Court |
| Company | NCLT → NCLAT → Supreme Court |
| Competition | CCI → NCLAT → Supreme Court |
| Securities | SAT → Supreme Court |
| Consumer | District Commission → State Commission → NCDRC → Supreme Court |
| Service | CAT → High Court (writ) → Supreme Court |
| Environment | NGT → Supreme Court |

Persuasive forums (foreign courts, international courts, arbitral tribunals)
appear in no ladder and can never outrank a domestic forum.

## Jurisdiction model

Every judgment carries forum + state + statute jurisdiction:

- The Supreme Court binds all states.
- A High Court ruling binds only its own state and is persuasive elsewhere.
- State Acts and state amendments match within their state only.
- A chain never crosses known-different states; an unknown side (national
  tribunals, unrecorded states) cannot prove a crossing, so upward steps
  are allowed — this is what lets AAR → AAAR → HC → SC resolve.

## API sketch

```rust
use citator_v2::{detect_all, resolve_ask, AskInput, Domain, Judgment, Forum};

// 1. Detect edges from a judgment's text.
let edges = detect_all(text, &source_judgment, &candidate_judgments);

// 2. Resolve an Ask.
let out = resolve_ask(&judgments, &edges, &cited_ids, &AskInput {
    state: Some("MH".to_string()),
    domain: Domain::Tax,
    applicant: Some("Acme Ltd".to_string()),
    good_law_only: false, // opt-in only
});
// out.governing  -> the authority the conclusion follows
// out.citations  -> all citations, ranked live-first, nothing dropped
// out.treatment_notes -> deterministic note lines
```

## Tests

```
cargo test
```

44 tests: unit tests for every ladder, chain resolution, conclusion
selection (latest-in-chain, highest-forum, persuasive exclusion, AAR rule,
SLP rule, rank-down, good-law-only), detection patterns and guards, plus a
synthetic multi-domain fixture eval (`tests/fixtures_eval.rs`): tax chain
AAR → AAAR → HC → SC, criminal chain Magistrate → Sessions → HC → SC,
consumer chain District → State → NCDRC → SC, and cross-case rules in
every domain.

## Integration with Juris Vault AI (Phase 2)

The crate is wired into `~/workspace/legal-rag` as a path dependency behind
an environment kill switch that **defaults to V1 behavior**. When the switch
is on, V2 resolution feeds Ask citation statuses, the verdict's governing
authority, and treatment notes. Verification happens on the test instance
(:3001) only; production (:3000) is never touched by this work.

## Deferred, with reasons

- **Web verification for authorities with no corpus evidence** — needs its
  own provenance + scope pass; V2 stays corpus-internal like V1.
- **Public primary-authority corpus** (India Code, eGazette, court sites) —
  the data the chain engine needs to answer for *any* authority, not just
  vault uploads; a separate ingestion arc.
- **District / tribunal data quality** — eCourts and tribunal records vary
  in completeness; chain coverage there will be partial at first.
- **SLP dismissals with reasons on the merits** — only explicit endorsement
  ("affirm", "agree with") counts as affirmance today; subtler merit
  language is deliberately not inferred.
