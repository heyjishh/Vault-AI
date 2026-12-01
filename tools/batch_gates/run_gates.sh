#!/bin/bash
# Phase B batch-gates runner — runs on the backend box as `hatch`
# (invoked via SSM from .github/workflows/batch-gates.yml).
# Usage: run_gates.sh probe|export|submit|collect
set -euo pipefail

PHASE="${1:?phase required}"
cd /home/hatch/workspace/legal-rag
export PATH="$HOME/.cargo/bin:$PATH"

# Source the running prod's environment (DATABASE_URL, SERENEDB_URL,
# LEGAL_RAG_* batch config live in the launch env, not in .env).
PROD_PID="$(ss -ltnp 2>/dev/null | sed -n 's/^.*:3000 .*pid=\([0-9][0-9]*\)).*$/\1/p' | head -1)"
if [ -n "$PROD_PID" ] && [ -r "/proc/$PROD_PID/environ" ]; then
  while IFS= read -r -d '' kv; do
    case "$kv" in
      DATABASE_URL=*|SERENEDB_URL=*|LEGAL_RAG_*|AWS_*) export "$kv" ;;
    esac
  done < "/proc/$PROD_PID/environ"
  echo "→ sourced prod env from PID $PROD_PID"
else
  echo "✗ prod process on :3000 not found; cannot source env" >&2
  exit 1
fi
: "${DATABASE_URL:?DATABASE_URL missing from prod env}"
: "${SERENEDB_URL:?SERENEDB_URL missing from prod env}"
: "${LEGAL_RAG_BATCH_ROLE_ARN:?LEGAL_RAG_BATCH_ROLE_ARN missing from prod env}"

export GATES_OUT="${GATES_OUT:-/home/hatch/jv-gates}"
export GATES_RUN_ID="${GATES_RUN_ID:-$(date +%s)}"
mkdir -p "$GATES_OUT"
echo "→ phase=$PHASE run_id=$GATES_RUN_ID out=$GATES_OUT"

cargo build --release --manifest-path tools/batch_gates/gates-bin/Cargo.toml 2>&1 | tail -3
BIN="tools/batch_gates/gates-bin/target/release/batch-gates"
set +e
"$BIN" "$PHASE"
CODE=$?
set -e
echo "→ batch-gates $PHASE exit=$CODE"
exit "$CODE"
