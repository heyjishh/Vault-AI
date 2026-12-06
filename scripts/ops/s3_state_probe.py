#!/usr/bin/env python3
"""Runner-side S3 state probe (no backend SSM needed).

Reads the phasec spend ledger, shard manifests and fleet-util
samples straight from S3 with whatever credentials the caller
holds (GitHub OIDC deploy role on the runner). Read-only.
Companion to fleet_measure.py, which additionally reads local
prod/SereneDB state on the backend box.
"""
import json
import statistics
import sys
import time
from collections import Counter, defaultdict

import boto3

BUCKET = "indian-tribunal-judgments-lex-149"
PREFIX = "_bootstrap/jv-phasec"
WINDOW_S = 900
GUARD = {"ocr": (2200, 1980), "embed": (2450, 2205)}
FAMILIES = ["SC", "Acts", "Trib", "HC"]

s3 = boto3.client("s3", region_name="ap-south-1")


def get_text(key):
    try:
        return s3.get_object(Bucket=BUCKET, Key=key)["Body"].read().decode()
    except Exception as exc:
        print(f"   <get {key} failed: {exc}>")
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
    now = time.time()
    print(f"== s3 state probe {time.strftime('%FT%TZ', time.gmtime(now))} ==")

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

    # ---- fleet-util workers ----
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
            "age_s": int(now - fresh[-1]["ts"]),
        }
    by_mode = defaultdict(list)
    for inst, d in per_inst.items():
        by_mode[d["mode"] or "?"].append((inst, d))
    print("\n-- workers (fleet-util, 15m window):")
    if not per_inst:
        print("   <no fresh samples>")
    for mode in sorted(by_mode):
        items = by_mode[mode]
        means = sorted(d["gpu_mean"] for _, d in items)
        zero = [i for i, d in items if d["gpu_mean"] < 1]
        print(f"   {mode}: workers={len(items)} gpu% min={means[0]:.0f} "
              f"median={statistics.median(means):.0f} max={means[-1]:.0f} at0={len(zero)}")
        for inst, d in sorted(items, key=lambda kv: kv[1]["gpu_mean"]):
            print(f"      {inst} gpu_mean={d['gpu_mean']:.0f}% gpu_min={d['gpu_min']:.0f}% "
                  f"shard={d['shard']} cpu={d['cpu']}% vram={d['vram_mib']}/{d['vram_total']}MiB "
                  f"ram={d['ram_mib']}MiB age={d['age_s']}s")

    # ---- shard stage census per family ----
    print("\n-- shard stage census:")
    sc7 = None
    for fam in FAMILIES:
        stage_counts = defaultdict(Counter)
        n_shards = 0
        for key in sorted(list_keys(f"{PREFIX}/{fam}/")):
            if not key.endswith("/manifest.json"):
                continue
            text = get_text(key)
            if not text:
                continue
            try:
                m = json.loads(text)
            except Exception:
                continue
            n_shards += 1
            for stage, v in (m.get("stages") or {}).items():
                state = v.get("state") if isinstance(v, dict) else v
                stage_counts[stage][str(state)] += 1
            if m.get("shard_id") == "SC-00007":
                sc7 = m
        print(f"   {fam}: shards={n_shards}")
        for stage in sorted(stage_counts):
            print(f"      {stage}: {dict(stage_counts[stage])}")

    # ---- SC shards detail ----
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
    if sc7:
        print(f"\n   SC-00007 ocr stage detail: {sc7.get('stages', {}).get('ocr')}")
        print(f"   SC-00007 embed stage detail: {sc7.get('stages', {}).get('embed')}")
        parts = list_keys(f"{PREFIX}/SC/SC-00007/embeddings/")
        print(f"   SC-00007 embedding parts: {len(parts)}")

    # ---- false-done six embed shards ----
    print("\n-- false-done six (embed stage):")
    for shard in ["Acts/Acts-00007", "Acts/Acts-00008", "Acts/Acts-00009",
                  "Trib/Trib-00004", "Trib/Trib-00009", "Trib/Trib-00013"]:
        text = get_text(f"{PREFIX}/{shard}/manifest.json")
        if not text:
            print(f"   {shard}: <no manifest>")
            continue
        m = json.loads(text)
        print(f"   {shard}: embed={m.get('stages', {}).get('embed')}")


if __name__ == "__main__":
    sys.exit(main())
