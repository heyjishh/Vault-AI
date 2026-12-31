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
#
# Blue-green restart (orchestrated deploys only, JV_DEPLOY_ORCHESTRATED=1,
# set by scripts/ci/deploy.sh): the new binary starts on the idle port
# (3000 <-> 3002 ping-pong) and loads state while the old prod keeps
# serving. Only once the new process is healthy does deploy.sh flip the
# micro's nginx upstream and stop the old process, so the ~12-minute
# state-load 502 window disappears. A memory preflight guards the dual
# residency: if MemAvailable cannot cover the old prod's RSS plus
# headroom, the script falls back to the legacy kill-first restart on
# the live port (never dual-load into an OOM). Standalone runs (no
# orchestrator to flip nginx) always take the legacy path.
# JV_DEPLOY_BLUEGREEN=0 forces the legacy path.
# Single-writer lock: the warming process starts STANDBY (JSON
# writes refused, snapshot saver skipped, mutations 503,
# /health standby:true) while the old prod holds
# <data_dir>/.writer.lock. When the old process exits it takes
# the lock, reloads JSON + Postgres state, claims the snapshot
# epoch, and only then serves writes. No script action needed;
# LEGAL_RAG_WRITER_LOCK=off disables the guard.
#
# FIRST DEPLOY OF THE LOCK BINARY IS LEGACY KILL-FIRST,
# automatically: if the running prod holds no writer lock (old
# binary, or LEGAL_RAG_WRITER_LOCK=off), a blue-green warm-up
# would take the lock immediately, believe itself the writer,
# and dual-write against the old prod — so the pre-restart
# checklist below forces the legacy path in that case.
# Blue-green is used only once the live prod holds the lock.
#
# Pre-restart checklist (after build, before any restart):
# prod env sanity (JWT secret present/>=32/not dev default —
# auto-rotated and persisted to .env when missing/short/dev,
# mock flags off, LEGAL_RAG_DB_TLS unset, connectors.json
# 0600), then migrate-json-to-pg --schema-only with the NEW
# binary (001+002+003, idempotent) and case-table verify.
# Any failure aborts with the old prod still serving.
set -euo pipefail

cd /home/hatch/workspace/legal-rag
export PATH="$HOME/.cargo/bin:$PATH"

# Keep the prod watchdog current: install if changed (the unit
# runs /usr/local/bin/jv-watchdog.sh every 60s).
if [ -f scripts/ops/jv-watchdog.sh ] && ! cmp -s scripts/ops/jv-watchdog.sh /usr/local/bin/jv-watchdog.sh 2>/dev/null; then
  sudo -n install -m 755 scripts/ops/jv-watchdog.sh /usr/local/bin/jv-watchdog.sh 2>/dev/null \
    && echo "→ watchdog updated" || echo "→ watchdog update skipped (no sudo)"
fi

# --- find the live prod ---------------------------------------------------
# Prod is the legal-rag-server process LISTENING on :3000 or :3002 —
# never pgrep, which returns the test instance (:3001) first and would
# kill the wrong server. /tmp/jv-prod-live-port records the live port
# after each successful deploy; discovery verifies it against the
# actual listener and refuses to guess when both ports are occupied.
listener_pid() {
  # sudo first: prod may run as root (a root-run deploy leaves a
  # root-owned prod), and unprivileged ss hides other users'
  # pids — discovery then wrongly reports "no running prod".
  { sudo -n ss -ltnp 2>/dev/null || ss -ltnp 2>/dev/null; } \
    | sed -n "s/^.*:$1 .*pid=\([0-9][0-9]*\).*$/\1/p" | head -1
}
# Owner-agnostic fallback: /proc cmdlines are world-readable.
# If exactly one legal-rag-server process exists and exactly
# one candidate port answers /health, that pid owns that port.
proc_scan_prod_pid() {
  local port="$1" pids="" pid
  for pid in $(pgrep -f 'legal-rag-server' 2>/dev/null); do
    is_prod_pid "$pid" && pids="$pids $pid"
  done
  set -- $pids
  [ "$#" -eq 1 ] || return 0
  if curl -fs -m 5 "http://127.0.0.1:$port/health" >/dev/null 2>&1; then
    echo "$1"
  fi
}
is_prod_pid() {
  [ -n "$1" ] && tr '\0' ' ' < "/proc/$1/cmdline" 2>/dev/null | grep -q 'legal-rag-server'
}
LIVE_PORT=""
OLD_PID=""
PID_3000="$(listener_pid 3000)"
PID_3002="$(listener_pid 3002)"
RECORDED_PORT=""
[ -r /tmp/jv-prod-live-port ] && RECORDED_PORT="$(tr -dc '0-9' < /tmp/jv-prod-live-port)"
for CANDIDATE in "$RECORDED_PORT" 3000 3002; do
  [ -n "$CANDIDATE" ] || continue
  CANDIDATE_PID="$(listener_pid "$CANDIDATE")"
  [ -n "$CANDIDATE_PID" ] || CANDIDATE_PID="$(proc_scan_prod_pid "$CANDIDATE")"
  if is_prod_pid "$CANDIDATE_PID"; then
    LIVE_PORT="$CANDIDATE"
    OLD_PID="$CANDIDATE_PID"
    break
  fi
done
if is_prod_pid "$PID_3000" && is_prod_pid "$PID_3002"; then
  # Mid-flip residue: a previous blue-green deploy warmed the new
  # prod but its flip/verify failed, leaving both listeners.
  # Converge instead of refusing (refusal wedged every later
  # deploy on 2026-12-05): the recorded live port's listener is
  # OLD (nginx still points there), the other is the warmed NEW.
  # Orchestrated: re-emit the blue-green state so deploy.sh
  # flips + stops OLD. Watchdog (non-orchestrated): stop NEW
  # and keep serving on the recorded port.
  if [ "$RECORDED_PORT" = "3002" ]; then
    RES_OLD_PID="$PID_3002"; RES_OLD_PORT=3002
    RES_NEW_PID="$PID_3000"; RES_NEW_PORT=3000
  else
    RES_OLD_PID="$PID_3000"; RES_OLD_PORT=3000
    RES_NEW_PID="$PID_3002"; RES_NEW_PORT=3002
  fi
  # Prefer the interrupted deploy's own assignment when its
  # state file still matches both listeners: the recorded port
  # can be stale relative to the state (it is only rewritten
  # after a completed flip), and re-deriving from it would
  # flip back to the older binary.
  if [ -r /tmp/jv-deploy-bluegreen.state ]; then
    ST_OLD_PID=""; ST_OLD_PORT=""; ST_NEW_PID=""; ST_NEW_PORT=""
    . /tmp/jv-deploy-bluegreen.state 2>/dev/null || true
    # shellcheck disable=SC2154
    if { [ "${OLD_PID:-}" = "$PID_3000" ] && [ "${NEW_PID:-}" = "$PID_3002" ]; } \
       || { [ "${OLD_PID:-}" = "$PID_3002" ] && [ "${NEW_PID:-}" = "$PID_3000" ]; }; then
      RES_OLD_PID="$OLD_PID"; RES_OLD_PORT="$OLD_PORT"
      RES_NEW_PID="$NEW_PID"; RES_NEW_PORT="$NEW_PORT"
      echo "→ Reusing interrupted deploy's state assignment"
    fi
  fi
  echo "→ Mid-flip residue: OLD PID $RES_OLD_PID on :$RES_OLD_PORT, NEW PID $RES_NEW_PID on :$RES_NEW_PORT"
  if [ "${JV_DEPLOY_ORCHESTRATED:-0}" = "1" ]; then
    if ! curl -fs -m 10 "http://127.0.0.1:$RES_NEW_PORT/health" >/dev/null; then
      echo "✗ warmed prod on :$RES_NEW_PORT is not healthy; refusing to flip to it"
      exit 1
    fi
    {
      echo "OLD_PID=$RES_OLD_PID"
      echo "OLD_PORT=$RES_OLD_PORT"
      echo "NEW_PID=$RES_NEW_PID"
      echo "NEW_PORT=$RES_NEW_PORT"
      echo "DEPLOY_SHA=$(git rev-parse HEAD 2>/dev/null || echo residue)"
    } > /tmp/jv-deploy-bluegreen.state
    echo "BLUEGREEN_READY old=$RES_OLD_PID:$RES_OLD_PORT new=$RES_NEW_PID:$RES_NEW_PORT (residue convergence)"
    exit 0
  fi
  echo "→ Non-orchestrated: stopping warmed PID $RES_NEW_PID on :$RES_NEW_PORT, keeping :$RES_OLD_PORT"
  kill "$RES_NEW_PID" 2>/dev/null || sudo -n kill "$RES_NEW_PID" 2>/dev/null || true
  for _ in $(seq 1 30); do kill -0 "$RES_NEW_PID" 2>/dev/null || break; sleep 1; done
  if kill -0 "$RES_NEW_PID" 2>/dev/null; then
    sudo -n kill -9 "$RES_NEW_PID" 2>/dev/null || kill -9 "$RES_NEW_PID" 2>/dev/null || true
  fi
  LIVE_PORT="$RES_OLD_PORT"
  OLD_PID="$RES_OLD_PID"
  PID_3000=""; PID_3002=""
  [ "$LIVE_PORT" = "3000" ] && PID_3000="$OLD_PID" || PID_3002="$OLD_PID"
fi
if [ -n "$LIVE_PORT" ]; then
  echo "→ Live prod: PID $OLD_PID on :$LIVE_PORT"
else
  LIVE_PORT=3000
  echo "→ No running prod found on :3000/:3002; cold start will use :3000"
fi
if [ "$LIVE_PORT" = "3000" ]; then BLUE_PORT=3002; else BLUE_PORT=3000; fi
OVERRIDES_FILE="/tmp/jv-prod-overrides.env"
# A root-run deploy can leave this file root-owned; the normal
# hatch-run deploy then dies on rm under set -e. Self-heal.
# JV_PRESERVE_OVERRIDES=1: a root shell pre-staged the file
# (root-owned prod case below); use it as-is.
if [ "${JV_PRESERVE_OVERRIDES:-0}" = "1" ] && [ -s "$OVERRIDES_FILE" ]; then
  echo "→ Using pre-staged launch overrides ($(wc -l < "$OVERRIDES_FILE" | tr -d ' ') lines)"
elif [ -n "$OLD_PID" ] && [ -r "/proc/$OLD_PID/environ" ]; then
  rm -f "$OVERRIDES_FILE" 2>/dev/null || sudo -n rm -f "$OVERRIDES_FILE" 2>/dev/null || true
  tr '\0' '\n' < "/proc/$OLD_PID/environ" | grep '^\(LEGAL_RAG_\|SERENEDB_URL=\)' > "$OVERRIDES_FILE" || true
  echo "→ Carrying forward $(wc -l < "$OVERRIDES_FILE" | tr -d ' ') launch override(s) from prod PID $OLD_PID"
elif [ -n "$OLD_PID" ]; then
  # Prod exists but its environ is unreadable (root-owned prod,
  # hatch-run deploy). Starting the new prod without the launch
  # overrides silently degrades it (Cloudflare embeddings
  # fallback) — refuse instead; a root shell must first copy
  # the overrides into $OVERRIDES_FILE owned by hatch.
  echo "✗ prod PID $OLD_PID environ unreadable; cannot carry launch overrides forward"
  echo "  Run as root: tr '\\0' '\\n' < /proc/$OLD_PID/environ | grep '^\\(LEGAL_RAG_\\|SERENEDB_URL=\\)' > $OVERRIDES_FILE && chown hatch $OVERRIDES_FILE"
  echo "  then re-run with JV_PRESERVE_OVERRIDES=1"
  exit 1
else
  echo "→ No running prod found; starting with .env only (launch overrides absent — see scripts/ci/README.md)"
fi

# --- build ---------------------------------------------------------------
cargo build --release
NEW_BIN="./target/release/legal-rag-server"
echo "→ New binary: $(stat -c '%y %s' "$NEW_BIN")"

# --- pre-restart checklist -------------------------------------------------
# Effective prod env = launch overrides (win) over .env, matching
# start_prod + dotenvy. Values are never printed; secrets are
# checked by presence/length only.
prod_env() {
  local key="$1" v=""
  if [ -s "$OVERRIDES_FILE" ] && grep -q "^${key}=" "$OVERRIDES_FILE"; then
    v="$(sed -n "s/^${key}=//p" "$OVERRIDES_FILE" | tail -1)"
  elif [ -f .env ] && grep -q "^${key}=" .env; then
    v="$(sed -n "s/^${key}=//p" .env | tail -1)"
  fi
  v="${v%$'\r'}"
  case "$v" in
    \"*\") v="${v#\"}"; v="${v%\"}" ;;
    \'*\') v="${v#\'}"; v="${v%\'}" ;;
  esac
  printf '%s' "$v"
}
flag_on() {
  case "$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]')" in
    1|true|yes|on) return 0 ;;
    *) return 1 ;;
  esac
}
checklist_fail() {
  echo "✗ Pre-restart checklist failed: $1"
  echo "  Aborting before restart; old prod (if any) is untouched and still serving."
  exit 1
}
echo "→ Pre-restart checklist"

# 1a. JWT secret: present, >=32 chars, not the public dev
# default (read from source so the copy cannot drift), and the
# dev opt-in off. Missing/short/dev-default auto-rotates
# instead of failing the deploy: a fresh 64-char secret is
# persisted to .env (0600, timestamped 0600 backup) and into
# the launch overrides when an entry exists there, so this
# deploy uses it and later deploys carry it from the new PID
# (or from .env when no override entry exists). Rotation
# invalidates existing sessions — intended, the old secret
# was unusable or unsafe anyway. The ALLOW_DEV opt-in still
# fails outright, checked before any rotation so a doomed
# deploy never churns the secret. Values are never logged.
JWT_SECRET="$(prod_env LEGAL_RAG_JWT_SECRET)"
JWT_SECRET="$(printf '%s' "$JWT_SECRET" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
DEV_JWT_SECRET="$(sed -n 's/.*DEV_JWT_SECRET[^=]*= *"\([^"]*\)".*/\1/p' crates/common/src/lib.rs | head -1)"
flag_on "$(prod_env LEGAL_RAG_ALLOW_DEV_JWT_SECRET)" \
  && checklist_fail "LEGAL_RAG_ALLOW_DEV_JWT_SECRET is on in prod env"
if [ -z "$JWT_SECRET" ] || [ "${#JWT_SECRET}" -lt 32 ] \
   || { [ -n "$DEV_JWT_SECRET" ] && [ "$JWT_SECRET" = "$DEV_JWT_SECRET" ]; }; then
  NEW_JWT_SECRET="$(openssl rand -hex 32 2>/dev/null \
    || head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
  [ "${#NEW_JWT_SECRET}" -eq 64 ] \
    || checklist_fail "could not generate a 64-char JWT secret for rotation"
  ENV_BACKUP=""
  if [ -f .env ]; then
    ENV_BACKUP=".env.bak-$(date +%Y%m%d%H%M%S)"
    [ -e "$ENV_BACKUP" ] && ENV_BACKUP="$ENV_BACKUP-$$"
    cp .env "$ENV_BACKUP" && chmod 600 "$ENV_BACKUP" \
      || checklist_fail "could not back up .env to $ENV_BACKUP before JWT rotation"
  fi
  ENV_TMP="$(mktemp ./.env.tmp.XXXXXX)" \
    || checklist_fail "could not create temp file for .env JWT rotation"
  if [ -f .env ]; then
    awk '!/^LEGAL_RAG_JWT_SECRET=/' .env > "$ENV_TMP" \
      || { rm -f "$ENV_TMP"; checklist_fail "could not rewrite .env for JWT rotation"; }
  fi
  printf 'LEGAL_RAG_JWT_SECRET=%s\n' "$NEW_JWT_SECRET" >> "$ENV_TMP"
  chmod 600 "$ENV_TMP" && mv "$ENV_TMP" .env && chmod 600 .env \
    || checklist_fail "could not persist rotated JWT secret to .env"
  OVERRIDES_UPDATED="no JWT entry in launch overrides (.env carries it)"
  if [ -s "$OVERRIDES_FILE" ] && grep -q '^LEGAL_RAG_JWT_SECRET=' "$OVERRIDES_FILE"; then
    OVR_TMP="$(mktemp "$(dirname "$OVERRIDES_FILE")/.jv-overrides.XXXXXX")" \
      || checklist_fail "could not create temp file for launch-overrides JWT rotation"
    awk '!/^LEGAL_RAG_JWT_SECRET=/' "$OVERRIDES_FILE" > "$OVR_TMP" \
      || { rm -f "$OVR_TMP"; checklist_fail "could not rewrite launch overrides for JWT rotation"; }
    printf 'LEGAL_RAG_JWT_SECRET=%s\n' "$NEW_JWT_SECRET" >> "$OVR_TMP"
    chmod 600 "$OVR_TMP" && mv "$OVR_TMP" "$OVERRIDES_FILE" \
      || checklist_fail "could not persist rotated JWT secret to launch overrides"
    OVERRIDES_UPDATED="launch overrides updated for this deploy"
  fi
  echo "  ⚠ LEGAL_RAG_JWT_SECRET was missing/short/dev-default (${#JWT_SECRET} chars); rotated to a new ${#NEW_JWT_SECRET}-char secret in .env${ENV_BACKUP:+ (backup $ENV_BACKUP)}, $OVERRIDES_UPDATED; existing sessions will need re-login"
  JWT_SECRET="$NEW_JWT_SECRET"
  unset NEW_JWT_SECRET ENV_BACKUP ENV_TMP OVERRIDES_UPDATED
  unset OVR_TMP 2>/dev/null || true
fi
[ "${#JWT_SECRET}" -ge 32 ] \
  || checklist_fail "LEGAL_RAG_JWT_SECRET is only ${#JWT_SECRET} characters; at least 32 required"
[ -n "$DEV_JWT_SECRET" ] && [ "$JWT_SECRET" = "$DEV_JWT_SECRET" ] \
  && checklist_fail "LEGAL_RAG_JWT_SECRET is the public dev default"
unset JWT_SECRET DEV_JWT_SECRET
echo "  ✓ LEGAL_RAG_JWT_SECRET present, >=32 chars, not the dev default"

# 1b. Mock providers / mock checkout off, payment provider not mock.
for MOCK_FLAG in LEGAL_RAG_USE_MOCK_PROVIDERS LEGAL_RAG_ALLOW_MOCK_CHECKOUT; do
  flag_on "$(prod_env "$MOCK_FLAG")" && checklist_fail "$MOCK_FLAG is on in prod env"
done
[ "$(prod_env LEGAL_RAG_PAYMENT_PROVIDER)" = "mock" ] \
  && checklist_fail "LEGAL_RAG_PAYMENT_PROVIDER=mock in prod env"
echo "  ✓ mock flags off"

# 1c. DB TLS unset: prod RDS runs the nossl parameter group;
# LEGAL_RAG_DB_TLS on would make prod unable to connect.
[ -n "$(prod_env LEGAL_RAG_DB_TLS)" ] \
  && checklist_fail "LEGAL_RAG_DB_TLS is set in prod env; prod RDS is nossl, it must stay unset"
echo "  ✓ LEGAL_RAG_DB_TLS unset"

# 1d. connectors.json (per-user OAuth tokens) must be 0600:
# fix the mode, or fail if it cannot be fixed.
DATA_DIR="$(prod_env LEGAL_RAG_DATA_DIR)"
[ -n "$DATA_DIR" ] || DATA_DIR="./data"
CONNECTORS_JSON="$DATA_DIR/connectors.json"
if [ -e "$CONNECTORS_JSON" ]; then
  if [ "$(stat -c '%a' "$CONNECTORS_JSON")" != "600" ]; then
    chmod 600 "$CONNECTORS_JSON" 2>/dev/null \
      || sudo -n chmod 600 "$CONNECTORS_JSON" 2>/dev/null \
      || checklist_fail "cannot chmod 600 $CONNECTORS_JSON (mode $(stat -c '%a' "$CONNECTORS_JSON"))"
    echo "  ✓ $CONNECTORS_JSON mode fixed to 600"
  else
    echo "  ✓ $CONNECTORS_JSON mode 600"
  fi
else
  echo "  ✓ $CONNECTORS_JSON not present yet (created 0600 at boot)"
fi

# 2. Schema first, with the NEW binary, before restart:
# migrate-json-to-pg --schema-only applies 001+002+003
# (idempotent IF NOT EXISTS; never the full JSON migration,
# which would clobber live Postgres rows with stale JSON).
DATABASE_URL_VALUE="$(prod_env DATABASE_URL)"
[ -n "$DATABASE_URL_VALUE" ] || checklist_fail "DATABASE_URL is not set in prod env (.env / launch overrides)"
MIGRATE_BIN="./target/release/migrate-json-to-pg"
[ -x "$MIGRATE_BIN" ] || checklist_fail "$MIGRATE_BIN missing after cargo build --release"
echo "  → Applying schema (migrate-json-to-pg --schema-only)"
env -u LEGAL_RAG_DB_TLS DATABASE_URL="$DATABASE_URL_VALUE" \
  LEGAL_RAG_DATA_DIR="$DATA_DIR" "$MIGRATE_BIN" --schema-only \
  || checklist_fail "migrate-json-to-pg --schema-only failed"
# Verify the case-management tables (002) actually exist.
# The connection string goes via psql -d: PGDATABASE is only
# a database name to libpq, so PGDATABASE=<URI> silently
# dials the local socket (deploy run 53012516265). The
# migrate binary (tokio-postgres) tolerates DATABASE_URL
# query params libpq rejects (schema=, pgbouncer=, sslmode
# variants the nossl RDS cannot satisfy, ...), so a psql
# failure here does not mean the schema failed. Surface the
# sanitized psql stderr (never the URL/password) and retry
# once with the query string stripped and sslmode=disable
# (prod RDS is nossl, checklist 1c) before aborting.
command -v psql >/dev/null 2>&1 \
  || checklist_fail "psql not found on this box; cannot verify case tables after schema apply"
PSQL_VERIFY_QUERY="SELECT count(*) FROM information_schema.tables WHERE table_schema='public' AND table_name IN ('case_parties','hearings','case_tasks')"
PSQL_ERR_FILE="$(mktemp)" \
  || checklist_fail "could not create temp file for psql verification stderr"
# Raw password from the URL userinfo, for literal redaction.
PSQL_DB_PASSWORD=""
case "$DATABASE_URL_VALUE" in
  *://*@*)
    PSQL_USERINFO="${DATABASE_URL_VALUE#*://}"
    PSQL_USERINFO="${PSQL_USERINFO%%@*}"
    case "$PSQL_USERINFO" in
      *:*) PSQL_DB_PASSWORD="${PSQL_USERINFO#*:}" ;;
    esac
    unset PSQL_USERINFO
    ;;
esac
sanitize_psql_error() {
  local msg
  msg="$(tr '\n' ' ' < "$PSQL_ERR_FILE" | head -c 500)"
  # Quoted pattern parts are literal in bash substitution.
  [ -n "$DATABASE_URL_VALUE" ] && msg="${msg//"$DATABASE_URL_VALUE"/[redacted]}"
  [ -n "${PSQL_CLEAN_URL:-}" ] && msg="${msg//"$PSQL_CLEAN_URL"/[redacted]}"
  [ -n "$PSQL_DB_PASSWORD" ] && msg="${msg//"$PSQL_DB_PASSWORD"/[redacted]}"
  printf '%s' "$msg" | sed -E \
    -e 's#postgres(ql)?://[^[:space:]]+#postgres://[redacted]#g' \
    -e 's/password=[^[:space:]]+/password=[redacted]/Ig'
}
run_psql_verify() {
  local conn="$1"; shift
  env -u PGDATABASE -u PGHOST -u PGPORT -u PGUSER -u PGPASSWORD \
    "$@" PGCONNECT_TIMEOUT=10 \
    psql -w -d "$conn" -v ON_ERROR_STOP=1 -tAc "$PSQL_VERIFY_QUERY" \
    2>"$PSQL_ERR_FILE" | tr -d '[:space:]'
}
if CASE_TABLES="$(run_psql_verify "$DATABASE_URL_VALUE")"; then
  :
else
  PSQL_FIRST_ERR="$(sanitize_psql_error)"
  case "$DATABASE_URL_VALUE" in
    postgres://*|postgresql://*) PSQL_CLEAN_URL="${DATABASE_URL_VALUE%%\?*}" ;;
    *) PSQL_CLEAN_URL="$DATABASE_URL_VALUE" ;;
  esac
  echo "  ⚠ case-table psql verify failed: ${PSQL_FIRST_ERR:-no stderr}; retrying with cleaned DATABASE_URL (query params stripped, sslmode=disable)"
  if CASE_TABLES="$(run_psql_verify "$PSQL_CLEAN_URL" PGSSLMODE=disable)"; then
    echo "  ⚠ cleaned-URL psql retry succeeded; DATABASE_URL carries params libpq rejects — consider cleaning it in .env"
  else
    PSQL_RETRY_ERR="$(sanitize_psql_error)"
    rm -f "$PSQL_ERR_FILE"
    checklist_fail "case-table verification query failed (psql: ${PSQL_FIRST_ERR:-no stderr}; cleaned retry: ${PSQL_RETRY_ERR:-no stderr})"
  fi
  unset PSQL_FIRST_ERR PSQL_CLEAN_URL
fi
rm -f "$PSQL_ERR_FILE"
unset DATABASE_URL_VALUE PSQL_VERIFY_QUERY PSQL_ERR_FILE PSQL_DB_PASSWORD
unset -f sanitize_psql_error run_psql_verify
[ "$CASE_TABLES" = "3" ] \
  || checklist_fail "case tables missing after schema apply (found $CASE_TABLES of case_parties/hearings/case_tasks)"
echo "  ✓ schema applied; case_parties, hearings, case_tasks present"

# 3. First deploy of the lock binary: if the running prod
# holds no writer lock, blue-green would dual-write — force
# legacy kill-first. Once prod holds the lock, blue-green.
FORCE_LEGACY=""
if [ -n "$OLD_PID" ]; then
  WRITER_LOCK_FILE="$DATA_DIR/.writer.lock"
  if [ ! -e "$WRITER_LOCK_FILE" ]; then
    FORCE_LEGACY=1
    echo "  → No writer lock file: running prod predates the lock; forcing legacy kill-first restart"
  elif ! command -v flock >/dev/null 2>&1; then
    FORCE_LEGACY=1
    echo "  → flock unavailable; cannot prove prod holds the writer lock; forcing legacy kill-first restart"
  elif flock -n "$WRITER_LOCK_FILE" true 2>/dev/null; then
    FORCE_LEGACY=1
    echo "  → Writer lock not held by running prod; forcing legacy kill-first restart"
  else
    echo "  ✓ Running prod holds the writer lock; blue-green allowed"
  fi
fi
echo "✓ Pre-restart checklist passed"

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
stop_prod() {
  local pid="$1"
  echo "→ Stopping prod PID $pid"
  kill "$pid" || true
  # SIGTERM can hang while an ingest is stuck in an LLM call (reqwest has
  # no timeout); give it 30s, then SIGKILL.
  for _ in $(seq 1 30); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 1
  done
  if kill -0 "$pid" 2>/dev/null; then
    echo "→ Prod PID $pid did not exit on SIGTERM; SIGKILL"
    kill -9 "$pid" || true
    sleep 2
  fi
}

start_prod() {
  local port="$1"
  (
    set -a
    [ -s "$OVERRIDES_FILE" ] && . "$OVERRIDES_FILE"
    set +a
    exec env LEGAL_RAG_ADDR="0.0.0.0:$port" "$NEW_BIN"
  ) >> server.log 2>&1 < /dev/null &
  echo $!
}

wait_healthy() {
  local port="$1" pid="$2"
  # 180 x 5s = 15 min: prod startup loads state from Postgres and
  # rebuilds in-memory indexes; measured ~6-7 min at pilot scale
  # (194 docs / 21k graph entities, 2026-12-01) and it grows with
  # the corpus. The old 300s window nearly failed a good deploy.
  for _ in $(seq 1 180); do
    if curl -fs "http://127.0.0.1:$port/health" >/dev/null 2>&1; then
      return 0
    fi
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "✗ prod PID $pid exited during startup"
      return 1
    fi
    sleep 5
  done
  return 1
}

# Blue-green eligibility: orchestrated deploy, blue-green not disabled,
# a live prod to keep serving, and enough free memory for dual residency
# (old RSS x 1.3 + 1 GiB headroom — the new process's state-load peak
# exceeds its steady RSS, and overlapping loads OOM-killed this box on
# 2026-12-02). Anything short of that takes the legacy path below.
BLUEGREEN=""
if [ "${JV_DEPLOY_ORCHESTRATED:-0}" = "1" ] && [ "${JV_DEPLOY_BLUEGREEN:-1}" != "0" ] && [ -z "$FORCE_LEGACY" ] && [ -n "$OLD_PID" ]; then
  OLD_RSS_KB="$(awk '/^VmRSS:/ {print $2}' "/proc/$OLD_PID/status" 2>/dev/null || true)"
  AVAIL_KB="$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo 2>/dev/null || true)"
  case "$OLD_RSS_KB" in ''|*[!0-9]*) OLD_RSS_KB=0 ;; esac
  case "$AVAIL_KB" in ''|*[!0-9]*) AVAIL_KB=0 ;; esac
  NEED_KB=$(( OLD_RSS_KB * 13 / 10 + 1048576 ))
  echo "→ Blue-green memory preflight: MemAvailable ${AVAIL_KB} kB, need ${NEED_KB} kB (old RSS ${OLD_RSS_KB} kB x1.3 + 1 GiB)"
  if [ "$AVAIL_KB" -ge "$NEED_KB" ]; then
    BLUEGREEN=1
  else
    echo "⚠ Insufficient memory headroom for dual residency; falling back to kill-first restart on :$LIVE_PORT"
  fi
fi

if [ -n "$BLUEGREEN" ]; then
  echo "→ Blue-green: starting new prod on :$BLUE_PORT while PID $OLD_PID keeps serving :$LIVE_PORT"
  NEW_PID="$(start_prod "$BLUE_PORT")"
  echo "→ New prod PID $NEW_PID (warming on :$BLUE_PORT)"
  if ! wait_healthy "$BLUE_PORT" "$NEW_PID"; then
    echo "✗ new prod did not become healthy on :$BLUE_PORT; old prod PID $OLD_PID untouched and still serving :$LIVE_PORT"
    tail -50 server.log || true
    kill "$NEW_PID" 2>/dev/null || true
    exit 1
  fi
  echo "→ New prod healthy on :$BLUE_PORT:"
  curl -fs "http://127.0.0.1:$BLUE_PORT/health" | head -c 500
  echo
  # Hand the flip to deploy.sh: it points the micro's nginx upstream at
  # BLUE_PORT, verifies the public path, then stops OLD_PID.
  cat > /tmp/jv-deploy-bluegreen.state <<EOF
OLD_PID=$OLD_PID
OLD_PORT=$LIVE_PORT
NEW_PID=$NEW_PID
NEW_PORT=$BLUE_PORT
DEPLOY_SHA=$(git rev-parse HEAD)
EOF
  echo "BLUEGREEN_READY old=$OLD_PID:$LIVE_PORT new=$NEW_PID:$BLUE_PORT"
  echo "✓ Backend warmed (flip + old-stop owned by deploy.sh)"
  exit 0
fi

# Legacy kill-first restart, on the live port so the micro's nginx
# upstream stays correct whichever port the last blue-green left live.
if [ -n "$OLD_PID" ]; then
  stop_prod "$OLD_PID"
fi

echo "→ Starting prod on the new binary (:$LIVE_PORT)"
NEW_PID="$(start_prod "$LIVE_PORT")"
echo "→ Prod PID $NEW_PID"

# --- verify ---------------------------------------------------------------
echo "→ Waiting for /health on :$LIVE_PORT"
if ! wait_healthy "$LIVE_PORT" "$NEW_PID"; then
  echo "✗ prod did not become healthy on :$LIVE_PORT"
  tail -50 server.log || true
  exit 1
fi
echo "→ /health OK"
curl -fs "http://127.0.0.1:$LIVE_PORT/health" | head -c 500
echo
echo "$LIVE_PORT" > /tmp/jv-prod-live-port 2>/dev/null \
  || { sudo -n rm -f /tmp/jv-prod-live-port && echo "$LIVE_PORT" > /tmp/jv-prod-live-port; }
echo "✓ Backend deployed"
