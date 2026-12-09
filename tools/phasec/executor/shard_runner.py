#!/usr/bin/env python3
"""Phase C shard runner — runs ON the Spot instance (or locally with --stub).

Two modes over one shard prefix
(s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-phasec/{family}/{shard_id}/):

  extract  records.jsonl -> outputs/part-*.jsonl
           gpt-oss-120b MXFP4 via vLLM offline batch, TP=4, temperature 0,
           max_tokens 4096. Prompt format matches the Phase B gates
           byte-for-byte (see MERGED_SYSTEM / record_user below).
  embed    texts.jsonl (+ aux_texts.jsonl) -> embeddings/part-*.jsonl
           BAAI/bge-m3 (1024-dim) via sentence-transformers, fp16, GPU,
           revision-pinned, 1024-token truncation, pack-budget
           batching (256 texts / 262,144 chars per forward),
           L2-normalized — interchangeable with the prod sidecar's
           query-time embeds (tools/embed/bge_m3_embeddings_sidecar.py).

Checkpointing: every batch is written as a part file and uploaded before
the next batch starts. On (re)start, record/text ids already present in
part files are skipped, so a Spot interruption loses at most the batch in
flight. Part numbering continues after the highest existing part — an
existing part is never overwritten.

Spot interruption: a background thread polls the IMDS spot/instance-action
endpoint (IMDSv2 token flow) every --poll-s seconds. On notice (or
SIGTERM/SIGINT) the runner finishes the current batch's part upload, writes
INTERRUPTED.json, and exits 3. The orchestrator relaunches; resume skips
finished records. Exit codes: 0 DONE, 3 interrupted, 4 fatal, 2 usage.

The runner never terminates the instance — the orchestrator owns the
lifecycle (user-data shutdown is the backstop; see orchestrator.py).

Local mode (--local DIR): every S3 operation becomes a filesystem
operation under DIR, so the full loop runs offline. --stub swaps vLLM /
sentence-transformers for deterministic fakes (dry-runs and tests).

boto3 / vllm / torch are imported lazily — this module imports cleanly on
a box with none of them installed.
"""
from __future__ import annotations

import argparse
import glob
import hashlib
import html
import json
import math
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

BUCKET = "indian-tribunal-judgments-lex-149"
DEFAULT_MODEL_DIR = "/opt/phasec/gpt-oss-120b"
EMBED_MODEL = "BAAI/bge-m3"
EMBED_DIM = 1024
# Pinned embed wiring (chunk/embed-first mode, JISHAN 2026-12-03):
# fleet vectors must be interchangeable with query-time embeds from
# the prod sidecar (tools/embed/bge_m3_embeddings_sidecar.py on the
# backend, EMBED_BATCH_MAX_TEXTS=256 / EMBED_BATCH_MAX_CHARS=262144).
# The revision pin + 1024 truncation are part of the contract and
# are recorded in every shard manifest (contracts::EMBED_*).
EMBED_REVISION = "5617a9f61b028005a4858fdac845db406aefb181"
EMBED_MAX_LENGTH = 1024
PACK_MAX_TEXTS = 512
PACK_MAX_CHARS = 1_048_576

EXIT_DONE = 0
EXIT_INTERRUPTED = 3
EXIT_FATAL = 4
EXIT_USAGE = 2

# ---------------------------------------------------------------------------
# Prompt — VERBATIM from tools/batch_gates/gates-bin/src/main.rs
# (MERGED_SYSTEM, and record_user()). Do not edit without re-running the
# Phase B gates: Phase C outputs must stay comparable to gate outputs.
# Note the en-dashes in "5–8" and "c1–c5" — they are part of the prompt.
# ---------------------------------------------------------------------------

MERGED_SYSTEM = """You are an expert Indian legal knowledge-graph and search-augmentation extractor.
You will receive up to 5 sequential chunks (`c1` to `c5`) from a single legal document.

TASK:
For EACH chunk independently, extract:
1. `e`: Legal entities (Parties, Judges, Courts, Statutes, Sections, Articles, Precedents, Legal Doctrines).
2. `r`: Directed legal relationships `[subject, predicate, object]` grounded strictly in that chunk (e.g., `CITES`, `OVERRULES`, `INTERPRETS`, `APPLIES_SECTION`, `HELD_AGAINST`, `AMENDS`).
3. `kw`: 5–8 high-signal search keywords/phrases (`#kw`) capturing legal issues, statutory provisions, and ratio decidendi for hybrid retrieval.

STRICT RULES:
- Use surrounding chunks (`c1`–`c5`) ONLY to resolve pronouns/abbreviations (e.g., "the Appellant", "the said Act"), but attribute every entity, relation, and `#kw` strictly to the `id` where it appears.
- Return ONLY valid JSON matching the exact schema below. No markdown, no explanations.
- Omit empty arrays (`e`, `r`, `kw`) if a chunk has no substantive legal content.
- Keep reasoning brief and direct; do not restate chunk text in reasoning.

OUTPUT JSON SCHEMA:
{"items":[{"id":"c1","e":[["Name","TYPE"]],"r":[["Subj","PRED","Obj"]],"kw":["term1","term2"]}]}"""


TRIMMED_SUFFIX = (
    "\n\nToken budget (hard rules): reasoning at most 8 words per chunk; "
    "exactly 5 keywords per chunk; never restate the chunk text; use "
    "the shortest canonical entity names.")


def system_prompt(group, trimmed=False):
    """System prompt for `group` chunks/record.

    Only the two chunk-count references change with the group size
    (the gates' merged_system_group8() replacement, generalized —
    the G8 re-gate arms run groups 5/3/2 on either route). The
    trimmed variant (re-gate arm 2) appends the token-budget rules.
    """
    if group == 5:
        base = MERGED_SYSTEM
    elif isinstance(group, int) and group >= 1:
        base = (MERGED_SYSTEM
                .replace("up to 5 sequential chunks (`c1` to `c5`)",
                         f"up to {group} sequential chunks "
                         f"(`c1` to `c{group}`)")
                .replace("surrounding chunks (`c1`–`c5`)",
                         f"surrounding chunks (`c1`–`c{group}`)"))
    else:
        raise ValueError(f"unsupported group {group!r} (expected int >= 1)")
    return base + (TRIMMED_SUFFIX if trimmed else "")


def record_user(title, texts):
    """User message — gates record_user() byte-for-byte.

    "Document: {title}\\n\\n" then per chunk "c{i}:\\n{text}\\n\\n"
    (cN is positional: texts[N-1]; trailing blank line after every chunk,
    including the last).
    """
    u = f"Document: {title}\n\n"
    for i, t in enumerate(texts):
        u += f"c{i + 1}:\n{t}\n\n"
    return u


def build_messages(record, group, trimmed=False):
    return [
        {"role": "system", "content": system_prompt(group, trimmed)},
        {"role": "user", "content": record_user(record.get("title", ""),
                                                record.get("texts", []))},
    ]


def record_id_of(record):
    return record.get("rid") or record.get("record_id") or record.get("id")


# ---------------------------------------------------------------------------
# Storage: S3 or local filesystem behind one interface.
# Names are shard-relative: "records.jsonl", "outputs/part-00000.jsonl",
# "progress.json", "heartbeat.json", "DONE.json", ...
# ---------------------------------------------------------------------------

class LocalStore:
    def __init__(self, root):
        self.root = Path(root)

    def _path(self, name):
        return self.root / name

    def exists(self, name):
        return self._path(name).is_file()

    def read_text(self, name):
        p = self._path(name)
        if not p.is_file():
            return None
        return p.read_text(encoding="utf-8")

    def download_to_file(self, name, path):
        """Copy the object to a local path; returns byte size or
        None when absent. Streaming readers use this so a multi-GB
        shard file never sits in RAM as one string."""
        p = self._path(name)
        if not p.is_file():
            return None
        shutil.copyfile(p, path)
        return p.stat().st_size

    def select_ids(self, name, id_field):
        """Ids in a JSONL part via raw-byte regex scan: skips
        JSON-parsing every embedding vector just to learn the
        resume skip-set (the embed fleet's 0%-GPU stall,
        2026-12-05). Returns a list of ids, or None when the
        part is absent."""
        p = self._path(name)
        if not p.is_file():
            return None
        pat = re.compile(rb'(?m)^\{"' + re.escape(id_field.encode())
                         + rb'"\s*:\s*"([^"]+)"')
        ids = []
        tail = b""
        with p.open("rb") as f:
            while True:
                chunk = f.read(1 << 20)
                if not chunk:
                    break
                data = tail + chunk
                ids.extend(m.decode("utf-8", "replace")
                           for m in pat.findall(data))
                nl = data.rfind(b"\n")
                tail = data[nl:] if nl != -1 else data[-256:]
        return ids

    def write_text(self, name, text):
        p = self._path(name)
        p = self._path(name)
        p.parent.mkdir(parents=True, exist_ok=True)
        tmp = p.with_suffix(p.suffix + ".tmp")
        tmp.write_text(text, encoding="utf-8")
        tmp.replace(p)  # atomic: a part is fully present or absent

    def list_names(self, prefix=""):
        base = self.root / prefix
        if not base.is_dir():
            return []
        return sorted(
            str(p.relative_to(self.root))
            for p in base.rglob("*") if p.is_file()
        )

    def delete(self, name):
        p = self._path(name)
        if p.is_file():
            p.unlink()

    def describe(self):
        return f"file://{self.root}"


class S3Store:
    """S3-backed shard store. Uses only get/put/list/head/delete object."""

    def __init__(self, s3_client, bucket, prefix):
        self.s3 = s3_client
        self.bucket = bucket
        self.prefix = prefix.strip("/")

    def _key(self, name):
        return f"{self.prefix}/{name}" if self.prefix else name

    def exists(self, name):
        try:
            self.s3.head_object(Bucket=self.bucket, Key=self._key(name))
            return True
        except Exception as exc:
            if _is_not_found(exc):
                return False
            raise

    def read_text(self, name):
        try:
            resp = self.s3.get_object(Bucket=self.bucket, Key=self._key(name))
        except Exception as exc:
            if _is_not_found(exc):
                return None
            raise
        body = resp["Body"].read()
        return body.decode("utf-8") if isinstance(body, bytes) else body

    def download_to_file(self, name, path):
        """Multipart parallel download to a local path; returns
        byte size or None when absent. A single-stream GET of a
        multi-GB texts.jsonl from a us-east-1 worker to the
        ap-south-1 bucket left the embed fleet at 0% GPU for
        15+ min per shard (2026-12-05); ranged parallel GETs
        saturate the link instead."""
        from boto3.s3.transfer import TransferConfig

        cfg = TransferConfig(multipart_threshold=8 * 1024 * 1024,
                             multipart_chunksize=8 * 1024 * 1024,
                             max_concurrency=16, use_threads=True)
        try:
            self.s3.download_file(self.bucket, self._key(name),
                                  str(path), Config=cfg)
        except Exception as exc:
            if _is_not_found(exc):
                return None
            raise
        return Path(path).stat().st_size

    def select_ids(self, name, id_field):
        """Project just `id_field` out of a JSONL part via S3
        Select: ~160KB of ids instead of a 168MB embedding
        part. The resume skip-set scan was the embed fleet's
        0%-GPU stall (2026-12-05: 72-285 parts x ~5s each
        before the first encode). Returns a list of ids, or
        None when Select cannot serve the object (caller
        falls back to a regex scan of the download)."""
        try:
            resp = self.s3.select_object_content(
                Bucket=self.bucket, Key=self._key(name),
                ExpressionType="SQL",
                Expression=f'SELECT s."{id_field}" FROM S3Object s',
                InputSerialization={"JSON": {"Type": "LINES"}},
                OutputSerialization={"JSON": {}})
        except Exception:
            return None
        ids = []
        buf = b""
        try:
            for event in resp["Payload"]:
                rec = event.get("Records")
                if not rec:
                    continue
                buf += rec["Payload"]
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    if line.strip():
                        val = json.loads(line).get(id_field)
                        if val is not None:
                            ids.append(val)
        except Exception:
            return None
        if buf.strip():
            val = json.loads(buf).get(id_field)
            if val is not None:
                ids.append(val)
        return ids

    def write_text(self, name, text):
        self.s3.put_object(Bucket=self.bucket, Key=self._key(name),
                           Body=text.encode("utf-8"))

    def list_names(self, prefix=""):
        full = self._key(prefix) if prefix else self.prefix
        names = []
        kwargs = {"Bucket": self.bucket, "Prefix": full}
        while True:
            resp = self.s3.list_objects_v2(**kwargs)
            for obj in resp.get("Contents", []):
                key = obj["Key"]
                rel = key[len(self.prefix) + 1:] if self.prefix else key
                names.append(rel)
            if not resp.get("IsTruncated"):
                break
            kwargs["ContinuationToken"] = resp["NextContinuationToken"]
        return sorted(names)

    def delete(self, name):
        self.s3.delete_object(Bucket=self.bucket, Key=self._key(name))

    def describe(self):
        return f"s3://{self.bucket}/{self.prefix}"


def _is_not_found(exc):
    code = ""
    resp = getattr(exc, "response", None)
    if isinstance(resp, dict):
        code = str(resp.get("Error", {}).get("Code", ""))
    text = f"{code} {exc}"
    return "NoSuchKey" in text or "NotFound" in text or "404" in text


def read_jsonl(store, name):
    """Tolerant JSONL reader: some shard files carry raw
    newlines inside strings (older writer); a strict line
    parser dies on them (Trib-00071, 2026-12-04). Stream-
    decode with strict=False; unrecoverable spans are
    counted and reported, never silent."""
    text = store.read_text(name)
    if text is None:
        return None
    dec = json.JSONDecoder(strict=False)
    recs, i, n, failed = [], 0, len(text), 0
    while i < n:
        while i < n and text[i] in " \t\r\n":
            i += 1
        if i >= n:
            break
        try:
            obj, j = dec.raw_decode(text, i)
            recs.append(obj)
            i = j
        except Exception:
            failed += 1
            nxt = text.find("\n{", i)
            if nxt == -1:
                break
            i = nxt + 1
    if failed:
        print(f"[jsonl] {name}: {failed} unrecoverable span(s) "
              f"skipped, {len(recs)} records read", flush=True)
    return recs


def _parse_jsonl_lines(lines, name):
    """Streaming twin of read_jsonl's tolerant decode: fast
    per-line json.loads, with raw_decode accumulation for the
    raw-newline spans older writers left. A corrupt span is
    skipped to the next record start and counted, never silent.
    Yields records one at a time — callers that need a list wrap
    with list(). (Materializing the full list inside the embed
    producer defeated streaming and OOM-killed the 4G-capped
    backend worker on large Acts shards, 2026-12-09.)"""
    dec = json.JSONDecoder(strict=False)
    n_read, failed = 0, 0
    buf = None
    for line in lines:
        if buf is None:
            if not line.strip():
                continue
            try:
                n_read += 1
                yield json.loads(line)
                continue
            except Exception:
                buf = line
                continue
        buf += line
        s = buf.lstrip(" \t\r\n")
        try:
            obj, j = dec.raw_decode(s)
        except Exception:
            if len(buf) > 8_000_000:
                failed += 1
                nxt = buf.find("\n{", 1)
                buf = buf[nxt + 1:] if nxt != -1 else None
            continue
        n_read += 1
        yield obj
        rest = s[j:]
        buf = rest if rest.strip() else None
    if buf is not None and buf.strip():
        failed += 1
    if failed:
        print(f"[jsonl] {name}: {failed} unrecoverable span(s) "
              f"skipped, {n_read} records read", flush=True)


def read_jsonl_stream(store, name):
    """read_jsonl for shard-scale files: parallel-download to a
    temp file, then stream-parse. Prints size + timings so the
    runner log shows where pre-encode time goes (embed fleet
    sat at 0% GPU inside read_text, 2026-12-05)."""
    import time as _time

    t0 = _time.time()
    with tempfile.TemporaryDirectory(prefix="phasec-jsonl-") as td:
        path = Path(td) / "obj.jsonl"
        size = store.download_to_file(name, path)
        if size is None:
            return None
        t_dl = _time.time() - t0
        with path.open(encoding="utf-8") as f:
            recs = list(_parse_jsonl_lines(f, name))
    print(f"[jsonl] {name}: {size / 1e6:.0f}MB downloaded in "
          f"{t_dl:.0f}s, {len(recs)} records parsed in "
          f"{_time.time() - t0:.0f}s total", flush=True)
    return recs


def write_jsonl(store, name, rows):
    store.write_text(name, "".join(json.dumps(r) + "\n" for r in rows))


def write_json(store, name, payload):
    store.write_text(name, json.dumps(payload, indent=1) + "\n")


def read_json(store, name):
    text = store.read_text(name)
    return json.loads(text) if text is not None else None


# ---------------------------------------------------------------------------
# Part files: resume skip-set, numbering, merge/dedupe helpers.
# ---------------------------------------------------------------------------

def part_names(store, subdir):
    return [n for n in store.list_names(subdir)
            if n.startswith(f"{subdir}/part-") and n.endswith(".jsonl")]


def next_part_index(store, subdir):
    idx = -1
    for name in part_names(store, subdir):
        stem = Path(name).stem  # part-00007
        try:
            idx = max(idx, int(stem.split("-", 1)[1]))
        except (IndexError, ValueError):
            continue
    return idx + 1


def _regex_ids_from_download(store, name, id_field):
    """Fallback id scan: parallel-download the part, regex the
    raw bytes. Still moves the bytes, but skips JSON-parsing
    every embedding vector."""
    pat = re.compile(rb'(?m)^\{"' + re.escape(id_field.encode())
                     + rb'"\s*:\s*"([^"]+)"')
    with tempfile.TemporaryDirectory(prefix="phasec-ids-") as td:
        path = Path(td) / "obj.jsonl"
        if store.download_to_file(name, path) is None:
            return []
        ids = []
        tail = b""
        with path.open("rb") as f:
            while True:
                chunk = f.read(1 << 20)
                if not chunk:
                    break
                data = tail + chunk
                ids.extend(m.decode("utf-8", "replace")
                           for m in pat.findall(data))
                nl = data.rfind(b"\n")
                tail = data[nl:] if nl != -1 else data[-256:]
        return ids


def _done_index_name(subdir):
    return f"{subdir}/done_ids.txt"


def _read_done_index(store, subdir):
    """Done-ids index: header line {"parts": N} + one id per
    line. Returns the id set when the stamp matches the current
    part count, else None (caller scans and rewrites). S3 Select
    is MethodNotAllowed on the phasec bucket, so the scan
    fallback downloads every ~160MB part — 148 parts held the
    backend embed worker at 0% GPU for 12+ min per shard
    (2026-12-09). The index makes resume O(ids), not O(bytes).
    A part written without its index update (crash between the
    two PUTs) breaks the stamp and forces a rescan — never a
    silent skip."""
    text = store.read_text(_done_index_name(subdir))
    if text is None:
        return None
    lines = text.splitlines()
    if not lines:
        return None
    try:
        stamp = json.loads(lines[0])
        if int(stamp["parts"]) != len(part_names(store, subdir)):
            return None
    except Exception:
        return None
    return {ln for ln in lines[1:] if ln}


def _write_done_index(store, subdir, ids, n_parts):
    body = json.dumps({"parts": n_parts, "ids": len(ids)}) + "\n" \
        + "\n".join(sorted(ids)) + "\n"
    store.write_text(_done_index_name(subdir), body)


def load_done_ids(store, subdir, id_field, row_ok=None):
    """Ids already present in part files (the resume skip-set).

    row_ok, when given, filters which rows count as done. OCR
    passes a non-empty-text predicate: a part row with empty
    text is a failed OCR, not a finished one, and honouring it
    as done strands the doc with zero chunks forever
    (SC-00007, 2026-12-05).

    Without row_ok the scan projects ids only (S3 Select /
    regex) across parts in parallel: fully parsing every
    168MB embedding part held resumed embed workers at 0%
    GPU for 6-24 min per shard (2026-12-05).
    """
    import time as _time
    from concurrent.futures import ThreadPoolExecutor

    done = set()
    names = part_names(store, subdir)
    if row_ok is not None:
        for pi, name in enumerate(names):
            for row in read_jsonl_stream(store, name) or []:
                if not row_ok(row):
                    continue
                rid = row.get(id_field)
                if rid is not None:
                    done.add(rid)
            if (pi + 1) % 50 == 0:
                print(f"[done-ids] {subdir}: {pi + 1}/{len(names)} "
                      f"parts, {len(done)} ids", flush=True)
        return done

    indexed = _read_done_index(store, subdir)
    if indexed is not None:
        print(f"[done-ids] {subdir}: index hit, {len(indexed)} ids",
              flush=True)
        return indexed

    t0 = _time.time()

    def scan(name):
        ids = store.select_ids(name, id_field)
        if ids is None:
            ids = _regex_ids_from_download(store, name, id_field)
        return ids

    with ThreadPoolExecutor(max_workers=8) as pool:
        for pi, ids in enumerate(pool.map(scan, names)):
            done.update(ids)
            if (pi + 1) % 50 == 0:
                print(f"[done-ids] {subdir}: {pi + 1}/{len(names)} "
                      f"parts, {len(done)} ids", flush=True)
    print(f"[done-ids] {subdir}: {len(names)} parts, {len(done)} ids "
          f"in {_time.time() - t0:.0f}s", flush=True)
    try:
        _write_done_index(store, subdir, done, len(names))
    except Exception as exc:  # index is an accelerator, never fatal
        print(f"[done-ids] index write failed ({exc}); scan stands",
              flush=True)
    return done


def merge_part_rows(rows):
    """Dedupe part rows by record_id/id (last wins). Returns (merged, dupes).

    Parts should never overlap (resume skips finished ids), but a manual
    rerun or a duplicated upload can create overlap; the apply driver
    merges with this rule so a record is applied exactly once.
    """
    merged = {}
    dupes = 0
    for row in rows:
        rid = row.get("record_id", row.get("id"))
        if rid is None:
            continue
        if rid in merged:
            dupes += 1
        merged[rid] = row
    return merged, dupes


def merge_parts(store, subdir):
    rows = []
    for name in part_names(store, subdir):
        rows.extend(read_jsonl(store, name) or [])
    return merge_part_rows(rows)


def part_name(subdir, idx):
    return f"{subdir}/part-{idx:05d}.jsonl"


# ---------------------------------------------------------------------------
# Spot interruption watcher (IMDSv2).
# ---------------------------------------------------------------------------

IMDS_BASE = "http://169.254.169.254/latest"


def _http(method, url, headers=None, timeout=2.0, opener=None):
    req = urllib.request.Request(url, method=method, headers=headers or {})
    open_fn = opener or urllib.request.urlopen
    with open_fn(req, timeout=timeout) as resp:
        return resp.status, resp.read()


def fetch_imds_token(opener=None, timeout=2.0):
    status, body = _http(
        "PUT", f"{IMDS_BASE}/api/token",
        headers={"X-aws-ec2-metadata-token-ttl-seconds": "21600"},
        timeout=timeout, opener=opener)
    if status != 200:
        raise RuntimeError(f"IMDS token PUT returned {status}")
    return body.decode("utf-8") if isinstance(body, bytes) else body


def fetch_spot_action(token=None, opener=None, timeout=2.0):
    """Return the spot instance-action dict, or None if no action pending.

    GET .../meta-data/spot/instance-action: 404 = no interruption notice,
    200 = {"action": "terminate"|"stop"|"hibernate", "time": ...}.
    Raises on transport errors / unexpected statuses (caller retries).
    """
    if token is None:
        token = fetch_imds_token(opener=opener, timeout=timeout)
    try:
        status, body = _http(
            "GET", f"{IMDS_BASE}/meta-data/spot/instance-action",
            headers={"X-aws-ec2-metadata-token": token},
            timeout=timeout, opener=opener)
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return None
        raise
    if status == 404:
        return None
    if status != 200:
        raise RuntimeError(f"spot/instance-action returned {status}")
    text = body.decode("utf-8") if isinstance(body, bytes) else body
    return json.loads(text)


class SpotWatcher:
    """Polls IMDS for a Spot interruption notice; sets `event` when seen."""

    def __init__(self, poll_s=5.0, fetch=None):
        self.poll_s = poll_s
        self.fetch = fetch or fetch_spot_action
        self.event = threading.Event()
        self.action = None
        self._stop = threading.Event()
        self._thread = None
        self._token = None

    def poll_once(self):
        """One poll. Returns True if an interruption action is pending."""
        try:
            action = self.fetch(token=self._token)
        except urllib.error.HTTPError as exc:
            if exc.code in (401, 403):  # token expired: refresh once
                self._token = None
                action = self.fetch(token=None)
            else:
                raise
        if action:
            self.action = action
            self.event.set()
            return True
        return False

    def _run(self):
        while not self._stop.is_set():
            try:
                if self.poll_once():
                    return
            except Exception as exc:  # IMDS blip: keep polling, never die
                print(f"[watcher] IMDS poll failed: {exc}", flush=True)
            self._stop.wait(self.poll_s)

    def start(self):
        self._thread = threading.Thread(target=self._run, daemon=True,
                                        name="spot-watcher")
        self._thread.start()
        return self

    def stop(self):
        self._stop.set()

    def trigger(self, action):
        """Set the interruption flag directly (signals / stub simulation)."""
        self.action = action
        self.event.set()


# ---------------------------------------------------------------------------
# Generators (extract) and encoders (embed).
# generate_records(records, batch_idx) -> list of result dicts:
#   {text, input_tokens, output_tokens, finish_reason}
# Tests monkeypatch / inject fakes through this seam.
# ---------------------------------------------------------------------------

class FatalEngineError(RuntimeError):
    """Engine-level failure: abort the shard (exit 4), do not write rows."""


class VLLMGenerator:
    def __init__(self, model_dir, tp, max_tokens, group, reasoning_effort,
                 trimmed=False):
        from vllm import LLM, SamplingParams  # lazy: GPU box only

        self._SamplingParams = SamplingParams
        self.max_tokens = max_tokens
        self.group = group
        self.trimmed = trimmed
        self.reasoning_effort = reasoning_effort
        print(f"loading vLLM model={model_dir} tp={tp}", flush=True)
        t0 = time.time()
        self.llm = LLM(model=model_dir, tensor_parallel_size=tp,
                       gpu_memory_utilization=0.92, max_model_len=16384,
                       enable_prefix_caching=True)
        self.load_s = time.time() - t0
        self.tokenizer = self.llm.get_tokenizer()
        print(f"model loaded in {self.load_s:.0f}s", flush=True)

    def build_prompts(self, records):
        prompts = []
        for rec in records:
            msgs = build_messages(rec, self.group, self.trimmed)
            try:
                prompts.append(self.tokenizer.apply_chat_template(
                    msgs, tokenize=False, add_generation_prompt=True,
                    reasoning_effort=self.reasoning_effort))
            except TypeError as exc:
                # A tokenizer that cannot take reasoning_effort would
                # silently change effort (quality + cost). Fail loud.
                raise FatalEngineError(
                    f"chat template rejected reasoning_effort="
                    f"{self.reasoning_effort!r}: {exc}") from exc
        return prompts

    def generate_records(self, records, batch_idx=0):
        prompts = self.build_prompts(records)
        sp = self._SamplingParams(temperature=0.0, max_tokens=self.max_tokens)
        outs = self.llm.generate(prompts, sp)
        results = []
        for o in outs:
            comp = o.outputs[0]
            results.append({
                "text": comp.text,
                "input_tokens": len(o.prompt_token_ids),
                "output_tokens": len(comp.token_ids),
                "finish_reason": comp.finish_reason,
            })
        return results


class StubGenerator:
    """Deterministic fake generator for dry-runs/tests (no GPU, no vLLM)."""

    def __init__(self, group=5, fail_batches=(), fail_records=(),
                 fail_all=False):
        self.group = group
        self.fail_batches = set(fail_batches)
        self.fail_records = set(fail_records)
        self.fail_all = fail_all
        self.load_s = 0.0

    def generate_records(self, records, batch_idx=0):
        if self.fail_all:
            raise RuntimeError("stub engine failure (fail_all)")
        if len(records) > 1 and batch_idx in self.fail_batches:
            raise RuntimeError(f"stub batch failure (batch {batch_idx})")
        results = []
        for rec in records:
            rid = record_id_of(rec)
            if rid in self.fail_records:
                raise RuntimeError(f"stub record failure ({rid})")
            items = [{"id": f"c{i + 1}", "e": [["Stub Entity", "ORG"]],
                      "r": [], "kw": ["stub"]}
                     for i in range(len(rec.get("texts", [])))]
            text = json.dumps({"items": items})
            user = record_user(rec.get("title", ""), rec.get("texts", []))
            results.append({
                "text": text,
                "input_tokens": max(1, len(user) // 4),
                "output_tokens": max(1, len(text) // 4),
                "finish_reason": "stop",
            })
        return results


def make_packs(texts, max_texts=PACK_MAX_TEXTS, max_chars=PACK_MAX_CHARS):
    """Length-sorted, budget-packed index groups for embed forwards.

    Mirrors the prod sidecar's make_packs exactly (same sort, same
    budget rule: accumulate until 256 texts or 262,144 chars, then
    encode). One GPU forward per pack instead of fixed-size slicing;
    sorting keeps padding near zero on mixed-length chunk streams
    and the char budget bounds activation memory on the 16GB T4
    regardless of text length. Callers restore input order from the
    returned indices. A single text longer than the char budget
    forms its own pack (truncation at EMBED_MAX_LENGTH bounds it).
    """
    order = sorted(range(len(texts)), key=lambda i: len(texts[i]))
    packs = []
    pack = []
    pack_chars = 0
    for i in order:
        n = len(texts[i])
        if pack and (len(pack) >= max_texts or pack_chars + n > max_chars):
            packs.append(pack)
            pack = []
            pack_chars = 0
        pack.append(i)
        pack_chars += n
    if pack:
        packs.append(pack)
    return packs


def _is_cuda_oom(exc):
    msg = str(exc).lower()
    return "out of memory" in msg or "failed to allocate" in msg


class STEncoder:
    """sentence-transformers BAAI/bge-m3, fp16 — pinned to match prod.

    Pinning (all four must hold for fleet vectors to be
    interchangeable with query-time embeds): revision=
    EMBED_REVISION, max_seq_length=EMBED_MAX_LENGTH (1024
    truncation, the sidecar's EMBED_MAX_LENGTH), CLS pooling (the
    model's 1_Pooling config), L2-normalized output, fp16 weights.
    Batching is pack-budget (make_packs), not fixed batch_size
    slicing; --embed-batch survives as the pack text ceiling.
    """

    def __init__(self, model_name=EMBED_MODEL, batch_size=PACK_MAX_TEXTS,
                 revision=EMBED_REVISION, max_length=EMBED_MAX_LENGTH):
        from sentence_transformers import SentenceTransformer  # lazy

        self.pack_max_texts = int(batch_size)
        self.revision = revision
        self.max_length = int(max_length)
        print(f"loading embedding model {model_name}@{revision} (fp16, "
              f"max_length={self.max_length})", flush=True)
        # Prefer S3-staged local weights: HF hub downloads stall
        # for tens of minutes under fleet concurrency (embed
        # fleet at 0% GPU "loading" on 2026-12-05). setup.sh
        # syncs the pinned snapshot to JV_EMBED_MODEL_DIR.
        import os
        import faulthandler
        import time as _time
        # A load stuck >10 min dumps its stack to the runner log
        # (embed fleet hung in model load on T4s, 2026-12-05).
        faulthandler.dump_traceback_later(600, repeat=True)
        _t0 = _time.time()
        local_dir = os.environ.get("JV_EMBED_MODEL_DIR", "")
        if local_dir and os.path.isdir(local_dir):
            print(f"loading from local weights {local_dir}", flush=True)
            self.model = SentenceTransformer(
                local_dir, local_files_only=True,
                model_kwargs={"torch_dtype": "float16"})
        else:
            self.model = SentenceTransformer(
                model_name, revision=revision,
                model_kwargs={"torch_dtype": "float16"})
        print(f"embedding model loaded in {_time.time() - _t0:.1f}s",
              flush=True)
        faulthandler.cancel_dump_traceback_later()
        self.model.max_seq_length = self.max_length
        self.dim = self.model.get_sentence_embedding_dimension()
        if self.dim != EMBED_DIM:
            raise FatalEngineError(
                f"embedding dim {self.dim} != expected {EMBED_DIM}")

    def _encode_pack(self, texts):
        """One forward; on CUDA OOM release cache and retry halved
        (the sidecar's guard — a single text that still OOMs raises)."""
        try:
            return self.model.encode(
                texts, normalize_embeddings=True, batch_size=len(texts),
                show_progress_bar=False)
        except Exception as exc:
            if not _is_cuda_oom(exc) or len(texts) == 1:
                raise
            import torch

            torch.cuda.empty_cache()
            mid = len(texts) // 2
            print(f"OOM guard: pack {len(texts)} -> {mid}+"
                  f"{len(texts) - mid}", flush=True)
            left = self._encode_pack(texts[:mid])
            right = self._encode_pack(texts[mid:])
            import numpy as np

            return np.concatenate([left, right], axis=0)

    def encode(self, texts):
        out = [None] * len(texts)
        for pack in make_packs(texts, max_texts=self.pack_max_texts):
            vecs = self._encode_pack([texts[i] for i in pack])
            for i, v in zip(pack, vecs):
                out[i] = [float(x) for x in v]
        return out


# ---------------------------------------------------------------------------
# OCR engines (mode=ocr)
# ---------------------------------------------------------------------------

# Tesseract triage thresholds measured in Phase B (gates ocr-bench):
# a page passing triage needs no Surya GPU time. Measured share
# 53.8% at Jaccard 0.902 vs Surya on passing pages (n=21).
TRIAGE_MIN_MEAN_CONF = 85.0
TRIAGE_MIN_CHARS = 200
# Surya batching from the Phase B bench: batch 16 pages, 8 slots.
SURYA_BATCH_PAGES = 32  # pages per surya_ocr call: bounds host RAM (the CLI loads
# every image into memory; a 168-page call OOM-killed the process on
# 2026-12-03). Server spin-up is amortized by SURYA_INFERENCE_KEEP_ALIVE.


def _surya_block_text(block):
    raw = block.get("html") or block.get("text") or ""
    return html.unescape(re.sub(r"<[^>]+>", "", raw)).strip()


def surya_extract_text(data):
    """Port of tools/ocr/surya_sidecar.py extract_text (both schemas)."""
    chunks = []
    for value in data.values():
        pages = value if isinstance(value, list) else [value]
        for page in pages:
            if not isinstance(page, dict):
                continue
            if page.get("blocks"):
                for block in page["blocks"]:
                    t = _surya_block_text(block)
                    if t:
                        chunks.append(t)
            elif page.get("text_lines"):
                for line in page["text_lines"]:
                    t = (line.get("text") or "").strip()
                    if t:
                        chunks.append(t)
    return "\n".join(chunks)


def tesseract_triage(tsv_text):
    """Parse tesseract TSV -> (passes, text, mean_conf, chars).

    Pass rule (Phase B measured): mean word confidence >= 85 and
    >= 200 chars of recognized text.
    """
    lines = tsv_text.splitlines()
    if len(lines) < 2:
        return False, "", 0.0, 0
    header = lines[0].split("\t")
    try:
        conf_i = header.index("conf")
        text_i = header.index("text")
    except ValueError:
        return False, "", 0.0, 0
    words, confs = [], []
    for line in lines[1:]:
        parts = line.split("\t")
        if len(parts) <= max(conf_i, text_i):
            continue
        word = parts[text_i].strip()
        if not word:
            continue
        try:
            conf = float(parts[conf_i])
        except ValueError:
            continue
        if conf < 0:
            continue
        words.append(word)
        confs.append(conf)
    text = " ".join(words)
    mean_conf = sum(confs) / len(confs) if confs else 0.0
    passes = mean_conf >= TRIAGE_MIN_MEAN_CONF and len(text) >= TRIAGE_MIN_CHARS
    return passes, text, mean_conf, len(text)


class SuryaOcrEngine:
    """Surya (GPU) OCR over PDF/image bytes, optional Tesseract triage.

    fetch_bytes(source_uri) -> bytes is injected (S3 or local).
    ocr_doc(source_uri) -> {text, pages, engine,
    pages_tesseract, pages_surya} or raises OcrSkip for docs that
    cannot be OCRed (encrypted, unsupported type) — those stay
    queued and are counted, never silently dropped.

    surya_only=True (JISHAN standing decision, chunk/embed-first
    2026-12-03): every page goes through Surya; the Phase B
    Tesseract triage (measured as a cost lever, NOT adopted) is
    skipped entirely. surya_only=False restores triage.

    Page rendering is CPU-parallel (render_workers threads, each
    with its own PyMuPDF Document — fitz Documents are not
    thread-safe to share). prepare()/ocr_prepared() split fetch+
    render from GPU OCR so the runner can render the next doc
    while Surya works the current one.
    """

    def __init__(self, fetch_bytes, render_dpi=200, surya_only=True,
                 render_workers=4):
        self.fetch_bytes = fetch_bytes
        self.render_dpi = render_dpi
        self.surya_only = surya_only
        self.render_workers = max(1, int(render_workers))

    def _render_pages(self, source_uri, data, workdir):
        """Return list of PNG paths (one per page)."""
        lower = source_uri.lower()
        # Image sources: the Surya/PIL loader sniffs the real
        # format from content, so webp/bmp/tiff/gif bytes ride
        # the same path as png/jpeg (multi-frame formats read
        # as their first frame). Without this, those docs raise
        # OcrSkip and strand in the queue with zero chunks —
        # the same stranded class as .html docs, which the
        # parser's HtmlParser now handles before queueing.
        if lower.endswith((".png", ".jpg", ".jpeg", ".webp", ".bmp",
                           ".tif", ".tiff", ".gif")):
            p = os.path.join(workdir, "page-0000.png")
            with open(p, "wb") as f:
                f.write(data)
            return [p]
        if not lower.endswith(".pdf"):
            raise OcrSkip(f"unsupported OCR source type: {source_uri}")
        # Render in a subprocess: a fitz C-level segfault on a
        # malformed PDF kills the whole runner when rendering
        # in-process (Acts-00012/13 rc=-11 loop). Subprocess
        # isolation turns a crash into a per-doc OcrSkip with
        # evidence; the shard completes and the doc is listed
        # in ocr_skipped.json for a later renderer pass.
        src_path = os.path.join(workdir, "src.pdf")
        with open(src_path, "wb") as f:
            f.write(data)
        code = (
            "import fitz, sys, os\n"
            "from concurrent.futures import ThreadPoolExecutor\n"
            "src, workdir, dpi = sys.argv[1], sys.argv[2], float(sys.argv[3])\n"
            "doc = fitz.open(src)\n"
            "if doc.needs_pass:\n"
            "    print('ENCRYPTED'); sys.exit(3)\n"
            "n = doc.page_count; doc.close()\n"
            "zoom = dpi / 72.0\n"
            "def one(i):\n"
            "    d = fitz.open(src)\n"
            "    try:\n"
            "        d.load_page(i).get_pixmap(matrix=fitz.Matrix(zoom, zoom)).save(os.path.join(workdir, f'page-{i:04d}.png'))\n"
            "    finally:\n"
            "        d.close()\n"
            "with ThreadPoolExecutor(max_workers=4) as pool:\n"
            "    list(pool.map(one, range(n)))\n"
            "print(n)\n"
        )
        try:
            proc = subprocess.run(
                [sys.executable, "-c", code, src_path, workdir,
                 str(self.render_dpi)],
                capture_output=True, text=True, timeout=1800)
        except subprocess.TimeoutExpired:
            raise OcrSkip("render_timeout")
        if proc.returncode == 3:
            raise OcrSkip("encrypted_pdf_no_password")
        if proc.returncode != 0:
            raise OcrSkip(
                f"render_crash rc={proc.returncode}: "
                f"{proc.stderr.strip()[-160:]}")
        n_pages = int(proc.stdout.strip().splitlines()[-1])
        return [os.path.join(workdir, f"page-{i:04d}.png")
                for i in range(n_pages)]

    def _tesseract_page(self, png_path):
        proc = subprocess.run(
            ["tesseract", png_path, "stdout", "--psm", "6", "tsv"],
            capture_output=True, text=True, timeout=300)
        if proc.returncode != 0:
            return False, "", 0.0, 0
        return tesseract_triage(proc.stdout)

    def _surya_pages(self, png_paths, workdir):
        """Run surya_ocr over pages; {path: text}.

        Failure isolation: a failed call splits the batch in half
        and retries; a single page that still fails yields "" and
        is counted in self.surya_failed_pages (never fatal — one
        bad page must not kill a shard; 2026-12-03 Acts-00001).
        """
        out = {}
        for i in range(0, len(png_paths), SURYA_BATCH_PAGES):
            batch = png_paths[i:i + SURYA_BATCH_PAGES]
            out.update(self._surya_batch(batch, workdir, f"b{i}"))
        return out

    def _surya_batch(self, batch, workdir, tag):
        batch_dir = os.path.join(workdir, f"surya-{tag}")
        os.makedirs(batch_dir, exist_ok=True)
        names = {}
        for j, p in enumerate(batch):
            name = f"p{j:03d}.png"
            shutil.copyfile(p, os.path.join(batch_dir, name))
            names[name] = p
        outdir = os.path.join(batch_dir, "out")
        # The runner is launched via the venv python but PATH
        # may not include the venv bin (fleet user-data);
        # resolve surya_ocr next to the interpreter first.
        surya_bin = shutil.which("surya_ocr") or os.path.join(
            os.path.dirname(sys.executable), "surya_ocr")
        env = dict(os.environ)
        # Persistent vLLM server across calls (spawn cost paid once);
        # fixed port so later calls attach instead of re-spawning.
        env.setdefault("SURYA_INFERENCE_KEEP_ALIVE", "1")
        env.setdefault("SURYA_INFERENCE_PORT", "18000")
        env.setdefault("SURYA_INFERENCE_PARALLEL", "48")
        env.setdefault("DISABLE_TQDM", "1")
        try:
            proc = subprocess.run(
                [surya_bin, batch_dir, "--output_dir", outdir],
                capture_output=True, text=True, timeout=1800, env=env)
            ok = proc.returncode == 0
            err = proc.stderr[-500:] if not ok else ""
        except subprocess.TimeoutExpired:
            ok, err = False, "timeout"
        candidates = glob.glob(os.path.join(outdir, "**", "results.json"),
                               recursive=True) if ok else []
        if not candidates:
            if len(batch) == 1:
                self.surya_failed_pages = getattr(
                    self, "surya_failed_pages", 0) + 1
                print(f"[ocr] surya page failed ({err[:120]}); "
                      "counted, continuing", flush=True)
                return {batch[0]: ""}
            mid = len(batch) // 2
            out = {}
            out.update(self._surya_batch(batch[:mid], workdir, tag + "a"))
            out.update(self._surya_batch(batch[mid:], workdir, tag + "b"))
            return out
        data = json.loads(open(candidates[0]).read())
        by_stem = {}
        for key, value in data.items():
            stem = os.path.splitext(os.path.basename(key))[0]
            by_stem[stem] = surya_extract_text({key: value})
        return {orig: by_stem.get(os.path.splitext(name)[0], "")
                for name, orig in names.items()}

    pooled = True

    def _predictor(self):
        """Lazy in-process Surya predictor (full-page mode).

        Measured 2026-12-04: 1.05 pages/s in-process vs ~0.18
        pages/s through per-call CLI subprocesses (spawn +
        layout detection serialization). Full-page mode is
        also surya's more accurate path. Falls back to the
        CLI batch path on any API failure.
        """
        pred = getattr(self, "_surya_pred", None)
        if pred is not None:
            return pred
        import threading
        lock = getattr(self, "_pred_lock", None)
        if lock is None:
            lock = self._pred_lock = threading.Lock()
        with lock:
            if getattr(self, "_surya_pred", None) is None:
                os.environ.setdefault("SURYA_INFERENCE_KEEP_ALIVE", "1")
                os.environ.setdefault("SURYA_INFERENCE_PORT", "18000")
                from surya.inference import SuryaInferenceManager
                from surya.recognition import RecognitionPredictor
                self._surya_pred = RecognitionPredictor(
                    SuryaInferenceManager())
        return self._surya_pred

    def reset_predictor(self):
        """Drop the in-process predictor and its keep-alive
        inference server so the next pooled call respawns both.
        Used when a whole drain returns empty even after
        bisection (engine wedged, not a poison page)."""
        import threading
        lock = getattr(self, "_pred_lock", None)
        if lock is None:
            lock = self._pred_lock = threading.Lock()
        with lock:
            self._surya_pred = None
        port = os.environ.get("SURYA_INFERENCE_PORT", "18000")
        try:
            subprocess.run(
                ["bash", "-lc",
                 f"fuser -k {port}/tcp 2>/dev/null || "
                 f"pkill -f 'surya.*{port}' 2>/dev/null || true"],
                capture_output=True, text=True, timeout=15)
        except Exception as exc:
            print(f"[ocr] predictor reset: server kill failed "
                  f"({exc}); predictor dropped anyway", flush=True)

    def surya_pages_pooled(self, paths, workdir):
        """Surya over pages pooled across docs, in-process
        full-page mode; CLI batch fallback on API failure."""
        try:
            from PIL import Image
            pred = self._predictor()
            imgs = [Image.open(p).convert("RGB") for p in paths]
            results = pred(imgs, full_page=True)
            out = {}
            n_blocks = n_skipped = n_error = n_nohtml = 0
            for path, res in zip(paths, results):
                blocks = sorted(
                    res.blocks,
                    key=lambda b: (b.reading_order
                                   if b.reading_order is not None else 0))
                chunks = []
                for b in blocks:
                    n_blocks += 1
                    if b.skipped:
                        n_skipped += 1
                        continue
                    if b.error:
                        n_error += 1
                        continue
                    t = _surya_block_text({"html": b.html or ""})
                    if t:
                        chunks.append(t)
                    else:
                        n_nohtml += 1
                out[path] = "\n".join(chunks)
            if out and not any(t.strip() for t in out.values()):
                print(f"[ocr] surya pooled all-empty: pages="
                      f"{len(paths)} blocks={n_blocks} "
                      f"skipped={n_skipped} error={n_error} "
                      f"nohtml={n_nohtml}", flush=True)
            return out
        except Exception as exc:
            print(f"[ocr] in-process surya failed ({exc}); "
                  f"CLI fallback", flush=True)
            import threading
            lock = getattr(self, "_pool_lock", None)
            if lock is None:
                lock = self._pool_lock = threading.Lock()
            with lock:
                self._pool_seq = getattr(self, "_pool_seq", 0) + 1
                seq = self._pool_seq
            return self._surya_batch(paths, workdir, f"pool{seq}")

    def prepare(self, source_uri):
        """Fetch + render one doc. Returns a handle for ocr_prepared.

        CPU/network work only — safe to run on a prefetch thread
        while the GPU OCRs the previous doc. The handle owns its
        temp dir; call release() when done.
        """
        data = self.fetch_bytes(source_uri)
        td = tempfile.TemporaryDirectory(prefix="phasec-ocr-")
        try:
            pages = self._render_pages(source_uri, data, td.name)
        except Exception:
            td.cleanup()
            raise
        return {"source_uri": source_uri, "pages": pages, "td": td}

    def ocr_prepared(self, prep):
        pages = prep["pages"]
        td = prep["td"].name
        texts = {}
        need_surya = []
        n_tess = 0
        if self.surya_only:
            # JISHAN standing decision: Surya-only. No Tesseract
            # triage — every page gets Surya GPU time.
            need_surya = list(pages)
        else:
            for p in pages:
                passes, text, _conf, _chars = self._tesseract_page(p)
                if passes:
                    texts[p] = text
                    n_tess += 1
                else:
                    need_surya.append(p)
        if need_surya:
            texts.update(self._surya_pages(need_surya, td))
        ordered = [texts.get(p, "") for p in pages]
        n_surya = len(need_surya)
        engine = ("tesseract" if n_surya == 0
                  else "surya" if n_tess == 0 else "mixed")
        return {
            "text": "\n\n".join(t for t in ordered if t.strip()),
            "pages": len(pages),
            "engine": engine,
            "pages_tesseract": n_tess,
            "pages_surya": n_surya,
        }

    @staticmethod
    def release(prep):
        if prep and prep.get("td") is not None:
            prep["td"].cleanup()
            prep["td"] = None

    def ocr_doc(self, source_uri):
        prep = self.prepare(source_uri)
        try:
            return self.ocr_prepared(prep)
        finally:
            self.release(prep)


class OcrSkip(Exception):
    """Doc cannot be OCRed (encrypted/unsupported); stays queued."""


class StubOcrEngine:
    """Deterministic fake OCR for dry-runs/tests."""

    def __init__(self, skip_doc_ids=(), surya_only=True):
        self.skip_doc_ids = set(skip_doc_ids)
        self.surya_only = surya_only

    def prepare(self, source_uri):
        return {"source_uri": source_uri}

    def ocr_prepared(self, prep):
        return self.ocr_doc(prep["source_uri"])

    @staticmethod
    def release(prep):
        pass

    def ocr_doc(self, source_uri):
        doc_id = source_uri.rsplit("/", 1)[-1].rsplit(".", 1)[0]
        if doc_id in self.skip_doc_ids:
            raise OcrSkip("stub skip")
        if self.surya_only:
            return {
                "text": (f"Stub OCR text for {doc_id}. The appeal is "
                         f"allowed. Section 34 of the Act applies to "
                         f"this matter."),
                "pages": 2,
                "engine": "stub",
                "pages_tesseract": 0,
                "pages_surya": 2,
            }
        return {
            "text": (f"Stub OCR text for {doc_id}. The appeal is allowed. "
                     f"Section 34 of the Act applies to this matter."),
            "pages": 2,
            "engine": "stub",
            "pages_tesseract": 1,
            "pages_surya": 1,
        }


class StubEncoder:
    """Deterministic 1024-dim fake embeddings (hash-seeded, normalized)."""

    dim = EMBED_DIM

    def __init__(self, batch_size=256):
        self.batch_size = batch_size

    def encode(self, texts):
        out = []
        for t in texts:
            seed = int.from_bytes(
                hashlib.sha256(t.encode("utf-8")).digest()[:8], "big")
            rng = random.Random(seed)
            vec = [rng.gauss(0.0, 1.0) for _ in range(EMBED_DIM)]
            norm = math.sqrt(sum(x * x for x in vec)) or 1.0
            out.append([x / norm for x in vec])
        return out


# ---------------------------------------------------------------------------
# Runner core
# ---------------------------------------------------------------------------

def _now_iso():
    return datetime.now(timezone.utc).isoformat()


class ShardRunner:
    def __init__(self, store, mode, generator=None, encoder=None,
                 ocr_engine=None,
                 batch_records=1000, group=5, watcher=None,
                 stub_interrupt_after_batches=None,
                 stub_hang_after_batches=None, stub_batch_delay_s=0.0):
        self.store = store
        self.mode = mode
        self.generator = generator
        self.encoder = encoder
        self.ocr_engine = ocr_engine
        self.batch_records = batch_records
        self.group = group
        self.watcher = watcher or SpotWatcher()
        self.stub_interrupt_after_batches = stub_interrupt_after_batches
        self.stub_hang_after_batches = stub_hang_after_batches
        self.stub_batch_delay_s = stub_batch_delay_s
        self.started = time.time()
        self.stats = {
            "records_done": 0, "records_total": 0, "input_tokens": 0,
            "output_tokens": 0, "truncated": 0, "errors": 0,
            "batches_done": 0, "batches_total": 0,
        }

    # -- markers -----------------------------------------------------------

    def write_heartbeat(self, batch_idx):
        write_json(self.store, "heartbeat.json", {
            "ts": time.time(), "ts_iso": _now_iso(), "mode": self.mode,
            "records_done": self.stats["records_done"],
            "batch_idx": batch_idx,
        })

    def write_progress(self):
        wall = max(time.time() - self.started, 1e-9)
        tok_s = (self.stats["input_tokens"] + self.stats["output_tokens"]) / wall
        payload = dict(self.stats)
        payload.update({"mode": self.mode, "tok_s": round(tok_s, 1),
                        "wall_s": round(wall, 1), "updated_at": _now_iso()})
        if self.mode == "embed":
            payload["texts_per_s"] = round(self.stats["records_done"] / wall, 2)
        write_json(self.store, "progress.json", payload)

    def write_done(self):
        wall = max(time.time() - self.started, 1e-9)
        tok_s = (self.stats["input_tokens"] + self.stats["output_tokens"]) / wall
        payload = {
            "mode": self.mode,
            "records_done": self.stats["records_done"],
            "records_total": self.stats["records_total"],
            "input_tokens": self.stats["input_tokens"],
            "output_tokens": self.stats["output_tokens"],
            "truncated": self.stats["truncated"],
            "errors": self.stats["errors"],
            "wall_s": round(wall, 1),
            "tok_s": round(tok_s, 1),
            "finished_at": _now_iso(),
        }
        if self.mode == "embed":
            payload["texts_per_s"] = round(self.stats["records_done"] / wall, 2)
            payload["dim"] = EMBED_DIM
            # Embed wiring audit: the exact pins these vectors were
            # computed under (must equal contracts::EMBED_*).
            payload["embed_model"] = EMBED_MODEL
            payload["embed_revision"] = EMBED_REVISION
            payload["embed_max_length"] = EMBED_MAX_LENGTH
            payload["pack_max_texts"] = PACK_MAX_TEXTS
            payload["pack_max_chars"] = PACK_MAX_CHARS
        if self.mode == "ocr":
            payload["pages_total"] = self.stats.get("pages_total", 0)
            payload["pages_tesseract"] = self.stats.get("pages_tesseract", 0)
            payload["pages_surya"] = self.stats.get("pages_surya", 0)
            payload["docs_skipped"] = self.stats.get("docs_skipped", 0)
            payload["pages_per_s"] = round(
                self.stats.get("pages_total", 0) / wall, 3)
            payload["surya_only"] = bool(
                getattr(self.ocr_engine, "surya_only", False))
        write_json(self.store, "DONE.json", payload)
        return payload

    def write_interrupted(self):
        payload = {
            "mode": self.mode,
            "records_done": self.stats["records_done"],
            "records_total": self.stats["records_total"],
            "action": self.watcher.action,
            "interrupted_at": _now_iso(),
        }
        write_json(self.store, "INTERRUPTED.json", payload)
        return payload

    def write_failed(self, reason):
        payload = {
            "mode": self.mode, "reason": str(reason),
            "records_done": self.stats["records_done"],
            "records_total": self.stats["records_total"],
            "failed_at": _now_iso(),
        }
        write_json(self.store, "FAILED.json", payload)
        return payload

    # -- batch loop plumbing -------------------------------------------------

    def _after_batch(self, batch_idx):
        """Post-upload bookkeeping; returns an exit code or None to continue."""
        self.stats["batches_done"] += 1
        self.write_progress()
        self.write_heartbeat(batch_idx)
        if self.stub_batch_delay_s:
            time.sleep(self.stub_batch_delay_s)
        if (self.stub_hang_after_batches is not None
                and self.stats["batches_done"] >= self.stub_hang_after_batches):
            print("[stub] hanging (simulating a stuck runner)", flush=True)
            while True:  # orchestrator stuck-detection must kill us
                time.sleep(3600)
        if (self.stub_interrupt_after_batches is not None
                and self.stats["batches_done"] >= self.stub_interrupt_after_batches):
            self.watcher.trigger({"action": "terminate", "simulated": True,
                                  "time": _now_iso()})
        if self.watcher.event.is_set():
            self.write_interrupted()
            print(f"interrupted after batch {batch_idx}: "
                  f"{self.stats['records_done']} done", flush=True)
            return EXIT_INTERRUPTED
        return None

    def _batches(self, pending):
        for i in range(0, len(pending), self.batch_records):
            yield pending[i:i + self.batch_records]

    # -- extract -------------------------------------------------------------

    def run_extract(self):
        records = read_jsonl_stream(self.store, "records.jsonl")
        if records is None:
            raise FatalEngineError("records.jsonl not found in shard prefix")
        done = load_done_ids(self.store, "outputs", "record_id")
        pending = [r for r in records if record_id_of(r) not in done]
        self.stats["records_total"] = len(records)
        self.stats["records_done"] = len(records) - len(pending)
        batches = list(self._batches(pending))
        self.stats["batches_total"] = len(batches)
        print(f"extract: {len(records)} records, {len(done)} already done, "
              f"{len(pending)} pending in {len(batches)} batches", flush=True)
        self.write_heartbeat(-1)
        self.write_progress()
        part_idx = next_part_index(self.store, "outputs")
        for batch_idx, batch in enumerate(batches):
            rows = self._generate_batch_rows(batch, batch_idx)
            write_jsonl(self.store, part_name("outputs", part_idx), rows)
            part_idx += 1
            for row in rows:
                self.stats["input_tokens"] += row["input_tokens"]
                self.stats["output_tokens"] += row["output_tokens"]
                if row["finish_reason"] == "length":
                    self.stats["truncated"] += 1
                if row["error"]:
                    self.stats["errors"] += 1
            self.stats["records_done"] += len(rows)
            rc = self._after_batch(batch_idx)
            if rc is not None:
                return rc
        self.write_done()
        print(f"extract DONE: {self.stats}", flush=True)
        return EXIT_DONE

    def _generate_batch_rows(self, batch, batch_idx):
        """Generate one batch; batch failure falls back to per-record.

        Error rows are written for records that fail individually (they
        count as done for resume — a poison record must not loop forever;
        the apply driver can requeue error rows). If EVERY record in the
        batch fails, the engine is presumed dead: raise FatalEngineError
        and write nothing, leaving the batch pending for a fresh instance.
        """
        try:
            results = self.generator.generate_records(batch, batch_idx)
            return [self._output_row(rec, res, None)
                    for rec, res in zip(batch, results)]
        except FatalEngineError:
            raise
        except Exception as batch_exc:
            print(f"[batch {batch_idx}] generate failed ({batch_exc}); "
                  f"falling back to per-record", flush=True)
        rows = []
        failures = 0
        for rec in batch:
            try:
                res = self.generator.generate_records([rec], batch_idx)[0]
                rows.append(self._output_row(rec, res, None))
            except FatalEngineError:
                raise
            except Exception as exc:
                failures += 1
                rows.append(self._output_row(rec, None, str(exc)))
        if failures == len(batch):
            raise FatalEngineError(
                f"all {len(batch)} records in batch {batch_idx} failed; "
                f"engine presumed dead, batch left pending")
        return rows

    @staticmethod
    def _output_row(record, result, error):
        if result is None:
            return {"record_id": record_id_of(record), "text": "",
                    "error": error, "input_tokens": 0, "output_tokens": 0,
                    "finish_reason": "error"}
        return {"record_id": record_id_of(record), "text": result["text"],
                "error": None,
                "input_tokens": int(result["input_tokens"]),
                "output_tokens": int(result["output_tokens"]),
                "finish_reason": result["finish_reason"]}

    # -- embed ---------------------------------------------------------------

    def _download_jsonl_file(self, name):
        """Parallel-download one shard jsonl to a temp file that
        outlives this call (streaming parse reads it after).
        Returns the path, or None when the object is absent."""
        import tempfile as _tf
        td = _tf.mkdtemp(prefix="phasec-embed-read-")
        path = Path(td) / "obj.jsonl"
        size = self.store.download_to_file(name, path)
        if size is None:
            return None
        print(f"[jsonl] {name}: {size / 1e6:.0f}MB downloaded "
              f"(streaming parse)", flush=True)
        return path

    def run_embed(self):
        # Streaming producer/consumer: downloads (texts + aux +
        # done-ids) run in parallel, then a producer thread parses
        # texts line-by-line and emits batches while the main
        # thread encodes. The old serial read-then-encode left the
        # GPU at 0% for the whole download+parse of every shard
        # (measured 2026-12-09: 55s+ idle tail per shard boundary
        # on the backend T4). Semantics preserved: aux wins on id
        # clash, done-ids skipped, empty texts fails the stage,
        # end-of-run coverage + fresh-texts checks unchanged.
        import queue as _queue
        from concurrent.futures import ThreadPoolExecutor

        with ThreadPoolExecutor(max_workers=3,
                                thread_name_prefix="embed-read") as rd:
            f_texts = rd.submit(self._download_jsonl_file, "texts.jsonl")
            f_aux = rd.submit(self._download_jsonl_file, "aux_texts.jsonl")
            f_done = rd.submit(load_done_ids, self.store, "embeddings", "id")
            texts_path = f_texts.result()
            aux_path = f_aux.result()
            done = f_done.result()
        if texts_path is None:
            raise FatalEngineError("texts.jsonl not found in shard prefix")

        aux_by_id = {}
        if aux_path is not None:
            with open(aux_path, encoding="utf-8") as f:
                for row in _parse_jsonl_lines(f, "aux_texts.jsonl"):
                    aux_by_id[row["id"]] = row

        batch_q: _queue.Queue = _queue.Queue(maxsize=2)
        prod_state = {"ids": set(), "n_texts": 0, "error": None}

        def produce():
            try:
                batch = []
                seen = set()
                with open(texts_path, encoding="utf-8") as f:
                    for row in _parse_jsonl_lines(f, "texts.jsonl"):
                        prod_state["n_texts"] += 1
                        rid = row["id"]
                        if rid in seen:
                            continue
                        seen.add(rid)
                        prod_state["ids"].add(rid)
                        row = aux_by_id.pop(rid, row)
                        if rid in done:
                            continue
                        batch.append(row)
                        if len(batch) >= self.batch_records:
                            batch_q.put(batch)
                            batch = []
                for rid, row in aux_by_id.items():
                    prod_state["ids"].add(rid)
                    if rid in done:
                        continue
                    batch.append(row)
                    if len(batch) >= self.batch_records:
                        batch_q.put(batch)
                        batch = []
                if batch:
                    batch_q.put(batch)
            except Exception as exc:  # surfaced in main thread
                prod_state["error"] = exc
            finally:
                batch_q.put(None)

        import threading
        producer = threading.Thread(target=produce, daemon=True,
                                    name="embed-producer")
        producer.start()
        # First batch (or producer completion) decides the
        # empty-texts gate before any encode work is reported.
        first = batch_q.get()
        producer.join(timeout=0)
        if first is None and prod_state["error"] is None \
                and not prod_state["ids"]:
            # texts.jsonl present but empty: the shard's texts have
            # not landed yet (embed claimed ahead of chunk/OCR
            # output). Fail the stage so it retries later instead
            # of flipping embed to done with zero parts — 7 shards
            # carried that false-done into apply (2026-12-05 audit:
            # SC-00008 + 3 Acts + 3 Trib, all missing_embedding).
            raise FatalEngineError(
                "texts.jsonl has no rows; embed cannot complete")
        if prod_state["error"] is not None and first is None:
            raise FatalEngineError(
                f"texts parse failed: {prod_state['error']}")
        self.stats["records_done"] = 0
        self.write_heartbeat(-1)
        self.write_progress()

        def batch_stream():
            if first is None:
                return  # sentinel already consumed: zero batches
            yield first
            while True:
                b = batch_q.get()
                if b is None:
                    return
                yield b

        batches = batch_stream()
        part_idx = next_part_index(self.store, "embeddings")
        # Async part writer: JSON serialization + S3 PUT of a
        # 1000-text part (~16 MB of float JSON) took as long as
        # the GPU forward, halving duty cycle (fleet median 21%
        # GPU, 2026-12-05 measure). Serialize+upload on writer
        # threads while the GPU encodes the next batch; bounded
        # in-flight parts bound memory. Coverage verification
        # below runs only after every write has landed.
        from concurrent.futures import ThreadPoolExecutor
        writer = ThreadPoolExecutor(max_workers=2,
                                    thread_name_prefix="embed-writer")
        inflight = []
        write_errors = []
        max_inflight = 4
        # Done-ids index upkeep: each landed part extends the
        # cumulative id set and rewrites the index (stamp =
        # parts on the store after this write). Serialized under
        # a lock; a crash between part PUT and index PUT breaks
        # the stamp and the next load rescans — safe direction.
        import threading as _th
        index_lock = _th.Lock()
        index_state = {"ids": set(done), "parts": part_idx}

        def write_part_and_index(name, rows):
            write_jsonl(self.store, name, rows)
            with index_lock:
                index_state["ids"].update(r["id"] for r in rows)
                index_state["parts"] += 1
                _write_done_index(self.store, "embeddings",
                                  index_state["ids"],
                                  index_state["parts"])

        def reap(block):
            while inflight and (block or len(inflight) >= max_inflight):
                fut = inflight.pop(0)
                try:
                    fut.result()
                except Exception as exc:  # surfaced after drain
                    write_errors.append(exc)

        rc = None
        try:
            for batch_idx, batch in enumerate(batches):
                _bt0 = time.time()
                rows = self._encode_batch_rows(batch, batch_idx)
                print(f"[embed] batch {batch_idx + 1} "
                      f"rows={len(rows)} encode="
                      f"{time.time() - _bt0:.1f}s done="
                      f"{self.stats['records_done'] + len(rows)}", flush=True)
                inflight.append(writer.submit(
                    write_part_and_index,
                    part_name("embeddings", part_idx), rows))
                part_idx += 1
                self.stats["records_done"] += len(rows)
                reap(block=False)
                if write_errors:
                    raise FatalEngineError(
                        f"embedding part write failed: {write_errors[0]}")
                rc = self._after_batch(batch_idx)
                if rc is not None:
                    break
        finally:
            reap(block=True)
            writer.shutdown(wait=True)
        if write_errors:
            raise FatalEngineError(
                f"embedding part write failed: {write_errors[0]}")
        if rc is not None:
            return rc
        producer.join()
        import shutil as _sh
        for _p in (texts_path, aux_path):
            if _p is not None:
                _sh.rmtree(Path(_p).parent, ignore_errors=True)
        if prod_state["error"] is not None:
            raise FatalEngineError(
                f"texts parse failed: {prod_state['error']}")
        all_ids = prod_state["ids"]
        self.stats["records_total"] = len(all_ids)
        self.stats["records_done"] = len(all_ids & done) \
            + self.stats["records_done"]
        print(f"embed: {prod_state['n_texts']} texts streamed, "
              f"{len(all_ids)} unique ids, {len(done)} already done",
              flush=True)
        covered = load_done_ids(self.store, "embeddings", "id")
        missing = [i for i in all_ids if i not in covered]
        if missing:
            raise FatalEngineError(
                f"embed incomplete: {len(missing)} of {len(all_ids)} "
                f"texts have no embedding part")
        # Texts can be rewritten under a running embed (OCR second
        # pass re-derives texts.jsonl and resets the stage; a
        # worker that downloaded the pre-pass snapshot computes
        # pending=0 against old done-ids and would mark done with
        # the new chunks unembedded — SC-00007, 2026-12-06: 216
        # docs missing_embedding, zero new parts). Re-read texts
        # fresh and require coverage of the CURRENT id set.
        fresh = read_jsonl_stream(self.store, "texts.jsonl") or []
        fresh_ids = {r["id"] for r in fresh}
        uncovered = fresh_ids - covered
        if uncovered:
            raise FatalEngineError(
                f"texts.jsonl changed during embed: {len(uncovered)} "
                f"of {len(fresh_ids)} current texts have no "
                f"embedding part; stage retries on fresh texts")
        self.write_done()
        print(f"embed DONE: {self.stats} "
              f"(apply driver merges embeddings/part-*.jsonl)", flush=True)
        return EXIT_DONE

    def _encode_batch_rows(self, batch, batch_idx):
        try:
            vecs = self.encoder.encode([r["text"] for r in batch])
            return self._embedding_rows(batch, vecs)
        except FatalEngineError:
            raise
        except Exception as batch_exc:
            print(f"[batch {batch_idx}] encode failed ({batch_exc}); "
                  f"falling back to per-text", flush=True)
        rows = []
        failures = 0
        for rec in batch:
            try:
                vec = self.encoder.encode([rec["text"]])[0]
                rows.append({"id": rec["id"], "embedding": vec})
            except FatalEngineError:
                raise
            except Exception:
                failures += 1  # no error-row shape for embeddings: skip+count
        if failures == len(batch):
            raise FatalEngineError(
                f"all {len(batch)} texts in batch {batch_idx} failed to "
                f"encode; batch left pending")
        if failures:
            self.stats["errors"] += failures
            print(f"[batch {batch_idx}] {failures} texts failed to encode; "
                  f"they stay pending for the next run", flush=True)
        return rows

    def _embedding_rows(self, batch, vecs):
        rows = []
        for rec, vec in zip(batch, vecs):
            if len(vec) != EMBED_DIM:
                raise FatalEngineError(
                    f"embedding for {rec['id']} has dim {len(vec)} "
                    f"!= {EMBED_DIM}")
            rows.append({"id": rec["id"],
                         "embedding": [float(x) for x in vec]})
        return rows

    # -- ocr -----------------------------------------------------------------

    def _ocr_batch_perdoc(self, engine, batch):
        from concurrent.futures import ThreadPoolExecutor

        rows = []
        failures = 0
        prefetch = ThreadPoolExecutor(max_workers=4)
        try:
            futs = [prefetch.submit(engine.prepare, rec["source_uri"])
                    for rec in batch]
            for rec, fut in zip(batch, futs):
                prep = None
                try:
                    prep = fut.result()
                    res = engine.ocr_prepared(prep)
                except OcrSkip as exc:
                    self.stats["docs_skipped"] += 1
                    self._ocr_skipped.append(
                        {"doc_id": rec["doc_id"],
                         "source_uri": rec["source_uri"],
                         "reason": str(exc)})
                    print(f"[ocr] skip {rec['doc_id']}: {exc}",
                          flush=True)
                    continue
                except FatalEngineError:
                    raise
                except Exception as exc:
                    failures += 1
                    print(f"[ocr] doc {rec['doc_id']} failed: {exc}; "
                          f"stays pending", flush=True)
                    continue
                finally:
                    if prep is not None:
                        engine.release(prep)
                if res["pages"] and not (res["text"] or "").strip():
                    # Same guard as the pooled path: an all-empty
                    # OCR result is a failure, never a done row
                    # (SC-00007 mass-empty window, 2026-12-05).
                    failures += 1
                    print(f"[ocr] doc {rec['doc_id']} produced no "
                          f"text from {res['pages']} pages; "
                          f"stays pending", flush=True)
                    continue
                rows.append({
                    "doc_id": rec["doc_id"],
                    "text": res["text"],
                    "pages": res["pages"],
                    "engine": res["engine"],
                })
                self.stats["pages_total"] += res["pages"]
                self.stats["pages_tesseract"] += res.get(
                    "pages_tesseract", 0)
                self.stats["pages_surya"] += res.get("pages_surya", 0)
        finally:
            prefetch.shutdown(wait=False, cancel_futures=True)
        return rows, failures

    def _ocr_batch_pooled(self, engine, batch):
        """Cross-doc page pool: every Surya call carries up to
        POOL_PAGES pages from many docs, so small docs cannot
        starve the GPU between calls (2026-12-03 saturation fix).
        Doc rows emit as each doc's pages complete."""
        from concurrent.futures import ThreadPoolExecutor

        POOL_PAGES = 384
        DRAIN_AT = 128
        rows = []
        failures = 0
        prefetch = ThreadPoolExecutor(max_workers=8)
        scratch = tempfile.TemporaryDirectory(prefix="phasec-pool-")
        docs = {}
        pool = []

        def emit(di):
            st = docs.pop(di)
            prep = st["prep"]
            ordered = [st["texts"].get(p, "") for p in prep["pages"]]
            text = "\n\n".join(t for t in ordered if t.strip())
            if prep["pages"] and not text.strip():
                # Every page came back empty. A genuinely blank
                # scan is possible, but a wedged inference server
                # produces exactly this shape at batch scale
                # (SC-00007: 216 docs emitted empty, 2026-12-05).
                # Never record it as a successful OCR: the doc
                # stays pending and the attempt cap surfaces it
                # as a residual with evidence if it persists.
                nonlocal failures
                failures += 1
                print(f"[ocr] doc {st['rec']['doc_id']} produced no "
                      f"text from {len(prep['pages'])} pages; "
                      f"stays pending", flush=True)
                engine.release(prep)
                return
            rows.append({
                "doc_id": st["rec"]["doc_id"],
                "text": text,
                "pages": len(prep["pages"]),
                "engine": "surya" if prep["pages"] else "tesseract",
            })
            self.stats["pages_total"] += len(prep["pages"])
            self.stats["pages_surya"] += len(prep["pages"])
            engine.release(prep)

        def drain(final=False):
            # In-process full-page Surya: one pooled call per
            # drain; the inference manager batches internally.
            reset_done = False

            def surya_take(take, depth=0):
                paths = [p for _, p in take]
                texts = engine.surya_pages_pooled(paths, scratch.name)
                if len(paths) < 32 or any(
                        (texts.get(p) or "").strip() for p in paths):
                    return texts
                # Whole pooled call empty at batch scale. Two
                # different workers wedged identically on
                # SC-00007's first drain (2026-12-05) while the
                # PDFs render non-blank with embedded text —
                # content-triggered, so bisect to isolate the
                # poison subset instead of failing the stage.
                if depth == 0:
                    print(f"[ocr] pooled call empty for all "
                          f"{len(paths)} pages; bisecting to "
                          f"isolate", flush=True)
                mid = len(take) // 2
                merged = {}
                merged.update(surya_take(take[:mid], depth + 1))
                merged.update(surya_take(take[mid:], depth + 1))
                return merged

            while pool and (len(pool) >= DRAIN_AT or final):
                take = pool[:POOL_PAGES]
                del pool[:POOL_PAGES]
                paths = [p for _, p in take]
                texts = surya_take(take)
                if len(paths) >= 32 and not any(
                        (texts.get(p) or "").strip() for p in paths):
                    # Bisection bottomed out all-empty: the
                    # engine itself is wedged, not one poison
                    # page. Reset the predictor once and retry
                    # the drain before declaring it fatal.
                    if not reset_done and hasattr(
                            engine, "reset_predictor"):
                        reset_done = True
                        print("[ocr] bisection still all-empty; "
                              "resetting surya predictor and "
                              "retrying drain", flush=True)
                        engine.reset_predictor()
                        texts = surya_take(take)
                    if not any((texts.get(p) or "").strip()
                               for p in paths):
                        raise FatalEngineError(
                            f"surya returned empty text for all "
                            f"{len(paths)} pooled pages after "
                            f"bisection"
                            f"{' and predictor reset' if reset_done else ''}; "
                            f"engine presumed wedged, batch left "
                            f"pending")
                for di, p in take:
                    docs[di]["texts"][p] = texts.get(p, "")
                    docs[di]["remaining"] -= 1
                    if docs[di]["remaining"] == 0:
                        emit(di)

        try:
            # Consume renders as they complete, not in submission
            # order: one huge PDF rendering for minutes must not
            # head-of-line-block the pool while the GPU idles
            # (2026-12-03 saturation audit).
            from concurrent.futures import as_completed

            fut_map = {prefetch.submit(engine.prepare,
                                        rec["source_uri"]): (di, rec)
                       for di, rec in enumerate(batch)}
            for fut in as_completed(fut_map):
                di, rec = fut_map[fut]
                try:
                    prep = fut.result()
                except OcrSkip as exc:
                    self.stats["docs_skipped"] += 1
                    self._ocr_skipped.append(
                        {"doc_id": rec["doc_id"],
                         "source_uri": rec["source_uri"],
                         "reason": str(exc)})
                    print(f"[ocr] skip {rec['doc_id']}: {exc}",
                          flush=True)
                    continue
                except FatalEngineError:
                    raise
                except Exception as exc:
                    failures += 1
                    print(f"[ocr] doc {rec['doc_id']} failed: {exc}; "
                          f"stays pending", flush=True)
                    continue
                docs[di] = {"rec": rec, "prep": prep, "texts": {},
                            "remaining": len(prep["pages"])}
                if not prep["pages"]:
                    emit(di)
                    continue
                pool.extend((di, p) for p in prep["pages"])
                drain()
            drain(final=True)
        finally:
            prefetch.shutdown(wait=False, cancel_futures=True)
            scratch.cleanup()
        return rows, failures

    def run_ocr(self):
        queue = read_jsonl(self.store, "ocr_queue.jsonl")
        if queue is None:
            raise FatalEngineError("ocr_queue.jsonl not found in shard prefix")
        done = load_done_ids(
            self.store, "ocr_texts", "doc_id",
            row_ok=lambda r: bool((r.get("text") or "").strip()))
        pending = [r for r in queue if r["doc_id"] not in done]
        self.stats["records_total"] = len(queue)
        self.stats["records_done"] = len(queue) - len(pending)
        self.stats["pages_total"] = 0
        self.stats["pages_tesseract"] = 0
        self.stats["pages_surya"] = 0
        self.stats["docs_skipped"] = 0
        batches = list(self._batches(pending))
        self.stats["batches_total"] = len(batches)
        print(f"ocr: {len(queue)} queued docs, {len(done)} already done, "
              f"{len(pending)} pending in {len(batches)} batches", flush=True)
        self.write_heartbeat(-1)
        self._ocr_skipped = []
        self.write_progress()
        part_idx = next_part_index(self.store, "ocr_texts")
        for batch_idx, batch in enumerate(batches):
            engine = self.ocr_engine
            if getattr(engine, "pooled", False) and engine.surya_only:
                rows, failures = self._ocr_batch_pooled(engine, batch)
            else:
                rows, failures = self._ocr_batch_perdoc(engine, batch)
            if failures == len(batch) and not rows:
                raise FatalEngineError(
                    f"all {len(batch)} OCR docs in batch {batch_idx} "
                    f"failed; engine presumed dead, batch left pending")
            if failures:
                self.stats["errors"] += failures
            if rows:
                write_jsonl(self.store, part_name("ocr_texts", part_idx), rows)
                part_idx += 1
            self.stats["records_done"] += len(rows)
            rc = self._after_batch(batch_idx)
            if rc is not None:
                return rc
        # Merged file for `phasec build-records --ocr-texts`
        # (dedupe by doc_id; parts should not overlap). A
        # non-empty row always wins over an empty one for the
        # same doc: parts written before the empty-row fix can
        # hold empty rows a later resume superseded.
        by_doc = {}
        for name in part_names(self.store, "ocr_texts"):
            for row in read_jsonl(self.store, name) or []:
                prev = by_doc.get(row["doc_id"])
                if prev is not None and (prev.get("text") or "").strip() \
                        and not (row.get("text") or "").strip():
                    continue
                by_doc[row["doc_id"]] = row
        write_jsonl(self.store, "ocr_texts.jsonl",
                    [by_doc[k] for k in sorted(by_doc)])
        if self._ocr_skipped:
            write_json(self.store, "ocr_skipped.json", self._ocr_skipped)
        self.write_done()
        print(f"ocr DONE: {self.stats}", flush=True)
        return EXIT_DONE

    # -- entry ---------------------------------------------------------------

    def run(self):
        if self.mode == "extract":
            return self.run_extract()
        if self.mode == "embed":
            return self.run_embed()
        if self.mode == "ocr":
            return self.run_ocr()
        raise FatalEngineError(f"unknown mode {self.mode!r}")


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def parse_s3_prefix(prefix, bucket):
    """Accept 's3://bucket/key', 'key', or 'bucket/key' shard prefixes."""
    if prefix.startswith("s3://"):
        rest = prefix[len("s3://"):]
        b, _, key = rest.partition("/")
        return b, key
    return bucket, prefix


def build_store(args):
    if args.local:
        return LocalStore(args.local)
    if not args.shard_prefix:
        raise SystemExit("--shard-prefix is required unless --local is given")
    import boto3  # lazy

    bucket, key = parse_s3_prefix(args.shard_prefix, args.bucket)
    s3 = boto3.client("s3", region_name=args.region)
    return S3Store(s3, bucket, key)


def infer_family(args, store):
    """Best-effort family from the shard path (for the medium-effort guard)."""
    text = args.local or args.shard_prefix or ""
    for fam in ("SC", "Acts", "Trib", "HC"):
        if f"/{fam}/" in text or text.endswith(f"/{fam}"):
            return fam
    return None


def main(argv=None):
    ap = argparse.ArgumentParser(description="Phase C shard runner")
    ap.add_argument("--shard-prefix", default=None,
                    help="S3 prefix (key or s3://bucket/key) of the shard")
    ap.add_argument("--local", default=None,
                    help="local shard directory (filesystem mode)")
    ap.add_argument("--bucket", default=BUCKET)
    ap.add_argument("--region", default="ap-south-1")
    ap.add_argument("--mode", required=True, choices=["extract", "embed", "ocr"])
    ap.add_argument("--doc-root", default=None,
                    help="ocr local mode: directory holding source docs "
                         "(source_uri key -> path under this root)")
    ap.add_argument("--surya-only", action=argparse.BooleanOptionalAction,
                    default=True,
                    help="ocr: every page through Surya, no Tesseract "
                         "triage (JISHAN standing decision; default ON; "
                         "SURYA_ONLY=0 in env also disables)")
    ap.add_argument("--render-workers", type=int, default=4,
                    help="ocr: CPU threads rendering PDF pages ahead "
                         "of the GPU")
    ap.add_argument("--model-dir", default=DEFAULT_MODEL_DIR)
    ap.add_argument("--tp", type=int, default=4)
    ap.add_argument("--max-tokens", type=int, default=4096)
    ap.add_argument("--batch-records", type=int, default=1000)
    ap.add_argument("--group", type=int, default=5,
                    help="chunks per record (re-gate arms: 5/3/2)")
    ap.add_argument("--trimmed", action="store_true",
                    help="append token-budget rules (re-gate arm 2)")
    ap.add_argument("--reasoning-effort", default="low",
                    choices=["low", "medium"],
                    help="medium is for SC shards only (orchestrator enforces)")
    ap.add_argument("--embed-model", default=EMBED_MODEL)
    ap.add_argument("--embed-batch", type=int, default=256)
    ap.add_argument("--poll-s", type=float, default=5.0,
                    help="IMDS spot-action poll interval")
    ap.add_argument("--stub", action="store_true",
                    help="deterministic fake generator/encoder (dry-run)")
    ap.add_argument("--stub-fail-batches", default="",
                    help="stub: comma batch indexes whose batch generate fails")
    ap.add_argument("--stub-fail-records", default="",
                    help="stub: comma record ids that always fail")
    ap.add_argument("--stub-fail-all", action="store_true",
                    help="stub: every generate fails (fatal path)")
    ap.add_argument("--stub-interrupt-after-batches", type=int, default=None,
                    help="stub: simulate Spot notice after N batches")
    ap.add_argument("--stub-hang-after-batches", type=int, default=None,
                    help="stub: hang after N batches (stuck-detection test)")
    ap.add_argument("--stub-batch-delay-s", type=float, default=0.0)
    args = ap.parse_args(argv)

    if args.batch_records < 1:
        print("--batch-records must be >= 1", file=sys.stderr)
        return EXIT_USAGE
    if args.mode == "ocr" and args.batch_records == 1000:
        # OCR docs average ~17 pages; checkpoint every 20 docs.
        args.batch_records = 20
    if args.mode == "embed" and args.batch_records == 1000:
        # Embed checkpoint: one part file per 8192 texts (~64s of
        # GPU work at the 128 texts/s budget rate) — part-file count
        # stays manageable at corpus scale while a Spot interruption
        # still loses at most ~1 minute of encodes.
        args.batch_records = 8192
    if args.max_tokens != 4096:
        print(f"WARNING: --max-tokens {args.max_tokens} != gates MAX_TOKENS "
              f"4096; outputs will not be gate-comparable", flush=True)

    store = build_store(args)
    family = infer_family(args, store)
    if args.reasoning_effort == "medium" and family not in (None, "SC"):
        print(f"WARNING: reasoning-effort medium on non-SC shard "
              f"(family={family}); medium is reserved for SC", flush=True)

    watcher = SpotWatcher(poll_s=args.poll_s)
    if not args.local and not args.stub:
        watcher.start()

    def _signal_handler(signum, frame):
        watcher.trigger({"action": "terminate", "signal": signum,
                         "time": _now_iso()})
    signal.signal(signal.SIGTERM, _signal_handler)
    signal.signal(signal.SIGINT, _signal_handler)

    # SURYA_ONLY env (set by fleet user-data) overrides the flag
    # default only when the flag was left at its default ON.
    surya_only = args.surya_only
    if surya_only and os.environ.get("SURYA_ONLY", "1") == "0":
        surya_only = False
    if args.mode == "ocr":
        print(f"ocr engine: surya_only={surya_only} "
              f"render_workers={args.render_workers}", flush=True)

    generator = encoder = ocr_engine = None
    try:
        if args.mode == "ocr":
            if args.stub:
                ocr_engine = StubOcrEngine(surya_only=surya_only)
            else:
                if args.local:
                    doc_root = Path(args.doc_root or args.local)

                    def fetch_local(source_uri):
                        key = source_uri.split("://", 1)[-1].split("/", 1)[-1]
                        return (doc_root / key).read_bytes()

                    ocr_engine = SuryaOcrEngine(
                        fetch_local, surya_only=surya_only,
                        render_workers=args.render_workers)
                else:
                    import boto3  # lazy

                    s3 = boto3.client("s3", region_name=args.region)

                    def fetch_s3(source_uri):
                        rest = source_uri[len("s3://"):]
                        b, _, key = rest.partition("/")
                        return s3.get_object(Bucket=b, Key=key)["Body"].read()

                    ocr_engine = SuryaOcrEngine(
                        fetch_s3, surya_only=surya_only,
                        render_workers=args.render_workers)
        elif args.mode == "extract":
            if args.stub:
                generator = StubGenerator(
                    group=args.group,
                    fail_batches=[int(x) for x in
                                  args.stub_fail_batches.split(",") if x],
                    fail_records=[x for x in
                                  args.stub_fail_records.split(",") if x],
                    fail_all=args.stub_fail_all)
            else:
                if not os.path.isdir(args.model_dir):
                    raise FatalEngineError(
                        f"model dir {args.model_dir} not found — run setup.sh "
                        f"(the HF id is not a valid --model-dir)")
                generator = VLLMGenerator(args.model_dir, args.tp,
                                          args.max_tokens, args.group,
                                          args.reasoning_effort,
                                          trimmed=args.trimmed)
        else:
            encoder = (StubEncoder(batch_size=args.embed_batch) if args.stub
                       else STEncoder(args.embed_model,
                                      batch_size=args.embed_batch))
        runner = ShardRunner(
            store, args.mode, generator=generator, encoder=encoder,
            ocr_engine=ocr_engine,
            batch_records=args.batch_records, group=args.group,
            watcher=watcher,
            stub_interrupt_after_batches=args.stub_interrupt_after_batches,
            stub_hang_after_batches=args.stub_hang_after_batches,
            stub_batch_delay_s=args.stub_batch_delay_s)
        return runner.run()
    except FatalEngineError as exc:
        print(f"FATAL: {exc}", file=sys.stderr, flush=True)
        try:
            ShardRunner(store, args.mode, watcher=watcher).write_failed(exc)
        except Exception as marker_exc:
            print(f"could not write FAILED marker: {marker_exc}",
                  file=sys.stderr, flush=True)
        return EXIT_FATAL
    finally:
        watcher.stop()


if __name__ == "__main__":
    sys.exit(main())
