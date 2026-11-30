# Juris Vault AI — Frontend

Two Vite + React 19 + TypeScript apps, styled with the ivory/ink design
system specified in [DESIGN.md](DESIGN.md):

- **User app** (`src/`) — Dashboard, Ask, Research, Agents, Vault,
  Briefs, Interact, Draft, Private Vault, Plans & Billing. Builds to
  `dist/`, served by the Rust server at `/`.
- **Admin Command Center** (`admin/`) — users, corpus & vault, retrieval
  & models, customization, billing, insights, golden-rule evals. Builds to
  `admin/dist/`, served at `/admin`.

## Develop

```bash
npm install
npm run dev          # user app (expects the API on :3000)
cd admin && npm install && npm run dev
```

### Frontend demonstration mode

The user app and Admin Command Center read `VITE_DEMO_MODE` from the
frontend environment. Set `VITE_DEMO_MODE=true` in `.env.local`, then
restart the Vite server. If `.env.local` already exists, preserve its
other settings and only add or change this line; otherwise copy
`.env.example` to `.env.local`. In PowerShell, you can also start the
user app for one session with:

```powershell
$env:VITE_DEMO_MODE = 'true'
npm run dev
```

Set `VITE_DEMO_MODE=false` (or remove the variable) and restart Vite to
restore the original API behavior. Demo data and simulated edits live
only in browser memory and are discarded on reload. Authentication is
intentionally unchanged and still uses the configured backend; an
authenticated session is required to enter the app. In Demo Mode, all
non-authentication API calls, including streaming research and agent
operations, use frontend fixtures. Connector authorization and external
bucket ingestion are not performed.

To restore the API-backed mode in PowerShell, restart the app with:

```powershell
$env:VITE_DEMO_MODE = 'false'
npm run dev
```

## Build

```bash
npm run build        # → dist/
cd admin && npm run build   # → admin/dist/
```

The server serves the built output from disk — rebuilding needs no
server restart.
