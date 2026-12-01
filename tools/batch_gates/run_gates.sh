#!/bin/bash
# Phase B batch-gates runner — runs on the backend box as `hatch`
# (invoked via SSM from .github/workflows/batch-gates.yml).
# Usage: run_gates.sh probe|export|submit|collect
set -euo pipefail

PHASE="${1:?phase required}"
cd /home/hatch/workspace/legal-rag
export PATH="$HOME/.cargo/bin:$PATH"

# Source config env. Preferred: the running prod's environ (launch
# overrides). Fallback when prod is down/restarting: .env (the server
# loads it via dotenvy; holds DATABASE_URL) + the deploy script's
# carried-forward overrides file. The gates need PG + SereneDB +
# embeddings + Batch config — none of which require the prod process.
source_kv() { # file with KEY=value lines (dotenv / overrides shape)
  [ -f "$1" ] || return 1
  while IFS= read -r line; do
    case "$line" in
      DATABASE_URL=*|SERENEDB_URL=*|LEGAL_RAG_*|AWS_*)
        export "${line%%=*}=${line#*=}" ;;
    esac
  done < "$1"
}
ENV_SOURCES=""
PROD_PID="$(ss -ltnp 2>/dev/null | sed -n 's/^.*:3000 .*pid=\([0-9][0-9]*\)).*$/\1/p' | head -1)"
if [ -n "$PROD_PID" ] && [ -r "/proc/$PROD_PID/environ" ]; then
  while IFS= read -r -d '' kv; do
    case "$kv" in
      DATABASE_URL=*|SERENEDB_URL=*|LEGAL_RAG_*|AWS_*) export "$kv" ;;
    esac
  done < "/proc/$PROD_PID/environ"
  ENV_SOURCES="prod-environ(PID $PROD_PID)"
fi
if [ -z "${DATABASE_URL:-}" ] || [ -z "${SERENEDB_URL:-}" ] || [ -z "${LEGAL_RAG_BATCH_ROLE_ARN:-}" ]; then
  source_kv ./.env && ENV_SOURCES="$ENV_SOURCES .env"
  source_kv /tmp/jv-prod-overrides.env && ENV_SOURCES="$ENV_SOURCES overrides"
fi
echo "→ env sources:$ENV_SOURCES"
: "${DATABASE_URL:?DATABASE_URL missing from all env sources}"
: "${SERENEDB_URL:?SERENEDB_URL missing from all env sources}"
: "${LEGAL_RAG_BATCH_ROLE_ARN:?LEGAL_RAG_BATCH_ROLE_ARN missing from all env sources}"

if [ "$PHASE" = "diag" ]; then
  echo "--- listeners ---"; ss -ltnp 2>/dev/null | grep -E ':3000|:8083|:8081|:7890' || echo "none of 3000/8083/8081/7890 listening"
  echo "--- processes ---"; ps aux | grep -E 'legal-rag|embed|rerank|serene' | grep -v grep | head -12
  echo "--- memory ---"; free -m | head -3
  echo "--- server.log tail ---"; tail -30 server.log 2>/dev/null || echo "no server.log in cwd"
  echo "--- embed health ---"; curl -s -m 5 http://127.0.0.1:8083/health || echo "embed unreachable"
  echo; echo "--- rerank health ---"; curl -s -m 5 http://127.0.0.1:8081/health || echo "rerank unreachable"
  echo
  exit 0
fi

# OCR phases need poppler + tesseract; install if missing (tolerant:
# the bench reports tesseract_available=false rather than failing).
case "$PHASE" in
  ocr-prep|ocr-bench)
    command -v pdftoppm >/dev/null 2>&1 || sudo -n apt-get install -y -qq poppler-utils >/dev/null 2>&1 || echo "⚠ poppler-utils unavailable"
    command -v tesseract >/dev/null 2>&1 || sudo -n apt-get install -y -qq tesseract-ocr >/dev/null 2>&1 || echo "⚠ tesseract unavailable (triage arm will report not-measured)"
    ;;
esac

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
