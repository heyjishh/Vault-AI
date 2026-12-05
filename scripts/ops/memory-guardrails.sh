#!/bin/bash
# Memory guardrails for the backend box (2026-12-05 stabilization).
#
# 16 GiB box; the two OOM mechanisms on record were SereneDB
# (11.3 GiB anon-rss, Dec 4) and the BM25 in-memory index
# (12.5 GiB, disabled). Caps: SereneDB 9G (already set; this
# script also bakes the memory_limit reapply into the unit,
# because SET GLOBAL resets on serened restart), embed 3G,
# rerank 3G. Prod is deploy-managed (no unit); its guardrails
# are the blue-green memory preflight in deploy-backend.sh and
# jv-watchdog. Idempotent: safe to re-run.
set -euo pipefail

install_dropin() {
  local unit="$1" name="$2" body="$3"
  local dir="/etc/systemd/system/${unit}.service.d"
  sudo mkdir -p "$dir"
  printf '%s\n' "$body" | sudo tee "$dir/$name" >/dev/null
  echo "→ $unit drop-in $name installed"
}

# SereneDB: cap + reapply the global memory limit after every
# start (it does not survive a serened restart).
sudo tee /usr/local/bin/jv-serenedb-limit.sh >/dev/null <<'EOF'
#!/bin/bash
# Reapply SereneDB's global memory limit once it accepts SQL.
# 5GB (was 6GB): frees ~1.2GB so blue-green dual residency
# passes its memory preflight on the 16GiB box.
for _ in $(seq 1 60); do
  if psql -h 127.0.0.1 -p 7890 -U postgres -d postgres \
       -c "SET GLOBAL memory_limit='5GB'" >/dev/null 2>&1; then
    echo "serenedb memory_limit=5GB applied"
    exit 0
  fi
  sleep 2
done
echo "serenedb memory_limit reapply FAILED" >&2
exit 1
EOF
sudo chmod +x /usr/local/bin/jv-serenedb-limit.sh
install_dropin serenedb 10-memory.conf '[Service]
MemoryMax=9G
ExecStartPost=/usr/local/bin/jv-serenedb-limit.sh'

install_dropin jv-embed 10-memory.conf '[Service]
MemoryMax=3G'
install_dropin jv-rerank 10-memory.conf '[Service]
MemoryMax=3G'

sudo systemctl daemon-reload
echo "→ daemon-reload done"
for unit in serenedb jv-embed jv-rerank; do
  echo "== $unit: $(systemctl show "$unit" -p MemoryMax --value 2>/dev/null || echo unknown)"
done
echo "✓ guardrails installed (restart units to apply caps to running processes)"
