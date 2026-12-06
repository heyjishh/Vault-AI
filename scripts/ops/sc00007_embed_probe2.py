#!/usr/bin/env python3
"""SC-00007 embed-done forensics: manifest embed stage detail,
the re-claim worker's runner.log tail, and texts/part id
membership for 3 sample docs (compact output)."""
import json
import sys

import boto3

BUCKET = "indian-tribunal-judgments-lex-149"
PREFIX = "_bootstrap/jv-phasec/SC/SC-00007/"
WORKER = "i-0a9da64e658f8895b"
SAMPLE = ["doc-a9eed8c2a9d4", "doc-3f0b23c9458e", "doc-19fa17306c6c"]


def get(s3, key):
    try:
        return s3.get_object(Bucket=BUCKET, Key=key)["Body"].read()
    except Exception as e:
        print(f"get {key} failed: {e}")
        return None


def main():
    s3 = boto3.client("s3", region_name="ap-south-1")
    m = json.loads(get(s3, PREFIX + "manifest.json"))
    print(f"embed stage: {json.dumps(m.get('stages', {}).get('embed'))}")
    print(f"ocr stage: {json.dumps(m.get('stages', {}).get('ocr'))}")
    print(f"apply_chunk_first stage: "
          f"{json.dumps(m.get('stages', {}).get('apply_chunk_first'))}")
    for suffix in ("runner.log", "exit.json", "json"):
        raw = get(s3, f"_bootstrap/jv-phasec/fleet-workers/{WORKER}.{suffix}")
        if raw:
            text = raw.decode("utf-8", "replace")
            print(f"--- {WORKER}.{suffix} ({len(text)} chars) tail ---")
            for line in text.strip().splitlines()[-25:]:
                print(line[:280])
    # sample chunk ids from chunks.jsonl
    want = {}
    body = s3.get_object(Bucket=BUCKET, Key=PREFIX + "chunks.jsonl")["Body"]
    for line in body.iter_lines():
        if not line:
            continue
        for d in SAMPLE:
            if d.encode() in line and d not in want:
                row = json.loads(line)
                if row.get("doc_id") == d:
                    ids = [c.get("chunk_id") for c in row.get("chunks", [])]
                    ids += [c.get("chunk_id") for c in row.get("children", [])]
                    want[d] = [i for i in ids if i]
    for d, ids in want.items():
        print(f"{d}: {len(ids)} ids first={ids[:2]}")
    allwant = {i for ids in want.values() for i in ids}
    in_texts = set()
    body = s3.get_object(Bucket=BUCKET, Key=PREFIX + "texts.jsonl")["Body"]
    for line in body.iter_lines():
        if not line:
            continue
        try:
            rid = json.loads(line).get("id")
        except Exception:
            continue
        if rid in allwant:
            in_texts.add(rid)
    print(f"sample ids in texts.jsonl: {len(in_texts)}/{len(allwant)}")
    # newest 3 parts: select ids, check membership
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
    print(f"parts={len(parts)} newest={parts[-1]['Key'].split('/')[-1]} "
          f"{parts[-1]['LastModified']}")
    found = set()
    for part in parts[-3:]:
        resp = s3.select_object_content(
            Bucket=BUCKET, Key=part["Key"], ExpressionType="SQL",
            Expression='SELECT s."id" FROM S3Object s',
            InputSerialization={"JSON": {"Type": "LINES"}},
            OutputSerialization={"JSON": {}})
        buf = b""
        n = 0
        for ev in resp["Payload"]:
            if "Records" in ev:
                buf += ev["Records"]["Payload"]
        for line in buf.decode().splitlines():
            if line.strip():
                n += 1
                v = json.loads(line).get("id")
                if v in allwant:
                    found.add(v)
        print(f"{part['Key'].split('/')[-1]}: {n} ids, "
              f"sample found so far {len(found)}")
    print(f"sample ids in newest 3 parts: {len(found)}/{len(allwant)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
