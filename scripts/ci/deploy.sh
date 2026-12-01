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

# === 1. Backend ============================================================
# Pulls main on the box, rebuilds, restarts prod (carrying the launch
# overrides forward), verifies /health. See scripts/ci/deploy-backend.sh.
echo "=== Deploying backend (b6e72cd+; box pulls main) ==="
ssm_run "$BACKEND_INSTANCE_ID" "jv deploy backend $GITHUB_SHA" \
  "su hatch -c 'cd /home/hatch/workspace/legal-rag && git pull --ff-only origin main && ./scripts/ci/deploy-backend.sh'"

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
