#!/usr/bin/env python3
"""Fetch a page and extract readable text — Playwright rebuild
(Piece 98).

The fetcher is a real Chromium (microsoft/playwright) with
playwright_stealth applied, driven through pwcommon. Fallback
order per URL, each attempt logged to stderr with its path label
so the winning path is visible in server logs:

- Direct browser navigation first (fast, and most legal sources
  serve it fine). A Cloudflare challenge page ("Just a moment…"),
  a block page, or too little text counts as a failure.
- The r.jina.ai reader, navigated to BY THE BROWSER, for
  bot-guarded pages (Indian Kanoon is Cloudflare-challenged
  even for the stealth browser) and for PDFs (the reader
  extracts their text). The reader is transport, not the
  fetcher — no urllib code and no invisible_playwright remain
  in this path.

Usage: webfetch.py "<url>"
Prints JSON {url, title, text, date} to stdout (date may be null).
Exits non-zero only when every path fails.
"""
import json
import os
import re
import sys
import urllib.parse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pwcommon import Browser, page_text  # noqa: E402

JINA_BASE = os.environ.get("WEBSEARCH_JINA_BASE", "https://r.jina.ai/")
MAX_CHARS = 20000
MIN_CHARS = 800
PAGE_TIMEOUT_MS = 45000

CHALLENGE_MARKERS = (
    "Just a moment",
    "Performing security verification",
    "Checking your browser",
    "verify you are human",
    "Attention Required",
)

EXTRACT_JS = """(maxChars) => {
    const doc = document;
    doc.querySelectorAll('script, style, noscript, nav, header, footer, aside, form, iframe, svg').forEach(e => e.remove());
    const root = doc.querySelector('article') || doc.querySelector('main')
        || doc.querySelector('[role="main"]') || doc.body;
    const text = (root.textContent || '');
    const lines = [];
    for (const line of text.split('\\n')) {
        const t = line.replace(/\\s+/g, ' ').trim();
        if (t.length > 40) lines.push(t);
    }
    const meta = doc.querySelector('meta[property="article:published_time"]');
    const time = doc.querySelector('time[datetime]');
    return {text: lines.join('\\n').slice(0, maxChars),
            date: (meta ? (meta.getAttribute('content') || '').slice(0, 10) : '')
                || (time ? (time.getAttribute('datetime') || '').slice(0, 10) : '')};
}"""


def lines_text(raw: str) -> str:
    lines = []
    for line in raw.split("\n"):
        t = re.sub(r"\s+", " ", line).strip()
        if len(t) > 40:
            lines.append(t)
    return "\n".join(lines)[:MAX_CHARS]


def is_challenge(title: str, text: str) -> bool:
    blob = f"{title}\n{text[:600]}"
    return any(m in blob for m in CHALLENGE_MARKERS)


def fetch_direct(page, url: str) -> dict | None:
    """Browser navigation + in-page extraction."""
    try:
        page.goto(url, timeout=PAGE_TIMEOUT_MS)
        page.wait_for_timeout(2500)
        title = (page.title() or "").strip()
        got = page.evaluate(EXTRACT_JS, MAX_CHARS) or {}
    except Exception as e:
        print(f"webfetch: direct failed: {e}", file=sys.stderr)
        return None
    text = (got.get("text") or "").strip()
    if is_challenge(title, text) or len(text) < MIN_CHARS:
        return None
    return {"title": title[:200], "text": text,
            "date": (got.get("date") or None) or None}


def fetch_reader(page, url: str) -> dict | None:
    """The reader proxy, navigated to by the browser — returns the
    page as markdown with Title:/Published Time: headers."""
    try:
        _, _, raw = page_text(page, JINA_BASE + url, PAGE_TIMEOUT_MS)
    except Exception as e:
        print(f"webfetch: reader failed: {e}", file=sys.stderr)
        return None
    tm = re.search(r"^Title:\s*(.+)$", raw, re.M)
    title = tm.group(1).strip() if tm else ""
    dm = re.search(r"Published Time:\s*([0-9]{4}-[0-9]{2}-[0-9]{2})", raw)
    date = dm.group(1) if dm else None
    body = raw.split("Markdown Content:", 1)[-1]
    body = re.sub(r"!\[[^\]]*\]\([^)]*\)", " ", body)          # images
    body = re.sub(r"\[([^\]]+)\]\([^)]*\)", r"\1", body)        # links -> text
    text = lines_text(body)
    if len(text) < 400:
        return None
    return {"title": title[:200], "text": text, "date": date}


def is_livelaw(url: str) -> bool:
    host = urllib.parse.urlparse(url).netloc.lower().removeprefix("www.")
    return host == "livelaw.in" or host.endswith(".livelaw.in")


def livelaw_amp_url(url: str) -> str | None:
    p = urllib.parse.urlparse(url)
    if "/amp/" in p.path:
        return None
    path = "/amp/" + p.path.lstrip("/")
    return urllib.parse.urlunparse(p._replace(path=path, query=""))


def is_kanoon(url: str) -> bool:
    host = urllib.parse.urlparse(url).netloc.lower().removeprefix("www.")
    return host == "indiankanoon.org" or host.endswith(".indiankanoon.org")


def is_pdf(url: str) -> bool:
    return urllib.parse.urlparse(url).path.lower().endswith(".pdf")


def main() -> None:
    url = sys.argv[1] if len(sys.argv) > 1 else ""
    if not url.startswith("http"):
        print("webfetch: need an http(s) url", file=sys.stderr)
        sys.exit(2)
    got = None
    with Browser() as page:
        if is_kanoon(url) or is_pdf(url):
            # Kanoon is Cloudflare-challenged even for the stealth
            # browser, and PDFs have no readable DOM text — the
            # reader leads for both; direct stays as fallback.
            got = fetch_reader(page, url)
            print(f"webfetch: path=reader {'ok' if got else 'fail'}",
                  file=sys.stderr)
            if not got:
                got = fetch_direct(page, url)
                print(f"webfetch: path=direct {'ok' if got else 'fail'}",
                      file=sys.stderr)
        elif is_livelaw(url):
            got = fetch_direct(page, url)
            print(f"webfetch: livelaw path=direct {'ok' if got else 'fail'}",
                  file=sys.stderr)
            if not got:
                amp = livelaw_amp_url(url)
                if amp:
                    got = fetch_direct(page, amp)
                    print(f"webfetch: livelaw path=amp {'ok' if got else 'fail'}",
                          file=sys.stderr)
            if not got:
                got = fetch_reader(page, url)
                print(f"webfetch: livelaw path=reader {'ok' if got else 'fail'}",
                      file=sys.stderr)
        else:
            got = fetch_direct(page, url)
            print(f"webfetch: path=direct {'ok' if got else 'fail'}",
                  file=sys.stderr)
            if not got:
                got = fetch_reader(page, url)
                print(f"webfetch: path=reader {'ok' if got else 'fail'}",
                      file=sys.stderr)
    if not got:
        print("webfetch: no readable text found", file=sys.stderr)
        sys.exit(1)
    print(json.dumps({"url": url, "title": got["title"],
                      "text": got["text"], "date": got["date"]}))


if __name__ == "__main__":
    main()
