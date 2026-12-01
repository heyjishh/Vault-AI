#!/bin/bash
# Deploy the backend on the backend box. Runs as `hatch` from the repo root
# (invoked via SSM as: su hatch -c 'cd /home/hatch/workspace/legal-rag
# && git pull --ff-only origin main && ./scripts/ci/deploy-backend.sh').
#
# Pulls main, rebuilds, restarts prod on the new binary, verifies /health.
# The running prod's LEGAL_RAG_* launch overrides (embeddings sidecar,
# reasoning effort) are carried forward from /proc/<pid>/environ, because
# they live in the launch env, not in .env — a plain restart would drop
# them and prod would fall back to Cloudflare embeddings.
set -euo pipefail

cd /home/hatch/workspace/legal-rag
export PATH="$HOME/.cargo/bin:$PATH"

# --- capture the running prod's launch overrides, if prod is up --------
# Prod is the process LISTENING on :3000 — never pgrep, which returns the
# test instance (:3001) first and would kill the wrong server.
OLD_PID="$(ss -ltnp 2>/dev/null | sed -n 's/^.*:3000 .*pid=\([0-9][0-9]*\).*$/\1/p' | head -1)"
if [ -n "$OLD_PID" ] && ! tr '\0' ' ' < "/proc/$OLD_PID/cmdline" 2>/dev/null | grep -q 'legal-rag-server'; then
  echo "✗ PID $OLD_PID on :3000 is not legal-rag-server; refusing to touch it"
  exit 1
fi
OVERRIDES_FILE="/tmp/jv-prod-overrides.env"
rm -f "$OVERRIDES_FILE"
if [ -n "$OLD_PID" ] && [ -r "/proc/$OLD_PID/environ" ]; then
  tr '\0' '\n' < "/proc/$OLD_PID/environ" | grep '^\(LEGAL_RAG_\|SERENEDB_URL=\)' > "$OVERRIDES_FILE" || true
  echo "→ Carrying forward $(wc -l < "$OVERRIDES_FILE" | tr -d ' ') launch override(s) from prod PID $OLD_PID"
else
  echo "→ No running prod found; starting with .env only (launch overrides absent — see scripts/ci/README.md)"
fi

# --- build ---------------------------------------------------------------
cargo build --release
NEW_BIN="./target/release/legal-rag-server"
echo "→ New binary: $(stat -c '%y %s' "$NEW_BIN")"

# --- restart the embeddings sidecar when its code changed -------------
# The sidecar serves the repo file via jv-embed.service; a pull that
# changes it must restart the unit or the old code keeps serving.
# Change-gated on the pull's reflog entry (HEAD@{1} is the pre-pull
# HEAD after --ff-only); restarts when the reflog is unavailable.
# Runs before the prod restart so a sidecar failure aborts with the
# old prod + old sidecar still serving.
if systemctl list-unit-files jv-embed.service >/dev/null 2>&1; then
  if git diff --quiet 'HEAD@{1}' HEAD -- tools/embed/bge_m3_embeddings_sidecar.py 2>/dev/null; then
    echo "→ Embeddings sidecar unchanged; leaving jv-embed running"
  else
    echo "→ Embeddings sidecar changed; restarting jv-embed"
    if sudo -n systemctl restart jv-embed 2>/dev/null || systemctl --user restart jv-embed 2>/dev/null; then
      SIDECAR_OK=""
      for _ in $(seq 1 60); do
        if curl -fs "http://127.0.0.1:8083/health" >/dev/null 2>&1; then
          SIDECAR_OK=1
          break
        fi
        sleep 2
      done
      if [ -z "$SIDECAR_OK" ]; then
        echo "✗ embeddings sidecar did not become healthy after restart"
        exit 1
      fi
      echo "→ Embeddings sidecar healthy"
    else
      echo "⚠ could not restart jv-embed (no sudo / no user unit); old sidecar code still serving — restart it manually"
    fi
  fi
fi

# --- restart the reranker sidecar when its code changed ----------------
# Same change-gate as jv-embed. The reranker degrades gracefully
# (retrieval order) when down, so a restart failure warns instead of
# aborting — but it must be visible, never silent.
for RERANK_UNIT in jv-rerank rerank bge-reranker; do
  if systemctl list-unit-files "$RERANK_UNIT.service" >/dev/null 2>&1; then
    if git diff --quiet 'HEAD@{1}' HEAD -- tools/rerank/bge_reranker_sidecar.py 2>/dev/null; then
      echo "→ Reranker sidecar unchanged; leaving $RERANK_UNIT running"
    else
      echo "→ Reranker sidecar changed; restarting $RERANK_UNIT"
      if sudo -n systemctl restart "$RERANK_UNIT" 2>/dev/null || systemctl --user restart "$RERANK_UNIT" 2>/dev/null; then
        RERANK_OK=""
        for _ in $(seq 1 60); do
          if curl -fs "http://127.0.0.1:8081/health" >/dev/null 2>&1; then
            RERANK_OK=1
            break
          fi
          sleep 2
        done
        if [ -n "$RERANK_OK" ]; then
          echo "→ Reranker sidecar healthy: $(curl -fs http://127.0.0.1:8081/health)"
        else
          echo "⚠ reranker sidecar did not become healthy after restart (queries degrade to retrieval order)"
        fi
      else
        echo "⚠ could not restart $RERANK_UNIT (no sudo / no user unit); old reranker code still serving — restart it manually"
      fi
    fi
    break
  fi
done

# --- restart prod --------------------------------------------------------
if [ -n "$OLD_PID" ]; then
  echo "→ Stopping prod PID $OLD_PID"
  kill "$OLD_PID" || true
  # SIGTERM can hang while an ingest is stuck in an LLM call (reqwest has
  # no timeout); give it 30s, then SIGKILL.
  for _ in $(seq 1 30); do
    kill -0 "$OLD_PID" 2>/dev/null || break
    sleep 1
  done
  if kill -0 "$OLD_PID" 2>/dev/null; then
    echo "→ Prod did not exit on SIGTERM; SIGKILL"
    kill -9 "$OLD_PID" || true
    sleep 2
  fi
fi

echo "→ Starting prod on the new binary"
(
  set -a
  [ -s "$OVERRIDES_FILE" ] && . "$OVERRIDES_FILE"
  set +a
  exec env LEGAL_RAG_ADDR=0.0.0.0:3000 "$NEW_BIN"
) >> server.log 2>&1 < /dev/null &
NEW_PID=$!
echo "→ Prod PID $NEW_PID"

# --- verify ---------------------------------------------------------------
echo "→ Waiting for /health"
HEALTHY=""
# 180 x 5s = 15 min: prod startup loads state from Postgres and
# rebuilds in-memory indexes; measured ~6-7 min at pilot scale
# (194 docs / 21k graph entities, 2026-12-01) and it grows with
# the corpus. The old 300s window nearly failed a good deploy.
for _ in $(seq 1 180); do
  if curl -fs "http://127.0.0.1:3000/health" >/dev/null 2>&1; then
    HEALTHY=1
    break
  fi
  sleep 5
done
if [ -z "$HEALTHY" ]; then
  echo "✗ prod did not become healthy on :3000"
  tail -50 server.log || true
  exit 1
fi
echo "→ /health OK"
curl -fs "http://127.0.0.1:3000/health" | head -c 500
echo
echo "✓ Backend deployed"
