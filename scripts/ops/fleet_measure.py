#!/usr/bin/env python3
"""Live fleet + prod measurement (runs on the backend box).

Reads S3 fleet-util samples (60s cadence), worker heartbeats,
SC shard manifests and the spend ledger via the instance role,
plus local prod/SereneDB state. Prints a compact receipt.
Read-only: no writes anywhere.
"""
import json
import statistics
import subprocess
import sys
import time
from collections import defaultdict

import boto3

BUCKET = "indian-tribunal-judgments-lex-149"
PREFIX = "_bootstrap/jv-phasec"
WINDOW_S = 900  # 15 min of 60s samples
GUARD = {"ocr": (1400, 1260), "embed": (1200, 1080)}

s3 = boto3.client("s3", region_name="ap-south-1")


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


def sh(cmd):
    try:
        return subprocess.run(cmd, shell=True, capture_output=True,
                              text=True, timeout=30).stdout.strip()
    except Exception as exc:
        return f"<{exc}>"


def main():
    now = time.time()
    print(f"== fleet measure {time.strftime('%FT%TZ', time.gmtime(now))} ==")

    # ---- GPU utilization per worker (window means) ----
    per_inst = {}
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
        fresh = [r for r in rows if now - r.get("ts", 0) <= WINDOW_S
                 and "gpu_util_pct" in r]
        if not fresh:
            continue
        inst = fresh[-1].get("instance_id") or key.rsplit("/", 1)[-1][:-6]
        per_inst[inst] = {
            "mode": fresh[-1].get("mode"),
            "shard": fresh[-1].get("shard"),
            "gpu_mean": statistics.mean(r["gpu_util_pct"] for r in fresh),
            "gpu_min": min(r["gpu_util_pct"] for r in fresh),
            "vram_mib": fresh[-1].get("mem_used_mib"),
            "vram_total": fresh[-1].get("mem_total_mib"),
            "cpu": fresh[-1].get("host_cpu_pct"),
            "ram_mib": fresh[-1].get("host_ram_used_mib"),
            "samples": len(fresh),
            "age_s": int(now - fresh[-1]["ts"]),
        }

    by_mode = defaultdict(list)
    for inst, d in per_inst.items():
        by_mode[d["mode"] or "?"].append((inst, d))
    for mode in sorted(by_mode):
        items = by_mode[mode]
        means = sorted(d["gpu_mean"] for _, d in items)
        below90 = [i for i, d in items if d["gpu_mean"] < 90]
        zero = [i for i, d in items if d["gpu_mean"] < 1]
        print(f"\n-- {mode}: workers={len(items)} gpu% min={means[0]:.0f} "
              f"median={statistics.median(means):.0f} max={means[-1]:.0f} "
              f"below90={len(below90)} at0={len(zero)}")
        for inst, d in sorted(items, key=lambda kv: kv[1]["gpu_mean"]):
            if d["gpu_mean"] < 90:
                print(f"   LOW {inst} gpu_mean={d['gpu_mean']:.0f}% "
                      f"gpu_min={d['gpu_min']:.0f}% shard={d['shard']} "
                      f"cpu={d['cpu']}% vram={d['vram_mib']}/{d['vram_total']}MiB "
                      f"samples={d['samples']} age={d['age_s']}s")
    if not per_inst:
        print("\n-- no fresh fleet-util samples in window")

    # ---- heartbeats ----
    hb = list_keys(f"{PREFIX}/fleet-workers/")
    print(f"\n-- heartbeat files: {len(hb)}")

    # ---- diagnose idle workers: heartbeat state + setup log ----
    idle = [(inst, d) for inst, d in per_inst.items()
            if d["gpu_mean"] < 5]
    if idle:
        print(f"\n-- idle worker diagnosis ({len(idle)} workers <5% GPU):")
        for inst, d in sorted(idle)[:12]:
            hb_raw = get_text(f"{PREFIX}/fleet-workers/{inst}.json")
            state = "?"
            if hb_raw:
                try:
                    h = json.loads(hb_raw)
                    state = (f"state={h.get('state')} shard={h.get('shard')} "
                             f"mode={h.get('mode')} session={h.get('session_id')}")
                except Exception:
                    state = hb_raw[:160]
            print(f"   {inst} [{d['mode']}] {state}")
            setup = get_text(f"{PREFIX}/fleet-workers/{inst}.setup.log")
            if setup:
                tail = " | ".join(setup.strip().splitlines()[-3:])
                print(f"      setup.log tail: {tail[:300]}")
            runner = get_text(f"{PREFIX}/fleet-workers/{inst}.runner.log")
            if runner:
                tail = " | ".join(runner.strip().splitlines()[-4:])
                print(f"      runner.log tail: {tail[:400]}")
            else:
                print("      runner.log: <none>")
            exit_raw = get_text(f"{PREFIX}/fleet-workers/{inst}.exit.json")
            if exit_raw:
                print(f"      exit.json: {exit_raw[:300]}")

    # ---- spend ledger ----
    ledger = get_text(f"{PREFIX}/spend_ledger.jsonl") or ""
    spend = defaultdict(float)
    last_ts = 0
    for line in ledger.splitlines():
        try:
            r = json.loads(line)
        except Exception:
            continue
        spend[r.get("mode", "?")] += float(r.get("cost_usd", 0) or 0)
        ts = r.get("ts", 0)
        if isinstance(ts, (int, float)):
            last_ts = max(last_ts, float(ts))
        elif isinstance(ts, str):
            try:
                from datetime import datetime
                last_ts = max(last_ts, datetime.fromisoformat(ts).timestamp())
            except Exception:
                pass
    print("\n-- spend (ledger, lags live burn):")
    for mode, usd in sorted(spend.items()):
        cap, halt = GUARD.get(mode, (None, None))
        extra = f" line=${cap} halt=${halt} headroom=${halt - usd:.0f}" if cap else ""
        print(f"   {mode}: ${usd:.2f}{extra}")
    if last_ts:
        print(f"   ledger last row age: {int(now - last_ts)}s")

    # ---- SC shard states ----
    print("\n-- SC shards:")
    for key in sorted(list_keys(f"{PREFIX}/SC/")):
        if not key.endswith("manifest.json"):
            continue
        text = get_text(key)
        if not text:
            continue
        m = json.loads(text)
        stages = m.get("stages", {})
        counts = m.get("counts", {})
        st = " ".join(f"{k}={v.get('state') if isinstance(v, dict) else v}"
                      for k, v in sorted(stages.items()))
        print(f"   {m.get('shard_id')}: {st} counts={counts}")

    # Failed-ledger reasons for SC-00007 (216 docs failed twice).
    failed_raw = get_text(f"{PREFIX}/SC/SC-00007/failed_chunk_first.jsonl")
    if failed_raw:
        from collections import Counter
        reasons = Counter()
        examples = []
        for line in failed_raw.splitlines():
            try:
                row = json.loads(line)
            except Exception:
                continue
            reasons[str(row.get("reason", ""))[:60]] += 1
            if len(examples) < 3:
                examples.append(row)
        print(f"\n-- SC-00007 failed ledger: {dict(reasons)}")
        for ex in examples:
            print(f"   {str(ex)[:220]}")

    # ---- prod / backend ----
    print("\n-- backend:")
    print("live-port:", sh("cat /tmp/jv-prod-live-port 2>/dev/null"))
    print("bluegreen-state:", sh("cat /tmp/jv-deploy-bluegreen.state 2>/dev/null") or "<none>")
    print("health:", sh("curl -s -m 15 http://127.0.0.1:$(cat /tmp/jv-prod-live-port 2>/dev/null || echo 3000)/health"))
    print("prod:", sh("ps -o pid,etimes,rss,args -C legal-rag-server 2>/dev/null | head -4"))
    print("serened:", sh("ps -o pid,etimes,rss,args -C serened 2>/dev/null | head -3"))
    print("mem:", sh("free -m | head -2"))
    print("serenedb-unit:", sh("systemctl show serenedb -p MemoryMax -p MemoryCurrent --value 2>/dev/null | tr '\\n' ' '"))
    print("sidecars:", sh("ps -o pid,rss,args -C python3 2>/dev/null | grep -E 'embed|rerank' | head -4; pgrep -af 'embed|rerank' | head -4"))
    print("oom:", sh("dmesg 2>/dev/null | grep -iE 'oom|killed process' | tail -5") or "<none/unreadable>")
    print("git:", sh("cd /home/hatch/workspace/legal-rag && git rev-parse --short HEAD"))
    for name in ("fleet-supervisor", "embed-supervisor"):
        print(f"{name} tail:", sh(f"tail -6 /home/hatch/{name}-20261203.log 2>/dev/null"))
        print(f"{name} launch-failures(2h):", sh(f"grep -cE 'InsufficientInstanceCapacity|launch.*fail|MaxSpotInstanceCountExceeded' /home/hatch/{name}-20261203.log 2>/dev/null"))
    print("supervisor procs:", sh("pgrep -af 'fleet_supervisor|embed_supervisor|orchestrator' | head -5"))


if __name__ == "__main__":
    sys.exit(main())
