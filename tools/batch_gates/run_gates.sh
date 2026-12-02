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
  echo "--- embed health ---"; curl -s -m 5 http://127.0.0.1:8083/health || echo "embed unreachable"
  echo; echo "--- rerank health ---"; curl -s -m 5 http://127.0.0.1:8081/health || echo "rerank unreachable"
  echo
  echo "--- bedrock access ---"
  python3 - <<'PY' 2>&1 | head -40
# Raw SigV4 REST (box botocore predates the availability/jobs APIs).
try:
    import botocore.session, urllib.request, urllib.error, json
    from botocore.auth import SigV4Auth
    from botocore.awsrequest import AWSRequest
    sess = botocore.session.get_session()
    creds = sess.get_credentials().get_frozen_credentials()
    def call(path):
        req = AWSRequest(method="GET", url=f"https://bedrock.ap-south-1.amazonaws.com{path}")
        SigV4Auth(creds, "bedrock", "ap-south-1").add_auth(req)
        prepared = req.prepare()
        http_req = urllib.request.Request(prepared.url, headers=dict(prepared.headers))
        try:
            with urllib.request.urlopen(http_req, timeout=30) as r:
                return r.status, r.read().decode()[:1200]
        except urllib.error.HTTPError as e:
            return e.code, e.read().decode()[:600]
        except Exception as e:
            return None, str(e)
    for label, path in [
        ("availability 120b", "/foundation-model-availability/openai.gpt-oss-120b-1%3A0"),
        ("availability 20b", "/foundation-model-availability/openai.gpt-oss-20b-1%3A0"),
        ("jobs", "/model-invocation-jobs?maxResults=5"),
    ]:
        code, body = call(path)
        print(label, "HTTP", code, body.replace("\n", " ")[:500])
except ImportError:
    print("botocore unavailable")
PY
  echo "--- server.log tail ---"; tail -5 server.log 2>/dev/null | cut -c1-200 || echo "no server.log in cwd"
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

# fetch-print: emit one base64 chunk of gzip($GATES_OUT/$FETCH_FILE)
# to stdout. The workflow's OIDC role cannot read the report bucket
# (403), so report files travel over SSM stdout in chunks instead.
if [ "$PHASE" = "fetch-print" ]; then
  SRC="$GATES_OUT/${FETCH_FILE:?FETCH_FILE required}"
  if [ ! -f "$SRC" ]; then echo "FETCH_MISSING $SRC"; exit 3; fi
  GZ="/tmp/jv-fetch-print.gz"
  gzip -n -c "$SRC" > "$GZ"
  TOTAL=$(stat -c %s "$GZ")
  OFF="${FETCH_OFFSET:-0}"
  echo "FETCH_TOTAL=$TOTAL FETCH_OFFSET=$OFF"
  dd if="$GZ" bs=9000 skip=$((OFF / 9000)) count=1 status=none | base64 -w 0
  echo
  echo "FETCH_CHUNK_END"
  exit 0
fi

cargo build --release --manifest-path tools/batch_gates/gates-bin/Cargo.toml 2>&1 | tail -3
BIN="tools/batch_gates/gates-bin/target/release/batch-gates"
set +e
"$BIN" "$PHASE"
CODE=$?
set -e
echo "→ batch-gates $PHASE exit=$CODE"
exit "$CODE"
