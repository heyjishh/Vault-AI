#!/bin/bash
# Prod watchdog: health-gated restart for legal-rag-server.
#
# Runs every 60s via jv-watchdog.timer. Three consecutive
# health failures restart prod through deploy-backend.sh (which
# carries launch overrides forward, discovers the live port,
# and verifies health). A young prod process (<20 min) counts
# as "loading state", not failed — the state load takes
# ~6-12 min and must not be restart-looped. After triggering a
# restart, a 20-minute cooldown suppresses re-triggers.
set -u

LOG=/home/hatch/jv-watchdog.log
STATE=/tmp/jv-watchdog-state
LOCK=/tmp/jv-watchdog.lock
FAIL_LIMIT=3
COOLDOWN_SECS=1200

log() { echo "$(date -u +%FT%TZ) $*" >> "$LOG"; }

exec 9>"$LOCK"
flock -n 9 || exit 0

listener_pid() {
  ss -ltnp 2>/dev/null | sed -n "s/^.*:$1 .*pid=\([0-9][0-9]*\).*$/\1/p" | head -1
}

LIVE_PORT=3000
[ -r /tmp/jv-prod-live-port ] && LIVE_PORT="$(tr -dc '0-9' < /tmp/jv-prod-live-port)"
[ -n "$LIVE_PORT" ] || LIVE_PORT=3000

# Healthy if EITHER port answers: a mid-flip residue can leave
# the live prod on the other port while the recorded port is
# dead (2026-12-05 wedge). Self-heal the recorded port to the
# answering one so deploys and nginx convergence see truth.
for port in "$LIVE_PORT" 3000 3002; do
  if curl -fs -m 10 "http://127.0.0.1:$port/health" >/dev/null 2>&1; then
    if [ "$port" != "$LIVE_PORT" ]; then
      log "prod healthy on :$port but recorded live port is :$LIVE_PORT; correcting record"
      echo "$port" > /tmp/jv-prod-live-port 2>/dev/null || true
    fi
    echo "fails=0 cooldown_until=0" > "$STATE"
    exit 0
  fi
done

# Young prod process = still loading state; do not count.
now=$(date +%s)
for pid in $(pgrep -f 'legal-rag-server' 2>/dev/null); do
  started=$(stat -c %Y "/proc/$pid" 2>/dev/null || echo 0)
  if [ "$started" -gt 0 ] && [ $((now - started)) -lt 1200 ]; then
    log "prod pid $pid age $((now - started))s < 1200s: treating as state load, not failure"
    exit 0
  fi
done

fails=0; cooldown_until=0
[ -r "$STATE" ] && . "$STATE"
if [ "$now" -lt "$cooldown_until" ]; then
  log "health failing but in cooldown until $cooldown_until"
  exit 0
fi
fails=$((fails + 1))
log "health failure $fails/$FAIL_LIMIT on :$LIVE_PORT"
if [ "$fails" -lt "$FAIL_LIMIT" ]; then
  echo "fails=$fails cooldown_until=$cooldown_until" > "$STATE"
  exit 0
fi

log "restarting prod via deploy-backend.sh"
echo "fails=0 cooldown_until=$((now + COOLDOWN_SECS))" > "$STATE"
su hatch -c 'cd /home/hatch/workspace/legal-rag && ./scripts/ci/deploy-backend.sh' >> "$LOG" 2>&1
rc=$?
log "deploy-backend.sh rc=$rc"
if curl -fs -m 10 "http://127.0.0.1:$LIVE_PORT/health" >/dev/null 2>&1; then
  log "prod healthy after restart"
else
  log "prod still unhealthy after restart (cooldown suppresses loops)"
fi
