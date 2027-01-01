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

## Court case sync checklist (Phases A–F, `feat/court-case-sync`)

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
