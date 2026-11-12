#!/usr/bin/env python3
"""Web search for the legal RAG — Playwright rebuild (Piece 98).

The search engine is a real Chromium (microsoft/playwright) with
playwright_stealth applied, driven through pwcommon. What it does
from this sandbox, verified live 2026-11-12:

- Direct search-engine queries from the browser are ALL blocked
  from this egress, stealth or not: DuckDuckGo answers its
  anomaly page (202), Brave serves a captcha, Mojeek 403s
  ("automated queries"), Bing hangs, Google redirects to /sorry,
  and Indian Kanoon stops at Cloudflare's "Just a moment…"
  challenge even after a 15 s wait. A pure-browser search leg
  returns nothing here — that is why the search sources below
  ask the r.jina.ai reader to render the engine pages
  (DDG HTML, Kanoon's own search) and the BROWSER parses the
  rendered markdown. The reader is transport, not the search
  engine; no urllib code, no Bing HTML parser, and no
  invisible_playwright remain in this path.
- Sources run sequentially in one browser (one page, ~5-7 s per
  render) under a hard global deadline (WEBSEARCH_DEADLINE,
  default 40 s); whatever has merged by then is printed.
  Results are deduped by canonical URL and ranked by
  legal-authority domain tier so primary sources lead. Every
  source logs its outcome (count or failure reason) to stderr —
  a silent empty search is how the old leg hid its death.

Usage: websearch.py "<query>" [max_results]
Returns up to 2x max_results candidates (min 8, cap 12) so the
caller can fall back when a fetch fails.
"""
import html
import json
import os
import re
import sys
import time
import urllib.parse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pwcommon import Browser, page_text  # noqa: E402

JINA_BASE = os.environ.get("WEBSEARCH_JINA_BASE", "https://r.jina.ai/")
DEADLINE = float(os.environ.get("WEBSEARCH_DEADLINE", "40"))
PAGE_TIMEOUT_MS = 45000

# Primary Indian legal authorities — these lead the merged list.
TIER1 = (
    "indiankanoon.org", "sci.gov.in", "judgments.ecourts.gov.in",
    "ecourts.gov.in", "egazette.nic.in", "legislative.gov.in",
    "lawmin.gov.in", "incometaxindia.gov.in", "gst.gov.in",
    "sebi.gov.in", "rbi.org.in", "cci.gov.in", "nclt.gov.in",
    "indiacode.nic.in", "barcouncilofindia.org", "ecommitteesci.gov.in",
)
# Quality legal commentary / reporting.
TIER2 = (
    "livelaw.in", "barandbench.com", "scconline.com", "scobserver.in",
    "thehindu.com", "indianexpress.com", "prsindia.org",
    "vidhilegalpolicy.in", "manupatra.com", "lexology.com",
    "mondaq.com", "law.asia", "vantageasia.com",
)


def tier_of(url: str) -> int:
    host = urllib.parse.urlparse(url).netloc.lower().removeprefix("www.")
    for d in TIER1:
        if host == d or host.endswith("." + d):
            return 2
    for d in TIER2:
        if host == d or host.endswith("." + d):
            return 1
    return 0


def canonical(url: str) -> str:
    """Dedupe key: scheme-less, www-less, no fragment/tracking params."""
    p = urllib.parse.urlparse(url)
    host = p.netloc.lower().removeprefix("www.")
    path = re.sub(r"/+$", "", p.path)
    qs = [(k, v) for k, v in urllib.parse.parse_qsl(p.query)
          if not k.startswith("utm_") and k not in ("fbclid", "gclid")]
    return host + path + ("?" + urllib.parse.urlencode(qs) if qs else "")


def clean(s: str) -> str:
    return re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", " ", s))).strip()


def clean_md(s: str) -> str:
    """Strip markdown dressing (images, links, bold) from reader output."""
    s = re.sub(r"!\[[^\]]*\]\([^)]*\)", " ", s)          # images
    s = re.sub(r"\[([^\]]+)\]\([^)]*\)", r"\1", s)       # links -> text
    s = s.replace("**", " ").replace("__", " ")
    return re.sub(r"\s+", " ", html.unescape(s)).strip()


# --- Sources: reader-rendered engine pages, parsed by the browser --------

def parse_ddg_markdown(md: str) -> list:
    """Reader markdown of the DDG HTML results page: each result is
    a `## [Title](https://duckduckgo.com/l/?uddg=<real>&rut=...)`
    heading followed by a snippet block."""
    out = []
    heads = list(re.finditer(
        r"## \[([^\]]+)\]\((https://duckduckgo\.com/l/\?[^)]+)\)", md))
    for i, m in enumerate(heads):
        qs = urllib.parse.parse_qs(urllib.parse.urlparse(m.group(2)).query)
        real = (qs.get("uddg") or [""])[0]
        if not real.startswith("http"):
            continue
        end = heads[i + 1].start() if i + 1 < len(heads) else len(md)
        snippet = clean_md(md[m.end():end])
        title = clean_md(m.group(1))
        if snippet.startswith(title):
            snippet = snippet[len(title):].strip()
        out.append({"url": real, "title": title, "snippet": snippet[:400]})
    return out


def search_ddg_jina(page, query: str) -> list:
    url = ("https://html.duckduckgo.com/html/?q="
           + urllib.parse.quote_plus(query))
    _, _, text = page_text(page, JINA_BASE + url, PAGE_TIMEOUT_MS)
    return parse_ddg_markdown(text)


def search_probe_jina(page, domain: str, terms: str) -> list:
    """site:-scoped probe through the working DDG path, host-filtered
    (DDG's site: support leaks neighbouring domains)."""
    out = []
    for r in search_ddg_jina(page, f"site:{domain} {terms}"):
        host = urllib.parse.urlparse(r["url"]).netloc.lower().removeprefix("www.")
        if host == domain or host.endswith("." + domain):
            out.append(r)
    return out[:4]


def search_kanoon_jina(page, terms: str) -> list:
    """Kanoon's own search — the single most useful primary source
    for Indian law (bare Acts + case law)."""
    url = ("https://indiankanoon.org/search/?formInput="
           + urllib.parse.quote_plus(terms))
    _, _, text = page_text(page, JINA_BASE + url, PAGE_TIMEOUT_MS)
    out = []
    heads = list(re.finditer(
        r"#### \[([^\]]+)\]\((https://indiankanoon\.org/(?:doc|docfragment)/\d+/)[^)]*\)",
        text))
    for i, m in enumerate(heads):
        doc_url = m.group(2)
        if "/docfragment/" in doc_url:
            doc_url = doc_url.replace("/docfragment/", "/doc/")
        end = heads[i + 1].start() if i + 1 < len(heads) else len(text)
        snippet = clean_md(text[m.end():end])
        out.append({"url": doc_url, "title": clean_md(m.group(1)),
                    "snippet": snippet[:400]})
    return out


PROBE_STOP = set(
    "what was the is are did does do when where who whom which that this "
    "of on in for and or a an to by with from as it its be been were has "
    "have had how why tell me detail about please explain give want know "
    "brief discuss overview".split()
)


def probe_terms(query: str) -> str:
    """Content words of the question, for site:-scoped probe searches."""
    words = re.findall(r"[a-z0-9][a-z0-9\-']+", query.lower())
    return " ".join([w for w in words if w not in PROBE_STOP][:8])


def run_source(name: str, fn) -> list:
    t0 = time.time()
    try:
        out = fn()
        print(f"websearch: {name}: {len(out)} results "
              f"in {time.time() - t0:.1f}s", file=sys.stderr)
        return out
    except Exception as e:
        print(f"websearch: {name} FAILED in {time.time() - t0:.1f}s: "
              f"{type(e).__name__}: {e}", file=sys.stderr)
        return []


def main() -> None:
    query = sys.argv[1] if len(sys.argv) > 1 else ""
    max_results = int(sys.argv[2]) if len(sys.argv) > 2 else 5
    if not query.strip():
        print(json.dumps([]))
        return
    want = min(max(max_results * 2, 8), 12)
    terms = probe_terms(query) or query

    q = query.lower()
    probes = []
    if any(c in q for c in (
        "judgment", "judgement", "supreme court", "high court",
        "tribunal", "verdict", "constitution bench",
    )) or " v. " in q or " vs " in q or " vs. " in q:
        probes.append("sci.gov.in")
    if re.search(r"\b(act|section|statute|amendment|notification|rules)\b", q):
        probes += ["indiacode.nic.in", "legislative.gov.in"]
    if re.search(r"\b(income tax|gst|customs|excise|taxation)\b", q):
        probes.append("incometaxindia.gov.in")
    if not probes:
        # Legal product: a web question with no trigger words still
        # deserves the statute-book probe.
        probes = ["indiacode.nic.in"]

    t0 = time.time()
    merged = []
    with Browser() as page:
        sources = [
            ("kanoon-jina", lambda: search_kanoon_jina(page, terms)),
            ("ddg-jina", lambda: search_ddg_jina(page, query)),
        ]
        for d in dict.fromkeys(probes):
            sources.append((f"probe:{d}",
                            (lambda dom: lambda: search_probe_jina(page, dom, terms))(d)))
        for name, fn in sources:
            if time.time() - t0 > DEADLINE:
                print(f"websearch: deadline reached, skipping {name}",
                      file=sys.stderr)
                break
            merged.extend(run_source(name, fn))

    # Dedupe by canonical URL, then rank: tier first, then the
    # source order (Kanoon first), keeping the first copy.
    seen = set()
    ranked = []
    for i, r in enumerate(merged):
        key = canonical(r["url"])
        if key in seen:
            continue
        seen.add(key)
        ranked.append((tier_of(r["url"]), -i, r))
    ranked.sort(key=lambda t: (t[0], t[1]), reverse=True)
    out = [r for _, _, r in ranked[:want]]
    print(f"websearch: {len(out)} merged results in {time.time() - t0:.1f}s",
          file=sys.stderr)
    print(json.dumps(out))


if __name__ == "__main__":
    main()
