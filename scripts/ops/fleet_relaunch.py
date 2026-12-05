#!/usr/bin/env python3
"""Fleet relaunch (runs on the backend box as root via SSM).

1. Build phasec-bin from current main.
2. Stage executor + phasec-bin to S3 (workers download at boot;
   supervisors read the repo checkout after restart).
3. Delete /tmp/phasec so the supervisor re-downloads the binary.
4. Restart both supervisors.
5. Terminate: wedged OCR workers (GPU ~0 over 15 min or stale
   sampler) and all embed workers (relaunch on the async-writer
   executor). Supervisors launch replacements; shard claims are
   reclaimed by the stale-heartbeat reaper.
6. Stranded-doc repair dry-run (report only; --apply is a
   separate reviewed step).

Usage: fleet_relaunch.py [--repair-apply]
"""
import json
import statistics
import subprocess
import sys
import time
from pathlib import Path

import boto3

BUCKET = "indian-tribunal-judgments-lex-149"
PREFIX = "_bootstrap/jv-phasec"
REPO = Path("/home/hatch/workspace/legal-rag")
EXECUTOR = REPO / "tools/phasec/executor"

s3 = boto3.client("s3", region_name="ap-south-1")


def sh(cmd, **kw):
    print(f"$ {cmd}", flush=True)
    return subprocess.run(cmd, shell=True, text=True, **kw)


def get_text(key):
    try:
        return s3.get_object(Bucket=BUCKET, Key=key)["Body"].read().decode()
    except Exception:
        return None


def list_keys(prefix):
    keys, token = [], None
    while True:
        kw = {"Bucket": BUCKET, "Prefix": prefix}
        if token:
            kw["ContinuationToken"] = token
        resp = s3.list_objects_v2(**kw)
        keys += [o["Key"] for o in resp.get("Contents", [])]
        if not resp.get("IsTruncated"):
            return keys
        token = resp["NextContinuationToken"]


def main():
    repair_apply = "--repair-apply" in sys.argv
    sh("su hatch -c 'cd /home/hatch/workspace/legal-rag && git fetch origin main && git merge --ff-only origin/main'",
       check=True)
    print("HEAD:", sh("su hatch -c 'cd /home/hatch/workspace/legal-rag && git rev-parse --short HEAD'",
                      capture_output=True).stdout.strip())

    print("== build phasec-bin")
    sh("su hatch -c 'cd /home/hatch/workspace/legal-rag/tools/phasec/phasec-bin "
       "&& ~/.cargo/bin/cargo build --release 2>&1 | tail -3'", check=True)
    binary = REPO / "tools/phasec/phasec-bin/target/release/phasec"
    print(f"binary: {binary.stat().st_size} bytes")

    print("== stage executor + phasec-bin")
    for name in ("shard_runner.py", "fleet_worker.py", "guard.py", "setup.sh"):
        s3.put_object(Bucket=BUCKET, Key=f"{PREFIX}/executor/{name}",
                      Body=(EXECUTOR / name).read_bytes())
        print(f"staged {name}")
    s3.put_object(Bucket=BUCKET, Key=f"{PREFIX}/executor/phasec-bin",
                  Body=binary.read_bytes())
    print("staged phasec-bin")
    sh("rm -f /tmp/phasec")

    print("== stage bge-m3 weights (S3, pinned revision)")
    weights_key = f"{PREFIX}/models/bge-m3-5617a9f/config.json"
    try:
        s3.head_object(Bucket=BUCKET, Key=weights_key)
        print("weights already staged")
    except Exception:
        snap = Path("/home/hatch/.cache/huggingface/hub/"
                    "models--BAAI--bge-m3/snapshots/"
                    "5617a9f61b028005a4858fdac845db406aefb181")
        if not (snap / "config.json").exists():
            print(f"WARNING: backend snapshot missing at {snap}; "
                  "workers fall back to HF download")
        else:
            # No aws CLI on the backend: upload via boto3,
            # resolving HF snapshot symlinks to blob content.
            n = 0
            for path in sorted(snap.rglob("*")):
                if path.is_dir():
                    continue
                rel = path.relative_to(snap)
                s3.upload_file(str(path.resolve()), BUCKET,
                               f"{PREFIX}/models/bge-m3-5617a9f/{rel}")
                n += 1
            print(f"weights staged from backend HF cache ({n} files)")

    print("== restart supervisors")
    units = sh("systemctl list-units --no-legend | grep -iE 'fleet-supervisor|embed-supervisor' | awk '{print $1}'",
               capture_output=True).stdout.split()
    print("supervisor units:", units)
    for unit in units:
        sh(f"systemctl restart {unit}")
    time.sleep(20)
    for unit in units:
        state = sh(f"systemctl is-active {unit}", capture_output=True).stdout.strip()
        print(f"{unit}: {state}")

    print("== terminate wedged OCR + all embed workers")
    now = time.time()
    regions = {}
    for key in list_keys(f"{PREFIX}/fleet-workers/"):
        if not key.endswith(".json") or key.endswith(".exit.json"):
            continue
        text = get_text(key)
        if not text:
            continue
        try:
            hb = json.loads(text)
        except Exception:
            continue
        az = hb.get("az") or ""
        if az:
            regions[hb.get("instance_id")] = az[:-1]

    targets = {}
    for key in list_keys(f"{PREFIX}/fleet-util/"):
        text = get_text(key)
        if not text:
            continue
        rows = []
        for line in text.splitlines()[-40:]:
            try:
                rows.append(json.loads(line))
            except Exception:
                pass
        fresh = [r for r in rows if now - r.get("ts", 0) <= 900
                 and "gpu_util_pct" in r]
        if not fresh:
            continue
        inst = fresh[-1].get("instance_id")
        mode = fresh[-1].get("mode")
        mean = statistics.mean(r["gpu_util_pct"] for r in fresh)
        age = now - fresh[-1]["ts"]
        if mode == "embed":
            targets[inst] = f"embed relaunch (gpu_mean={mean:.0f}%)"
        elif mode == "ocr" and (mean < 5 or age > 300):
            targets[inst] = f"wedged ocr (gpu_mean={mean:.0f}% age={int(age)}s shard={fresh[-1].get('shard')})"

    by_region = {}
    for inst, why in sorted(targets.items()):
        region = regions.get(inst, "ap-south-1")
        by_region.setdefault(region, []).append(inst)
        print(f"terminate {inst} [{region}]: {why}")
    for region, ids in by_region.items():
        ec2 = boto3.client("ec2", region_name=region)
        try:
            ec2.terminate_instances(InstanceIds=ids)
            print(f"terminated {len(ids)} in {region}")
        except Exception as exc:
            print(f"terminate in {region} failed: {exc}")
            for inst in ids:
                try:
                    ec2.terminate_instances(InstanceIds=[inst])
                    print(f"terminated {inst}")
                except Exception as exc2:
                    print(f"terminate {inst} failed: {exc2}")

    print("== stranded repair", "--apply" if repair_apply else "(dry-run)")
    cmd = "python3 scripts/ops/phasec_stranded_repair.py" + (" --apply" if repair_apply else "")
    out = sh(f"su hatch -c 'cd /home/hatch/workspace/legal-rag && {cmd}'",
             capture_output=True)
    print(out.stdout[-4000:])
    if out.returncode != 0:
        print("repair stderr:", out.stderr[-2000:])
    print("RELAUNCH_DONE")


if __name__ == "__main__":
    main()
