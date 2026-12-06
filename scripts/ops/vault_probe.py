#!/usr/bin/env python3
"""Vault probe: identify one document in the verify-admin vault
(doc-6389eb46db08 flagged by the SC apply finish intersection)
and compare it against the SC corpus doc of the same id.

Prints vault-side metadata (name, size, created, source fields)
and corpus-side manifest identity (bucket/key/size/hash) so the
pilot-upload vs corpus-leak question is answered with evidence.
Runs on the backend (has S3 + localhost API access).
"""
import json
import os
import sys
import urllib.request

def _api_base():
    # Blue-green: recorded live port can lag the listener during
    # a deploy; probe /health on each candidate (same approach
    # as sc_apply_finish.health()).
    ports = []
    try:
        ports.append(open("/tmp/jv-prod-live-port").read().strip())
    except OSError:
        pass
    ports += ["3000", "3002"]
    for port in ports:
        if not port.isdigit():
            continue
        try:
            with urllib.request.urlopen(
                    f"http://127.0.0.1:{port}/health", timeout=10) as r:
                if r.status == 200:
                    print(f"api base: 127.0.0.1:{port}")
                    return f"http://127.0.0.1:{port}"
        except Exception:
            continue
    return "http://127.0.0.1:3002"


API = _api_base()
TARGET = sys.argv[1] if len(sys.argv) > 1 else "doc-6389eb46db08"
CREDS = "/home/hatch/.jv-verify-creds.json"
BUCKET = "indian-tribunal-judgments-lex-149"


def call(method, path, body=None, token=None):
    req = urllib.request.Request(API + path, method=method)
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        req.add_header("Content-Type", "application/json")
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    with urllib.request.urlopen(req, data=data, timeout=30) as r:
        return json.loads(r.read().decode())


def main():
    creds = json.load(open(CREDS))
    login = call("POST", "/api/v1/auth/login", creds)
    token = login["tokens"]["access_token"]
    docs = call("GET", "/api/v1/vault/documents", token=token)
    items = docs if isinstance(docs, list) else docs.get("documents", [])
    print(f"vault documents: {len(items)}")
    hit = None
    for d in items:
        if d.get("id") == TARGET or d.get("doc_id") == TARGET:
            hit = d
    if hit is None:
        print(f"{TARGET} NOT in vault listing")
    else:
        print(f"vault hit: {json.dumps(hit, default=str)[:1500]}")

    import boto3
    s3 = boto3.client("s3", region_name="ap-south-1")
    # Corpus side: find the doc in SC shard documents.jsonl files.
    for n in range(1, 9):
        key = f"_bootstrap/jv-phasec/SC/SC-{n:05d}/documents.jsonl"
        try:
            body = s3.get_object(Bucket=BUCKET, Key=key)["Body"]
        except Exception as e:
            print(f"SC-{n:05d} documents unreadable: {e}")
            continue
        found = None
        for line in body.iter_lines():
            if TARGET.encode() in line:
                found = json.loads(line)
                break
        if found:
            print(f"corpus hit SC-{n:05d}: {json.dumps(found, default=str)[:1500]}")
            return 0
    print("corpus: doc not found in SC documents.jsonl")
    return 0


if __name__ == "__main__":
    sys.exit(main())
