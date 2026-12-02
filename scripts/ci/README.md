# CI/CD — GitHub Actions

Push to `main` → build + test → deploy to the AWS boxes automatically.
PRs get the build + tests only (no deploy).

## What runs

| Job | Trigger | What it does |
|---|---|---|
| `frontend` | push + PR | `npm ci` + `npm run build` (tsc + vite); uploads `dist/` as an artifact |
| `backend` | push + PR | `cargo test --locked` (full workspace) |
| `deploy` | push to `main` only | OIDC into AWS, then `scripts/ci/deploy.sh` |

`deploy.sh` (runs in the Actions runner):
1. **Backend** — SSM to the backend box (`i-0f00732467aa95b9c`): pull main, run `scripts/ci/deploy-backend.sh` (cargo build --release, restart prod on the new binary, verify `/health`). The running prod's `LEGAL_RAG_*` launch overrides are carried forward from `/proc/<pid>/environ`, because they live in the launch env, not in `.env` — a plain restart would drop them and prod would fall back to Cloudflare embeddings. The restart is **blue-green**: the new binary starts on the idle port (3000 ↔ 3002 ping-pong; live port recorded in `/tmp/jv-prod-live-port`) and loads state while the old prod keeps serving; `deploy.sh` then flips the micro's nginx upstream to the warmed port, verifies the public health path, and stops the old process — so deploys no longer carry the ~12-minute state-load 502 window. A memory preflight (MemAvailable ≥ old RSS × 1.3 + 1 GiB) guards the dual residency and falls back to the legacy kill-first restart on the live port when headroom is short; `JV_DEPLOY_BLUEGREEN=0` forces the legacy path. A failed warmup leaves the old prod untouched; a failed flip rolls the nginx conf back from its `*.jv-bak-<sha>` backup.
2. **Frontend** — build the dist in the runner, tar it to S3 (`indian-tribunal-judgments-lex-149/_bootstrap/jv-deploy/jv-dist.tar.gz`, the same key the manual deploy used), then SSM to the micro (`i-013449c22485f1e01`): download the tar, extract it over the nginx dist dir (root read from `nginx -T`), `chmod 755 dist && chmod -R a+rX dist` (the 2770-setgid 403 from the first manual deploy), reload nginx, and verify the served bundle hash matches the one just built.

## One-time setup (AWS side)

The workflow uses OIDC — no long-lived AWS keys. A role must exist in
account 149471546115:

- **Role:** `jv-github-deploy`
- **Trust:** OIDC provider `token.actions.githubusercontent.com`, audience `sts.amazonaws.com`, condition `sub = repo:heyjishh/Vault-AI:ref:refs/heads/main` (deploy only runs on push to main).
- **Permissions:**
  - `ssm:SendCommand`, `ssm:GetCommandInvocation` on the backend + micro instance ARNs (and the `AWS-RunShellScript` document).
  - `s3:PutObject`, `s3:GetObject` on `arn:aws:s3:::indian-tribunal-judgments-lex-149/_bootstrap/jv-deploy/*`.
- **Micro role:** the micro must be able to `aws s3 cp` the dist tar from the staging prefix (attach the same S3 read to its instance role, or confirm it already has it).
- **GitHub variable:** set the role ARN as the repo variable `AWS_DEPLOY_ROLE_ARN` (`gh variable set AWS_DEPLOY_ROLE_ARN --body arn:aws:iam::149471546115:role/jv-github-deploy`). Until that variable is set, the deploy job fails at the credentials step; CI (build + tests) still runs.

## Notes

- The deploy job only runs when both CI jobs pass.
- `deploy-backend.sh` kills prod with SIGTERM, waits 30s, then SIGKILL (SIGTERM can hang while an ingest is stuck in an LLM call — reqwest has no timeout).
- If prod is not running when the backend deploys, it starts with `.env` only and prints a warning: the `LEGAL_RAG_*` launch overrides (embeddings sidecar `:8083`, reasoning effort `low`) are not in `.env` yet — writing them into `.env` is a pending decision, and a deploy that starts a cold prod will run without them until then.
- Site go-live (Cloudflare relay repoint / ALB + HTTPS) is NOT part of this pipeline — the micro keeps serving at its IP, and the password-over-HTTP browser warning stays until HTTPS is set up.
