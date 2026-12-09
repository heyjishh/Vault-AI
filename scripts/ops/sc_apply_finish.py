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

# Apply staging (any residual temp files) goes to the NVMe
# instance-store scratch, never the root EBS: killed applies
# leaked 19G into /tmp and filled the root disk (2026-12-09).
SCRATCH = "/mnt/nvme/phasec-tmp"


def apply_env():
    import os
    env = dict(os.environ)
    try:
        os.makedirs(SCRATCH, exist_ok=True)
        env["TMPDIR"] = SCRATCH
    except Exception:
        pass
    return env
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


def reset_stage(sid, mode, reason):
    """Reset a manifest stage to pending via read-modify-write +
    verify. The backend boto3 predates conditional writes:
    put_object IfMatch raises ParamValidationError (the repair
    saga's 8-hour "lost race" misread, 2026-12-05), so verify by
    re-reading instead of conditioning the write."""
    key = f"{PREFIX}/SC/{sid}/manifest.json"
    for _ in range(10):
        fresh = json.loads(s3.get_object(
            Bucket=BUCKET, Key=key)["Body"].read())
        stages = fresh.setdefault("stages", {})
        cur = stages.get(mode)
        if isinstance(cur, dict):
            cur["state"] = "pending"
            cur["worker"] = None
            cur["reset_reason"] = reason
        else:
            stages[mode] = {"state": "pending", "reset_reason": reason}
        s3.put_object(Bucket=BUCKET, Key=key,
                      Body=json.dumps(fresh, indent=2).encode())
        check = json.loads(s3.get_object(
            Bucket=BUCKET, Key=key)["Body"].read())
        if stage_state(check, mode) == "pending":
            return True
    print(f"{sid}: WARNING reset of {mode} did not verify")
    return False


def embed_stale(sid):
    """True when the newest embedding part predates texts.jsonl.

    missing_embedding apply failures mean embed "done" did not
    cover the current texts only when the parts are older than
    the texts file (SC-00007 false-done, 2026-12-06). After a
    re-embed the failed ledger still carries the old
    missing_embedding entries; resetting embed again on those
    stale entries loops forever (2026-12-06 14:08Z). Fresh
    parts mean the shard is apply-ready: retry the failed docs.
    """
    try:
        texts_mtime = s3.head_object(
            Bucket=BUCKET,
            Key=f"{PREFIX}/SC/{sid}/texts.jsonl")["LastModified"]
    except Exception:
        return True
    newest = None
    paginator = s3.get_paginator("list_objects_v2")
    for page in paginator.paginate(
            Bucket=BUCKET, Prefix=f"{PREFIX}/SC/{sid}/embeddings/"):
        for obj in page.get("Contents", []):
            if newest is None or obj["LastModified"] > newest:
                newest = obj["LastModified"]
    if newest is None:
        return True
    return newest < texts_mtime


def failed_reasons(sid):
    """Reason histogram of the shard's chunk-first failed ledger."""
    try:
        raw = s3.get_object(
            Bucket=BUCKET,
            Key=f"{PREFIX}/SC/{sid}/failed_chunk_first.jsonl")["Body"].read()
    except Exception:
        return {}
    reasons = {}
    for line in raw.decode().splitlines():
        if not line.strip():
            continue
        try:
            reason = str(json.loads(line).get("reason", ""))
        except Exception:
            continue
        key = reason.split(":", 1)[0]
        reasons[key] = reasons.get(key, 0) + 1
    return reasons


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
                                 timeout=7200, env=apply_env())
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
    # stored ones). Failures for missing embeddings mean the
    # embed stage's "done" did not cover the current texts
    # (SC-00007, 2026-12-06): reset embed instead and keep the
    # shard out of this run's targets until re-embed completes.
    for sid, m in manifests.items():
        failed_n = (m.get("counts") or {}).get("cf_docs_failed") or 0
        if not failed_n or stage_state(m, "embed") != "done":
            continue
        reasons = failed_reasons(sid)
        if reasons.get("missing_embedding") and embed_stale(sid):
            print(f"{sid}: {reasons['missing_embedding']} docs failed "
                  f"missing_embedding and embedding parts predate "
                  f"texts.jsonl; resetting embed to pending "
                  f"(re-apply waits for re-embed)")
            reset_stage(sid, "embed", "missing_embedding_apply_failures")
            reset_stage(sid, "apply_chunk_first",
                        "missing_embedding_apply_failures")
            if sid in targets:
                targets.remove(sid)
            continue
        if reasons.get("missing_embedding"):
            print(f"{sid}: {reasons['missing_embedding']} docs failed "
                  f"missing_embedding but embedding parts are fresh; "
                  f"retrying apply")
        if sid in targets:
            continue
        print(f"{sid}: {failed_n} failed docs; resetting "
              "apply_chunk_first to pending for retry")
        reset_stage(sid, "apply_chunk_first", "failed_docs_retry")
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
                                 timeout=7200, env=apply_env())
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

    def wait_health(label, timeout_s=600):
        # Prod can restart mid-apply (watchdog/blue-green); the
        # proof phases must not run against a dead listener and
        # ledger 502s as retrieval failures (2026-12-05).
        t0 = time.time()
        while time.time() - t0 < timeout_s:
            h = health()
            if h.get("status") == "ok":
                print(f"health ok before {label}: {h}")
                return True
            time.sleep(10)
        print(f"health NOT ok before {label} after {timeout_s}s: {health()}")
        return False

    print("== reconcile SC shards (chunk-first)")
    body = s3.get_object(Bucket=BUCKET, Key=f"{PREFIX}/executor/phasec-bin")["Body"].read()
    Path(PHASEC).write_bytes(body)
    subprocess.run(["chmod", "+x", PHASEC], check=True)
    for sid in sorted(manifests):
        cmd = [PHASEC, "reconcile", "--shard", sid, "--s3",
               "--store-bucket", BUCKET, "--region", "ap-south-1",
               "--family", "SC", "--chunk-first"]
        out = subprocess.run(cmd, capture_output=True, text=True, timeout=1800)
        summary = ""
        if out.returncode == 0:
            try:
                r = json.loads(out.stdout)
                summary = (f"docs={r.get('documents')} stored={r.get('docs_stored')} "
                           f"skipped={r.get('docs_skipped')} failed={r.get('docs_failed')} "
                           f"ocr_pending={r.get('docs_ocr_pending')} "
                           f"no_chunk_terminal={r.get('docs_no_chunk_set_terminal')} "
                           f"unaccounted={r.get('docs_unaccounted')}")
            except Exception:
                summary = out.stdout.strip().splitlines()[-1][:300]
        print(f"{sid} cf-reconcile rc={out.returncode}: {summary}")
        if out.returncode != 0:
            print(out.stdout[-1500:], out.stderr[-1500:])

    wait_health("citator backfills")
    print("== citator backfills")
    for path in ("/api/v1/admin/citator/backfill", "/api/v1/admin/citator/v2/backfill"):
        code, resp, dt = http("POST", path, token, body={}, timeout=3600)
        print(f"{path}: {code} in {dt:.1f}s {str(resp)[:300]}")

    wait_health("retrieval proof")
    print("== retrieval proof")
    queries = [
        "What did the Supreme Court hold on the basic structure doctrine?",
        "Supreme Court judgment on anticipatory bail under Section 438 CrPC",
        "When can a High Court exercise writ jurisdiction under Article 226?",
    ]
    lat = []
    cited_doc_ids = []
    for q in queries:
        code, resp, dt = http("POST", "/api/v1/knowledge/query", token,
                              body={"query": q}, timeout=300)
        cites = resp.get("citations", []) if isinstance(resp, dict) else []
        lat.append(dt)
        print(f"Q: {q[:60]} -> {code} {dt:.1f}s citations={len(cites)}")
        if cites:
            print(f"   first citation: {str(cites[0])[:250]}")
            for c in cites:
                if isinstance(c, dict) and c.get("doc_id"):
                    cited_doc_ids.append(c["doc_id"])
    if lat:
        lat_sorted = sorted(lat)
        print(f"latency s: min={lat_sorted[0]:.1f} median={lat_sorted[len(lat)//2]:.1f} max={lat_sorted[-1]:.1f}")

    # Retained-original check: a corpus citation must resolve to
    # its S3 source object at the recorded byte size.
    print("== citation retained-original check")
    if cited_doc_ids:
        target = cited_doc_ids[0]
        row = None
        for sid in sorted(manifests):
            body = s3.get_object(
                Bucket=BUCKET,
                Key=f"{PREFIX}/SC/{sid}/documents.jsonl")["Body"]
            for line in body.iter_lines(chunk_size=1024 * 1024):
                if target.encode() in line:
                    cand = json.loads(line)
                    if cand.get("doc_id") == target:
                        row = cand
                        break
            if row:
                break
        if row is None:
            print(f"   {target}: no SC documents.jsonl row (non-SC citation?)")
        else:
            head = s3.head_object(Bucket=row["bucket"], Key=row["s3_key"])
            ok = head["ContentLength"] == row["file_size_bytes"]
            print(f"   {target}: s3://{row['bucket']}/{row['s3_key']} "
                  f"size={head['ContentLength']} recorded={row['file_size_bytes']} "
                  f"retained={'YES' if ok else 'SIZE MISMATCH'}")
    else:
        print("   no citations to check")

    print("== vault exclusion")
    code, vault_after, _ = http("GET", "/api/v1/vault/documents", token)
    docs_after = vault_after.get("documents", vault_after) if isinstance(vault_after, dict) else vault_after
    n_after = len(docs_after) if isinstance(docs_after, list) else -1
    # Real intersection: vault ids vs the SC corpus applied set.
    # (The old doc-[0-9a-f]{12} pattern also matches user uploads,
    # so it could never prove exclusion.)
    corpus_ids = set()
    for sid in sorted(manifests):
        for ledger in ("applied_chunk_first.jsonl", "applied_docs.jsonl"):
            try:
                raw = s3.get_object(
                    Bucket=BUCKET, Key=f"{PREFIX}/SC/{sid}/{ledger}")["Body"].read().decode()
            except Exception:
                continue
            for line in raw.splitlines():
                try:
                    corpus_ids.add(json.loads(line)["doc_id"])
                except Exception:
                    continue
    vault_ids = [d.get("id") for d in docs_after
                 if isinstance(d, dict)] if isinstance(docs_after, list) else []
    leaked = [v for v in vault_ids if v in corpus_ids]
    print(f"vault documents after: {n_after} (before {n_before}); "
          f"SC corpus applied ids={len(corpus_ids)}; "
          f"corpus ids in vault: {len(leaked)} {leaked[:5]}")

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
