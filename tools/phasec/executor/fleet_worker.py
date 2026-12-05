#!/usr/bin/env python3
"""Phase C fleet worker — runs ON a Spot instance (chunk/embed-first).

One long-lived worker per instance instead of one instance per
shard: setup (Surya/bge-m3 weights) is paid once, then the worker
loops claiming pending shards from S3 until the queues drain.

Claim protocol: the shard manifest is the claim. A worker reads
manifest.json (+ETag); if the stage is pending (or running with a
stale heartbeat — a dead worker's claim) and the stage input file
exists, it PUTs the manifest back with stage=running +
worker=<instance-id> guarded by IfMatch=<etag>. Exactly one
worker wins; losers move on. The classic per-shard orchestrator
refuses `running` shards, so fleet workers and orchestrator
launches do not double-run a shard.

Mode order (co-pack): OCR shards first across all families
(SC -> Acts -> Trib -> HC); embed shards only when no OCR shard
is claimable. A worker whose OCR queue drains picks up embed
work instead of idling (OCR+embed co-residency measured at
4.1GB VRAM on a T4).

Spend: instance time is attributed sequentially — each shard's
ledger row covers the wall time since the previous attribution
point (setup + idle + work), priced at the launch price
(price_source=fleet_launch; the supervisor reconciles realized
prices and any unattributed tail from a hard-killed worker).
A final idle-tail row is written at shutdown so no fleet burn
escapes the mode line caps.

Shutdown conditions (checked between shards): HALT file present,
mode line cap launch-halt reached for every claimable mode, or
no claimable shard for --empty-timeout-s (default 2h; the
supervisor keeps a pre-warm floor while queues are still
landing). User-data shuts the instance down after the worker
exits (shutdown-behavior=terminate).

GPU util sampler: a thread appends nvidia-smi samples every
--util-interval-s to a local JSONL and uploads it to
_bootstrap/jv-phasec/fleet-util/{instance_id}.jsonl. Worker
heartbeat: _bootstrap/jv-phasec/fleet-workers/{instance_id}.json.
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import guard

BUCKET = guard.BUCKET
PHASEC_PREFIX = guard.PHASEC_PREFIX
FAMILIES = ["SC", "Acts", "Trib", "HC"]
STAGE_INPUT = {"ocr": "ocr_queue.jsonl", "embed": "texts.jsonl"}
MAX_ATTEMPTS = 5


def _now():
    return time.time()


def _now_iso():
    return datetime.now(timezone.utc).isoformat()


# ---------------------------------------------------------------------------
# Manifest stage helpers (mirror orchestrator.py's tolerant shapes)
# ---------------------------------------------------------------------------

def get_stage(manifest, mode):
    """Return (state, stage_dict_or_None)."""
    if not isinstance(manifest, dict):
        return None, None
    stages = manifest.get("stages")
    if isinstance(stages, dict) and mode in stages:
        val = stages[mode]
        return (val.get("state") if isinstance(val, dict) else val,
                val if isinstance(val, dict) else None)
    if mode in manifest:
        val = manifest[mode]
        return (val.get("state") if isinstance(val, dict) else val,
                val if isinstance(val, dict) else None)
    return None, None


def set_stage(manifest, mode, state, **extra):
    manifest = dict(manifest or {})
    stages = manifest.get("stages")
    stages = dict(stages) if isinstance(stages, dict) else {}
    cur = stages.get(mode)
    stage = dict(cur) if isinstance(cur, dict) else {}
    stage["state"] = state
    stage.update(extra)
    stages[mode] = stage
    manifest["stages"] = stages
    return manifest


# ---------------------------------------------------------------------------
# S3 helpers
# ---------------------------------------------------------------------------

def _is_not_found(exc):
    code = ""
    resp = getattr(exc, "response", None)
    if isinstance(resp, dict):
        code = str(resp.get("Error", {}).get("Code", ""))
    text = f"{code} {exc}"
    return "NoSuchKey" in text or "NotFound" in text or "404" in text


class FleetS3:
    def __init__(self, s3, bucket=BUCKET):
        self.s3 = s3
        self.bucket = bucket

    def get_json(self, key):
        """(payload, etag) or (None, None)."""
        try:
            resp = self.s3.get_object(Bucket=self.bucket, Key=key)
        except Exception as exc:
            if _is_not_found(exc):
                return None, None
            raise
        body = resp["Body"].read()
        if isinstance(body, bytes):
            body = body.decode("utf-8")
        return json.loads(body), resp.get("ETag")

    def put_json(self, key, payload, if_match=None):
        kwargs = {"Bucket": self.bucket, "Key": key,
                  "Body": (json.dumps(payload, indent=1) + "\n").encode()}
        if if_match:
            kwargs["IfMatch"] = if_match
        try:
            self.s3.put_object(**kwargs)
            return True
        except TypeError:
            kwargs.pop("IfMatch", None)
            self.s3.put_object(**kwargs)
            return True
        except Exception as exc:
            code = ""
            resp = getattr(exc, "response", None)
            if isinstance(resp, dict):
                code = str(resp.get("Error", {}).get("Code", ""))
            if "PreconditionFailed" in code or "412" in str(exc):
                return False
            raise

    def exists(self, key):
        try:
            self.s3.head_object(Bucket=self.bucket, Key=key)
            return True
        except Exception as exc:
            if _is_not_found(exc):
                return False
            raise

    def shard_ids(self, family):
        resp = self.s3.list_objects_v2(
            Bucket=self.bucket, Prefix=f"{PHASEC_PREFIX}/{family}/",
            Delimiter="/")
        return sorted(cp["Prefix"].rstrip("/").rsplit("/", 1)[-1]
                      for cp in resp.get("CommonPrefixes", []))

    def manifest_key(self, family, shard_id):
        return f"{PHASEC_PREFIX}/{family}/{shard_id}/manifest.json"

    def shard_key(self, family, shard_id, name):
        return f"{PHASEC_PREFIX}/{family}/{shard_id}/{name}"


# ---------------------------------------------------------------------------
# GPU util sampler
# ---------------------------------------------------------------------------

class UtilSampler(threading.Thread):
    def __init__(self, fs3, instance_id, interval_s=60.0,
                 local_path="/opt/phasec/fleet-util.jsonl"):
        super().__init__(daemon=True, name="util-sampler")
        self.fs3 = fs3
        self.instance_id = instance_id
        self.interval_s = interval_s
        self.local_path = Path(local_path)
        self.current = {"shard": None, "mode": None}
        self._stop = threading.Event()

    def _sample(self):
        row = {"ts": _now(), "ts_iso": _now_iso(),
               "instance_id": self.instance_id,
               "shard": self.current.get("shard"),
               "mode": self.current.get("mode")}
        # Host CPU/RAM from /proc (no psutil dependency).
        try:
            stat = open("/proc/stat").readline().split()[1:]
            vals = [int(x) for x in stat]
            idle = vals[3] + vals[4]
            total = sum(vals)
            prev = getattr(self, "_cpu_prev", None)
            self._cpu_prev = (idle, total)
            if prev and total > prev[1]:
                row["host_cpu_pct"] = round(
                    100.0 * (1 - (idle - prev[0]) / (total - prev[1])), 1)
            mem = {}
            for line in open("/proc/meminfo"):
                k, _, v = line.partition(":")
                mem[k] = int(v.split()[0])
            row["host_ram_used_mib"] = round(
                (mem["MemTotal"] - mem["MemAvailable"]) / 1024)
            row["host_ram_total_mib"] = round(mem["MemTotal"] / 1024)
        except Exception:
            pass
        try:
            out = subprocess.run(
                ["nvidia-smi",
                 "--query-gpu=utilization.gpu,memory.used,memory.total,"
                 "temperature.gpu",
                 "--format=csv,noheader,nounits"],
                capture_output=True, text=True, timeout=20)
            parts = [p.strip() for p in out.stdout.strip().splitlines()[0]
                     .split(",")]
            row.update({"gpu_util_pct": float(parts[0]),
                        "mem_used_mib": float(parts[1]),
                        "mem_total_mib": float(parts[2]),
                        "temp_c": float(parts[3])})
        except Exception as exc:
            row["error"] = str(exc)[:200]
        return row

    def run(self):
        self.local_path.parent.mkdir(parents=True, exist_ok=True)
        while not self._stop.is_set():
            row = self._sample()
            with self.local_path.open("a", encoding="utf-8") as f:
                f.write(json.dumps(row) + "\n")
            try:
                self.fs3.s3.put_object(
                    Bucket=self.fs3.bucket,
                    Key=f"{PHASEC_PREFIX}/fleet-util/"
                        f"{self.instance_id}.jsonl",
                    Body=self.local_path.read_bytes())
            except Exception as exc:
                print(f"[sampler] upload failed: {exc}", flush=True)
            self._stop.wait(self.interval_s)

    def stop(self):
        self._stop.set()


# ---------------------------------------------------------------------------
# Worker
# ---------------------------------------------------------------------------

class FleetWorker:
    def __init__(self, fs3, ledger, instance_id, itype, az, launch_price,
                 region="ap-south-1", surya_only=True, poll_s=30.0,
                 empty_timeout_s=7200.0, stale_claim_s=1800.0,
                 runner_cmd=None, market="spot", preferred_mode="any"):
        self.fs3 = fs3
        self.ledger = ledger
        self.instance_id = instance_id
        self.itype = itype
        self.az = az
        self.launch_price = float(launch_price)
        self.market = market if market in ("spot", "od") else "spot"
        self.preferred_mode = preferred_mode
        self.region = region
        self.surya_only = surya_only
        self.poll_s = poll_s
        self.empty_timeout_s = empty_timeout_s
        self.stale_claim_s = stale_claim_s
        self.runner_cmd = runner_cmd  # test hook: fn(family, shard, mode)
        self.started = _now()
        self.last_attr = self.started
        self.session = {"shards_done": 0, "shards_failed": 0,
                        "docs_done": 0, "pages_total": 0,
                        "pages_surya": 0, "last_family": None,
                        "last_mode": "ocr"}
        self.sampler = None

    # -- heartbeat / status --------------------------------------------------

    def heartbeat(self, state, shard=None, mode=None):
        payload = {
            "ts": _now(), "ts_iso": _now_iso(), "state": state,
            "instance_id": self.instance_id, "itype": self.itype,
            "az": self.az, "launch_price": self.launch_price,
            "shard": shard, "mode": mode,
            "started_at": datetime.fromtimestamp(
                self.started, timezone.utc).isoformat(),
            "session": dict(self.session),
            "surya_only": self.surya_only,
        }
        try:
            self.fs3.put_json(
                f"{PHASEC_PREFIX}/fleet-workers/{self.instance_id}.json",
                payload)
        except Exception as exc:
            print(f"[worker] heartbeat failed: {exc}", flush=True)

    def _upload_runner_log(self):
        """Upload the runner log tail to S3 (best-effort)."""
        path = getattr(self, "_runner_log_path", None)
        if not path:
            return
        try:
            with open(path, "rb") as f:
                f.seek(0, 2)
                size = f.tell()
                f.seek(max(0, size - 16384))
                tail = f.read().decode(errors="replace")
            self.fs3.s3.put_object(
                Bucket=self.fs3.bucket,
                Key=f"{PHASEC_PREFIX}/fleet-workers/"
                    f"{self.instance_id}.runner.log",
                Body=tail.encode())
        except Exception:
            pass

    # -- guard gates -----------------------------------------------------------

    def mode_halted(self, mode):
        """True when new work in `mode` must not start (line cap)."""
        cap = guard.MODE_LINE_CAPS.get(mode)
        if cap is None:
            return False
        return (guard.spend(self.ledger, mode=mode, route="spot")
                + guard.spend(self.ledger, mode=mode, route="od")) \
            >= cap * guard.HALT_AT

    def halt_file_present(self):
        check = getattr(self.ledger, "halt_file_present", None)
        return bool(check and check())

    # -- claim -----------------------------------------------------------------

    def _claimable(self, family, shard_id, mode):
        manifest, etag = self.fs3.get_json(
            self.fs3.manifest_key(family, shard_id))
        state, stage = get_stage(manifest, mode)
        attempt = int((stage or {}).get("attempt", 0))
        if state in ("done", "failed"):
            return None
        if state == "running":
            if (stage or {}).get("worker") == self.instance_id:
                return None
            owner = (stage or {}).get("worker")
            hb, _ = self.fs3.get_json(
                f"{PHASEC_PREFIX}/fleet-workers/{owner}.json") \
                if owner else (None, None)
            if hb and hb.get("shard") != f"{family}/{shard_id}":
                hb = None  # owner moved on; claim is stale
            hb_ts = None
            if hb and hb.get("ts") is not None:
                try:
                    hb_ts = float(hb["ts"])
                except (TypeError, ValueError):
                    hb_ts = None
            claimed_at = (stage or {}).get("claimed_at_ts")
            ref = hb_ts if hb_ts is not None else claimed_at
            if ref is not None and _now() - float(ref) < self.stale_claim_s:
                return None  # live claim by someone else
            # stale claim: reclaimable
        if int((stage or {}).get("failures", 0)) >= MAX_ATTEMPTS:
            return None  # cap counts genuine failures, not claims:
            # rolling-restart claim resets must not exhaust a shard
        if mode == "embed":
            # Embed only after the shard's OCR stage is done (or
            # the shard has no OCR docs): OCR adds chunks, and
            # embedding first would strand those chunks without
            # vectors until a full re-embed.
            ocr_state, _ = get_stage(manifest, "ocr")
            docs_ocr = (manifest.get("counts") or {}).get("docs_ocr", 0)
            if docs_ocr and ocr_state != "done":
                return None
        if not self.fs3.exists(
                self.fs3.shard_key(family, shard_id, STAGE_INPUT[mode])):
            return None
        return manifest, etag, attempt

    def try_claim(self, family, shard_id, mode):
        got = self._claimable(family, shard_id, mode)
        if got is None:
            return False
        manifest, etag, attempt = got
        new_manifest = set_stage(
            manifest, mode, "running", worker=self.instance_id,
            instance_id=self.instance_id, attempt=attempt + 1,
            claimed_at=_now_iso(), claimed_at_ts=_now(),
            itype=self.itype, az=self.az)
        ok = self.fs3.put_json(self.fs3.manifest_key(family, shard_id),
                               new_manifest, if_match=etag)
        if ok:
            print(f"[worker] claimed {family}/{shard_id} mode={mode} "
                  f"attempt={attempt + 1}", flush=True)
        return ok

    def find_work(self):
        """Next claimable (family, shard_id, mode).

        A mode-strict worker (launched by the embed supervisor)
        claims only its own mode; otherwise OCR-first scanning
        starves embed while any OCR work exists."""
        modes = (self.preferred_mode,) if self.preferred_mode in (
            "ocr", "embed") else ("ocr", "embed")
        for mode in modes:
            if self.mode_halted(mode):
                continue
            for family in FAMILIES:
                for shard_id in self.fs3.shard_ids(family):
                    if self.try_claim(family, shard_id, mode):
                        return family, shard_id, mode
        return None

    # -- spend -----------------------------------------------------------------

    def _attribute_spend(self, family, shard_id, event, mode,
                         records_done=0, price_source="fleet_launch"):
        now = _now()
        hours = max((now - self.last_attr) / 3600.0, 0.0)
        self.last_attr = now
        if hours <= 0:
            hours = 1e-4
        row = guard.record_spend(
            self.ledger, family, shard_id, event, self.instance_id,
            self.itype, self.az, hours, self.launch_price,
            records_done=records_done, price_source=price_source,
            mode=mode, route=self.market)
        print(f"[worker] spend {event} {family}/{shard_id} mode={mode}: "
              f"{hours:.3f}h x ${self.launch_price:.2f} = "
              f"${row['cost_usd']:.2f}", flush=True)
        return row

    def _shard_records_done(self, family, shard_id):
        for name in ("DONE.json", "progress.json", "INTERRUPTED.json"):
            payload, _ = self.fs3.get_json(
                self.fs3.shard_key(family, shard_id, name))
            if payload and payload.get("records_done") is not None:
                return int(payload["records_done"]), payload
        return 0, {}

    # -- run one shard -----------------------------------------------------------

    def run_shard(self, family, shard_id, mode):
        label = f"{family}/{shard_id}"
        if self.sampler:
            self.sampler.current = {"shard": label, "mode": mode}
        self.heartbeat("running", shard=label, mode=mode)
        prefix = f"{PHASEC_PREFIX}/{family}/{shard_id}"
        if self.runner_cmd is not None:
            rc = self.runner_cmd(family, shard_id, mode)
        else:
            cmd = [sys.executable, "/opt/phasec/shard_runner.py",
                   "--shard-prefix", prefix, "--bucket", self.fs3.bucket,
                   "--region", self.region, "--mode", mode]
            if mode == "ocr":
                cmd += ["--surya-only" if self.surya_only
                        else "--no-surya-only"]
            print(f"[worker] running {' '.join(cmd)}", flush=True)
            # Heartbeat thread: the claim-staleness check reads this
            # worker's heartbeat; without periodic beats during a
            # long shard the claim looks dead after stale_claim_s
            # and another worker double-claims (2026-12-03).
            stop_beat = threading.Event()

            def _beat():
                while not stop_beat.wait(120):
                    self.heartbeat("running", shard=label, mode=mode)
                    self._upload_runner_log()

            beat_thread = threading.Thread(target=_beat, daemon=True)
            beat_thread.start()
            # Runner output to a file (uploaded periodically by
            # the beat thread): a runner stuck before its first
            # print was invisible from S3 (embed fleet at 0% GPU
            # with no diagnosable trace, 2026-12-05).
            self._runner_log_path = "/tmp/jv-runner.log"
            try:
                with open(self._runner_log_path, "w") as log_f:
                    proc = subprocess.run(cmd, timeout=6 * 3600,
                                          stdout=log_f,
                                          stderr=subprocess.STDOUT)
                rc = proc.returncode
            except subprocess.TimeoutExpired:
                print(f"[worker] runner timeout on {label}", flush=True)
                rc = 124
            finally:
                stop_beat.set()
                self._upload_runner_log()
        records_done, done_payload = self._shard_records_done(
            family, shard_id)
        manifest, etag = self.fs3.get_json(
            self.fs3.manifest_key(family, shard_id))
        _, stage = get_stage(manifest, mode)
        attempt = int((stage or {}).get("attempt", 1))
        failures = int((stage or {}).get("failures", 0))
        if self.fs3.exists(self.fs3.shard_key(family, shard_id,
                                               "DONE.json")):
            self._attribute_spend(family, shard_id, "shard_complete",
                                  mode, records_done)
            self.fs3.put_json(
                self.fs3.manifest_key(family, shard_id),
                set_stage(manifest, mode, "done",
                          worker=self.instance_id,
                          records_done=records_done,
                          finished_at=_now_iso()),
                if_match=etag)
            self.session["shards_done"] += 1
            self.session["docs_done"] += records_done
            self.session["pages_total"] += int(
                done_payload.get("pages_total", 0) or 0)
            self.session["pages_surya"] += int(
                done_payload.get("pages_surya", 0) or 0)
            outcome = "done"
        elif self.fs3.exists(self.fs3.shard_key(family, shard_id,
                                                 "FAILED.json")) or rc == 4:
            failed, _ = self.fs3.get_json(
                self.fs3.shard_key(family, shard_id, "FAILED.json"))
            self._attribute_spend(family, shard_id, "shard_failed",
                                  mode, records_done)
            self.fs3.put_json(
                self.fs3.manifest_key(family, shard_id),
                set_stage(manifest, mode, "failed",
                          worker=self.instance_id,
                          failures=failures + 1,
                          reason=(failed or {}).get("reason",
                                                     f"runner_rc_{rc}"),
                          finished_at=_now_iso()),
                if_match=etag)
            self.session["shards_failed"] += 1
            outcome = "failed"
        else:
            # Interrupted / crashed: back to pending for resume
            # (runner skips finished part files), unless genuine
            # failures are exhausted. A runner that exits nonzero
            # counts one failure; claims lost to worker termination
            # never reach here and never count.
            self._attribute_spend(family, shard_id, "shard_interrupted",
                                  mode, records_done)
            failures += 1
            exhausted = failures >= MAX_ATTEMPTS
            self.fs3.put_json(
                self.fs3.manifest_key(family, shard_id),
                set_stage(manifest, mode,
                          "failed" if exhausted else "pending",
                          worker=None,
                          failures=failures,
                          reason=(f"attempts_exhausted_rc_{rc}"
                                  if exhausted else f"interrupted_rc_{rc}"),
                          finished_at=_now_iso()),
                if_match=etag)
            outcome = "failed" if exhausted else "interrupted"
        self.session["last_family"] = family
        self.session["last_mode"] = mode
        if self.sampler:
            self.sampler.current = {"shard": None, "mode": None}
        self.heartbeat("idle")
        print(f"[worker] {label} mode={mode} -> {outcome} (rc={rc})",
              flush=True)
        return outcome

    # -- main loop -----------------------------------------------------------------

    def run(self):
        self.heartbeat("starting")
        empty_since = None
        while True:
            if self.halt_file_present():
                print("[worker] HALT file present — shutting down",
                      flush=True)
                break
            if self.mode_halted("ocr") and self.mode_halted("embed"):
                print("[worker] both mode lines at launch-halt — "
                      "shutting down", flush=True)
                break
            work = self.find_work()
            if work is None:
                if empty_since is None:
                    empty_since = _now()
                    print("[worker] queue empty — idle-waiting",
                          flush=True)
                self.heartbeat("idle_wait")
                if _now() - empty_since >= self.empty_timeout_s:
                    print(f"[worker] queue empty for "
                          f"{self.empty_timeout_s:.0f}s — shutting down",
                          flush=True)
                    break
                time.sleep(self.poll_s)
                continue
            empty_since = None
            family, shard_id, mode = work
            outcome = self.run_shard(family, shard_id, mode)
            if outcome == "interrupted":
                # Spot notice or signal: the instance is going
                # away; stop claiming new work.
                print("[worker] interrupted — shutting down", flush=True)
                break
        # Idle-tail attribution: every billed minute lands on a line.
        tail_h = (_now() - self.last_attr) / 3600.0
        if tail_h > 0.005:
            self._attribute_spend(
                self.session["last_family"] or "SC",
                f"fleet-{self.instance_id}", "shard_complete",
                self.session["last_mode"], records_done=0,
                price_source="fleet_idle_tail")
        self.heartbeat("shutdown")
        return 0


def _imds(path):
    import urllib.request

    def _get(url, headers=None, method="GET"):
        req = urllib.request.Request(url, method=method,
                                     headers=headers or {})
        with urllib.request.urlopen(req, timeout=3) as resp:
            return resp.read().decode()

    token = _get("http://169.254.169.254/latest/api/token",
                 {"X-aws-ec2-metadata-token-ttl-seconds": "300"}, "PUT")
    return _get(f"http://169.254.169.254/latest/meta-data/{path}",
                {"X-aws-ec2-metadata-token": token})


def main(argv=None):
    ap = argparse.ArgumentParser(description="Phase C fleet worker")
    ap.add_argument("--bucket", default=BUCKET)
    ap.add_argument("--region", default="ap-south-1")
    ap.add_argument("--instance-id", default=os.environ.get("INSTANCE_ID"))
    ap.add_argument("--itype", default=os.environ.get("ITYPE",
                                                      "g4dn.xlarge"))
    ap.add_argument("--az", default=os.environ.get("AZ"))
    ap.add_argument("--launch-price", type=float,
                    default=float(os.environ.get("LAUNCH_PRICE", "0") or 0))
    ap.add_argument("--market", choices=["spot", "od"],
                    default=os.environ.get("MARKET", "spot"))
    ap.add_argument("--mode", choices=["ocr", "embed", "any"],
                    default="any",
                    help="claim only this stage (embed fleet)")
    ap.add_argument("--poll-s", type=float, default=30.0)
    ap.add_argument("--empty-timeout-s", type=float, default=7200.0)
    ap.add_argument("--stale-claim-s", type=float, default=1800.0)
    ap.add_argument("--util-interval-s", type=float, default=60.0)
    ap.add_argument("--surya-only",
                    action=argparse.BooleanOptionalAction, default=True)
    args = ap.parse_args(argv)

    instance_id = args.instance_id
    az = args.az
    if not instance_id:
        instance_id = _imds("instance-id")
    if not az:
        az = _imds("placement/availability-zone")
    if args.launch_price <= 0:
        print("LAUNCH_PRICE/--launch-price required (>0) for spend "
              "attribution", file=sys.stderr)
        return 2
    surya_only = args.surya_only
    if surya_only and os.environ.get("SURYA_ONLY", "1") == "0":
        surya_only = False

    import boto3  # lazy: instance-only path

    s3 = boto3.client("s3", region_name=args.region)
    fs3 = FleetS3(s3, bucket=args.bucket)
    ledger = guard.S3Ledger(s3, bucket=args.bucket)
    worker = FleetWorker(
        fs3, ledger, instance_id, args.itype, az, args.launch_price,
        region=args.region, surya_only=surya_only, poll_s=args.poll_s,
        empty_timeout_s=args.empty_timeout_s,
        stale_claim_s=args.stale_claim_s, market=args.market,
        preferred_mode=args.mode)
    sampler = UtilSampler(fs3, instance_id,
                          interval_s=args.util_interval_s)
    worker.sampler = sampler
    sampler.start()
    try:
        return worker.run()
    finally:
        sampler.stop()


if __name__ == "__main__":
    sys.exit(main())
