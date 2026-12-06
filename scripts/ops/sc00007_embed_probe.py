#!/usr/bin/env python3
"""Diagnose SC-00007 missing_embedding apply failures.

For sample failed docs: list their chunk ids from chunks.jsonl,
check which appear in texts.jsonl (embed input) and which appear
in embeddings parts (S3 Select id projection per part is too
slow across ~250 parts; instead scan parts newest-first until
found or 40 parts scanned). Also print object timestamps to
expose stale-input ordering (chunks vs texts vs embeddings).
"""
import json
import sys

import boto3

BUCKET = "indian-tribunal-judgments-lex-149"
PREFIX = "_bootstrap/jv-phasec/SC/SC-00007/"


def head(s3, key):
    try:
        r = s3.head_object(Bucket=BUCKET, Key=key)
        return f"{r['LastModified']} size={r['ContentLength']}"
    except Exception as e:
        return f"missing ({e})"


def main():
    s3 = boto3.client("s3", region_name="ap-south-1")
    for name in ("chunks.jsonl", "texts.jsonl", "documents.jsonl",
                 "manifest.json", "ocr_texts.jsonl"):
        print(f"{name}: {head(s3, PREFIX + name)}")
    parts = []
    tok = None
    while True:
        kw = {"Bucket": BUCKET, "Prefix": PREFIX + "embeddings/"}
        if tok:
            kw["ContinuationToken"] = tok
        r = s3.list_objects_v2(**kw)
        parts += r.get("Contents", [])
        if not r.get("IsTruncated"):
            break
        tok = r["NextContinuationToken"]
    parts.sort(key=lambda o: o["LastModified"])
    print(f"embedding parts: {len(parts)}; oldest "
          f"{parts[0]['Key'].split('/')[-1]} {parts[0]['LastModified']}; "
          f"newest {parts[-1]['Key'].split('/')[-1]} "
          f"{parts[-1]['LastModified']}")

    failed = s3.get_object(Bucket=BUCKET,
                           Key=PREFIX + "failed_chunk_first.jsonl")
    sample = []
    reasons = {}
    for line in failed["Body"].read().decode().splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        reasons[row.get("reason", "")] = reasons.get(row.get("reason", ""), 0) + 1
        if row.get("doc_id") and row["doc_id"] not in sample:
            sample.append(row["doc_id"])
    print(f"failed ledger reasons: {reasons}")
    sample = sample[:3]
    print(f"sample docs: {sample}")

    # chunk ids per sample doc from chunks.jsonl (streamed)
    chunk_ids = {d: [] for d in sample}
    body = s3.get_object(Bucket=BUCKET, Key=PREFIX + "chunks.jsonl")["Body"]
    for line in body.iter_lines():
        if not line:
            continue
        for d in sample:
            if d.encode() in line:
                row = json.loads(line)
                if row.get("doc_id") == d:
                    ids = [c.get("chunk_id") or c.get("id")
                           for c in row.get("chunks", [])]
                    chunk_ids[d] = [i for i in ids if i]
                break
    for d, ids in chunk_ids.items():
        print(f"{d}: {len(ids)} chunk ids, first={ids[:2]}")

    # texts.jsonl membership
    want = {i for ids in chunk_ids.values() for i in ids}
    in_texts = set()
    body = s3.get_object(Bucket=BUCKET, Key=PREFIX + "texts.jsonl")["Body"]
    for line in body.iter_lines():
        if not line:
            continue
        try:
            row = json.loads(line)
        except Exception:
            continue
        rid = row.get("id") or row.get("record_id")
        if rid in want:
            in_texts.add(rid)
    print(f"chunk ids in texts.jsonl: {len(in_texts)}/{len(want)}")

    # embeddings membership: scan parts newest-first, S3 Select ids
    remaining = set(want)
    scanned = 0
    for part in reversed(parts):
        if not remaining or scanned >= 60:
            break
        scanned += 1
        try:
            resp = s3.select_object_content(
                Bucket=BUCKET, Key=part["Key"], ExpressionType="SQL",
                Expression="SELECT s.id FROM S3Object s",
                InputSerialization={"JSON": {"Type": "LINES"}},
                OutputSerialization={"JSON": {}})
            buf = b""
            for ev in resp["Payload"]:
                if "Records" in ev:
                    buf += ev["Records"]["Payload"]
            for line in buf.decode().splitlines():
                if line.strip():
                    remaining.discard(json.loads(line).get("id"))
        except Exception as e:
            print(f"select failed {part['Key']}: {e}")
            break
    print(f"embedding parts scanned: {scanned}; "
          f"chunk ids missing from scanned parts: {len(remaining)}")
    if remaining:
        print(f"missing sample: {sorted(remaining)[:5]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
