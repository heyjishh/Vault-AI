# Deploying Juris Vault AI

One image, one command. The image contains everything: the Rust API, the
user app, the admin Command Center, the OCR sidecar (Surya; pages
rendered with poppler), and the stealth web-search sidecar.

## Quick start

```bash
./deploy.sh
```

That is the whole flow. On first run it:

1. Creates `.env` from `.env.example` and generates a random JWT secret.
2. Stops and tells you if the Cloudflare placeholders are still unfilled —
   edit `.env` (your account ID + API token; see the ready-made block in
   `.env.example`), then re-run.
3. Builds the image and starts the container.
4. Waits for health, then prints the URLs.

- App: `http://localhost:3000/`
- Admin Command Center: `http://localhost:3000/admin`
- Host port is `LEGAL_RAG_PORT` in `.env` (default 3000).

Register the first account in the app. Any email listed in
`LEGAL_RAG_ADMIN_EMAILS` (`.env`) is promoted to admin automatically and
gets the Command Center link.

## Without the script

```bash
cp .env.example .env   # fill in provider keys + JWT secret
docker compose up -d --build
```

## Day-to-day

```bash
./deploy.sh logs       # follow logs
./deploy.sh restart    # restart the app
./deploy.sh down       # stop (data volume is kept)
```

## What's inside the image

| Piece | Source |
|---|---|
| Rust server (`legal-rag-server`) | `crates/`, release build, `--locked` |
| User app | `frontend/` → served at `/` |
| Admin Command Center | `frontend/admin/` → served at `/admin` |
| OCR | Surya (`tools/ocr/surya_sidecar.py`), the only OCR engine; poppler `pdftoppm` renders pages. The sidecar's Python dep (surya-ocr) is operator-installed or run as a separate service |
| Web-search sidecar | `tools/web` uv venv (invisible-playwright); its patched Firefox downloads on first search |
| Reranker | Local cross-encoder service (`tools/rerank/bge_reranker_sidecar.py`, bge-reranker-v2-m3) via `LEGAL_RAG_RERANK_URL`; LLM listwise reranker optional (`LEGAL_RAG_RERANKER=llm`) |

## Persistence

Snapshots (chunks, knowledge graph, documents, users) live in the
`legal-rag-data` volume at `/data` (`LEGAL_RAG_DATA_DIR`). Back it up with
any volume tooling; the app restores from it on boot.

## Optional: SereneDB vector store

```bash
docker compose --profile serenedb up -d
# and in .env:
SERENEDB_URL=postgres://postgres@serenedb:7890/postgres
```

When `SERENEDB_URL` is set, vectors persist in SereneDB and JSON snapshots
are skipped. Verify SereneDB's data directory against its current Docker
docs before relying on the compose volume for production persistence.

## Notes

- The server binds `0.0.0.0:3000` inside the container (compose sets
  `LEGAL_RAG_ADDR`); outside Docker the default stays `127.0.0.1:3000`.
- `.env` is never baked into the image (`.dockerignore`); compose injects
  it at runtime.
- Vault S3/R2 ingest is configured purely through `.env`
  (`LEGAL_RAG_S3_*` + standard AWS credential chain).
- Building needs network access for crates.io, npm, PyPI, and uv — the
  runtime container needs outbound HTTPS for your model provider, S3,
  and (optionally) web search.

## Court case sync checklist (Phases A–F + G1–G6, `feat/fetch-everything-v2`)

Built, not yet deployed. Before enabling on prod, in order:

1. **Schema first, schema-only.** Apply migrations **001–014** with
   `migrate-json-to-pg --schema-only` before restart (010 registry, 011
   court_cases/documents/hearings/links/snapshots/change-events, 012 ingest
   queue, 013 hearing proposals, 014 summary cache + aliases/relations +
   adapter columns). All additive/idempotent; never a full re-migrate.
2. **Seed upsert.** The registry seed (3 families, 42 courts, 285 benches,
   6,058 case types) is embedded in the binary and upserted idempotently at
   boot on the bulk writer lane; the API serves the embedded copy, so
   dropdowns work even before the upsert lands. Verify the boot log line
   `court registry seed upsert queued` and spot-check
   `GET /api/v1/court-registry/courts?family=tribunal` (16 rows incl. IPAB).
3. **Dry-run counts before enabling.** `GET /api/v1/court-cases/backfill/dry-run`
   (admin only) reports grouping counts over current corpus documents and
   mutates nothing. Compare cases/documents/skipped against expectations.
   Court cases are stored in the JSON store (`court_cases.json`); grouping
   is lazy, idempotent, regroups only when the corpus count changes, and
   the 011–014 Postgres tables are reserved schema — no PG backfill exists
   or runs at boot.
4. **Sync job.** The daily-sync tick is in-app (6-hour interval,
   standby-aware; adaptive cadence inside: daily near a hearing, weekly
   otherwise, disposed stops). No separate cron to install. Admins can force
   a run with `POST /api/v1/court-cases/sync/run`. Public no-captcha routes
   only — a captcha wall records `needs_manual`, never a solve attempt.
5. **Smoke after deploy.** Registry cascade (SC/HC/tribunal), CNR detect,
   lookup hit + `needs_manual` miss, manual import, matter link
   (viewer/admin-non-member denied), summary generate + cache hit, alias
   lookup (e.g. ITAT ack number), IPAB lookup routing to HC-DELHI, alerts
   and proposal confirm/discard on a linked case.
6. **Rollback.** Additive schema + embedded seed: rolling back the binary
   leaves 010–014 tables unused; no data migration to undo. Court-case
   links/proposals created meanwhile are inert without the new binary.
7. **G1 open-data ingest (operator, dry-run first).** Convert each
   parquet shard to JSONL before ingest (no parquet reader in the
   binary): DuckDB `COPY (SELECT * FROM 'shard.parquet') TO
   'shard.jsonl'` or pyarrow. Either post `records_text` (JSONL/JSON,
   64 MB body cap, admin only) or host the JSONL at a public https URL
   and set `LEGAL_RAG_OPEN_DATA_INDEX_URL` (fetch is rate-limited,
   redirects are not followed, private/loopback hosts rejected).
   Run `POST /api/v1/court-cases/open-data/ingest` with
   `dry_run: true` (the default) first and check seen/new/merged/
   duplicate/withheld/skipped counts per shard; only then re-run with
   `dry_run: false`. **Withheld list:** supply the current withheld
   identifiers (CNR / canonical key / pdf url / pdf key / basename) on
   every run — they block incoming records and remove stored
   cases/documents; an empty list on a later run does not resurrect
   anything, but a withheld order in a new shard would land.
   **Attribution:** Dattam Labs CC-BY-4.0 attribution rides the ingest
   response and each merged case's provenance; verify it on one merged
   case detail after the first real run, and keep it wherever the data
   is shown/exported.
8. **G2 cause-list URL verification (operator, per bench).** Adapter
   URL templates ship `url_verified=false` — they are NOT confirmed
   live. Before enabling `fetch: true` for an adapter, open the
   template URL for a real date in a browser, confirm it is the
   official public cause list for that bench (and its terms/robots
   allow a once-daily fetch), and correct the template in
   `crates/server/src/cause_list.rs` if the portal path differs; only
   then flip `url_verified`. Until verified, post extracted text
   (`text`, dry-run first) — that path needs no URL. Fetch is
   host-pinned, rate-limited per adapter, 16 MB-capped, and stops on a
   captcha/login wall; a PDF response is rejected for operator text
   extraction. Check the dry-run report (matched/review-only/unmatched)
   before a real run; party-only and ambiguous matches never apply.
9. **G5 facet first scan.** The first search/detail/coverage request
   after deploy classifies every unchecked case from title/order titles
   and saves the JSON store once (`ensure_facets`). Trigger it yourself
   off-peak (one authenticated `GET /api/v1/court-cases/coverage`),
   watch latency/RAM on the backend, and confirm coverage shows
   practice-area/precedent inferred counts > 0 before announcing the
   facets. Later scans are incremental (new orders re-mark a case).
10. **G3–G5 smoke.** Research workspace facets + exact CNR hit first,
    order viewer (official embed + corpus text), Add-to-Workspace
    duplicate banner + receipt + pending proposal (no silent hearing),
    fallback chain links open the right public searches, whole-case
    analysis generate + cache hit + documents-unavailable reasons,
    coverage counts vs the dry-run/ingest counts above.
