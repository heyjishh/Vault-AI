# CNR / Case-Status Source Spike (Task 16)

Date: 2026-12-31 · Status: spike complete, awaiting JISHAN go-ahead to build
Scope: legitimate sources only. No scraping, no captcha bypass, no portal automation.

## Verdict

**No-build for an official-API integration (none is available to us).
Build the smallest legitimate version now: CNR validation + official-portal
deep-link + manual status import. Treat a commercial provider as a later,
contract-gated option — do not sign up or embed a key on this spike alone.**

Reason in one line: the only official programmatic route (NJDG / eCourts
Open API) is restricted to government and institutional litigants; the
public portals are captcha-gated human UIs, not APIs; commercial APIs exist
and are cheap, but their data provenance and our right to store/display/
resell what they return is not established by their marketing pages.

## What a CNR is

Case Number Record: 16 alphanumeric characters, unique per case in the
eCourts Case Information System, stable for the life of the case.
Layout: state code (2) + district code (2) + court establishment (2) +
serial (6) + filing year (4), e.g. the portal's own example
`MHAU019999992015`. Entered without hyphens/spaces. It is a lookup key,
not a credential — anyone can search a CNR they know.

Coverage limit: CNR/eCourts covers District & Taluka courts and High
Courts. It does **not** cover the Supreme Court (own system at sci.gov.in,
diary/case-number based), consumer commissions, or most tribunals
(NCLT, ITAT, CESTAT etc. run their own portals). A CNR feature must say
"district/High Court only" in the UI, not imply all-India coverage.

## Sources examined

### 1. eCourts public portals (official, human UI only)

- District/Taluka: services.ecourts.gov.in — "Search by CNR number",
  case status by party/case number/FIR/advocate, cause lists, orders.
- High Courts: hcservices.ecourts.gov.in — same, per High Court/bench.
  A CNR typed on the wrong portal returns nothing.
- Free, no login. Every search form requires solving a captcha.
- Also official: eCourts Services mobile app (CNR/QR search, "My Cases")
  and SMS `ECOURTS <CNR>` to 9766899899. These are end-user channels,
  not integration surfaces; automating SMS/app traffic would be abuse
  of a public service, not an API.
- Terms/disclaimer (services.ecourts.gov.in): content is "for reference
  purposes only", "not meant for legal evidence", accuracy/updation not
  guaranteed, verify with the concerned court/record; e-Committee/NIC
  disclaim liability. Copyright policy (eFiling portal, same programme):
  reproduction requires prominent source acknowledgement, no misleading
  context, third-party material needs the concerned court's permission.
- Constraint for us: captcha is an explicit anti-automation control.
  Solving/outsourcing it, or scraping behind it, breaks the portal's
  evident intent and is excluded by this task. Deep-linking a human to
  the portal, where the human solves the captcha, is ordinary use.

### 2. NJDG / eCourts Open API (official, restricted)

- National Judicial Data Grid (njdg.ecourts.gov.in): national repository
  of case status/orders/judgments from computerised district and High
  Courts, built for pendency monitoring.
- Open APIs exist under the National Data Sharing and Accessibility
  Policy, but access is issued as a departmental ID + authentication
  key to Central/State Government and institutional litigants within
  government (incl. semi-government bodies and PSUs), registered via
  the National API Exchange Platform (bharatapi.gov.in). Purpose stated
  by government: departments tracking/monitoring their own litigation.
  Expansion to non-institutional litigants has been "proposed" since
  2020–2023; no public opening to private developers was found as of
  this spike (Dec 2026 sources agree).
- Juris Vault AI is a private product, not a government institutional
  litigant. **We are not eligible.** Applying under a customer's
  government identity, or reselling NJDG data obtained that way, would
  exceed the stated purpose — not a route.
- Revisit trigger: an official notice opening the Open API to
  non-institutional/private users, or a customer who is itself an
  eligible institutional litigant asking us to integrate *their* key
  for *their* cases (then: their key, their data, contract first).

### 3. Individual court websites

High Court and tribunal sites publish cause lists/orders/case status
with their own search forms, commonly captcha-gated, each with its own
terms/disclaimer. There is no common API. Per-court integration is
N fragile integrations for data eCourts already aggregates for HC/
district. **Not recommended** except as deep-link targets where a
court is outside eCourts (Supreme Court, tribunals).

### 4. Commercial court-data APIs (private, contract-gated)

Providers found selling CNR lookup / case status / orders / cause lists
as REST APIs (prices as published Dec 2026, **unverified — several
comparison pages are provider-affiliated SEO; confirm on the provider's
own pricing page and in a contract before relying on any number**):

| Provider | Offer | Published price signal |
|---|---|---|
| eCourtsIndia (Billion Insights Ventures) | `GET /api/partner/case/{cnr}`, search, refresh, orders, cause lists, MCP server; claims SC + 25 HC + district + tribunals | ₹1.50/case detail PAYG, ₹0.50 enterprise base, ₹200 free credit |
| CourtMesh | CNR lookup, case search, CNR watch/monitoring + webhooks | ~₹0.10/credit, free tier |
| Vakeel360 | Case status/orders/cause lists, 25+ named courts/tribunals, X-API-Key | Monthly plans, quote on request |
| LegalKart | CNR records, orders, cause lists | Per-call, partly published |
| Surepass / Attestr / Claw LegalTech | CNR/case-status inside KYC/litigation-check suites | Quote-based |

Cost is not the blocker: even at ₹1.50/lookup, 1,000 tracked cases
refreshed daily ≈ ₹45k/month worst case, and refresh/monitoring
endpoints are quoted far cheaper. The blockers are legal/provenance:

1. **Provenance.** These APIs are built on public court data; at least
   one markets "force a live re-scrape from official eCourts servers".
   If the provider's collection itself defeats captchas or breaches
   portal terms, buying it launders the same conduct this spike
   excludes. Require a written statement of collection method and
   right to supply the data for commercial display/storage.
2. **Use rights.** Typical terms (e.g. Vakeel360's published API terms):
   internal business use, may serve clients and build value-added apps,
   may **not** resell/redistribute raw API access or build a competing
   database. Juris Vault storing case status inside a customer's own
   matter is plausibly "value-added/internal"; building a cross-customer
   case database or public case search from it plausibly is not.
   Needs a contract clause naming our exact use: store per-matter,
   display to the matter's users, retain history, export.
3. **Accuracy/freshness.** Mirrored records lag the portal until
   refreshed; official data itself is "reference only, not legal
   evidence". UI must show source + fetched-at + "verify on eCourts"
   and never present status as certified.
4. **Sensitive cases.** Party names/status can involve sealed,
   in-camera, juvenile, or sexual-offence matters where courts
   restrict identity disclosure. A provider feed does not transfer
   that judgement to us. Mitigation: only fetch CNRs a user entered
   for their own matter (no party-name fishing, no bulk harvest),
   no public indexing, delete on matter deletion.
5. **DPDP.** Party/advocate names are personal data. User-entered CNR
   for their own case = their instruction; minimise fields stored,
   purpose-limit to the matter, honour erasure with the matter.
6. **Vendor risk.** Young providers, SEO-heavy claims ("35 crore+
   records"), no published SLA found. Any integration must be behind
   one adapter, feature-flagged, with manual import as fallback, so
   losing the vendor loses nothing structural.

## Recommendation: smallest legitimate integration (build now)

No external call at all in v1:

1. **CNR field validation** on the matter (already in schema as
   `cnr: Option<String>`): normalise (strip spaces/hyphens, uppercase),
   validate `^[A-Z]{4}[0-9]{2}[0-9]{6}[0-9]{4}$`-shape (16 chars;
   establishment digits included), reject otherwise with a plain error.
   Validation proves shape only — never claim the case exists.
2. **Official deep-link**: "Check on eCourts" button opening the
   district or High Court portal (user picks court level, or store it
   on the matter) in a new tab, CNR shown with a copy button — portals
   do not accept a prefilled CNR via URL, and the human solves the
   captcha. Label: "Official eCourts portal — district/High Court
   cases. Status there is for reference; verify with the court record."
   Also show the SMS option (`ECOURTS <CNR>` → 9766899899) as text.
3. **Manual status import**: user pastes/types stage, next hearing
   date, last order date from the portal into the matter's existing
   stage/hearing fields, stamped `source: manual-ecourts`,
   `checked_at`, `checked_by`. This is the user's own data entry from
   a public record — no terms issue, works for SC/tribunals too.
4. **No** background polling, no stored portal HTML/PDFs fetched by us,
   no captcha handling anywhere in the codebase.

This ships the user value (one-click to the authoritative status, CNR
kept with the matter, next date tracked) with zero third-party
dependency and zero terms exposure.

## Later option: commercial provider (only on explicit go-ahead)

Gate checklist before any key is bought or code written:

- [ ] Provider chosen after checking its own pricing/terms pages
      directly (not comparison SEO) — eCourtsIndia and CourtMesh
      publish the most; Vakeel360 names coverage most precisely.
- [ ] Written answers: collection method, right to supply for
      commercial per-matter storage/display, retention after
      termination, sealed/sensitive-case handling, data residency,
      sub-processors, SLA, price lock.
- [ ] Trial on free credit with CNRs we already lawfully know;
      measure field completeness/freshness vs the portal by hand.
- [ ] Adapter behind feature flag + per-matter opt-in ("Fetch status"
      button, user-initiated first; scheduled refresh only if terms
      and cost allow), source + fetched-at shown, manual import kept
      as fallback, hard monthly spend cap.
- [ ] Party-name search stays out of scope unless separately approved
      (it changes the privacy posture from "my case" to "anyone").

## Explicitly not doing

- Scraping eCourts/court portals, captcha solving/outsourcing, SMS/app
  automation, NJDG access under someone else's eligibility, bulk CNR
  enumeration, public case-status search built on any of the above.

## Sources (read 2026-12-31)

- eCourts district services portal + terms/disclaimer:
  services.ecourts.gov.in (CNR search form, captcha, reference-only
  disclaimer); eFiling copyright policy: csc.ecourts.gov.in
- NJDG Open API eligibility: PIB release PRID=1848425; Dept. of Justice
  / e-Committee 2020 registration letter (departmental ID + key,
  institutional litigants within government, NAPIX registration);
  NJDG descriptions 2023 (expansion to non-institutional litigants
  "proposed")
- Commercial providers: ecourtsindia.com/api + /api/docs,
  courtmesh.ai pricing, vakeel360.com/api/docs (incl. API terms);
  comparison summaries jurisgrid.com, clawlaw.in — treated as
  provider-adjacent, prices unverified
