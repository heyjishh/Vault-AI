#!/bin/bash
# Stabilization prep — runs as root on the backend via SSM
# (scripts/ops/stabilize workflow). Idempotent.
# 1. Pull main (as hatch — root pulls poison .git ownership).
# 2. Memory guardrails + watchdog install.
# 3. Restart SereneDB (applies 5GB limit via ExecStartPost)
#    and sidecars (apply 3G caps).
# 4. Stage launch overrides from the (root-owned) prod environ
#    so the hatch-run blue-green deploy can carry them forward.
# 5. Print blue-green preflight math.
set -euo pipefail
cd /home/hatch/workspace/legal-rag
su hatch -c 'cd /home/hatch/workspace/legal-rag && git pull --ff-only origin main'
echo "HEAD: $(su hatch -c 'cd /home/hatch/workspace/legal-rag && git rev-parse --short HEAD')"

bash scripts/ops/memory-guardrails.sh
install -m 755 scripts/ops/jv-watchdog.sh /usr/local/bin/jv-watchdog.sh
install -m 644 scripts/ops/jv-watchdog.service /etc/systemd/system/jv-watchdog.service
install -m 644 scripts/ops/jv-watchdog.timer /etc/systemd/system/jv-watchdog.timer
systemctl daemon-reload
systemctl enable --now jv-watchdog.timer
echo "watchdog timer: $(systemctl is-active jv-watchdog.timer)"

echo "== restarting serenedb (5GB limit via ExecStartPost)"
systemctl restart serenedb
for _ in $(seq 1 60); do
  psql -h 127.0.0.1 -p 7890 -U postgres -d postgres -tAc "SELECT 1" >/dev/null 2>&1 && break
  sleep 2
done
journalctl -u serenedb --since "-3min" --no-pager 2>/dev/null | grep -E "memory_limit|MemoryMax" | tail -3 || true
systemctl show serenedb -p MemoryMax -p MemoryCurrent

echo "== restarting sidecars (3G caps)"
systemctl restart jv-embed jv-rerank || true
for port in 8081 8083; do
  for _ in $(seq 1 30); do
    curl -fs -m 5 "http://127.0.0.1:$port/health" >/dev/null 2>&1 && break
    sleep 2
  done
  echo "sidecar :$port health: $(curl -s -m 5 http://127.0.0.1:$port/health || echo DOWN)"
done

echo "== staging launch overrides from prod environ"
PROD_PID="$(pgrep -f 'legal-rag-server' | head -1)"
echo "prod pid: $PROD_PID owner: $(stat -c %U /proc/$PROD_PID 2>/dev/null)"
tr '\0' '\n' < "/proc/$PROD_PID/environ" | grep '^\(LEGAL_RAG_\|SERENEDB_URL=\)' > /tmp/jv-prod-overrides.env
chown hatch /tmp/jv-prod-overrides.env
echo "overrides staged: $(wc -l < /tmp/jv-prod-overrides.env) lines"

echo "== blue-green preflight math"
OLD_RSS_KB="$(awk '/^VmRSS:/ {print $2}' /proc/$PROD_PID/status)"
AVAIL_KB="$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo)"
NEED_KB=$(( OLD_RSS_KB * 13 / 10 + 1048576 ))
echo "MemAvailable ${AVAIL_KB} kB; need ${NEED_KB} kB (old RSS ${OLD_RSS_KB} kB x1.3 + 1 GiB)"
free -m | head -2
echo "health: $(curl -s -m 15 http://127.0.0.1:3000/health)"
echo "PREP_DONE"
