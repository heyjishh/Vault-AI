# Stabilization runbook — 2026-12-05

Authority: JISHAN, "do whatever is best" (blue-green hold lifted).

## Root cause (48h)

Not a crash loop. Two memory defects, both mitigated, plus the
restart bind window:

1. SereneDB OOM (Dec 4 ~20:34Z, 11.3 GiB anon-rss during SC
   apply upserts). Mitigated: systemd MemoryMax=9G +
   Restart=on-failure + `SET GLOBAL memory_limit='6GB'`
   (resets on serened restart — now baked into the unit via
   ExecStartPost in memory-guardrails.sh).
2. BM25 in-memory index OOM-killed prod (12.5 GiB RSS at ~2M
   records). Mitigated: BM25 disabled; tantivy replacement
   pending the chunk-store decision.
3. Restart 502 class: prod loads state (~6–12 min) before
   binding; nginx 502s throughout every restart. Removed by
   blue-green (fff5702): warm on idle port, health-gate, flip
   nginx, stop old.

## Execute (backend shell, in order)

1. Diagnostics: process RSS table, `free -m`, dmesg OOM lines,
   serenedb unit state, live port. Record.
2. `git pull --ff-only origin main` (CI green required first).
3. Memory guardrails:
   `bash scripts/ops/memory-guardrails.sh`
   then restart sidecars to apply caps:
   `sudo systemctl restart serenedb jv-embed jv-rerank`
   (serenedb restart reapplies the 6GB limit via ExecStartPost;
   verify `SHOW GLOBAL VARIABLES LIKE 'memory_limit'` or unit
   log line). Verify prod health after.
4. Watchdog:
   `sudo install -m 755 scripts/ops/jv-watchdog.sh /usr/local/bin/`
   `sudo install -m 644 scripts/ops/jv-watchdog.{service,timer} /etc/systemd/system/`
   `sudo systemctl daemon-reload && sudo systemctl enable --now jv-watchdog.timer`
5. Blue-green deploy (controlled restart proof):
   - Backend: `JV_DEPLOY_ORCHESTRATED=1 ./scripts/ci/deploy-backend.sh`
     Expect `BLUEGREEN_READY old=<pid>:<port> new=<pid>:<port>`.
     If it falls back to kill-first (memory preflight), stop
     and report — do not force.
   - Frontend (i-013449c22485f1e01): point nginx upstream at
     the new port, `nginx -t && systemctl reload nginx`.
   - Verify public: `curl https://jurisvault.ai/api/v1/auth/me`
     → 401; probe log shows zero 502s across the flip.
   - Backend: stop old PID (from /tmp/jv-deploy-bluegreen.state),
     write new port to /tmp/jv-prod-live-port.
6. SC apply resume (serialized: one apply group at a time so
   prod keeps headroom):
   - Stage executor + phasec-bin (built from current main) to
     S3 `_bootstrap/jv-phasec/executor/`; delete backend
     /tmp/phasec; restart supervisors; terminate OCR workers.
   - Run stranded repair dry-run, review, --apply, --verify.
   - SC-00006 apply when embed done; SC-00007 after repair
     re-OCR → second pass → embed.
   - Per-shard reconciliation (`phasec reconcile`) all 8 SC
     shards; retrieval proof; citator backfill; BM25 tantivy.
7. Report: root cause, downtime windows (probe log), what
   deployed, zero-502 restart proof, SC apply state, risks.

## Remaining risks

- Blue-green overlap memory: preflight guards it (old RSS
  x1.3 + 1 GiB); flip while apply is idle.
- SereneDB limit reapply depends on psql availability in
  ExecStartPost; verify the log line after first restart.
- Chunk-store decision still open (JSON snapshot path cannot
  hold 137M chunks); Acts apply waits on it.
- BM25 tantivy switch rides with the chunk-store decision.
