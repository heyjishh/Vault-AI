#!/bin/bash
# CI/CD deploy, run by GitHub Actions (after `aws-actions/configure-aws-credentials`
# with the OIDC role). Deploys the backend to the backend box and the frontend
# dist to the micro, then verifies both. Fails the workflow if any step fails.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO_ROOT"

# --- helper: run an SSM command on one instance, wait, fail unless Success
ssm_run() {
  local instance_id="$1" comment="$2"
  shift 2
  # Remaining args are the shell lines to run on the box.
  local cmd_json
  cmd_json="$(printf '%s\n' "$@" | python3 -c 'import json,sys; print(json.dumps(sys.stdin.read().splitlines()))')"
  local cmd_id
  cmd_id="$(aws ssm send-command \
    --instance-ids "$instance_id" \
    --document-name "AWS-RunShellScript" \
    --parameters "commands=$cmd_json" \
    --comment "$comment" \
    --query "Command.CommandId" --output text)"
  echo "→ SSM command $cmd_id on $instance_id ($comment)"
  # Poll instead of `aws ssm wait command-executed`: the waiter's
  # default budget (~100s) is far shorter than a backend release
  # build on the box (~10 min), which failed the first real deploy
  # while the SSM command itself was still running fine.
  local status="" waited=0
  while [ "$waited" -lt 1800 ]; do
    status="$(aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$instance_id" --query "Status" --output text 2>/dev/null || echo Pending)"
    case "$status" in
      Success|Failed|Cancelled|TimedOut|Cancelling) break ;;
    esac
    sleep 15
    waited=$((waited + 15))
  done
  echo "→ SSM status: $status"
  if [ "$status" != "Success" ]; then
    echo "✗ Deploy step failed on $instance_id ($comment)"
    aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$instance_id" --query "StandardErrorContent" --output text || true
    aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$instance_id" --query "StandardOutputContent" --output text || true
    exit 1
  fi
}

# --- helper: run an SSM command and capture its stdout (tolerant) -------
# Used to read the blue-green state file after the backend step. Prints
# the command's StandardOutputContent on Success; prints nothing (and
# returns non-zero) otherwise, so "no state file" reads as "legacy path".
ssm_capture() {
  local instance_id="$1" comment="$2"
  shift 2
  local cmd_json cmd_id status="" waited=0
  cmd_json="$(printf '%s\n' "$@" | python3 -c 'import json,sys; print(json.dumps(sys.stdin.read().splitlines()))')"
  cmd_id="$(aws ssm send-command \
    --instance-ids "$instance_id" \
    --document-name "AWS-RunShellScript" \
    --parameters "commands=$cmd_json" \
    --comment "$comment" \
    --query "Command.CommandId" --output text)"
  while [ "$waited" -lt 600 ]; do
    status="$(aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$instance_id" --query "Status" --output text 2>/dev/null || echo Pending)"
    case "$status" in
      Success|Failed|Cancelled|TimedOut|Cancelling) break ;;
    esac
    sleep 10
    waited=$((waited + 10))
  done
  if [ "$status" != "Success" ]; then
    return 1
  fi
  aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$instance_id" --query "StandardOutputContent" --output text
}

# === 1. Backend ============================================================
# Pulls main on the box, rebuilds, restarts prod (carrying the launch
# overrides forward), verifies /health. See scripts/ci/deploy-backend.sh.
# JV_DEPLOY_ORCHESTRATED=1 enables the blue-green warmup there: the new
# binary loads state on the idle port while the old prod keeps serving,
# and step 1b below flips nginx + stops the old process.
echo "=== Deploying backend (b6e72cd+; box pulls main) ==="
# Local tracked edits on the box (e.g. hand-patched deploy-backend.sh /
# orchestrator.py) would block the ff-only merge; stash them first
# (preserved on the box, ref logged) so the deploy can proceed.
# Untracked files are left untouched.
ssm_run "$BACKEND_INSTANCE_ID" "jv deploy backend $GITHUB_SHA" \
  "su hatch -c 'cd /home/hatch/workspace/legal-rag && git fetch origin main && { if ! git diff --quiet || ! git diff --cached --quiet; then echo \"dirty tracked changes on box; stashing before merge\"; git stash push -m \"deploy-stash-\$(date -u +%Y%m%dT%H%M%SZ)\"; echo \"stash ref: \$(git rev-parse \"stash@{0}\")\"; git stash list -1; fi; } && git merge --ff-only origin/main && JV_DEPLOY_ORCHESTRATED=1 JV_PRESERVE_OVERRIDES=${JV_PRESERVE_OVERRIDES:-0} ./scripts/ci/deploy-backend.sh'"

# === 1b. Blue-green flip (only when the backend warmed a new prod) =======
BG_STATE="$(ssm_capture "$BACKEND_INSTANCE_ID" "jv bluegreen state $GITHUB_SHA" \
  "cat /tmp/jv-deploy-bluegreen.state" || true)"
if [ -n "$BG_STATE" ]; then
  BG_OLD_PORT="$(printf '%s\n' "$BG_STATE" | sed -n 's/^OLD_PORT=//p')"
  BG_NEW_PORT="$(printf '%s\n' "$BG_STATE" | sed -n 's/^NEW_PORT=//p')"
  BG_OLD_PID="$(printf '%s\n' "$BG_STATE" | sed -n 's/^OLD_PID=//p')"
  BG_NEW_PID="$(printf '%s\n' "$BG_STATE" | sed -n 's/^NEW_PID=//p')"
  case "$BG_OLD_PORT:$BG_NEW_PORT" in
    3000:3002|3002:3000) ;;
    *) echo "✗ Unexpected blue-green ports '$BG_OLD_PORT -> $BG_NEW_PORT'; refusing to flip"; exit 1 ;;
  esac
  echo "=== Blue-green flip: nginx :$BG_OLD_PORT -> :$BG_NEW_PORT (old PID $BG_OLD_PID, new PID $BG_NEW_PID) ==="

  # Flip the micro's nginx upstream to the warmed port. Discovers the
  # conf carrying proxy_pass, backs it up, rewrites only the backend
  # port, tests + reloads, verifies the public health path, and rolls
  # the conf back on any failure (old prod keeps serving throughout).
  ssm_run "$FRONTEND_INSTANCE_ID" "jv bluegreen flip $GITHUB_SHA" \
    "set -e" \
    "mkdir -p /etc/nginx/jv-backups; for b in /etc/nginx/sites-enabled/*.jv-bak*; do [ -e \"\$b\" ] && mv \"\$b\" /etc/nginx/jv-backups/; done; true" \
    "CONF=\$(grep -rl 'proxy_pass' /etc/nginx/sites-enabled /etc/nginx/conf.d /etc/nginx/nginx.conf 2>/dev/null | grep -v 'jv-bak' | head -1)" \
    "[ -n \"\$CONF\" ] || { echo 'no nginx conf with proxy_pass found'; exit 1; }" \
    "echo \"nginx conf: \$CONF\"" \
    "grep -n 'proxy_pass\\|upstream\\|server 1' \"\$CONF\" || true" \
    "cp \"\$CONF\" \"\$CONF.jv-bak-$GITHUB_SHA\"" \
    "if grep -q ':$BG_OLD_PORT' \"\$CONF\"; then sed -i 's/:$BG_OLD_PORT\\([;/ ]\\|$\\)/:$BG_NEW_PORT\\1/g' \"\$CONF\"; elif grep -q ':$BG_NEW_PORT' \"\$CONF\"; then echo 'nginx already points at :$BG_NEW_PORT (diverged state); treating as flipped'; else echo \"neither :$BG_OLD_PORT nor :$BG_NEW_PORT found in \$CONF\"; exit 1; fi" \
    "grep -n 'proxy_pass\\|upstream\\|server 1' \"\$CONF\" || true" \
    "if ! nginx -t; then cp \"\$CONF.jv-bak-$GITHUB_SHA\" \"\$CONF\"; nginx -t; echo 'nginx -t failed; rolled back'; exit 1; fi" \
    "systemctl reload nginx" \
    "sleep 2" \
    "ok=0; for i in \$(seq 1 15); do if curl -fs -m 10 --resolve jurisvault.ai:443:127.0.0.1 https://jurisvault.ai/api/v1/health >/dev/null; then ok=1; break; fi; sleep 2; done; [ \"\$ok\" = 1 ] || { cp \"\$CONF.jv-bak-$GITHUB_SHA\" \"\$CONF\"; nginx -t && systemctl reload nginx; echo 'public health failed after flip (30s of retries); rolled back'; exit 1; }" \
    "echo \"flipped \$CONF :$BG_OLD_PORT -> :$BG_NEW_PORT; public health OK\"" \
    "mv \"\$CONF.jv-bak-$GITHUB_SHA\" /etc/nginx/jv-backups/ && nginx -t && systemctl reload nginx" \
    "ls /etc/nginx/sites-enabled/*.jv-bak* >/dev/null 2>&1 && { echo 'backup still in sites-enabled after flip'; exit 1; } || echo 'sites-enabled clean of backups'"

  # Public path verified on the new prod: stop the old one and prove a
  # single listener remains on the new port. Runs as the SSM root user
  # (can signal the hatch-owned prod); the live-port file is chmodded
  # so the next hatch-run deploy can overwrite it.
  ssm_run "$BACKEND_INSTANCE_ID" "jv bluegreen stop-old $GITHUB_SHA" \
    "set -e" \
    "kill $BG_OLD_PID || true" \
    "for i in \$(seq 1 30); do kill -0 $BG_OLD_PID 2>/dev/null || break; sleep 1; done" \
    "if kill -0 $BG_OLD_PID 2>/dev/null; then echo 'old prod did not exit on SIGTERM; SIGKILL'; kill -9 $BG_OLD_PID || true; sleep 2; fi" \
    "NEW_LISTENER=\$(ss -ltnp 2>/dev/null | sed -n \"s/^.*:$BG_NEW_PORT .*pid=\\([0-9][0-9]*\\).*$/\\1/p\" | head -1)" \
    "[ \"\$NEW_LISTENER\" = \"$BG_NEW_PID\" ] || { echo \"expected PID $BG_NEW_PID listening on :$BG_NEW_PORT, found '\$NEW_LISTENER'\"; exit 1; }" \
    "OLD_LISTENER=\$(ss -ltnp 2>/dev/null | sed -n \"s/^.*:$BG_OLD_PORT .*pid=\\([0-9][0-9]*\\).*$/\\1/p\" | head -1)" \
    "[ -z \"\$OLD_LISTENER\" ] || { echo \"stale listener PID \$OLD_LISTENER still on :$BG_OLD_PORT\"; exit 1; }" \
    "curl -fs http://127.0.0.1:$BG_NEW_PORT/health >/dev/null" \
    "echo $BG_NEW_PORT > /tmp/jv-prod-live-port && chmod 666 /tmp/jv-prod-live-port" \
    "rm -f /tmp/jv-deploy-bluegreen.state" \
    "echo 'old prod stopped; single listener on :$BG_NEW_PORT verified'"
  echo "✓ Blue-green flip complete (live port :$BG_NEW_PORT)"
else
  echo "→ No blue-green state (legacy restart path taken); nothing to flip"
fi

# === 2. Frontend ===========================================================
# Build the dist in the runner, tar it to S3, then have the micro pull it
# from S3, extract it over the nginx dist dir, fix perms (the 2770-setgid
# 403 from the first manual deploy), reload nginx, and verify the served
# bundle hash matches the one just built.
echo "=== Building frontend dist ==="
cd "$REPO_ROOT/frontend"
npm ci
npm run build
BUNDLE="$(basename dist/assets/index-*.js)"
echo "→ New bundle: $BUNDLE"
cd "$REPO_ROOT"
tar -czf jv-dist.tar.gz -C frontend dist
aws s3 cp jv-dist.tar.gz "s3://$S3_DEPLOY_BUCKET/$S3_DIST_KEY"
echo "→ Dist staged at s3://$S3_DEPLOY_BUCKET/$S3_DIST_KEY"

echo "=== Deploying frontend dist to the micro ==="
ssm_run "$FRONTEND_INSTANCE_ID" "jv deploy frontend $GITHUB_SHA" \
  "set -e" \
  "cd /tmp" \
  "aws s3 cp s3://$S3_DEPLOY_BUCKET/$S3_DIST_KEY jv-dist.tar.gz" \
  "ROOT=\$(nginx -T 2>/dev/null | sed -n 's/^[[:space:]]*root[[:space:]]\\+\\([^;]*\\);.*/\\1/p' | head -1)" \
  "[ -n \"\$ROOT\" ] || { echo 'nginx root not found'; exit 1; }" \
  "echo \"nginx root: \$ROOT\"" \
  "cd \"\$(dirname \"\$ROOT\")\"" \
  "tar -xzf /tmp/jv-dist.tar.gz" \
  "chmod 755 dist" \
  "chmod -R a+rX dist" \
  "printf 'proxy_read_timeout 300s;\nproxy_send_timeout 300s;\n' > /etc/nginx/conf.d/jv-proxy-timeouts.conf" \
  "nginx -t" \
  "systemctl reload nginx" \
  "curl -fs --resolve jurisvault.ai:443:127.0.0.1 https://jurisvault.ai/ | grep -q \"$BUNDLE\" || { echo \"served bundle does not match $BUNDLE\"; exit 1; }" \
  "echo \"served bundle matches $BUNDLE\""

echo "✓ Frontend deployed (bundle $BUNDLE live on the micro)"
echo "✓ Deploy complete"
