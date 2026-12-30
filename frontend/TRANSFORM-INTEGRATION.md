# Language Transform integration

The Transform page is rendered inside JurisVault AI's existing authenticated AppShell. It reuses the active JurisVault matter and calls only the Language Transform FastAPI API. No second sign-in, external redirect, direct LibreTranslate request, or direct IndicTrans2 request is used by the browser.

## Local services

Start each service in its own terminal. Existing installations and model checkpoints are reused.

```powershell
# Terminal 1: existing JurisVault Rust backend (port 3000)
Set-Location C:\Vault-AI
cargo run --release -p legal-rag-server

# Terminal 2: existing LibreTranslate and already-installed Argos models
Set-Location C:\Transform-Prototype
.\.libretranslate-test-venv\Scripts\libretranslate.exe --host 127.0.0.1 --port 5000 --char-limit 50000 --disable-web-ui --load-only en,hi,bn,ur,fr

# Terminal 3: existing IndicTrans2 WSL service and downloaded checkpoints
wsl.exe -d Ubuntu-24.04 -- bash -lc 'source ~/indictrans2-env/bin/activate && cd /mnt/c/Transform-Prototype/backend && uvicorn indictrans2_service:app --host 127.0.0.1 --port 8002'

# Terminal 4: FastAPI
Set-Location C:\Transform-Prototype\backend
.\.venv\Scripts\python.exe -m uvicorn app.main:app --host 127.0.0.1 --port 8001

# Terminal 5: JurisVault frontend
Set-Location C:\Vault-AI\frontend
npm.cmd run dev -- --host 127.0.0.1
```

The LibreTranslate command uses only the already-installed English, Hindi, Bengali, Urdu, and French models and does not update or download models. For another locally installed fallback pair, add its source and target codes to `--load-only`; keep IndicTrans2 as the route for the ten supported Indian languages.

The browser requests `/transform-api/api/v1/...` on the JurisVault origin. Vite forwards that prefix to FastAPI on port 8001 and strips `/transform-api`. The Translation Engine dropdown is sent to FastAPI with each request. FastAPI calls only the selected engine: IndicTrans2 for supported English↔Indic and Indic↔Indic pairs, or LibreTranslate for pairs it supports. Auto Detect is available with LibreTranslate; choose a source language when using IndicTrans2.

The embedded page sends the existing `jurisvault.access` bearer token and uses the existing JurisVault auth gate. FastAPI remains loopback-only in local development. Development CORS origins `localhost:5174` and `127.0.0.1:5174` are allowed in `C:Transform-Prototypeackend`.

## Production

Set `VITE_API_BASE_URL` to the same-origin `/transform-api` path when building the frontend. Configure the production web server or private gateway to authenticate the existing JurisVault session, forward `/transform-api/*` to the private FastAPI service, and strip `/transform-api`. Keep FastAPI, LibreTranslate, and IndicTrans2 ports private. Configure `LIBRETRANSLATE_URL` and `INDICTRANS2_SERVICE_URL` on the FastAPI host for the production private service addresses.

Production must run the existing LibreTranslate/Argos setup and IndicTrans2 checkpoints on managed infrastructure reachable by FastAPI. The developer machine and its WSL instance are not production dependencies. No translation model weights are stored in this frontend integration.
