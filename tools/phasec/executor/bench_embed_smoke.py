#!/usr/bin/env python3
"""Embed smoke bench — runs ON a Spot g4dn.xlarge, self-terminates.

Measures STEncoder (pinned bge-m3) throughput on real SC chunk
texts (pack-budget forwards) and emits interchangeability vectors
for fixed probe texts. Results -> S3 _bootstrap/jv-phasec/smoke/.
"""
import json
import sys
import time

sys.path.insert(0, "/opt/phasec")
import boto3
import shard_runner as sr

BUCKET = "indian-tribunal-judgments-lex-149"
s3 = boto3.client("s3", region_name="ap-south-1")


def put_json(key, payload):
    s3.put_object(Bucket=BUCKET, Key=key,
                  Body=json.dumps(payload, indent=1).encode())


def main():
    body = s3.get_object(
        Bucket=BUCKET,
        Key="_bootstrap/jv-phasec/smoke/texts.jsonl")["Body"].read().decode()
    rows = [json.loads(l) for l in body.splitlines() if l.strip()]
    texts = [r["text"] for r in rows]
    print(f"bench texts: {len(texts)} "
          f"(chars min={min(map(len, texts))} "
          f"max={max(map(len, texts))} "
          f"mean={sum(map(len, texts))/len(texts):.0f})", flush=True)

    t0 = time.time()
    enc = sr.STEncoder()
    load_s = time.time() - t0
    print(f"model loaded in {load_s:.1f}s revision={enc.revision} "
          f"max_length={enc.max_length}", flush=True)

    # Interchangeability probes: fixed texts incl. >1024-token tail.
    probes = [
        "Section 86 of the Income-tax Act, 1961 deals with the share "
        "of a member of an association of persons or body of individuals.",
        "The appeal is allowed. The impugned order of the High Court "
        "is set aside and the matter is remanded for fresh consideration "
        "in accordance with law.",
        "Article 21 of the Constitution of India guarantees the right "
        "to life and personal liberty, which has been interpreted to "
        "include the right to livelihood.",
        ("This is a deliberately long probe text. " * 400),
        "S. 34 Arbitration and Conciliation Act, 1996: application for "
        "setting aside arbitral award; public policy of India.",
    ]
    probe_vecs = enc.encode(probes)
    put_json("_bootstrap/jv-phasec/smoke/probe_vectors.json", {
        "revision": enc.revision, "max_length": enc.max_length,
        "probes": probes, "vectors": probe_vecs,
    })

    # Warmup (first forwards pay CUDA graph/allocator warmup).
    enc.encode(texts[:256])

    # Timed: 3 passes over the real texts.
    total_texts = 0
    total_chars = 0
    per_pass = []
    for p in range(3):
        t0 = time.time()
        vecs = enc.encode(texts)
        dt = time.time() - t0
        assert len(vecs) == len(texts) and len(vecs[0]) == 1024
        per_pass.append({"pass": p, "texts": len(texts),
                         "wall_s": round(dt, 2),
                         "texts_per_s": round(len(texts) / dt, 1)})
        total_texts += len(texts)
        total_chars += sum(map(len, texts))
        print(f"pass {p}: {len(texts)} texts in {dt:.1f}s "
              f"= {len(texts)/dt:.1f} texts/s", flush=True)

    wall = sum(p["wall_s"] for p in per_pass)
    result = {
        "model": sr.EMBED_MODEL, "revision": enc.revision,
        "max_length": enc.max_length,
        "pack_max_texts": sr.PACK_MAX_TEXTS,
        "pack_max_chars": sr.PACK_MAX_CHARS,
        "load_s": round(load_s, 1),
        "texts_per_pass": len(texts),
        "chars_per_pass": sum(map(len, texts)),
        "passes": per_pass,
        "texts_per_s": round(total_texts / wall, 1),
        "chars_per_s": round(total_chars / wall, 0),
        "mean_text_chars": round(sum(map(len, texts)) / len(texts), 1),
    }
    put_json("_bootstrap/jv-phasec/smoke/bench_result.json", result)
    print(json.dumps(result, indent=1), flush=True)


if __name__ == "__main__":
    main()
