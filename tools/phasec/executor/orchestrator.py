#!/usr/bin/env python3
"""Phase C Spot orchestrator — launches and babysits shard instances.

Runs on the operator box (or CI). Per shard:

  guard.may_launch (live cheapest-AZ Spot price) -> one-time Spot launch
  with MaxPrice = ceiling, IAM profile, 300GB gp3 root, phasec tags,
  IMDSv2 required, shutdown-behavior=terminate -> poll S3 markers
  (DONE / INTERRUPTED / FAILED) + heartbeat freshness + instance state ->
  on DONE: hours x realized price -> ledger -> terminate -> manifest done.
  On interruption / Spot termination: record partial spend, relaunch
  (runner resume skips finished part files), up to --max-relaunches.
  Stuck (no heartbeat for --stuck-min): terminate + relaunch once, then
  mark the shard failed.

Safety: guard PAUSE/HALT refuses the launch (exit 2); a shard whose
manifest stage is already done is refused; a stage left "running" by
another orchestrator is refused without --force. Instances also
self-terminate: user-data ends with `shutdown -h now` and the launch sets
InstanceInitiatedShutdownBehavior=terminate, so a dead orchestrator cannot
leave a finished instance billing (a hung instance still needs the
orchestrator's stuck detection or a manual terminate — see README).

Modes:
  AWS (default)   real EC2/S3 via boto3 (imported lazily).
  --dry-run       prints every would-be AWS call; makes none.
  --local DIR     filesystem mode: shards under DIR/{family}/{shard_id}/,
                  "instances" are shard_runner.py --stub subprocesses.
                  The full loop (launch/poll/relaunch/spend/manifest)
                  runs offline; this is how the tests exercise it.

Exit codes: 0 all shards done · 2 guard/manifest refusal · 3 shard
failures · 4 usage/config error.
"""
from __future__ import annotations

import argparse
import json
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from string import Template

sys.path.insert(0, str(Path(__file__).resolve().parent))

import guard
import shard_runner
from shard_runner import LocalStore, S3Store, read_json, write_json

EXIT_OK = 0
EXIT_REFUSED = 2
EXIT_FAILED = 3
EXIT_USAGE = 4

DEFAULT_AMI_NAME = "Deep Learning OSS Nvidia Driver AMI GPU PyTorch*Ubuntu 22.04*"


# ---------------------------------------------------------------------------
# Config / shard refs
# ---------------------------------------------------------------------------

@dataclass
class Config:
    family: str = "HC"
    mode: str = "extract"
    itype: str = "g5.12xlarge"
    region: str = "ap-south-1"   # primary + S3 contract region
    regions: tuple = ("ap-south-1", "us-east-1")  # Spot launch order
    max_concurrency: int = 8
    dry_run: bool = False
    local_root: str = None
    ledger_file: str = None
    bucket: str = guard.BUCKET
    iam_profile: str = "hc-copy-role"
    model_snapshot: str = None
    ami_id: str = None
    subnet_id: str = None
    security_group_id: str = None
    key_name: str = None
    max_relaunches: int = 5
    poll_s: float = 30.0
    stuck_s: float = 30 * 60.0
    reasoning_effort: str = "low"
    group: int = 5
    batch_records: int = 1000
    max_tokens: int = 4096
    tp: int = 4
    model_dir: str = "/opt/phasec/gpt-oss-120b"
    embed_batch: int = 256
    executor_prefix: str = f"{guard.PHASEC_PREFIX}/executor"
    price_override: float = None
    simulated_hours: float = None   # local-mode test hook for spend math
    stub_interrupt_first: bool = False
    stub_hang_always: bool = False
    no_stub: bool = False
    force: bool = False
    retry_failed: bool = False

    @property
    def effective_concurrency(self):
        return max(1, min(self.max_concurrency, guard.MAX_CONCURRENCY))


@dataclass
class ShardRef:
    family: str
    shard_id: str
    store: object          # shard_runner LocalStore/S3Store
    prefix_key: str        # S3 key prefix or local path string
    _attempts: int = 0     # launches so far (local stub hooks read this)

    @property
    def label(self):
        return f"{self.family}/{self.shard_id}"


# ---------------------------------------------------------------------------
# Manifest stage helpers (tolerant of the shapes phasec-bin may write).
# Canonical shape: {"stages": {"extract": {"state": "pending", ...}}}.
# Also accepted: stages values as bare strings, or top-level stage keys.
# Writes preserve the existing shape; extras go into the stage dict when
# there is one, else under manifest["executor"][mode].
# ---------------------------------------------------------------------------

def get_stage_state(manifest, mode):
    if not isinstance(manifest, dict):
        return None
    stages = manifest.get("stages")
    if isinstance(stages, dict) and mode in stages:
        val = stages[mode]
        return val.get("state") if isinstance(val, dict) else val
    if mode in manifest:
        val = manifest[mode]
        return val.get("state") if isinstance(val, dict) else val
    return None


def set_stage_state(manifest, mode, state, **extra):
    manifest = dict(manifest or {})
    stages = manifest.get("stages")
    if isinstance(stages, dict) and mode in stages:
        val = stages[mode]
        if isinstance(val, dict):
            val = dict(val)
            val["state"] = state
            val.update(extra)
            stages = dict(stages)
            stages[mode] = val
            manifest["stages"] = stages
        else:
            stages = dict(stages)
            stages[mode] = state
            manifest["stages"] = stages
            _stash_executor_extra(manifest, mode, extra)
        return manifest
    if mode in manifest and not isinstance(stages, dict):
        val = manifest[mode]
        if isinstance(val, dict):
            val = dict(val)
            val["state"] = state
            val.update(extra)
            manifest[mode] = val
        else:
            manifest[mode] = state
            _stash_executor_extra(manifest, mode, extra)
        return manifest
    stages = dict(stages) if isinstance(stages, dict) else {}
    stage = {"state": state}
    stage.update(extra)
    stages[mode] = stage
    manifest["stages"] = stages
    return manifest


def _stash_executor_extra(manifest, mode, extra):
    if not extra:
        return
    ex = dict(manifest.get("executor") or {})
    cur = dict(ex.get(mode) or {})
    cur.update(extra)
    ex[mode] = cur
    manifest["executor"] = ex


def read_manifest(store):
    return read_json(store, "manifest.json")


def update_manifest(store, mode, state, **extra):
    manifest = read_manifest(store) or {}
    manifest = set_stage_state(manifest, mode, state, **extra)
    write_json(store, "manifest.json", manifest)
    return manifest


# ---------------------------------------------------------------------------
# AWS discovery helpers (pure over injected clients; unit-testable)
# ---------------------------------------------------------------------------

def cheapest_az_price(ec2, itype):
    """Return (az, price, {az: price}) using the latest price per AZ."""
    resp = ec2.describe_spot_price_history(
        InstanceTypes=[itype], ProductDescriptions=["Linux/UNIX"],
        MaxResults=100)
    latest = {}
    for entry in resp.get("SpotPriceHistory", []):
        az = entry["AvailabilityZone"]
        ts = entry.get("Timestamp")
        if az not in latest or (ts is not None and ts > latest[az][0]):
            latest[az] = (ts, float(entry["SpotPrice"]))
    per_az = {az: price for az, (_, price) in latest.items()}
    if not per_az:
        return None, None, {}
    az = min(per_az, key=per_az.get)
    return az, per_az[az], per_az


def pick_subnet(ec2, az, subnet_id_override=None):
    """Default-VPC subnet in `az` (or the override's AZ). Returns (subnet, az).

    Assumption: the account has a default VPC with a default subnet per AZ
    (public, so the instance can reach HF/S3 without a NAT). Override with
    --subnet-id when that does not hold.
    """
    if subnet_id_override:
        resp = ec2.describe_subnets(SubnetIds=[subnet_id_override])
        sub = resp["Subnets"][0]
        return sub["SubnetId"], sub["AvailabilityZone"]
    resp = ec2.describe_subnets(Filters=[
        {"Name": "default-for-az", "Values": ["true"]},
        {"Name": "availability-zone", "Values": [az]},
    ])
    subs = resp.get("Subnets", [])
    if not subs:
        raise RuntimeError(
            f"no default-VPC subnet in {az}; pass --subnet-id explicitly")
    return subs[0]["SubnetId"], az


def latest_ami(ec2):
    resp = ec2.describe_images(Owners=["amazon"], Filters=[
        {"Name": "name", "Values": [DEFAULT_AMI_NAME]},
        {"Name": "architecture", "Values": ["x86_64"]},
        {"Name": "state", "Values": ["available"]}])
    images = sorted(resp.get("Images", []),
                    key=lambda i: i["CreationDate"], reverse=True)
    if not images:
        raise RuntimeError("no Deep Learning AMI found; pass --ami-id")
    return images[0]["ImageId"]


def count_running_phasec(ec2):
    """Live instances carrying the phasec:shard tag (any orchestrator)."""
    count = 0
    kwargs = {"Filters": [
        {"Name": "tag-key", "Values": ["phasec:shard"]},
        {"Name": "instance-state-name", "Values": ["pending", "running"]}]}
    while True:
        resp = ec2.describe_instances(**kwargs)
        for res in resp.get("Reservations", []):
            count += len(res.get("Instances", []))
        token = resp.get("NextToken")
        if not token:
            return count
        kwargs["NextToken"] = token


# ---------------------------------------------------------------------------
# Launch spec + user-data
# ---------------------------------------------------------------------------

USER_DATA = Template("""#!/bin/bash
# Phase C shard bootstrap (orchestrator-generated). Always writes an exit
# marker and shuts down; shutdown behavior=terminate makes that a
# self-termination backstop if the orchestrator dies.
set -uo pipefail
exec > >(tee -a /var/log/phasec-userdata.log) 2>&1
BUCKET="$bucket"
SHARD_PREFIX="$shard_prefix"
EXECUTOR_PREFIX="$executor_prefix"
MODE="$mode"
export MODE MODEL_SNAPSHOT="$model_snapshot" BUCKET SHARD_PREFIX
export MODEL_DIR="$model_dir"
mkdir -p /opt/phasec
TOKEN=$(curl -s -X PUT -H "X-aws-ec2-metadata-token-ttl-seconds: 300" http://169.254.169.254/latest/api/token || true)
IID=$(curl -s -H "X-aws-ec2-metadata-token: $TOKEN" http://169.254.169.254/latest/meta-data/instance-id || echo unknown)
hb() {
  printf '{"ts": %s, "mode": "%s", "records_done": 0, "batch_idx": -2, "source": "userdata"}' "$(date +%s)" "$MODE" | aws s3 cp - "s3://$BUCKET/$SHARD_PREFIX/heartbeat.json" >/dev/null 2>&1 || true
}
hb
aws s3 cp "s3://$BUCKET/$EXECUTOR_PREFIX/shard_runner.py" /opt/phasec/shard_runner.py
aws s3 cp "s3://$BUCKET/$EXECUTOR_PREFIX/setup.sh" /opt/phasec/setup.sh
chmod +x /opt/phasec/setup.sh
/opt/phasec/setup.sh
SETUP_RC=$$?
RC=4
if [ $$SETUP_RC -eq 0 ]; then
  hb
  /opt/phasec/venv/bin/python /opt/phasec/shard_runner.py \\
    --shard-prefix "$SHARD_PREFIX" --bucket "$BUCKET" --region "$region" \\
    --mode "$MODE" --model-dir "$MODEL_DIR" --tp $tp \\
    --max-tokens $max_tokens --batch-records $batch_records \\
    --group $group --reasoning-effort $reasoning_effort \\
    --embed-batch $embed_batch
  RC=$$?
else
  printf '{"mode": "%s", "reason": "setup_failed", "setup_rc": %s, "instance_id": "%s"}' "$MODE" "$$SETUP_RC" "$$IID" | aws s3 cp - "s3://$BUCKET/$SHARD_PREFIX/FAILED.json" || true
fi
printf '{"rc": %s, "setup_rc": %s, "instance_id": "%s"}' "$$RC" "$$SETUP_RC" "$$IID" | aws s3 cp - "s3://$BUCKET/$SHARD_PREFIX/runner_exit.json" || true
shutdown -h now
""")


def build_user_data(cfg, shard):
    # safe_substitute: bash $VAR / $(...) sequences that are not template
    # placeholders pass through untouched; $$ renders as a literal $.
    return USER_DATA.safe_substitute(
        bucket=cfg.bucket,
        shard_prefix=shard.prefix_key,
        executor_prefix=cfg.executor_prefix,
        mode=cfg.mode,
        model_snapshot="1" if cfg.model_snapshot else "0",
        model_dir=cfg.model_dir,
        region=cfg.region,
        tp=cfg.tp,
        max_tokens=cfg.max_tokens,
        batch_records=cfg.batch_records,
        group=cfg.group,
        reasoning_effort=cfg.reasoning_effort,
        embed_batch=cfg.embed_batch,
    )


def shard_tags(cfg, shard):
    return [
        {"Key": "Name", "Value": f"phasec-{shard.family}-{shard.shard_id}-{cfg.mode}"},
        {"Key": "phasec:shard", "Value": shard.shard_id},
        {"Key": "phasec:family", "Value": shard.family},
        {"Key": "phasec:mode", "Value": cfg.mode},
    ]


def build_launch_spec(cfg, shard, az, subnet_id, ami_id, snapshot_size=None):
    """run_instances kwargs for one shard. Pure: unit-tested directly."""
    ceiling = guard.PRICE_CEILINGS[cfg.itype]
    tags = shard_tags(cfg, shard)
    iface = {"DeviceIndex": 0, "SubnetId": subnet_id,
             "AssociatePublicIpAddress": True}
    if cfg.security_group_id:
        iface["Groups"] = [cfg.security_group_id]
    devices = [{"DeviceName": "/dev/sda1",
                "Ebs": {"VolumeSize": 300, "VolumeType": "gp3",
                        "DeleteOnTermination": True}}]
    if cfg.model_snapshot:
        ebs = {"SnapshotId": cfg.model_snapshot, "VolumeType": "gp3",
               "DeleteOnTermination": True}
        if snapshot_size:
            ebs["VolumeSize"] = int(snapshot_size)
        devices.append({"DeviceName": "/dev/sdf", "Ebs": ebs})
    spec = {
        "ImageId": ami_id,
        "InstanceType": cfg.itype,
        "MinCount": 1,
        "MaxCount": 1,
        "InstanceMarketOptions": {
            "MarketType": "spot",
            "SpotOptions": {
                "SpotInstanceType": "one-time",
                "InstanceInterruptionBehavior": "terminate",
                "MaxPrice": f"{ceiling:.2f}",
            },
        },
        "IamInstanceProfile": {"Name": cfg.iam_profile},
        "NetworkInterfaces": [iface],
        "BlockDeviceMappings": devices,
        "TagSpecifications": [
            {"ResourceType": "instance", "Tags": tags},
            {"ResourceType": "volume", "Tags": tags},
        ],
        "UserData": build_user_data(cfg, shard),
        "InstanceInitiatedShutdownBehavior": "terminate",
        "MetadataOptions": {"HttpEndpoint": "enabled",
                            "HttpTokens": "required",
                            "HttpPutResponseHopLimit": 1},
        "EbsOptimized": True,
    }
    if cfg.key_name:
        spec["KeyName"] = cfg.key_name
    return spec


# ---------------------------------------------------------------------------
# Backends: how an "instance" is launched / observed / terminated.
# ---------------------------------------------------------------------------

@dataclass
class Handle:
    instance_id: str
    az: str
    price: float
    launch_dt: datetime
    region: str = "ap-south-1"
    proc: object = None
    log_f: object = None


CAPACITY_ERRORS = ("InsufficientInstanceCapacity", "SpotMaxPriceTooLow",
                   "MaxSpotInstanceCountExceeded", "VcpuLimitExceeded",
                   "InstanceLimitExceeded")


def pick_region_az(prices_by_region, ceiling):
    """First region (in order) with an AZ at/below ceiling wins.

    prices_by_region: [(region, {az: price}), ...] in launch order.
    Returns (region, az, price, per_az) or (None, az, price, per_az)
    of the primary region when nothing is at/below ceiling (so the
    guard can refuse with real numbers). Pure: unit-tested."""
    primary = None
    for region, per_az in prices_by_region:
        if not per_az:
            continue
        az, price = min(per_az.items(), key=lambda kv: kv[1])
        if primary is None:
            primary = (None, az, price, per_az)
        if price <= ceiling:
            return region, az, price, per_az
    if primary is not None:
        return primary
    return None, None, float("inf"), {}


class AwsBackend:
    def __init__(self, cfg, ec2, ec2_by_region=None):
        self.cfg = cfg
        self.ec2 = ec2
        self.ec2_by_region = ec2_by_region or {cfg.region: ec2}
        self._launch_region = cfg.region

    def _client(self, region):
        return self.ec2_by_region[region]

    def running_count(self):
        return sum(count_running_phasec(c)
                   for c in self.ec2_by_region.values())

    def price_and_az(self):
        ceiling = guard.PRICE_CEILINGS[self.cfg.itype]
        prices = []
        for region in self.cfg.regions:
            client = self.ec2_by_region.get(region)
            if client is None:
                continue
            _, _, per_az = cheapest_az_price(client, self.cfg.itype)
            prices.append((region, per_az))
        region, az, price, per_az = pick_region_az(prices, ceiling)
        self._launch_region = region or self.cfg.region
        return az, price, per_az

    def _launch_in(self, shard, region, az, price):
        cfg = self.cfg
        ec2 = self._client(region)
        subnet_id, az = pick_subnet(ec2, az,
                                    cfg.subnet_id if region == cfg.region
                                    else None)
        if cfg.subnet_id and region == cfg.region:
            # Override pins the AZ: re-price in that AZ for the guard record.
            _, _, per_az = cheapest_az_price(ec2, cfg.itype)
            price = per_az.get(az, price)
        ami_id = (cfg.ami_id if region == cfg.region else None) \
            or latest_ami(ec2)
        snapshot_size = None
        snapshot = cfg.model_snapshot if region == cfg.region else None
        if snapshot:
            snap = ec2.describe_snapshots(
                SnapshotIds=[snapshot])["Snapshots"][0]
            snapshot_size = snap.get("VolumeSize")
        spec = build_launch_spec(cfg, shard, az, subnet_id, ami_id,
                                 snapshot_size=snapshot_size)
        if not snapshot:
            spec["BlockDeviceMappings"] = [
                d for d in spec["BlockDeviceMappings"]
                if d["DeviceName"] == "/dev/sda1"]
        resp = ec2.run_instances(**spec)
        inst = resp["Instances"][0]
        launch_dt = inst.get("LaunchTime") or datetime.now(timezone.utc)
        return Handle(instance_id=inst["InstanceId"], az=az, price=price,
                      launch_dt=launch_dt, region=region)

    def launch(self, shard, az, price):
        ceiling = guard.PRICE_CEILINGS[self.cfg.itype]
        order = [self._launch_region] + [
            r for r in self.cfg.regions if r != self._launch_region]
        last_exc = None
        for region in order:
            client = self.ec2_by_region.get(region)
            if client is None:
                continue
            if region != self._launch_region:
                az_r, price_r, _ = cheapest_az_price(client, self.cfg.itype)
                if price_r > ceiling:
                    print(f"[{shard.label}] fallback {region}: "
                          f"${price_r:.2f} above ceiling ${ceiling:.2f} — "
                          f"skipping", flush=True)
                    continue
                az, price = az_r, price_r
            try:
                return self._launch_in(shard, region, az, price)
            except Exception as exc:
                code = getattr(exc, "response", {}).get(
                    "Error", {}).get("Code", "") \
                    if hasattr(exc, "response") else ""
                if code in CAPACITY_ERRORS or \
                        any(e in str(exc) for e in CAPACITY_ERRORS):
                    print(f"[{shard.label}] launch {region} blocked "
                          f"({code or 'capacity'}) — trying next region",
                          flush=True)
                    last_exc = exc
                    continue
                raise
        raise last_exc

    def state(self, handle):
        resp = self._client(handle.region).describe_instances(
            InstanceIds=[handle.instance_id])
        for res in resp.get("Reservations", []):
            for inst in res.get("Instances", []):
                name = inst.get("State", {}).get("Name", "")
                if name in ("terminated", "shutting-down"):
                    return "terminated"
                return "running"
        return "terminated"

    def terminate(self, handle):
        try:
            self._client(handle.region).terminate_instances(
                InstanceIds=[handle.instance_id])
        except Exception as exc:
            print(f"terminate {handle.instance_id} failed: {exc}", flush=True)

    def realized_price(self, handle, end_dt):
        return guard.realized_price(self._client(handle.region),
                                    self.cfg.itype, handle.az,
                                    handle.launch_dt, end_dt)


class LocalBackend:
    """Filesystem mode: instances are shard_runner subprocesses."""

    def __init__(self, cfg):
        self.cfg = cfg
        self._procs = {}
        self._lock = threading.Lock()
        self._counter = 0

    def running_count(self):
        with self._lock:
            return sum(1 for p in self._procs.values() if p.poll() is None)

    def price_and_az(self):
        price = self.cfg.price_override
        if price is None:
            price = guard.PRICE_CEILINGS[self.cfg.itype]
        return "local", price, {"local": price}

    def launch(self, shard, az, price):
        cfg = self.cfg
        runner = Path(__file__).resolve().parent / "shard_runner.py"
        cmd = [sys.executable, str(runner),
               "--local", str(shard.store.root),
               "--mode", cfg.mode,
               "--model-dir", cfg.model_dir,
               "--tp", str(cfg.tp),
               "--max-tokens", str(cfg.max_tokens),
               "--batch-records", str(cfg.batch_records),
               "--group", str(cfg.group),
               "--reasoning-effort", cfg.reasoning_effort,
               "--embed-batch", str(cfg.embed_batch)]
        if not cfg.no_stub:
            cmd.append("--stub")
        with self._lock:
            self._counter += 1
            n = self._counter
        shard_attempts = getattr(shard, "_attempts", 0)
        if cfg.stub_interrupt_first and shard_attempts == 0:
            cmd += ["--stub-interrupt-after-batches", "1"]
        if cfg.stub_hang_always:
            cmd += ["--stub-hang-after-batches", "1"]
        log_path = Path(shard.store.root) / "runner.log"
        log_path.parent.mkdir(parents=True, exist_ok=True)
        log_f = log_path.open("a", encoding="utf-8")
        proc = subprocess.Popen(cmd, stdout=log_f,
                                stderr=subprocess.STDOUT, text=True)
        iid = f"local-{shard.shard_id}-{n}"
        with self._lock:
            self._procs[iid] = proc
        return Handle(instance_id=iid, az="local", price=price,
                      launch_dt=datetime.now(timezone.utc), proc=proc,
                      log_f=log_f)

    def state(self, handle):
        if handle.proc.poll() is not None:
            if handle.log_f is not None and not handle.log_f.closed:
                handle.log_f.close()
            return "terminated"
        return "running"

    def terminate(self, handle):
        proc = handle.proc
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=10)

    def realized_price(self, handle, end_dt):
        return handle.price


# ---------------------------------------------------------------------------
# Orchestrator
# ---------------------------------------------------------------------------

class MemoryLedger:
    """Empty in-memory ledger for AWS dry-runs (no S3 read)."""

    def read_rows(self):
        return []

    def append(self, row):
        return row

    def describe(self):
        return "memory://dry-run (WOULD read S3 ledger)"


class Orchestrator:
    def __init__(self, cfg, backend, ledger):
        self.cfg = cfg
        self.backend = backend
        self.ledger = ledger
        self._launch_lock = threading.Lock()

    # -- marker / progress reads --------------------------------------------

    def _records_done(self, shard):
        for name in ("DONE.json", "progress.json", "INTERRUPTED.json"):
            payload = read_json(shard.store, name)
            if payload and payload.get("records_done") is not None:
                return int(payload["records_done"])
        return 0

    def _heartbeat_ts(self, shard):
        payload = read_json(shard.store, "heartbeat.json")
        if payload and payload.get("ts") is not None:
            try:
                return float(payload["ts"])
            except (TypeError, ValueError):
                return None
        return None

    def _clear_stale_markers(self, shard):
        for name in ("INTERRUPTED.json", "FAILED.json", "runner_exit.json",
                     "heartbeat.json"):
            shard.store.delete(name)

    # -- spend ---------------------------------------------------------------

    def _record_attempt_spend(self, shard, handle, outcome):
        end_dt = datetime.now(timezone.utc)
        if self.cfg.simulated_hours is not None:
            hours = float(self.cfg.simulated_hours)
        else:
            hours = max((end_dt - handle.launch_dt).total_seconds() / 3600.0, 0.0)
        price = self.backend.realized_price(handle, end_dt)
        price_source = "realized"
        if price is None:
            price = handle.price
            price_source = "launch_fallback"
        event = {"DONE": "shard_complete", "FAILED": "shard_failed"}.get(
            outcome, "shard_interrupted")
        row = guard.record_spend(
            self.ledger, shard.family, shard.shard_id, event,
            handle.instance_id, self.cfg.itype, handle.az, hours, price,
            records_done=self._records_done(shard),
            price_source=price_source, mode=self.cfg.mode)
        print(f"[{shard.label}] spend {event}: {hours:.3f}h x ${price:.2f} "
              f"= ${row['cost_usd']:.2f} ({price_source})", flush=True)
        return row

    # -- poll one attempt ------------------------------------------------------

    def _poll_attempt(self, shard, handle):
        """Wait for a terminal outcome. Returns DONE/FAILED/INTERRUPTED/
        SPOT_TERMINATED/CRASH/STUCK."""
        launch_epoch = handle.launch_dt.timestamp()
        while True:
            store = shard.store
            if store.exists("DONE.json"):
                return "DONE"
            if store.exists("FAILED.json"):
                return "FAILED"
            if store.exists("INTERRUPTED.json"):
                return "INTERRUPTED"
            if self.backend.state(handle) == "terminated":
                # Markers can lag termination by a poll cycle: re-check.
                if store.exists("DONE.json"):
                    return "DONE"
                if store.exists("FAILED.json"):
                    return "FAILED"
                if store.exists("INTERRUPTED.json"):
                    return "INTERRUPTED"
                rc = None
                if handle.proc is not None:
                    rc = handle.proc.returncode
                else:
                    exit_marker = read_json(store, "runner_exit.json")
                    if exit_marker:
                        rc = exit_marker.get("rc")
                if rc == shard_runner.EXIT_INTERRUPTED:
                    return "INTERRUPTED"
                if rc == shard_runner.EXIT_FATAL:
                    return "FAILED"
                if rc == shard_runner.EXIT_DONE:
                    return "FAILED"  # exit 0 without DONE: trust markers
                return "SPOT_TERMINATED" if rc is None else "CRASH"
            hb = self._heartbeat_ts(shard)
            last_beat = max(launch_epoch, hb) if hb else launch_epoch
            if time.time() - last_beat > self.cfg.stuck_s:
                print(f"[{shard.label}] stuck: no heartbeat for "
                      f"{time.time() - last_beat:.0f}s "
                      f"(threshold {self.cfg.stuck_s:.0f}s)", flush=True)
                return "STUCK"
            time.sleep(self.cfg.poll_s)

    # -- one shard -------------------------------------------------------------

    def run_shard(self, shard):
        cfg = self.cfg
        manifest = read_manifest(shard.store)
        state = get_stage_state(manifest, cfg.mode)
        if state == "done":
            print(f"[{shard.label}] stage {cfg.mode} already done — refusing",
                  flush=True)
            return {"shard": shard.label, "status": "refused_done"}
        if state == "running" and not cfg.force:
            print(f"[{shard.label}] stage {cfg.mode} is 'running' (another "
                  f"orchestrator?) — refusing without --force", flush=True)
            return {"shard": shard.label, "status": "refused_running"}
        relaunches = 0
        stuck_relaunch_used = False
        attempt = 0
        total_cost = 0.0
        while True:
            attempt += 1
            shard._attempts = attempt - 1
            with self._launch_lock:
                az, price, per_az = self.backend.price_and_az()
                running = self.backend.running_count()
                decision, reason = guard.may_launch(
                    self.ledger, cfg.itype, price, shard.family, running)
                print(f"[{shard.label}] guard {decision}: {reason} "
                      f"(az={az} prices={per_az})", flush=True)
                if decision != guard.LAUNCH:
                    return {"shard": shard.label, "status": "refused_guard",
                            "decision": decision, "reason": reason,
                            "cost_usd": round(total_cost, 2)}
                self._clear_stale_markers(shard)
                handle = self.backend.launch(shard, az, price)
            print(f"[{shard.label}] attempt {attempt}: instance "
                  f"{handle.instance_id} az={handle.az} price=${price:.2f}",
                  flush=True)
            update_manifest(shard.store, cfg.mode, "running",
                            instance_id=handle.instance_id,
                            launched_at=datetime.now(timezone.utc).isoformat(),
                            attempt=attempt)
            outcome = self._poll_attempt(shard, handle)
            print(f"[{shard.label}] attempt {attempt} outcome: {outcome}",
                  flush=True)
            if outcome == "STUCK":
                self.backend.terminate(handle)
            row = self._record_attempt_spend(shard, handle, outcome)
            total_cost += row["cost_usd"]
            if outcome == "DONE":
                self.backend.terminate(handle)
                update_manifest(shard.store, cfg.mode, "done",
                                instance_id=handle.instance_id,
                                cost_usd=round(total_cost, 2),
                                records_done=self._records_done(shard),
                                finished_at=datetime.now(timezone.utc).isoformat())
                return {"shard": shard.label, "status": "done",
                        "attempts": attempt, "cost_usd": round(total_cost, 2)}
            if outcome == "FAILED":
                self.backend.terminate(handle)
                failed = read_json(shard.store, "FAILED.json") or {}
                update_manifest(shard.store, cfg.mode, "failed",
                                reason=failed.get("reason", "runner_failed"),
                                cost_usd=round(total_cost, 2),
                                finished_at=datetime.now(timezone.utc).isoformat())
                return {"shard": shard.label, "status": "failed",
                        "attempts": attempt, "cost_usd": round(total_cost, 2)}
            # INTERRUPTED / SPOT_TERMINATED / CRASH / STUCK: relaunch path.
            self.backend.terminate(handle)
            if outcome == "STUCK" and stuck_relaunch_used:
                update_manifest(shard.store, cfg.mode, "failed",
                                reason="stuck_twice",
                                cost_usd=round(total_cost, 2),
                                finished_at=datetime.now(timezone.utc).isoformat())
                return {"shard": shard.label, "status": "failed",
                        "attempts": attempt, "cost_usd": round(total_cost, 2),
                        "reason": "stuck_twice"}
            if outcome == "STUCK":
                stuck_relaunch_used = True
            relaunches += 1
            if relaunches > cfg.max_relaunches:
                update_manifest(shard.store, cfg.mode, "failed",
                                reason=f"max_relaunches_exceeded ({outcome})",
                                cost_usd=round(total_cost, 2),
                                finished_at=datetime.now(timezone.utc).isoformat())
                return {"shard": shard.label, "status": "failed",
                        "attempts": attempt, "cost_usd": round(total_cost, 2),
                        "reason": "max_relaunches_exceeded"}
            print(f"[{shard.label}] relaunching ({relaunches}/"
                  f"{cfg.max_relaunches}) — runner resume skips finished "
                  f"part files", flush=True)

    # -- all shards --------------------------------------------------------------

    def run(self, shards):
        results = []
        with ThreadPoolExecutor(
                max_workers=self.cfg.effective_concurrency) as pool:
            futures = {pool.submit(self.run_shard, s): s for s in shards}
            for fut in as_completed(futures):
                shard = futures[fut]
                try:
                    results.append(fut.result())
                except Exception as exc:
                    print(f"[{shard.label}] orchestrator error: {exc}",
                          flush=True)
                    results.append({"shard": shard.label, "status": "failed",
                                    "reason": f"orchestrator_error: {exc}"})
        return results


def exit_code_for(results):
    if any(r["status"] == "failed" for r in results):
        return EXIT_FAILED
    if any(r["status"].startswith("refused") for r in results):
        return EXIT_REFUSED
    return EXIT_OK


# ---------------------------------------------------------------------------
# Shard discovery
# ---------------------------------------------------------------------------

def shard_prefix_key(family, shard_id):
    return f"{guard.PHASEC_PREFIX}/{family}/{shard_id}"


def discover_shards(cfg, s3=None, shard_ids=None):
    """Build ShardRefs (explicit ids, or --all-pending discovery)."""
    fam = guard.canonical_family(cfg.family)
    if fam is None:
        raise ValueError(f"unknown family {cfg.family!r}")
    if cfg.local_root:
        base = Path(cfg.local_root) / fam
        if shard_ids:
            ids = shard_ids
        else:
            ids = sorted(p.name for p in base.iterdir() if p.is_dir()) \
                if base.is_dir() else []
        refs = [ShardRef(fam, sid, LocalStore(base / sid), str(base / sid))
                for sid in ids]
    else:
        if shard_ids:
            ids = shard_ids
        else:
            resp = s3.list_objects_v2(
                Bucket=cfg.bucket,
                Prefix=f"{guard.PHASEC_PREFIX}/{fam}/", Delimiter="/")
            ids = sorted(
                cp["Prefix"].rstrip("/").rsplit("/", 1)[-1]
                for cp in resp.get("CommonPrefixes", []))
        refs = [ShardRef(fam, sid,
                         S3Store(s3, cfg.bucket, shard_prefix_key(fam, sid)),
                         shard_prefix_key(fam, sid))
                for sid in ids]
    if shard_ids:
        return refs
    # --all-pending: keep shards whose stage is pending (or failed with
    # --retry-failed). Done/running shards are skipped here; run_shard
    # re-checks at launch time.
    kept = []
    for ref in refs:
        state = get_stage_state(read_manifest(ref.store), cfg.mode)
        if state in (None, "pending") or (cfg.retry_failed and state == "failed"):
            kept.append(ref)
        else:
            print(f"[{ref.label}] skipping: stage {cfg.mode}={state}",
                  flush=True)
    return kept


# ---------------------------------------------------------------------------
# Dry-run
# ---------------------------------------------------------------------------

def dry_run_plan(cfg, shards, ledger):
    """Print every would-be AWS call. Makes none. Returns exit code."""
    ceiling = guard.PRICE_CEILINGS.get(cfg.itype)
    if ceiling is None:
        print(f"HALT: no price ceiling defined for {cfg.itype}")
        return EXIT_REFUSED
    price = cfg.price_override if cfg.price_override is not None else ceiling
    price_note = ("--price-override" if cfg.price_override is not None
                  else "assumed = ceiling (WOULD call "
                       "describe_spot_price_history for the live price)")
    az = f"{cfg.region}a (assumed cheapest; WOULD call describe_spot_price_history)"
    print("=== Phase C orchestrator DRY RUN (no AWS calls) ===")
    print(f"family={cfg.family} mode={cfg.mode} itype={cfg.itype} "
          f"region={cfg.region} concurrency={cfg.effective_concurrency}")
    print(f"ledger: {ledger.describe()}")
    print(f"price: ${price:.2f}/h ({price_note}); ceiling ${ceiling:.2f}/h")
    worst = EXIT_OK
    for shard in shards:
        print(f"\n--- shard {shard.label} ---")
        if cfg.local_root:
            state = get_stage_state(read_manifest(shard.store), cfg.mode)
            print(f"manifest stage {cfg.mode}: {state}")
            if state == "done":
                print("REFUSE: stage already done")
                worst = EXIT_REFUSED
                continue
        else:
            print(f"WOULD s3.get_object s3://{cfg.bucket}/"
                  f"{shard.prefix_key}/manifest.json (refuse if stage done)")
        decision, reason = guard.may_launch(ledger, cfg.itype, price,
                                            shard.family, 0)
        print(f"guard: {decision} — {reason}")
        if decision != guard.LAUNCH:
            print("REFUSE: guard blocks launch (exit 2)")
            worst = EXIT_REFUSED
            continue
        print(f"WOULD ec2.describe_spot_price_history InstanceTypes=[{cfg.itype}] "
              f"-> pick cheapest AZ")
        print(f"WOULD ec2.describe_subnets default-for-az in {az} "
              f"(or --subnet-id override)")
        print(f"WOULD ec2.describe_images '{DEFAULT_AMI_NAME}' -> latest AMI"
              if not cfg.ami_id else f"AMI: {cfg.ami_id} (--ami-id)")
        spec = build_launch_spec(
            cfg, shard, az, cfg.subnet_id or "<default-vpc-subnet>",
            cfg.ami_id or "<latest-dl-ami>")
        spec_print = dict(spec)
        spec_print["UserData"] = "<user-data below>"
        print("WOULD ec2.run_instances:")
        print(json.dumps(spec_print, indent=1, default=str))
        print("user-data:")
        print(build_user_data(cfg, shard))
        print("WOULD poll: s3 DONE/INTERRUPTED/FAILED + heartbeat.json "
              f"every {cfg.poll_s}s; ec2.describe_instances; stuck after "
              f"{cfg.stuck_s:.0f}s without heartbeat -> terminate + "
              f"relaunch once")
        print("WOULD on DONE: ec2.describe_spot_price_history (realized "
              "price) -> ledger append shard_complete -> "
              "ec2.terminate_instances -> s3.put_object manifest.json "
              "stage=done")
        print(f"WOULD on INTERRUPTED/Spot termination: ledger append "
              f"shard_interrupted -> relaunch (max {cfg.max_relaunches})")
    return worst


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def build_config(args):
    fam = guard.canonical_family(args.family)
    if fam is None:
        raise ValueError(f"unknown family {args.family!r} "
                         f"(known: {', '.join(guard.FAMILY_ENVELOPES)})")
    if args.reasoning_effort == "medium" and fam != "SC":
        raise ValueError("reasoning-effort medium is reserved for SC shards")
    regions = tuple(r.strip() for r in
                    getattr(args, "regions", "ap-south-1,us-east-1").split(",")
                    if r.strip()) or (args.region,)
    return Config(
        family=fam, mode=args.mode, itype=args.itype, region=args.region,
        regions=regions,
        max_concurrency=args.max_concurrency, dry_run=args.dry_run,
        local_root=args.local, ledger_file=args.ledger_file,
        bucket=args.bucket, iam_profile=args.iam_profile,
        model_snapshot=args.model_snapshot, ami_id=args.ami_id,
        subnet_id=args.subnet_id, security_group_id=args.security_group_id,
        key_name=args.key_name, max_relaunches=args.max_relaunches,
        poll_s=args.poll_s, stuck_s=args.stuck_min * 60.0,
        reasoning_effort=args.reasoning_effort, group=args.group,
        batch_records=args.batch_records, max_tokens=args.max_tokens,
        tp=args.tp, model_dir=args.model_dir, embed_batch=args.embed_batch,
        executor_prefix=args.executor_prefix,
        price_override=args.price_override,
        simulated_hours=args.simulated_hours,
        stub_interrupt_first=args.stub_interrupt_first,
        stub_hang_always=args.stub_hang_always, no_stub=args.no_stub,
        force=args.force, retry_failed=args.retry_failed)


def main(argv=None):
    ap = argparse.ArgumentParser(description="Phase C Spot orchestrator")
    ap.add_argument("--family", required=True)
    ap.add_argument("--shard-id", default=None)
    ap.add_argument("--all-pending", action="store_true")
    ap.add_argument("--mode", required=True, choices=["extract", "embed", "ocr"])
    ap.add_argument("--itype", default="g5.12xlarge")
    ap.add_argument("--region", default="ap-south-1")
    ap.add_argument("--regions", default="ap-south-1,us-east-1",
                    help="Spot launch order; capacity fallback across regions")
    ap.add_argument("--max-concurrency", type=int, default=8)
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--local", default=None,
                    help="local root DIR with {family}/{shard_id}/ shards")
    ap.add_argument("--ledger-file", default=None)
    ap.add_argument("--bucket", default=guard.BUCKET)
    ap.add_argument("--iam-profile", default="hc-copy-role",
                    help="IAM instance profile (SSM+S3); verify before launch")
    ap.add_argument("--model-snapshot", default=None,
                    help="EBS snapshot id holding the model (skips download)")
    ap.add_argument("--ami-id", default=None)
    ap.add_argument("--subnet-id", default=None)
    ap.add_argument("--security-group-id", default=None)
    ap.add_argument("--key-name", default=None)
    ap.add_argument("--max-relaunches", type=int, default=5)
    ap.add_argument("--poll-s", type=float, default=30.0)
    ap.add_argument("--stuck-min", type=float, default=30.0)
    ap.add_argument("--reasoning-effort", default="low",
                    choices=["low", "medium"])
    ap.add_argument("--group", type=int, default=5, choices=[5, 8])
    ap.add_argument("--batch-records", type=int, default=1000)
    ap.add_argument("--max-tokens", type=int, default=4096)
    ap.add_argument("--tp", type=int, default=4)
    ap.add_argument("--model-dir", default="/opt/phasec/gpt-oss-120b")
    ap.add_argument("--embed-batch", type=int, default=256)
    ap.add_argument("--executor-prefix",
                    default=f"{guard.PHASEC_PREFIX}/executor")
    ap.add_argument("--price-override", type=float, default=None,
                    help="dry-run/local price assumption")
    ap.add_argument("--simulated-hours", type=float, default=None,
                    help="local-mode test hook: bill this many hours/attempt")
    ap.add_argument("--stub-interrupt-first", action="store_true",
                    help="local: first attempt simulates a Spot interruption")
    ap.add_argument("--stub-hang-always", action="store_true",
                    help="local: runner hangs (stuck-detection test)")
    ap.add_argument("--no-stub", action="store_true",
                    help="local: run the real runner (needs GPU/model)")
    ap.add_argument("--force", action="store_true",
                    help="launch even if manifest stage is 'running'")
    ap.add_argument("--retry-failed", action="store_true",
                    help="--all-pending also picks up failed shards")
    args = ap.parse_args(argv)

    if not args.shard_id and not args.all_pending:
        print("pass --shard-id or --all-pending", file=sys.stderr)
        return EXIT_USAGE
    try:
        cfg = build_config(args)
    except ValueError as exc:
        print(f"config error: {exc}", file=sys.stderr)
        return EXIT_USAGE
    if cfg.itype not in guard.PRICE_CEILINGS:
        print(f"config error: no price ceiling for {cfg.itype} "
              f"(known: {', '.join(guard.PRICE_CEILINGS)})", file=sys.stderr)
        return EXIT_USAGE

    shard_ids = [args.shard_id] if args.shard_id else None

    if cfg.dry_run:
        ledger = (guard.LocalLedger(cfg.ledger_file) if cfg.ledger_file
                  else (guard.LocalLedger(Path(cfg.local_root) /
                                          "spend_ledger.jsonl")
                        if cfg.local_root else MemoryLedger()))
        shards = discover_shards(cfg, s3=None, shard_ids=shard_ids) \
            if cfg.local_root else [
                ShardRef(cfg.family, sid, None,
                         shard_prefix_key(cfg.family, sid))
                for sid in (shard_ids or ["<all-pending: WOULD list S3>"])]
        return dry_run_plan(cfg, shards, ledger)

    if cfg.local_root:
        ledger_path = cfg.ledger_file or str(
            Path(cfg.local_root) / "spend_ledger.jsonl")
        ledger = guard.LocalLedger(ledger_path)
        backend = LocalBackend(cfg)
        shards = discover_shards(cfg, shard_ids=shard_ids)
    else:
        import boto3  # lazy: AWS path only

        ec2 = boto3.client("ec2", region_name=cfg.region)
        s3 = boto3.client("s3", region_name=cfg.region)
        ledger = guard.default_ledger(cfg.ledger_file, s3_client=s3,
                                      bucket=cfg.bucket, region=cfg.region)
        ec2_by_region = {r: boto3.client("ec2", region_name=r)
                         for r in cfg.regions}
        backend = AwsBackend(cfg, ec2, ec2_by_region=ec2_by_region)
        shards = discover_shards(cfg, s3=s3, shard_ids=shard_ids)

    if not shards:
        print("no shards to run", flush=True)
        return EXIT_OK
    print(f"running {len(shards)} shard(s): "
          f"{[s.label for s in shards]}", flush=True)
    orch = Orchestrator(cfg, backend, ledger)
    results = orch.run(shards)
    print(json.dumps({"results": results}, indent=1))
    print(guard.report(ledger))
    return exit_code_for(results)


if __name__ == "__main__":
    sys.exit(main())
