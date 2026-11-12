# Web sidecar — Playwright Chromium + playwright_stealth (Piece 98)

`websearch.py "<query>" [max_results]` → JSON list of
`{url, title, snippet}`. `webfetch.py "<url>"` → JSON
`{url, title, text, date}`. Both run a real headless Chromium
(microsoft/playwright) with Mattwmaster58/playwright_stealth
applied; the shared bootstrap lives in `pwcommon.py`.

## What works from this sandbox (verified live 2026-11-12)

Direct search-engine queries from the browser are ALL blocked
from this egress, stealth or not — DuckDuckGo its anomaly page,
Brave a captcha, Mojeek a 403, Bing a hang, Google a /sorry
redirect, Indian Kanoon a Cloudflare challenge even after 15 s.
So the search leg asks the r.jina.ai reader to render the engine
pages (DDG HTML, Kanoon's own search, plus `site:` probes of
sci.gov.in / indiacode.nic.in / legislative.gov.in /
incometaxindia.gov.in) and the BROWSER parses the rendered
markdown. The reader is transport, not the search engine.

The fetch leg navigates directly first (works for ordinary
pages); a Cloudflare challenge, block page, or too little text
falls back to the reader, navigated to by the browser. Kanoon
and PDF URLs go to the reader first.

## Sandbox plumbing (pwcommon.py)

- The egress proxy is IPv6-only and Chromium cannot use it
  directly, so the sidecar runs a loopback forwarder
  (127.0.0.1 → proxy over IPv6) and points Chromium at it.
  Credentials come from `HTTPS_PROXY` at runtime.
- The proxy MITMs TLS with the Hatch CA, which Chromium's NSS
  store does not trust, so browser contexts use
  `ignore_https_errors=True`. Fetched pages are public text,
  cited as `[web:N]` and never executed.

## Setup

```sh
.venv/bin/python -m pip install playwright playwright-stealth
./install-browser.sh   # curl-based; `playwright install` fails through this proxy
```

Browsers live in `~/.cache/ms-playwright` (home, survives VM
replacements). No system packages are needed — `ldd` on the
Chromium binary shows no missing libraries. The Rust side
(`StealthWebSearch`) only checks that `websearch.py` and
`webfetch.py` exist; if the sidecar cannot run, the web leg
fails isolated and answers come back corpus-only with a note.
