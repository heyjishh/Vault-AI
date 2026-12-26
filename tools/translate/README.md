# Translate tooling (backend-called, not a separate service)

The Translate feature lives in the existing backend
(`crates/server/src/translate.rs`, routes `/api/v1/translate/*`,
existing auth) and frontend (`TranslatePage`). These scripts are
the minimal worker pieces the backend shells out to, rewritten
from JISHAN's pdf-translate-engine spec:

- `worker/pdf_worker.py` — split (250 pages / 9 MB chunk rule),
  scanned-page detection, local OCR (RapidOCR), exact-format
  rebuild on the original template, shaped rebuild, merge, verify.
- `browser/translate.mjs` — Playwright automation of Google
  Translate Documents, one chunk per fresh browser context.
- `browser/translate-text.mjs` — Google Translate text mode for
  OCR blocks. `browser/ocr-lens.mjs` — Google Lens OCR fallback.

## Host requirements (prod backend)

- Python 3 + `pip install -r requirements.txt`
  (PyMuPDF, WeasyPrint, Pillow, numpy, rapidocr-onnxruntime).
  Or set `LEGAL_RAG_TRANSLATE_PYTHON` / place a venv at
  `tools/translate/.venv`.
- Node 18+ and `npm install` in this directory (playwright-core).
- Google Chrome or Chromium installed, or `CHROME_PATH` set
  (or `npx playwright-core install chromium`).
- Env (optional): `LEGAL_RAG_TRANSLATE_DIR` (job files; default
  `$LEGAL_RAG_DATA_DIR/translate-jobs`), `LEGAL_RAG_TRANSLATE_TOOLS`
  (default `tools/translate` relative to server cwd),
  `TRANSLATE_MAX_PAGES` / `TRANSLATE_MAX_MB` (chunk rule overrides),
  `HEADFUL=1` to watch Chrome (captcha debugging).

`GET /api/v1/translate/status` reports what is missing; job
creation refuses with that list until the runtime is ready.
