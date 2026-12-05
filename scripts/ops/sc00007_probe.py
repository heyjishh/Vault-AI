#!/usr/bin/env python3
"""Probe SC-00007's 216 re-OCR docs: do their PDFs render blank?

Two OCR claims on different workers wedged identically (Surya
empty on all 243/252 pooled pages). Either the pages render
blank (shard-specific content property) or a poison page wedges
the engine. This probe downloads sample PDFs, renders page 1
with PyMuPDF at the executor's DPI, and reports pixel stats +
embedded-text presence. Runs on the backend (no GPU needed).
"""
import io
import json
import sys

import boto3

BUCKET = "indian-tribunal-judgments-lex-149"
PREFIX = "_bootstrap/jv-phasec/SC/SC-00007/"


def main():
    s3 = boto3.client("s3", region_name="ap-south-1")
    queue = s3.get_object(Bucket=BUCKET, Key=PREFIX + "ocr_queue.jsonl")
    qids = [json.loads(line)["doc_id"]
            for line in queue["Body"].read().decode().splitlines()
            if line.strip()]
    docs = {}
    body = s3.get_object(Bucket=BUCKET, Key=PREFIX + "documents.jsonl")
    for line in body["Body"].read().decode().splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        if row["doc_id"] in qids[:5]:
            docs[row["doc_id"]] = row
    print(f"queue docs: {len(qids)}; probing {len(docs)}")
    try:
        import fitz
    except ImportError:
        print("PyMuPDF (fitz) not installed on backend")
        return 1
    for doc_id, row in docs.items():
        uri = row.get("source_uri") or ""
        bucket = row.get("bucket")
        key = row.get("s3_key")
        print(f"\n{doc_id}: bucket={bucket} key={key} uri={uri[:80]}")
        if not bucket or not key:
            print("  no bucket/key on row")
            continue
        data = s3.get_object(Bucket=bucket, Key=key)["Body"].read()
        print(f"  bytes={len(data)} head={data[:8]!r}")
        try:
            pdf = fitz.open(stream=data, filetype="pdf")
        except Exception as exc:
            print(f"  fitz open failed: {exc}")
            continue
        print(f"  pages={len(pdf)}")
        for pno in range(min(2, len(pdf))):
            page = pdf[pno]
            text = page.get_text().strip()
            pix = page.get_pixmap(dpi=150)
            samples = pix.samples
            n = len(samples)
            mean = sum(samples) / n if n else 0
            dark = sum(1 for b in samples[::997] if b < 128)
            total = len(samples[::997])
            print(f"  p{pno}: rect={page.rect} embedded_text_chars="
                  f"{len(text)} pix={pix.width}x{pix.height} "
                  f"mean={mean:.1f} dark_frac={dark}/{total}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
