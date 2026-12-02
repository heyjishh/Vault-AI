#!/usr/bin/env python3
"""Store reconciliation for Phase C chunk-first apply.

Truth comes from the stores, never from apply logs:

  chunk_sets (S3 chunks.jsonl) parents+children
    == SereneDB rows for the shard's doc set, excluding pc=hyper
       (hyperedge rows are server-generated at apply; reported
       as their own line, never folded into the equality)
  BM25 searchable units == SereneDB rows with pc != "parent"
       (vector_store::is_searchable; BM25 index builds from
       searchable records only)
  docs in store (distinct doc_id) == manifest docs_in - docs_ocr
       (minus docs the apply report marks failed, which must be 0
       for a clean shard)

Also: per-doc row counts vs chunk_sets, table footprint, and an
embedding spot-check (stored vector vs S3 embeddings/part row,
cosine).

Runs on the backend (psql -> SereneDB :7890) or anywhere psql can
reach SereneDB. S3 reads use the instance role / env credentials.

Usage:
  reconcile_stores.py --family SC --table legal_chunks_phasec_test \
      [--shards SC-00001,SC-00002] [--spot-check 5]
"""
import argparse
import json
import math
import subprocess
import sys

import boto3

BUCKET = "indian-tribunal-judgments-lex-149"
PREFIX = "_bootstrap/jv-phasec"


def psql(sql, url):
    out = subprocess.run(
        ["psql", url, "-tA", "-F", "\t", "-c", sql],
        capture_output=True, text=True, timeout=3600)
    if out.returncode != 0:
        raise RuntimeError(f"psql failed: {out.stderr[:500]}")
    return [l.split("\t") for l in out.stdout.strip().splitlines()
            if l.strip()]


def pc_class(metadata_json):
    """Classify a stored metadata JSON string the way the server
    does (metadata is a HashMap<String,String> JSON blob)."""
    try:
        meta = json.loads(metadata_json) if metadata_json else {}
    except Exception:
        return "unparseable"
    return meta.get("pc") or "none"


def load_shard_expectations(s3, family, shard):
    """doc_id -> (parents, children) from chunks.jsonl + manifest."""
    base = f"{PREFIX}/{family}/{shard}"
    manifest = json.loads(s3.get_object(
        Bucket=BUCKET, Key=f"{base}/manifest.json")["Body"].read())
    body = s3.get_object(
        Bucket=BUCKET, Key=f"{base}/chunks.jsonl")["Body"].read().decode()
    docs = {}
    for line in body.splitlines():
        if not line.strip():
            continue
        cs = json.loads(line)
        parents = len(cs.get("chunks") or [])
        children = sum(len(c.get("children") or [])
                       for c in cs.get("chunks") or [])
        docs[cs["doc_id"]] = (parents, children)
    counts = manifest.get("counts") or {}
    return docs, counts


def store_counts(url, table):
    """Per-doc pc-class counts from SereneDB, classified in Python
    (exact JSON parse, no LIKE guessing)."""
    rows = psql(f"SELECT doc_id, metadata FROM {table}", url)
    per_doc = {}
    classes = {}
    for doc_id, meta in rows:
        cls = pc_class(meta)
        classes[cls] = classes.get(cls, 0) + 1
        per_doc.setdefault(doc_id, {})[cls] = \
            per_doc.setdefault(doc_id, {}).get(cls, 0) + 1
    return per_doc, classes, len(rows)


def table_footprint(url, table):
    try:
        r = psql(
            "SELECT pg_total_relation_size('%s'), "
            "pg_relation_size('%s')" % (table, table), url)
        total, heap = int(r[0][0]), int(r[0][1])
        return {"total_bytes": total, "heap_bytes": heap}
    except Exception as e:
        return {"error": str(e)[:200]}


def spot_check(s3, url, table, family, shard, n):
    """Compare stored embeddings vs S3 part rows for n chunks."""
    base = f"{PREFIX}/{family}/{shard}"
    r = s3.list_objects_v2(Bucket=BUCKET, Prefix=f"{base}/embeddings/")
    keys = sorted(o["Key"] for o in r.get("Contents", [])
                  if o["Key"].endswith(".jsonl"))
    if not keys:
        return {"checked": 0, "note": "no embedding parts"}
    body = s3.get_object(Bucket=BUCKET, Key=keys[0])["Body"].read().decode()
    want = {}
    for line in body.splitlines():
        if len(want) >= n:
            break
        if line.strip():
            row = json.loads(line)
            want[row["id"]] = row["embedding"]
    results = []
    for cid, emb in want.items():
        rows = psql(
            f"SELECT embedding FROM {table} WHERE chunk_id = '{cid}'",
            url)
        if not rows:
            results.append({"chunk_id": cid, "found": False})
            continue
        stored = json.loads(rows[0][0].replace("{", "[").replace("}", "]")) \
            if rows[0][0].startswith("{") else json.loads(rows[0][0])
        dot = sum(a * b for a, b in zip(emb, stored))
        na = math.sqrt(sum(a * a for a in emb))
        nb = math.sqrt(sum(b * b for b in stored))
        results.append({"chunk_id": cid, "found": True,
                        "dim": len(stored),
                        "cosine": round(dot / (na * nb), 6)})
    return {"checked": len(results), "results": results}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--family", required=True)
    ap.add_argument("--table", required=True)
    ap.add_argument("--shards", default="")
    ap.add_argument("--serenedb-url",
                    default="postgres://postgres@127.0.0.1:7890/postgres")
    ap.add_argument("--spot-check", type=int, default=5)
    args = ap.parse_args()

    s3 = boto3.client("s3", region_name="ap-south-1")
    if args.shards:
        shards = [s.strip() for s in args.shards.split(",") if s.strip()]
    else:
        r = s3.list_objects_v2(
            Bucket=BUCKET, Prefix=f"{PREFIX}/{args.family}/",
            Delimiter="/")
        shards = sorted(p["Prefix"].rstrip("/").split("/")[-1]
                        for p in r.get("CommonPrefixes", []))

    per_doc, classes, total_rows = store_counts(args.serenedb_url,
                                                args.table)
    bm25_units = total_rows - classes.get("parent", 0)
    report = {
        "family": args.family, "table": args.table,
        "store_rows_total": total_rows,
        "store_pc_classes": classes,
        "bm25_searchable_units": bm25_units,
        "store_docs_total": len(per_doc),
        "footprint": table_footprint(args.serenedb_url, args.table),
        "shards": {},
    }
    ok_all = True
    for shard in shards:
        docs, counts = load_shard_expectations(s3, args.family, shard)
        exp_parents = sum(p for p, _ in docs.values())
        exp_children = sum(c for _, c in docs.values())
        got_docs = 0
        got_rows = 0
        got_hyper = 0
        doc_mismatches = []
        for doc_id, (p, c) in docs.items():
            cls = per_doc.get(doc_id)
            if cls is None:
                doc_mismatches.append(
                    {"doc_id": doc_id, "expected": p + c, "stored": 0})
                continue
            got_docs += 1
            stored = sum(cls.values()) - cls.get("hyper", 0)
            got_rows += stored
            got_hyper += cls.get("hyper", 0)
            if stored != p + c:
                doc_mismatches.append(
                    {"doc_id": doc_id, "expected": p + c,
                     "stored": stored, "classes": cls})
        extra_docs = [d for d in per_doc
                      if d not in docs and d.startswith(
                          f"phasec-{args.family}-")]
        docs_in = counts.get("docs_in")
        docs_ocr = counts.get("docs_ocr")
        expected_docs = None
        if docs_in is not None and docs_ocr is not None:
            expected_docs = docs_in - docs_ocr
        shard_ok = (got_rows == exp_parents + exp_children
                    and not doc_mismatches
                    and (expected_docs is None
                         or got_docs == expected_docs))
        ok_all = ok_all and shard_ok
        entry = {
            "expected_parents": exp_parents,
            "expected_children": exp_children,
            "expected_rows": exp_parents + exp_children,
            "stored_rows_excl_hyper": got_rows,
            "stored_hyper_rows": got_hyper,
            "docs_expected_in_store": expected_docs,
            "docs_in_store": got_docs,
            "doc_mismatches": doc_mismatches[:20],
            "doc_mismatch_count": len(doc_mismatches),
            "ok": shard_ok,
        }
        if args.spot_check:
            entry["embedding_spot_check"] = spot_check(
                s3, args.serenedb_url, args.table, args.family, shard,
                args.spot_check)
        report["shards"][shard] = entry
        print(f"{shard}: expected {exp_parents}+{exp_children}"
              f"={exp_parents + exp_children} stored {got_rows} "
              f"(hyper {got_hyper}) docs {got_docs}/{expected_docs} "
              f"mismatches {len(doc_mismatches)} "
              f"{'OK' if shard_ok else 'FAIL'}", flush=True)
    report["all_shards_ok"] = ok_all
    print(json.dumps(report, indent=1))
    return 0 if ok_all else 1


if __name__ == "__main__":
    sys.exit(main())
