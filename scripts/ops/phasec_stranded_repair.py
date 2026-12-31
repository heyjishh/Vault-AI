#!/usr/bin/env python3
"""Repair docs stranded by the empty-OCR-row defect (2026-12-05).

The pre-fix OCR second pass resolved queued docs whose OCR row
carried empty text, stamping ocr_status=done at chunk_count=0
and removing them from ocr_queue.jsonl. Apply rejects
zero-chunk docs, and no stage re-queues them: they are stranded.

Stranded = documents row with chunk_count==0 and
ocr_status=="done" whose doc_id is not in ocr_queue.jsonl.
("done" is only ever stamped by the second pass; first-pass
zero-chunk docs carry ocr_status queued/not_needed.)

Repair per shard:
  1. Strip empty-text rows from ocr_texts parts + merged file.
  2. Re-queue stranded docs (queue row + documents row back to
     ocr_status=queued, text_source=none).
  3. Manifest: counts.docs_ocr = queue length,
     ocr_second_pass_runs=0, stranded_repaired += n; OCR stage
     back to pending; embed/apply_chunk_first back to pending
     when done (texts will change under them).
  4. Delete DONE.json (stale completion marker).

Shards with OCR or embed running are skipped and reported;
re-run after they settle. Dry-run by default; --apply writes.
--verify re-scans and fails if any non-skipped shard still has
stranded docs or empty OCR rows.
"""
import argparse
import json
import os
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

import boto3

BUCKET = "indian-tribunal-judgments-lex-149"
PREFIX = "_bootstrap/jv-phasec"
FAMILIES = ["SC", "Acts", "Trib", "HC"]


def s3_client():
    return boto3.client("s3", region_name="ap-south-1")


def list_shards(s3):
    shards = []
    for fam in FAMILIES:
        resp = s3.list_objects_v2(
            Bucket=BUCKET, Prefix=f"{PREFIX}/{fam}/", Delimiter="/")
        for cp in resp.get("CommonPrefixes", []):
            sid = cp["Prefix"].rstrip("/").rsplit("/", 1)[-1]
            shards.append((fam, sid, cp["Prefix"]))
    return shards


def get_json(s3, key):
    r = s3.get_object(Bucket=BUCKET, Key=key)
    return json.loads(r["Body"].read()), r["ETag"]


def stage_state(manifest, mode):
    st = (manifest.get("stages") or {}).get(mode)
    if isinstance(st, dict):
        return st.get("state")
    return st


def set_stage(manifest, mode, state, **extra):
    stages = manifest.setdefault("stages", {})
    cur = stages.get(mode)
    if isinstance(cur, dict):
        cur = dict(cur)
        cur["state"] = state
        cur.update(extra)
        stages[mode] = cur
    else:
        stages[mode] = {"state": state, **extra}


def iter_jsonl(s3, key):
    body = s3.get_object(Bucket=BUCKET, Key=key)["Body"]
    for line in body.iter_lines():
        line = line.strip()
        if line:
            yield json.loads(line)


def exists(s3, key):
    try:
        s3.head_object(Bucket=BUCKET, Key=key)
        return True
    except Exception:
        return False


def scan_shard(s3, fam, sid, prefix):
    """Read-only scan. Returns a report dict."""
    rep = {"family": fam, "shard": sid, "prefix": prefix,
           "skip": None, "stranded": [], "empty_rows": 0,
           "queue_len": 0}
    try:
        manifest, _ = get_json(s3, prefix + "manifest.json")
    except Exception as e:
        rep["skip"] = f"manifest unreadable: {type(e).__name__}"
        return rep
    rep["manifest"] = manifest
    for mode in ("ocr", "embed"):
        if stage_state(manifest, mode) == "running":
            rep["skip"] = f"{mode} running"
            return rep
    queue_ids = set()
    if exists(s3, prefix + "ocr_queue.jsonl"):
        for row in iter_jsonl(s3, prefix + "ocr_queue.jsonl"):
            queue_ids.add(row["doc_id"])
    rep["queue_len"] = len(queue_ids)
    rep["queue_ids"] = queue_ids
    if exists(s3, prefix + "documents.jsonl"):
        for row in iter_jsonl(s3, prefix + "documents.jsonl"):
            # Stranded = zero chunks, OCR settled or queued,
            # and no queue row for OCR to claim. The queued
            # case matters: a pass that drained the queue file
            # without resolving leaves docs stamped queued
            # with nothing to claim (SC-00007's 216).
            if (row.get("chunk_count") or 0) == 0 \
                    and row.get("ocr_status") in ("done", "queued") \
                    and row["doc_id"] not in queue_ids:
                rep["stranded"].append(row["doc_id"])
    # Empty OCR rows across parts + merged.
    resp = s3.list_objects_v2(Bucket=BUCKET, Prefix=prefix + "ocr_texts/")
    part_keys = [o["Key"] for o in resp.get("Contents", [])
                 if o["Key"].endswith(".jsonl")]
    rep["part_keys"] = part_keys
    empty_in = {}
    for key in part_keys:
        n = sum(1 for row in iter_jsonl(s3, key)
                if not (row.get("text") or "").strip())
        if n:
            empty_in[key] = n
    if exists(s3, prefix + "ocr_texts.jsonl"):
        n = sum(1 for row in iter_jsonl(s3, prefix + "ocr_texts.jsonl")
                if not (row.get("text") or "").strip())
        if n:
            empty_in[prefix + "ocr_texts.jsonl"] = n
    rep["empty_in"] = empty_in
    rep["empty_rows"] = sum(empty_in.values())
    # Queue/manifest divergence: queued docs exist but the
    # manifest says OCR is done (or counts disagree) — the
    # residue of a repair whose manifest write lost a race, or
    # of the pre-fix second pass. Needs the manifest reset
    # even with zero stranded docs.
    counts = manifest.get("counts", {})
    rep["manifest_diverged"] = bool(
        rep["queue_len"] > 0
        and (stage_state(manifest, "ocr") in ("done", "failed")
             or (counts.get("docs_ocr") or 0) != rep["queue_len"]))
    return rep


def rewrite_jsonl_filtered(s3, key, keep):
    """Stream key -> temp file keeping rows where keep(row); upload."""
    fd, path = tempfile.mkstemp(suffix=".jsonl")
    kept = 0
    with os.fdopen(fd, "w") as out:
        for row in iter_jsonl(s3, key):
            if keep(row):
                out.write(json.dumps(row) + "\n")
                kept += 1
    if kept == 0 and "/ocr_texts/part-" in key:
        s3.delete_object(Bucket=BUCKET, Key=key)
    else:
        s3.upload_file(path, BUCKET, key)
    os.unlink(path)
    return kept


def repair_shard(s3, rep):
    fam, sid, prefix = rep["family"], rep["shard"], rep["prefix"]
    stranded = set(rep["stranded"])
    # 1. Strip empty OCR rows.
    for key in rep["empty_in"]:
        rewrite_jsonl_filtered(
            s3, key, lambda r: bool((r.get("text") or "").strip()))
    if not stranded and not rep.get("manifest_diverged"):
        return {"shard": f"{fam}/{sid}", "stranded": 0,
                "empty_stripped": rep["empty_rows"]}
    # A diverged manifest (queue rows exist but OCR reads
    # done / counts disagree) needs the reset below even with
    # zero stranded docs — returning early here left SC-00007
    # looped: actionable every scan, repaired never.
    # 2. Re-queue stranded docs; fix their documents rows.
    queue_rows = []
    if exists(s3, prefix + "ocr_queue.jsonl"):
        queue_rows = list(iter_jsonl(s3, prefix + "ocr_queue.jsonl"))
    doc_meta = {}
    fd, path = tempfile.mkstemp(suffix=".jsonl")
    with os.fdopen(fd, "w") as out:
        for row in iter_jsonl(s3, prefix + "documents.jsonl"):
            if row["doc_id"] in stranded:
                doc_meta[row["doc_id"]] = row
                row = dict(row)
                row["ocr_status"] = "queued"
                row["text_source"] = "none"
            out.write(json.dumps(row) + "\n")
    s3.upload_file(path, BUCKET, prefix + "documents.jsonl")
    os.unlink(path)
    for doc_id in sorted(stranded):
        meta = doc_meta.get(doc_id, {})
        bucket = meta.get("bucket") or ""
        s3_key = meta.get("s3_key") or ""
        queue_rows.append({
            "doc_id": doc_id,
            "source_uri": f"s3://{bucket}/{s3_key}" if bucket else s3_key,
            "reason": "stranded_empty_ocr_repair",
        })
    fd, path = tempfile.mkstemp(suffix=".jsonl")
    with os.fdopen(fd, "w") as out:
        for row in queue_rows:
            out.write(json.dumps(row) + "\n")
    s3.upload_file(path, BUCKET, prefix + "ocr_queue.jsonl")
    os.unlink(path)
    # 3. Manifest. The backend's boto3 predates conditional
    # writes (put_object IfMatch -> ParamValidationError, found
    # 2026-12-05 after 60 "lost races" that were never races:
    # the manifest had not been written in 8h). Read-modify-
    # write, then verify our stage values stuck; retry if a
    # supervisor write landed in between.
    import random as _random
    import time as _time
    for attempt in range(10):
        manifest, etag = get_json(s3, prefix + "manifest.json")
        counts = manifest.setdefault("counts", {})
        counts["docs_ocr"] = len(queue_rows)
        counts["ocr_second_pass_runs"] = 0
        counts["stranded_repaired"] = \
            (counts.get("stranded_repaired") or 0) + len(stranded)
        set_stage(manifest, "ocr", "pending", worker=None,
                  attempt=0, failures=0,
                  reason="stranded_empty_ocr_repair")
        if stage_state(manifest, "embed") == "done":
            set_stage(manifest, "embed", "pending", worker=None,
                      reason="stranded_empty_ocr_repair")
        if stage_state(manifest, "apply_chunk_first") == "done":
            set_stage(manifest, "apply_chunk_first", "pending",
                      worker=None, reason="stranded_empty_ocr_repair")
        s3.put_object(Bucket=BUCKET, Key=prefix + "manifest.json",
                      Body=json.dumps(manifest, indent=2).encode())
        check, _ = get_json(s3, prefix + "manifest.json")
        if stage_state(check, "ocr") == "pending" and \
                (check.get("counts") or {}).get("docs_ocr") == len(queue_rows):
            break
        _time.sleep(_random.uniform(0.5, 2.0))
    else:
        raise RuntimeError(f"{fam}/{sid}: manifest reset did not stick")
    # 4. Stale completion marker.
    if exists(s3, prefix + "DONE.json"):
        s3.delete_object(Bucket=BUCKET, Key=prefix + "DONE.json")
    return {"shard": f"{fam}/{sid}", "stranded": len(stranded),
            "empty_stripped": rep["empty_rows"],
            "queue_len": len(queue_rows)}


def write_report(path, report):
    """Write the JSON report, creating parent dirs. SSM runs as root,
    where the default ~/workspace/tools/ path does not exist; fall
    back to /tmp rather than crashing after the scan (or after
    --apply repairs) and masking the verify result."""
    try:
        parent = os.path.dirname(os.path.abspath(path))
        os.makedirs(parent, exist_ok=True)
        with open(path, "w") as f:
            json.dump(report, f, indent=2)
        return path
    except OSError as exc:
        fallback = os.path.join(tempfile.gettempdir(),
                                "stranded-repair-report.json")
        print(f"report write to {path} failed ({exc}); "
              f"writing {fallback}")
        with open(fallback, "w") as f:
            json.dump(report, f, indent=2)
        return fallback


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--apply", action="store_true",
                    help="write repairs (default: dry-run scan)")
    ap.add_argument("--verify", action="store_true",
                    help="fail if any non-skipped shard is unrepaired")
    ap.add_argument("--report", default=os.path.expanduser(
        "~/workspace/tools/stranded-repair-report.json"))
    ap.add_argument("--only", action="append", default=[],
                    help="restrict to FAMILY/SHARD (repeatable)")
    args = ap.parse_args()
    s3 = s3_client()
    shards = list_shards(s3)
    if args.only:
        want = set(args.only)
        shards = [t for t in shards if f"{t[0]}/{t[1]}" in want]
    print(f"shards: {len(shards)}")
    with ThreadPoolExecutor(max_workers=16) as ex:
        reports = list(ex.map(lambda t: scan_shard(s3, *t), shards))
    skipped = [r for r in reports if r["skip"]]
    actionable = [r for r in reports if not r["skip"]
                  and (r["stranded"] or r["empty_rows"]
                       or r.get("manifest_diverged"))]
    total_stranded = sum(len(r["stranded"]) for r in reports)
    total_empty = sum(r["empty_rows"] for r in reports)
    print(f"skipped (running/unreadable): {len(skipped)}")
    for r in skipped:
        print(f"  skip {r['family']}/{r['shard']}: {r['skip']}")
    print(f"actionable shards: {len(actionable)}; "
          f"stranded docs: {total_stranded}; "
          f"empty OCR rows: {total_empty}")
    for r in sorted(actionable,
                    key=lambda r: -len(r["stranded"]))[:40]:
        print(f"  {r['family']}/{r['shard']}: stranded="
              f"{len(r['stranded'])} empty_rows={r['empty_rows']} "
              f"queue={r['queue_len']}")
    results = []
    failures = []
    if args.apply:
        # Largest stranded sets first: a shard blocking a family
        # gate (e.g. SC-00007's 216) repairs before cosmetic
        # empty-row strips elsewhere.
        actionable.sort(key=lambda r: -len(r["stranded"]))
        for r in actionable:
            try:
                res = repair_shard(s3, r)
            except Exception as exc:
                failures.append({"shard": f"{r['family']}/{r['shard']}",
                                 "error": str(exc)[:300]})
                print(f"FAILED {r['family']}/{r['shard']}: {exc}")
                continue
            results.append(res)
            print(f"repaired {res['shard']}: stranded="
                  f"{res['stranded']} empty_stripped="
                  f"{res['empty_stripped']}")
    report = {
        "skipped": [{"shard": f"{r['family']}/{r['shard']}",
                     "reason": r["skip"]} for r in skipped],
        "actionable": [{"shard": f"{r['family']}/{r['shard']}",
                        "stranded": len(r["stranded"]),
                        "empty_rows": r["empty_rows"]}
                       for r in actionable],
        "total_stranded": total_stranded,
        "total_empty_rows": total_empty,
        "applied": results,
        "failures": failures,
    }
    print(f"report: {write_report(args.report, report)}")
    if failures:
        print(f"APPLY INCOMPLETE: {len(failures)} shard(s) failed; re-run")
        return 1
    if args.verify and actionable:
        print("VERIFY FAILED: unrepaired shards remain")
        return 1
    if args.verify:
        print("VERIFY OK: no stranded docs or empty OCR rows "
              "outside skipped shards")
    return 0


if __name__ == "__main__":
    sys.exit(main())
