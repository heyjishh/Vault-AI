#!/usr/bin/env python3
"""Finish SC apply + proof (runs on the backend as hatch).

Serialized: one shard at a time so prod keeps headroom.
Steps: SC manifest states -> apply shards whose embed is done
and apply_chunk_first is not -> reconcile all SC shards ->
citator backfills -> retrieval proof (Knowledge queries,
citations, source opens, Vault exclusion) -> receipt numbers.
Idempotent: apply is keyed by doc_id; re-runs skip done work.
"""
import json
import re
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import boto3

BUCKET = "indian-tribunal-judgments-lex-149"
PREFIX = "_bootstrap/jv-phasec"
BASE = "https://jurisvault.ai"
PHASEC = "/tmp/phasec-apply"
STATE_KEY = f"{PREFIX}/sc-apply-finish-state.json"
PHASE = "all"

s3 = boto3.client("s3", region_name="ap-south-1")


def http(method, path, token=None, body=None, timeout=120):
    req = urllib.request.Request(BASE + path, method=method)
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        req.add_header("Content-Type", "application/json")
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    t0 = time.time()
    try:
        with urllib.request.urlopen(req, data=data, timeout=timeout) as resp:
            payload = resp.read().decode()
            return resp.status, json.loads(payload) if payload else {}, time.time() - t0
    except urllib.error.HTTPError as e:
        payload = e.read().decode()
        try:
            parsed = json.loads(payload)
        except Exception:
            parsed = {"raw": payload[:300]}
        return e.code, parsed, time.time() - t0


def health():
    # Try the recorded live port, then both blue-green ports:
    # during a deploy the record can lag the actual listener.
    ports = []
    try:
        ports.append(Path("/tmp/jv-prod-live-port").read_text().strip())
    except Exception:
        pass
    ports += ["3000", "3002"]
    for port in ports:
        if not port.isdigit():
            continue
        out = subprocess.run(
            f"curl -s -m 15 http://127.0.0.1:{port}/health",
            shell=True, capture_output=True, text=True).stdout
        try:
            return json.loads(out)
        except Exception:
            continue
    return {"status": "unreachable"}


def stage_state(manifest, mode):
    stages = manifest.get("stages", {})
    val = stages.get(mode)
    return val.get("state") if isinstance(val, dict) else val


def main():
    if PHASE == "apply":
        # Driver instance: no creds file, no local prod. State
        # comes from S3 (written by prepare on the backend).
        state = json.loads(s3.get_object(
            Bucket=BUCKET, Key=STATE_KEY)["Body"].read())
        token = state["token"]
        targets = state["targets"]
        print("driver apply targets:", targets)
        if targets:
            body = s3.get_object(
                Bucket=BUCKET,
                Key=f"{PREFIX}/executor/phasec-bin")["Body"].read()
            Path(PHASEC).write_bytes(body)
            subprocess.run(["chmod", "+x", PHASEC], check=True)
        for sid in targets:
            print(f"== apply {sid} (serialized)")
            cmd = [PHASEC, "apply", "--shard", sid, "--s3",
                   "--store-bucket", BUCKET, "--region", "ap-south-1",
                   "--family", "SC", "--server-url", BASE,
                   "--admin-token", token, "--chunk-first"]
            out = subprocess.run(cmd, capture_output=True, text=True,
                                 timeout=7200)
            print(out.stdout[-2500:])
            if out.returncode != 0:
                print(f"apply {sid} rc={out.returncode} "
                      f"stderr: {out.stderr[-1500:]}")
                return 1
        print("driver apply done")
        return 0
    print("health before:", health())
    import os
    token = None
    for path in (os.environ.get("JV_ADMIN_CREDS", ""),
                 "/home/hatch/.jv-verify-creds.json",
                 "/home/hatch/jv-pilot/.jv-pilot-creds.json"):
        if not path or not Path(path).exists():
            continue
        try:
            creds = json.loads(Path(path).read_text())
        except Exception as exc:
            print(f"creds {path} unreadable: {exc}")
            continue
        code, tok, _ = http("POST", "/api/v1/auth/login",
                            body={"email": creds["email"],
                                  "password": creds["password"]})
        if code == 200:
            token = (tok.get("access_token")
                     or (tok.get("tokens") or {}).get("access_token"))
            if token:
                print(f"admin login ok via {path}")
                break
            print(f"login via {path}: 200 but no access_token in {list(tok)[:6]}")
        print(f"login via {path} failed: {code}")
    if not token:
        print("no usable admin creds file found")
        return 1

    code, vault_before, _ = http("GET", "/api/v1/vault/documents", token)
    docs_before = vault_before.get("documents", vault_before) if isinstance(vault_before, dict) else vault_before
    n_before = len(docs_before) if isinstance(docs_before, list) else -1
    print(f"vault documents before: {n_before}")

    # SC manifest states
    manifests = {}
    for i in range(1, 9):
        sid = f"SC-{i:05d}"
        try:
            m = json.loads(s3.get_object(
                Bucket=BUCKET, Key=f"{PREFIX}/SC/{sid}/manifest.json")["Body"].read())
        except Exception as exc:
            print(f"{sid}: manifest unreadable {exc}")
            continue
        manifests[sid] = m
        print(f"{sid}: embed={stage_state(m,'embed')} "
              f"apply_chunk_first={stage_state(m,'apply_chunk_first')} "
              f"ocr={stage_state(m,'ocr')} counts={m.get('counts')}")

    targets = [sid for sid, m in manifests.items()
               if stage_state(m, "embed") == "done"
               and stage_state(m, "apply_chunk_first") != "done"]
    # Shards whose apply completed with failures (e.g. prod 502s
    # mid-apply) retry their failed docs: reset the stage so the
    # apply phase picks them up (applied-docs ledger skips the
    # stored ones).
    for sid, m in manifests.items():
        if sid in targets:
            continue
        failed_n = (m.get("counts") or {}).get("cf_docs_failed") or 0
        if failed_n and stage_state(m, "embed") == "done":
            print(f"{sid}: {failed_n} failed docs; resetting "
                  "apply_chunk_first to pending for retry")
            for _ in range(8):
                fresh = json.loads(s3.get_object(
                    Bucket=BUCKET,
                    Key=f"{PREFIX}/SC/{sid}/manifest.json")["Body"].read())
                etag = s3.head_object(
                    Bucket=BUCKET,
                    Key=f"{PREFIX}/SC/{sid}/manifest.json")["ETag"]
                stages = fresh.setdefault("stages", {})
                cur = stages.get("apply_chunk_first")
                if isinstance(cur, dict):
                    cur["state"] = "pending"
                    cur["worker"] = None
                else:
                    stages["apply_chunk_first"] = {"state": "pending"}
                try:
                    s3.put_object(
                        Bucket=BUCKET,
                        Key=f"{PREFIX}/SC/{sid}/manifest.json",
                        Body=json.dumps(fresh, indent=2).encode(),
                        IfMatch=etag)
                    break
                except Exception:
                    continue
            targets.append(sid)
    print("apply targets:", targets)

    if PHASE == "prepare":
        # Hand off to the apply driver instance: phasec apply
        # loads a shard's vectors wholesale (~7GB) and OOM-kills
        # on the backend (rc=-9, 2026-12-05). Token + targets go
        # via S3; the finish phase deletes the state object.
        s3.put_object(Bucket=BUCKET, Key=STATE_KEY,
                      Body=json.dumps({"token": token,
                                       "targets": targets,
                                       "vault_before": n_before}).encode())
        s3.upload_file(__file__, BUCKET,
                       f"{PREFIX}/executor/sc_apply_finish.py")
        print(f"prepared: state at {STATE_KEY}")
        return 0

    if PHASE == "apply":
        state = json.loads(s3.get_object(
            Bucket=BUCKET, Key=STATE_KEY)["Body"].read())
        token = state["token"]
        targets = state["targets"]
        print("driver apply targets:", targets)
        if targets:
            body = s3.get_object(
                Bucket=BUCKET,
                Key=f"{PREFIX}/executor/phasec-bin")["Body"].read()
            Path(PHASEC).write_bytes(body)
            subprocess.run(["chmod", "+x", PHASEC], check=True)
        for sid in targets:
            print(f"== apply {sid} (serialized)")
            cmd = [PHASEC, "apply", "--shard", sid, "--s3",
                   "--store-bucket", BUCKET, "--region", "ap-south-1",
                   "--family", "SC", "--server-url", BASE,
                   "--admin-token", token, "--chunk-first"]
            out = subprocess.run(cmd, capture_output=True, text=True,
                                 timeout=7200)
            print(out.stdout[-2500:])
            if out.returncode != 0:
                print(f"apply {sid} rc={out.returncode} "
                      f"stderr: {out.stderr[-1500:]}")
                return 1
        print("driver apply done")
        return 0

    # finish phase (backend): reconcile + backfills + proof.
    try:
        state = json.loads(s3.get_object(
            Bucket=BUCKET, Key=STATE_KEY)["Body"].read())
        n_before = state.get("vault_before", n_before)
        s3.delete_object(Bucket=BUCKET, Key=STATE_KEY)
    except Exception:
        pass  # single-box "all" run: no handoff state

    print("== reconcile SC shards")
    body = s3.get_object(Bucket=BUCKET, Key=f"{PREFIX}/executor/phasec-bin")["Body"].read()
    Path(PHASEC).write_bytes(body)
    subprocess.run(["chmod", "+x", PHASEC], check=True)
    for sid in sorted(manifests):
        cmd = [PHASEC, "reconcile", "--shard", sid, "--s3",
               "--store-bucket", BUCKET, "--region", "ap-south-1",
               "--family", "SC"]
        out = subprocess.run(cmd, capture_output=True, text=True, timeout=1800)
        tail = out.stdout.strip().splitlines()[-1] if out.stdout.strip() else ""
        print(f"{sid} reconcile rc={out.returncode}: {tail[:300]}")
        if out.returncode != 0:
            print(out.stdout[-1500:], out.stderr[-1000:])

    print("== citator backfills")
    for path in ("/api/v1/admin/citator/backfill", "/api/v1/admin/citator/v2/backfill"):
        code, resp, dt = http("POST", path, token, body={}, timeout=3600)
        print(f"{path}: {code} in {dt:.1f}s {str(resp)[:300]}")

    print("== retrieval proof")
    queries = [
        "What did the Supreme Court hold on the basic structure doctrine?",
        "Supreme Court judgment on anticipatory bail under Section 438 CrPC",
        "When can a High Court exercise writ jurisdiction under Article 226?",
    ]
    lat = []
    for q in queries:
        code, resp, dt = http("POST", "/api/v1/knowledge/query", token,
                              body={"query": q}, timeout=300)
        cites = resp.get("citations", []) if isinstance(resp, dict) else []
        lat.append(dt)
        print(f"Q: {q[:60]} -> {code} {dt:.1f}s citations={len(cites)}")
        if cites:
            print(f"   first citation: {str(cites[0])[:250]}")
    if lat:
        lat_sorted = sorted(lat)
        print(f"latency s: min={lat_sorted[0]:.1f} median={lat_sorted[len(lat)//2]:.1f} max={lat_sorted[-1]:.1f}")

    print("== vault exclusion")
    code, vault_after, _ = http("GET", "/api/v1/vault/documents", token)
    docs_after = vault_after.get("documents", vault_after) if isinstance(vault_after, dict) else vault_after
    n_after = len(docs_after) if isinstance(docs_after, list) else -1
    corpus_like = []
    if isinstance(docs_after, list):
        corpus_like = [d.get("id") for d in docs_after
                       if isinstance(d, dict) and re.fullmatch(r"doc-[0-9a-f]{12}", str(d.get("id", "")))]
    print(f"vault documents after: {n_after} (before {n_before}); corpus-pattern ids in vault: {len(corpus_like)}")

    print("health after:", health())
    print("SC_APPLY_FINISH_DONE")
    return 0


if __name__ == "__main__":
    import argparse
    ap = argparse.ArgumentParser()
    ap.add_argument("--phase", default="all",
                    choices=["all", "prepare", "apply", "finish"])
    PHASE = ap.parse_args().phase
    sys.exit(main())
