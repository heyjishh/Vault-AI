#!/usr/bin/env python3
"""SereneDB live probe: row count, indexes, vector-search plan +
timing (alias ORDER BY vs direct ORDER BY), and paged-fetch
repro (OFFSET 74000 vs chunk_id keyset). Runs on the backend
via psql against 127.0.0.1:7890.
"""
import subprocess
import sys
import time

PSQL = ["psql", "-h", "127.0.0.1", "-p", "7890", "-U", "postgres",
        "-d", "postgres", "-v", "ON_ERROR_STOP=0", "-t", "-A"]


def run(sql, timeout=120, label=""):
    t0 = time.time()
    try:
        p = subprocess.run(PSQL + ["-c", sql], capture_output=True,
                           text=True, timeout=timeout)
        dt = time.time() - t0
        out = (p.stdout or "").strip()
        err = (p.stderr or "").strip()
        print(f"[{label}] {dt:.1f}s rc={p.returncode}")
        for line in out.splitlines()[:25]:
            print(f"  {line[:300]}")
        if err:
            for line in err.splitlines()[:6]:
                print(f"  ERR {line[:300]}")
        return out
    except subprocess.TimeoutExpired:
        print(f"[{label}] TIMEOUT >{timeout}s")
        return ""


def main():
    run("SELECT count(*) FROM legal_chunks", 60, "count")
    run("SELECT indexname FROM pg_indexes WHERE tablename='legal_chunks'",
        30, "pg_indexes")
    run("SELECT count(*) FROM legal_chunks WHERE doc_id LIKE 'doc-%'",
        60, "corpus-doc-count")
    emb = run("SELECT embedding FROM legal_chunks LIMIT 1", 30, "one-embedding")
    lit = emb.splitlines()[0].strip() if emb else ""
    if lit.startswith("{") and lit.endswith("}"):
        lit = "[" + lit[1:-1] + "]"
    if not lit:
        print("no embedding literal; skipping search timing")
        return 0
    print(f"embedding literal len={len(lit)} head={lit[:60]}")
    alias_sql = (
        "SELECT chunk_id, (embedding <=> '" + lit + "')::float8 AS distance "
        "FROM legal_chunks ORDER BY distance ASC LIMIT 200")
    direct_sql = (
        "SELECT chunk_id, (embedding <=> '" + lit + "')::float8 AS distance "
        "FROM legal_chunks ORDER BY embedding <=> '" + lit + "' ASC LIMIT 200")
    idx_sql = (
        "SELECT chunk_id, (embedding <=> '" + lit + "')::float8 AS distance "
        "FROM legal_chunks_vec_idx ORDER BY embedding <=> '" + lit + "' ASC LIMIT 200")
    idx_full_sql = (
        "SELECT chunk_id, doc_id, ordinal, text, metadata, "
        "(embedding <=> '" + lit + "')::float8 AS distance "
        "FROM legal_chunks_vec_idx ORDER BY embedding <=> '" + lit + "' ASC LIMIT 200")
    run("EXPLAIN " + idx_sql, 60, "explain-index")
    run(idx_sql, 90, "search-index")
    run(idx_full_sql, 90, "search-index-fullcols")
    run("EXPLAIN " + alias_sql, 60, "explain-alias")
    run("EXPLAIN " + direct_sql, 60, "explain-direct")
    run(direct_sql, 150, "search-direct-table")
    run("SELECT chunk_id, doc_id, ordinal FROM legal_chunks "
        "ORDER BY doc_id ASC, ordinal ASC, chunk_id ASC "
        "LIMIT 2000 OFFSET 74000", 90, "page-offset-74000")
    run("SELECT chunk_id, doc_id, ordinal FROM legal_chunks "
        "ORDER BY chunk_id ASC LIMIT 2000 OFFSET 74000", 90,
        "page-chunkid-offset-74000")
    first = run("SELECT chunk_id FROM legal_chunks ORDER BY chunk_id "
                "ASC LIMIT 1 OFFSET 73999", 90, "keyset-anchor")
    anchor = first.splitlines()[0].strip() if first else ""
    if anchor:
        run("SELECT chunk_id, doc_id, ordinal FROM legal_chunks "
            f"WHERE chunk_id > '{anchor}' ORDER BY chunk_id ASC "
            "LIMIT 2000", 90, "page-chunkid-keyset")
    return 0


if __name__ == "__main__":
    sys.exit(main())
