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
GUARD = {"ocr": (2200, 1980), "embed": (2450, 2205)}

s3 = boto3.client("s3", region_name="ap-south-1")


def get_text(key):
    try:
        return s3.get_object(Bucket=BUCKET, Key=key)["Body"].read().decode()
    except Exception:
        return None


def head_size(key):
    try:
        return s3.head_object(Bucket=BUCKET, Key=key)["ContentLength"]
    except Exception:
        return None


def stream_lines(key):
    """Yield raw lines of an S3 object without loading it whole."""
    try:
        body = s3.get_object(Bucket=BUCKET, Key=key)["Body"]
    except Exception:
        return
    for line in body.iter_lines(chunk_size=1024 * 1024):
        yield line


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

    # ---- SC-00007 early state (SSM output truncates ~24KB;
    # the full SC section below can fall off the end) ----
    m7_raw = get_text(f"{PREFIX}/SC/SC-00007/manifest.json")
    if m7_raw:
        try:
            m7 = json.loads(m7_raw)
            st7 = " ".join(
                f"{k}={v.get('state') if isinstance(v, dict) else v}"
                for k, v in sorted(m7.get("stages", {}).items()))
            c7 = m7.get("counts", {})
            print(f"\n-- SC-00007 early: {st7} "
                  f"chunks_total={c7.get('chunks_total')} "
                  f"ocr_resolved={c7.get('ocr_resolved')} "
                  f"second_pass={c7.get('ocr_second_pass_runs')} "
                  f"cf_failed={c7.get('cf_docs_failed')}")
        except Exception as exc:
            print(f"\n-- SC-00007 early: unreadable ({exc})")

    # ---- diagnose idle workers: heartbeat state + setup log ----
    idle = [(inst, d) for inst, d in per_inst.items()
            if d["gpu_mean"] < 5]
    if idle:
        print(f"\n-- idle worker diagnosis ({len(idle)} workers <5% GPU):")
        for inst, d in sorted(idle)[:6]:
            hb_raw = get_text(f"{PREFIX}/fleet-workers/{inst}.json")
            state = "?"
            if hb_raw:
                try:
                    h = json.loads(hb_raw)
                    hb_age = int(now - float(h.get("ts", now)))
                    state = (f"state={h.get('state')} shard={h.get('shard')} "
                             f"mode={h.get('mode')} itype={h.get('itype')} "
                             f"az={h.get('az')} hb_age={hb_age}s "
                             f"util_age={d['age_s']}s samples={d['samples']}")
                except Exception:
                    state = hb_raw[:160]
            print(f"   {inst} [{d['mode']}] {state}")
            setup = get_text(f"{PREFIX}/fleet-workers/{inst}.setup.log")
            if setup:
                tail = " | ".join(setup.strip().splitlines()[-3:])
                print(f"      setup.log tail: {tail[:300]}")
            runner = get_text(f"{PREFIX}/fleet-workers/{inst}.runner.log")
            if runner:
                tail = " | ".join(runner.strip().splitlines()[-10:])
                print(f"      runner.log tail: {tail[:300]}")
            else:
                print("      runner.log: <none>")
            exit_raw = get_text(f"{PREFIX}/fleet-workers/{inst}.exit.json")
            if exit_raw:
                print(f"      exit.json: {exit_raw[:300]}")
            shard = d.get("shard")
            if shard:
                for fname in ("progress.json", "heartbeat.json"):
                    raw = get_text(f"{PREFIX}/{shard}/{fname}")
                    if raw:
                        print(f"      shard {fname}: {raw[:320]}")
                if d["mode"] == "embed":
                    ts = head_size(f"{PREFIX}/{shard}/texts.jsonl")
                    aux = head_size(f"{PREFIX}/{shard}/aux_texts.jsonl")
                    parts = list_keys(f"{PREFIX}/{shard}/embeddings/")
                    print(f"      shard inputs: texts.jsonl="
                          f"{(ts or 0) / 1e6:.0f}MB aux="
                          f"{(aux or 0) / 1e6:.0f}MB embed_parts={len(parts)}")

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
        if m.get("shard_id") == "SC-00007":
            print(f"   SC-00007 ocr stage detail: {stages.get('ocr')}")
            print(f"   SC-00007 embed stage detail: {stages.get('embed')}")

    # Failed-ledger reasons for SC-00007 (216 docs failed twice),
    # plus a per-doc payload diagnostic mirroring the server's
    # plan_prepared validation (the bare http_400 hid which rule
    # rejected them; post_payload now records the message too).
    failed_raw = get_text(f"{PREFIX}/SC/SC-00007/failed_chunk_first.jsonl")
    if failed_raw:
        from collections import Counter
        reasons = Counter()
        failed_ids = []
        for line in failed_raw.splitlines():
            try:
                row = json.loads(line)
            except Exception:
                continue
            reasons[str(row.get("reason", ""))[:80]] += 1
            if row.get("doc_id") and row["doc_id"] not in failed_ids:
                failed_ids.append(row["doc_id"])
        print(f"\n-- SC-00007 failed ledger: {dict(reasons)}")
        queue_raw = get_text(f"{PREFIX}/SC/SC-00007/ocr_queue.jsonl") or ""
        queue_ids = set()
        for line in queue_raw.splitlines():
            try:
                queue_ids.add(json.loads(line)["doc_id"])
            except Exception:
                continue
        print(f"   ocr_queue.jsonl rows={len(queue_ids)} "
              f"failed∩queue={len(queue_ids & set(failed_ids))}")
        sample = failed_ids[:3]
        if sample:
            ocr_rows = {}
            for line in stream_lines(f"{PREFIX}/SC/SC-00007/ocr_texts.jsonl"):
                for doc_id in sample:
                    if doc_id.encode() in line and doc_id not in ocr_rows:
                        try:
                            row = json.loads(line)
                        except Exception:
                            continue
                        if row.get("doc_id") == doc_id:
                            ocr_rows[doc_id] = row
            for doc_id in sample:
                row = ocr_rows.get(doc_id)
                if row is None:
                    print(f"   {doc_id}: NO ocr_texts row")
                else:
                    print(f"   {doc_id}: ocr row engine={row.get('engine')} "
                          f"pages={row.get('pages')} "
                          f"text_len={len(row.get('text') or '')}")
        if sample:
            wanted = {d.encode(): d for d in sample}
            doc_rows = {}
            for line in stream_lines(f"{PREFIX}/SC/SC-00007/documents.jsonl"):
                for needle, doc_id in wanted.items():
                    if needle in line and doc_id not in doc_rows:
                        try:
                            doc_rows[doc_id] = json.loads(line)
                        except Exception:
                            pass
            chunk_sets = {}
            for line in stream_lines(f"{PREFIX}/SC/SC-00007/chunks.jsonl"):
                for needle, doc_id in wanted.items():
                    if needle in line and doc_id not in chunk_sets:
                        try:
                            cs = json.loads(line)
                        except Exception:
                            continue
                        if cs.get("doc_id") == doc_id:
                            chunk_sets[doc_id] = cs
                if len(chunk_sets) == len(sample):
                    break
            want_emb = {}
            for doc_id in sample:
                dr = doc_rows.get(doc_id, {})
                cs = chunk_sets.get(doc_id)
                print(f"   {doc_id}: doc chunk_count={dr.get('chunk_count')} "
                      f"children={dr.get('children_count')} "
                      f"ocr_status={dr.get('ocr_status')} "
                      f"text_source={dr.get('text_source')} "
                      f"parse_error={str(dr.get('parse_error'))[:80]}")
                if cs is None:
                    print("      NO chunk set in chunks.jsonl")
                    continue
                parents = cs.get("chunks") or []
                children = cs.get("children") or []
                pids = [p.get("chunk_id") for p in parents]
                ords = [p.get("ordinal") for p in parents]
                empty = sum(1 for p in parents + children
                            if not str(p.get("text", "")).strip())
                dup_ids = len(pids) + len(children) - len(
                    set(pids) | {c.get("chunk_id") for c in children})
                dup_ords = len(ords) - len(set(ords))
                orphans = sum(1 for c in children
                              if c.get("parent_id") not in set(pids))
                print(f"      chunk_set: ocr_needed={cs.get('ocr_needed')} "
                      f"title={str(cs.get('title'))[:60]!r} "
                      f"source_uri={str(cs.get('source_uri'))[:60]} "
                      f"parents={len(parents)} children={len(children)} "
                      f"empty_text={empty} dup_ids={dup_ids} "
                      f"dup_ordinals={dup_ords} orphan_children={orphans}")
                for cid in pids + [c.get("chunk_id") for c in children]:
                    if cid:
                        want_emb[cid.encode()] = cid
            if want_emb:
                found = {}
                for key in sorted(list_keys(f"{PREFIX}/SC/SC-00007/embeddings/")):
                    if len(found) == len(want_emb):
                        break
                    for line in stream_lines(key):
                        for needle, cid in want_emb.items():
                            if cid not in found and needle in line:
                                try:
                                    row = json.loads(line)
                                except Exception:
                                    continue
                                if row.get("id") == cid:
                                    emb = row.get("embedding") or []
                                    finite = all(
                                        isinstance(v, (int, float)) and
                                        v == v and abs(v) != float("inf")
                                        for v in emb)
                                    found[cid] = (len(emb), finite)
                missing = [c for c in want_emb.values() if c not in found]
                bad = {c: v for c, v in found.items()
                       if v[0] != 1024 or not v[1]}
                print(f"      embeddings: wanted={len(want_emb)} "
                      f"found={len(found)} missing={len(missing)} "
                      f"bad_dim_or_nonfinite={bad}")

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
    print("ports:", sh("ss -ltnp 2>/dev/null | grep -E ':3000|:3002' | head -6"))
    print("health3000:", sh("curl -s -m 10 http://127.0.0.1:3000/health"))
    print("health3002:", sh("curl -s -m 10 http://127.0.0.1:3002/health"))
    print("watchdog-timer:", sh("systemctl is-active jv-watchdog.timer 2>/dev/null"))
    print("watchdog log tail:", sh("tail -12 /home/hatch/jv-watchdog.log 2>/dev/null"))
    print("server.log tail:", sh("tail -12 /home/hatch/workspace/legal-rag/server.log 2>/dev/null"))
    print("serenedb journal tail:", sh("journalctl -u serenedb -n 12 --no-pager 2>/dev/null | tail -12"))
    print("repair/apply procs:", sh("pgrep -af 'phasec_stranded_repair|phasec apply|sc_apply_finish' | head -6") or "<none>")
    print("supervisor SC-00007 lines:", sh("grep -h 'SC-00007' /home/hatch/fleet-supervisor-20261203.log /home/hatch/embed-supervisor-20261203.log 2>/dev/null | tail -12"))
    print("SC-00007 second-pass count:", sh("grep -c 'OCR second pass SC/SC-00007' /home/hatch/fleet-supervisor-20261203.log 2>/dev/null"))
    print("SC-00007 manifest write probe:", sh("cd /home/hatch/workspace/legal-rag && python3 -c \""
        "import boto3,time;"
        "s3=boto3.client('s3',region_name='ap-south-1');"
        "k='_bootstrap/jv-phasec/SC/SC-00007/manifest.json';"
        "h1=s3.head_object(Bucket='indian-tribunal-judgments-lex-149',Key=k);"
        "time.sleep(10);"
        "h2=s3.head_object(Bucket='indian-tribunal-judgments-lex-149',Key=k);"
        "print('etag1',h1['ETag'],'mod1',h1['LastModified']);"
        "print('etag2',h2['ETag'],'mod2',h2['LastModified'])\" 2>&1 | tail -3"))
    print("git:", sh("cd /home/hatch/workspace/legal-rag && git rev-parse --short HEAD"))
    for name in ("fleet-supervisor", "embed-supervisor"):
        print(f"{name} tail:", sh(f"tail -6 /home/hatch/{name}-20261203.log 2>/dev/null"))
        print(f"{name} launch-failures(2h):", sh(f"grep -cE 'InsufficientInstanceCapacity|launch.*fail|MaxSpotInstanceCountExceeded' /home/hatch/{name}-20261203.log 2>/dev/null"))
    print("supervisor procs:", sh("pgrep -af 'fleet_supervisor|embed_supervisor|orchestrator' | head -5"))


if __name__ == "__main__":
    sys.exit(main())
