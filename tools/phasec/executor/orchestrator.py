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
    regions: tuple = ("ap-south-1",)  # Mumbai-only (standing order); --regions opts out explicitly
    max_concurrency: int = 8
    dry_run: bool = False
    local_root: str = None
    ledger_file: str = None
    bucket: str = guard.BUCKET
    iam_profile: str = "hc-copy-profile"  # profile name (role: hc-copy-role)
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
    trimmed: bool = False
    batch_records: int = None  # None -> per-mode default (see resolved_batch_records)
    max_tokens: int = 4096
    tp: int = 4
    model_dir: str = "/opt/phasec/gpt-oss-120b"
    embed_batch: int = 256
    surya_only: bool = True       # ocr: Surya-only (JISHAN standing decision)
    fallback_itypes: tuple = ()   # capacity fallback, e.g. ("g4dn.2xlarge",)
    # Fleet supervisor (chunk/embed-first): persistent workers claim
    # shards from S3; supervisor keeps the fleet at target size.
    fleet: bool = False
    prewarm_workers: int = 2
    fleet_poll_s: float = 60.0
    # Hybrid OD (JISHAN 2026-12-03 11:27 IST): when Spot capacity
    # is dry, fill up to od_max_workers with on-demand workers;
    # Spot swaps back in as capacity returns and idle OD workers
    # are terminated. Guard mode lines bound OD burn.
    od_enabled: bool = False
    od_max_workers: int = 0
    od_itype: str = "g5.xlarge"
    worker_empty_timeout_s: float = 7200.0
    executor_prefix: str = f"{guard.PHASEC_PREFIX}/executor"
    price_override: float = None
    simulated_hours: float = None   # local-mode test hook for spend math
    stub_interrupt_first: bool = False
    stub_hang_always: bool = False
    no_stub: bool = False
    force: bool = False
    retry_failed: bool = False
    # Bedrock Batch fallback route (backend="bedrock"). Token means
    # default to the G8 measurement; re-gate numbers replace them at
    # trigger. Cap default is JISHAN's ~$12k fallback figure.
    backend: str = "spot"
    bedrock_model_id: str = "openai.gpt-oss-120b-1:0"
    bedrock_role_arn: str = None
    bedrock_cap_usd: float = guard.BEDROCK_INFERENCE_CAP
    bedrock_max_jobs: int = 100
    bedrock_mean_in_tokens: float = 1893.7
    bedrock_mean_out_tokens: float = 994.7
    bedrock_poll_s: float = 60.0
    bedrock_max_records_per_job: int = 100_000
    bedrock_max_input_bytes: int = 900_000_000

    @property
    def effective_concurrency(self):
        cap = guard.MODE_MAX_CONCURRENCY.get(self.mode, guard.MAX_CONCURRENCY)
        return max(1, min(self.max_concurrency, cap))

    @property
    def resolved_batch_records(self):
        """Checkpoint batch size: explicit --batch-records wins;
        otherwise the per-mode default (embed checkpoints every
        8192 texts ~1 min of GPU work; OCR every 20 docs; extract
        every 1000 records). The runner mirrors these defaults,
        but user-data passes the value explicitly, so the
        orchestrator must resolve it here."""
        if self.batch_records is not None:
            return int(self.batch_records)
        return {"embed": 8192, "ocr": 20}.get(self.mode, 1000)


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


def ocr_second_pass_owed(manifest):
    """True when a shard's OCR finished but the OCR second pass
    (phasec build-records --ocr-texts) has not folded the OCR
    texts into chunks/records/texts yet.

    The chunk stage runs before OCR for most shards, so queued
    docs sit with text_source=none until the second pass chunks
    their OCR text. counts.docs_ocr is the queued-doc count the
    chunk stage recorded; the second pass recomputes it to the
    still-queued remainder (0 when every queued doc resolved).
    Shards whose OCR is not done, or whose embed is mid-run
    (texts would change under it), are not owed yet. Runs are
    capped: a shard whose queued docs never resolve (renderer
    skips) must surface as a residual, not loop forever.
    """
    if not isinstance(manifest, dict):
        return False
    if get_stage_state(manifest, "ocr") != "done":
        return False
    if get_stage_state(manifest, "embed") == "running":
        return False
    counts = manifest.get("counts") or {}
    if not (counts.get("docs_ocr") or 0):
        return False
    if (counts.get("ocr_second_pass_runs") or 0) >= 3:
        return False
    return True


def second_pass_requeue_ocr(manifest):
    """True when a finished second pass left docs still queued.

    A doc still queued after the pass has no usable OCR text
    (missing row, empty row, or text that derives zero
    chunks); nothing else re-runs OCR for it, so the OCR stage
    goes back to pending and the fleet OCRs it again. Bounded
    by the runs cap in ocr_second_pass_owed: after 3 passes
    the shard stops being owed and surfaces as a residual.
    """
    if not isinstance(manifest, dict):
        return False
    counts = manifest.get("counts") or {}
    return bool(counts.get("docs_ocr") or 0)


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


def list_phasec_instances(ec2):
    """Live phasec instances (shard runners + fleet workers).

    Returns dicts {instance_id, itype, az, state, launch_dt, tags}.
    Filters on the phasec:mode tag, which both launch paths set.
    """
    out = []
    kwargs = {"Filters": [
        {"Name": "tag-key", "Values": ["phasec:mode"]},
        {"Name": "instance-state-name", "Values": ["pending", "running"]}]}
    while True:
        resp = ec2.describe_instances(**kwargs)
        for res in resp.get("Reservations", []):
            for inst in res.get("Instances", []):
                tags = {t["Key"]: t["Value"]
                        for t in inst.get("Tags", [])}
                out.append({
                    "instance_id": inst["InstanceId"],
                    "itype": inst["InstanceType"],
                    "az": inst["Placement"]["AvailabilityZone"],
                    "state": inst["State"]["Name"],
                    "launch_dt": inst.get("LaunchTime"),
                    "tags": tags,
                })
        token = resp.get("NextToken")
        if not token:
            return out
        kwargs["NextToken"] = token


def count_running_phasec(ec2, mode=None):
    """Live phasec instances, optionally only one mode's."""
    insts = list_phasec_instances(ec2)
    if mode is not None:
        insts = [i for i in insts if i["tags"].get("phasec:mode") == mode]
    return len(insts)


def phasec_vcpus(insts, mode=None, market=None):
    """G vCPUs held by phasec instances (optionally one mode/market).

    Spot and OD draw on separate regional G quotas, so market
    filtering keeps each quota check honest. Instances without a
    phasec:market tag are Spot (pre-OD launches).
    """
    total = 0
    for i in insts:
        if mode is not None and i["tags"].get("phasec:mode") != mode:
            continue
        if market is not None and \
                i["tags"].get("phasec:market", "spot") != market:
            continue
        total += guard.ITYPE_VCPU.get(i["itype"], 0)
    return total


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
# GPU util sampler: appends nvidia-smi samples to a local JSONL and
# uploads it to _bootstrap/jv-phasec/fleet-util/{instance_id}.jsonl
# every 60s (fleet saturation evidence; see fleet_worker.py).
util_sampler() {
  local f=/opt/phasec/fleet-util.jsonl
  : > "$$f"
  while true; do
    local line
    line=$(nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu --format=csv,noheader,nounits 2>/dev/null | head -1)
    if [ -n "$$line" ]; then
      local util mem_used mem_total temp
      IFS=',' read -r util mem_used mem_total temp <<< "$$line"
      printf '{"ts": %s, "instance_id": "%s", "shard": "%s", "mode": "%s", "gpu_util_pct": %s, "mem_used_mib": %s, "mem_total_mib": %s, "temp_c": %s}\n' \
        "$(date +%s)" "$$IID" "$SHARD_PREFIX" "$MODE" \
        "$$(echo $$util | tr -d ' ')" "$$(echo $$mem_used | tr -d ' ')" \
        "$$(echo $$mem_total | tr -d ' ')" "$$(echo $$temp | tr -d ' ')" >> "$$f" || true
      aws s3 cp "$$f" "s3://$BUCKET/_bootstrap/jv-phasec/fleet-util/$$IID.jsonl" >/dev/null 2>&1 || true
    fi
    sleep 60
  done
}
util_sampler &
SAMPLER_PID=$$!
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
    --embed-batch $embed_batch $trimmed_flag $surya_flag
  RC=$$?
else
  printf '{"mode": "%s", "reason": "setup_failed", "setup_rc": %s, "instance_id": "%s"}' "$MODE" "$$SETUP_RC" "$$IID" | aws s3 cp - "s3://$BUCKET/$SHARD_PREFIX/FAILED.json" || true
fi
printf '{"rc": %s, "setup_rc": %s, "instance_id": "%s"}' "$$RC" "$$SETUP_RC" "$$IID" | aws s3 cp - "s3://$BUCKET/$SHARD_PREFIX/runner_exit.json" || true
kill $$SAMPLER_PID 2>/dev/null || true
shutdown -h now
""")


WORKER_USER_DATA = Template("""#!/bin/bash
# Phase C fleet worker bootstrap (chunk/embed-first). Setup once,
# then fleet_worker.py claims shards from S3 until the queues
# drain; shutdown at the end self-terminates the instance.
set -uo pipefail
exec > >(tee -a /var/log/phasec-userdata.log) 2>&1
BUCKET="$bucket"
EXECUTOR_PREFIX="$executor_prefix"
export MODE="fleet" SURYA_ONLY="$surya_only" BUCKET
export JV_EMBED_MODEL_DIR="/opt/phasec/models/bge-m3"
export HF_HUB_OFFLINE="1" TRANSFORMERS_OFFLINE="1"
export MODEL_SNAPSHOT="0" MODEL_DIR="$model_dir"
mkdir -p /opt/phasec
TOKEN=$(curl -s -X PUT -H "X-aws-ec2-metadata-token-ttl-seconds: 300" http://169.254.169.254/latest/api/token || true)
IID=$(curl -s -H "X-aws-ec2-metadata-token: $$TOKEN" http://169.254.169.254/latest/meta-data/instance-id || echo unknown)
AZ=$(curl -s -H "X-aws-ec2-metadata-token: $$TOKEN" http://169.254.169.254/latest/meta-data/placement/availability-zone || echo unknown)
export INSTANCE_ID="$$IID" AZ="$$AZ" ITYPE="$itype" LAUNCH_PRICE="$launch_price" MARKET="$market"
for f in shard_runner.py fleet_worker.py guard.py setup.sh; do
  aws s3 cp "s3://$BUCKET/$EXECUTOR_PREFIX/$$f" "/opt/phasec/$$f"
done
chmod +x /opt/phasec/setup.sh
/opt/phasec/setup.sh
SETUP_RC=$$?
RC=4
if [ $$SETUP_RC -eq 0 ]; then
  /opt/phasec/venv/bin/python /opt/phasec/fleet_worker.py \\
    --bucket "$BUCKET" --region "$region" --mode $mode \\
    --empty-timeout-s $empty_timeout_s $surya_flag
  RC=$$?
else
  printf '{"ts": %s, "state": "setup_failed", "setup_rc": %s, "instance_id": "%s"}' "$(date +%s)" "$$SETUP_RC" "$$IID" | aws s3 cp - "s3://$BUCKET/_bootstrap/jv-phasec/fleet-workers/$$IID.json" || true
fi
printf '{"rc": %s, "setup_rc": %s, "instance_id": "%s"}' "$$RC" "$$SETUP_RC" "$$IID" | aws s3 cp - "s3://$BUCKET/_bootstrap/jv-phasec/fleet-workers/$$IID.exit.json" || true
aws s3 cp /opt/phasec/setup.log "s3://$BUCKET/_bootstrap/jv-phasec/fleet-workers/$$IID.setup.log" || true
aws s3 cp /var/log/phasec-userdata.log "s3://$BUCKET/_bootstrap/jv-phasec/fleet-workers/$$IID.userdata.log" || true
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
        batch_records=cfg.resolved_batch_records,
        group=cfg.group,
        reasoning_effort=cfg.reasoning_effort,
        embed_batch=cfg.embed_batch,
        trimmed_flag="--trimmed" if cfg.trimmed else "",
        surya_flag=("--surya-only" if cfg.surya_only
                    else "--no-surya-only") if cfg.mode == "ocr" else "",
    )


def build_worker_user_data(cfg, itype, launch_price, market="spot"):
    return WORKER_USER_DATA.safe_substitute(
        bucket=cfg.bucket,
        executor_prefix=cfg.executor_prefix,
        surya_only="1" if cfg.surya_only else "0",
        model_dir=cfg.model_dir,
        itype=itype,
        launch_price=f"{launch_price:.4f}",
        market=market,
        region=cfg.region,
        empty_timeout_s=int(cfg.worker_empty_timeout_s),
        surya_flag="--surya-only" if cfg.surya_only else "--no-surya-only",
        mode=cfg.mode if cfg.mode in ("ocr", "embed") else "any",
    )


def shard_tags(cfg, shard):
    return [
        {"Key": "Name", "Value": f"phasec-{shard.family}-{shard.shard_id}-{cfg.mode}"},
        {"Key": "phasec:shard", "Value": shard.shard_id},
        {"Key": "phasec:family", "Value": shard.family},
        {"Key": "phasec:mode", "Value": cfg.mode},
    ]


def build_launch_spec(cfg, shard, az, subnet_id, ami_id, snapshot_size=None,
                      itype=None):
    """run_instances kwargs for one shard. Pure: unit-tested directly."""
    itype = itype or cfg.itype
    ceiling = guard.PRICE_CEILINGS[itype]
    tags = shard_tags(cfg, shard)
    iface = {"DeviceIndex": 0, "AssociatePublicIpAddress": True}
    if subnet_id:
        iface["SubnetId"] = subnet_id
    if cfg.security_group_id:
        iface["Groups"] = [cfg.security_group_id]
    # Extract needs room for the 63GB model; ocr/embed/fleet boxes
    # carry only Surya/bge-m3 weights + transient page renders.
    volume_gb = 300 if cfg.mode == "extract" else 120
    devices = [{"DeviceName": "/dev/sda1",
                "Ebs": {"VolumeSize": volume_gb, "VolumeType": "gp3",
                        "DeleteOnTermination": True}}]
    if cfg.model_snapshot:
        ebs = {"SnapshotId": cfg.model_snapshot, "VolumeType": "gp3",
               "DeleteOnTermination": True}
        if snapshot_size:
            ebs["VolumeSize"] = int(snapshot_size)
        devices.append({"DeviceName": "/dev/sdf", "Ebs": ebs})
    spec = {
        "ImageId": ami_id,
        "InstanceType": itype,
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

def build_worker_launch_spec(cfg, worker_name, subnet_id, ami_id, itype,
                             launch_price, market="spot"):
    """run_instances kwargs for one fleet worker. Pure: unit-tested."""
    ceiling = guard.PRICE_CEILINGS[itype]
    tags = [
        {"Key": "Name", "Value": f"phasec-fleet-{cfg.mode}-{worker_name}"},
        {"Key": "phasec:worker", "Value": "1"},
        {"Key": "phasec:fleet", "Value": "chunkfirst"},
        {"Key": "phasec:mode", "Value": cfg.mode},
        {"Key": "phasec:market", "Value": market},
    ]
    iface = {"DeviceIndex": 0, "AssociatePublicIpAddress": True}
    if subnet_id:
        iface["SubnetId"] = subnet_id
    if cfg.security_group_id:
        iface["Groups"] = [cfg.security_group_id]
    spec = {
        "ImageId": ami_id,
        "InstanceType": itype,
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
        "BlockDeviceMappings": [{"DeviceName": "/dev/sda1",
                                 "Ebs": {"VolumeSize": 120,
                                         "VolumeType": "gp3",
                                         "DeleteOnTermination": True}}],
        "TagSpecifications": [
            {"ResourceType": "instance", "Tags": tags},
            {"ResourceType": "volume", "Tags": tags},
        ],
        "UserData": build_worker_user_data(cfg, itype, launch_price,
                                           market=market),
        "InstanceInitiatedShutdownBehavior": "terminate",
        "MetadataOptions": {"HttpEndpoint": "enabled",
                            "HttpTokens": "required",
                            "HttpPutResponseHopLimit": 1},
        "EbsOptimized": True,
    }
    if market == "od":
        # On-demand: no market options; the guard's mode line
        # caps bound the burn (hybrid OD, JISHAN 2026-12-03).
        del spec["InstanceMarketOptions"]
    if cfg.key_name:
        spec["KeyName"] = cfg.key_name
    return spec


@dataclass
class Handle:
    instance_id: str
    az: str
    price: float
    launch_dt: datetime
    region: str = "ap-south-1"
    itype: str = None
    market: str = "spot"
    proc: object = None
    log_f: object = None
    # Bedrock backend state (unused on the Spot/local paths).
    job_arn: str = None
    collector: object = None
    stop_requested: bool = False
    attempt_input_tokens: int = 0
    attempt_output_tokens: int = 0
    attempt_records_done: int = 0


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

    def live_instances(self):
        insts = []
        for region, client in self.ec2_by_region.items():
            try:
                region_insts = list_phasec_instances(client)
            except Exception as exc:
                # One region's endpoint timing out must not blind
                # the whole fleet view (proxy bad stretches).
                print(f"[fleet] live_instances {region} failed: {exc}",
                      flush=True)
                continue
            for i in region_insts:
                i["region"] = region
                insts.append(i)
        return insts

    def running_count(self, mode=None):
        return sum(count_running_phasec(c, mode=mode)
                   for c in self.ec2_by_region.values())

    def running_vcpus(self, mode=None):
        return phasec_vcpus(self.live_instances(), mode=mode)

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

    def _candidates(self):
        """(region, itype, az, price) launch candidates, best first.

        Region order, then primary itype before fallbacks, then
        cheapest AZ first. Only candidates at/below their itype
        ceiling are returned (never chase price).
        """
        cfg = self.cfg
        itypes = [cfg.itype] + [t for t in cfg.fallback_itypes
                                if t != cfg.itype]
        per_tier = []  # one candidate list per (region, itype)
        for region in cfg.regions:
            client = self.ec2_by_region.get(region)
            if client is None:
                continue
            for itype in itypes:
                ceiling = guard.PRICE_CEILINGS.get(itype)
                if ceiling is None:
                    continue
                _, _, per_az = cheapest_az_price(client, itype)
                cands = [(region, itype, az, price)
                         for az, price in sorted(per_az.items(),
                                                 key=lambda kv: kv[1])
                         if price <= ceiling]
                # Last resort per itype: let EC2 pick the AZ (AWS
                # capacity errors sometimes clear when no AZ is
                # pinned). Priced at the max AZ price for guard
                # conservatism; the realized AZ/price come from
                # the launch response.
                if per_az and max(per_az.values()) <= ceiling:
                    cands.append((region, itype, None,
                                  max(per_az.values())))
                per_tier.append(cands)
        # Round-robin across (region, itype) tiers: best AZ of
        # every tier before second AZs, so a dry region/itype
        # reaches fallbacks (other itypes AND other regions) in
        # the first minute of the hunt.
        out = []
        depth = max((len(c) for c in per_tier), default=0)
        for i in range(depth):
            for cands in per_tier:
                if i < len(cands):
                    out.append(cands[i])
        return out

    def _launch_in(self, shard, region, az, price, itype=None):
        cfg = self.cfg
        itype = itype or cfg.itype
        ec2 = self._client(region)
        if az is None:
            subnet_id = None  # EC2 picks AZ + default subnet
        else:
            subnet_id, az = pick_subnet(
                ec2, az, cfg.subnet_id if region == cfg.region else None)
        if cfg.subnet_id and region == cfg.region:
            # Override pins the AZ: re-price in that AZ for the guard record.
            _, _, per_az = cheapest_az_price(ec2, itype)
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
                                 snapshot_size=snapshot_size, itype=itype)
        if not snapshot:
            spec["BlockDeviceMappings"] = [
                d for d in spec["BlockDeviceMappings"]
                if d["DeviceName"] == "/dev/sda1"]
        resp = ec2.run_instances(**spec)
        inst = resp["Instances"][0]
        launch_dt = inst.get("LaunchTime") or datetime.now(timezone.utc)
        if az is None:
            az = inst.get("Placement", {}).get("AvailabilityZone", "unknown")
            _, _, per_az = cheapest_az_price(ec2, itype)
            price = per_az.get(az, price)
        return Handle(instance_id=inst["InstanceId"], az=az, price=price,
                      launch_dt=launch_dt, region=region, itype=itype)

    def launch(self, shard, az, price):
        """Capacity hunt: every AZ, then fallback itypes, then regions."""
        candidates = self._candidates()
        if not candidates:
            candidates = [(self._launch_region, self.cfg.itype, az, price)]
        last_exc = None
        for region, itype, cand_az, cand_price in candidates:
            try:
                return self._launch_in(shard, region, cand_az, cand_price,
                                       itype=itype)
            except Exception as exc:
                code = (getattr(exc, "response", None) or {}).get(
                    "Error", {}).get("Code", "") \
                    if hasattr(exc, "response") else ""
                if code in CAPACITY_ERRORS or \
                        any(e in str(exc) for e in CAPACITY_ERRORS):
                    print(f"[{shard.label}] launch {region} {itype} "
                          f"{cand_az} blocked ({code or 'capacity'}) — "
                          f"trying next candidate", flush=True)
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
        if getattr(handle, "market", "spot") == "od":
            return handle.price  # OD list rate is fixed
        return guard.realized_price(self._client(handle.region),
                                    handle.itype or self.cfg.itype,
                                    handle.az,
                                    handle.launch_dt, end_dt)

    def launch_worker(self, worker_name):
        """Launch one fleet worker via the same capacity hunt.

        Returns a Handle, or raises the last capacity error when
        every candidate AZ/itype is dry. AZ choice spreads workers:
        among candidates of the best (region, itype) tier, prefer
        the AZ holding the fewest live workers.
        """
        candidates = self._candidates()
        if not candidates:
            raise RuntimeError(
                "no Spot candidate at/below ceiling for "
                f"{self.cfg.itype} (+fallbacks {self.cfg.fallback_itypes})")
        live = self.live_instances()
        workers_per_az = {}
        for i in live:
            if i["tags"].get("phasec:worker") == "1":
                workers_per_az[i["az"]] = workers_per_az.get(i["az"], 0) + 1
        # Preserve the round-robin hunt order (best AZ of every
        # itype first); within one round prefer 4-vCPU itypes
        # (one GPU each: a 2xlarge burns twice the mode vCPU
        # share per GPU, and the share cap binds before the
        # worker count does — embed sat at 15/24 workers on
        # 96/96 vCPUs, 2026-12-05), then AZs holding fewer
        # workers so the fleet spreads across AZs.
        rank = {}
        seen = {}
        for region, itype, az, price in candidates:
            key = (region, itype)
            rank[(region, itype, az)] = seen.get(key, 0)
            seen[key] = seen.get(key, 0) + 1
        candidates.sort(key=lambda c: (rank[(c[0], c[1], c[2])],
                                       guard.ITYPE_VCPU.get(c[1], 99),
                                       workers_per_az.get(c[2], 0),
                                       c[3]))
        # A fallback itype with more vCPUs must still fit the mode
        # share (e.g. g4dn.2xlarge at 44/48 OCR vCPUs does not fit).
        mode_cap = guard.MODE_VCPU_CAPS.get(self.cfg.mode)
        if mode_cap is not None:
            mode_vcpus = phasec_vcpus(live, mode=self.cfg.mode,
                                      market="spot")
            total_vcpus = phasec_vcpus(live, market="spot")
            candidates = [
                c for c in candidates
                if mode_vcpus + guard.ITYPE_VCPU.get(c[1], 0) <= mode_cap
                and total_vcpus + guard.ITYPE_VCPU.get(c[1], 0)
                <= guard.TOTAL_SPOT_G_VCPU_CAP]
            if not candidates:
                raise RuntimeError(
                    "no candidate fits the vCPU shares "
                    f"(mode {mode_vcpus}/{mode_cap}, total "
                    f"{total_vcpus}/{guard.TOTAL_SPOT_G_VCPU_CAP})")
        last_exc = None
        for region, itype, az, price in candidates:
            ec2 = self._client(region)
            try:
                if az is None:
                    subnet_id = None
                else:
                    subnet_id, az = pick_subnet(
                        ec2, az, self.cfg.subnet_id
                        if region == self.cfg.region else None)
                ami_id = (self.cfg.ami_id if region == self.cfg.region
                          else None) or latest_ami(ec2)
                spec = build_worker_launch_spec(
                    self.cfg, worker_name, subnet_id, ami_id, itype, price)
                resp = ec2.run_instances(**spec)
                inst = resp["Instances"][0]
                launch_dt = inst.get("LaunchTime") \
                    or datetime.now(timezone.utc)
                if az is None:
                    az = inst.get("Placement", {}).get(
                        "AvailabilityZone", "unknown")
                    _, _, per_az = cheapest_az_price(ec2, itype)
                    price = per_az.get(az, price)
                return Handle(instance_id=inst["InstanceId"], az=az,
                              price=price, launch_dt=launch_dt,
                              region=region, itype=itype)
            except Exception as exc:
                code = (getattr(exc, "response", None) or {}).get(
                    "Error", {}).get("Code", "") \
                    if hasattr(exc, "response") else ""
                if code in CAPACITY_ERRORS or \
                        any(e in str(exc) for e in CAPACITY_ERRORS):
                    print(f"[fleet] worker launch {region} {itype} {az} "
                          f"blocked ({code or 'capacity'}) — next "
                          f"candidate", flush=True)
                    last_exc = exc
                    continue
                if any(s in str(exc) for s in
                       ("Failed to connect", "Connection", "timed out",
                        "Timeout", "EndpointConnectionError")):
                    # Egress transient on one candidate must not
                    # abandon the rest of the hunt.
                    print(f"[fleet] worker launch {region} {itype} {az} "
                          f"transient network failure — next candidate",
                          flush=True)
                    last_exc = exc
                    continue
                raise
        raise last_exc

    def launch_worker_od(self, worker_name):
        """Launch one on-demand fleet worker (hybrid OD path).

        Region order is cfg.regions (ap-south-1 preferred);
        capacity errors walk AZs then regions. Price is the OD
        list rate for guard accounting.
        """
        itype = self.cfg.od_itype
        live = self.live_instances()
        workers_per_az = {}
        for i in live:
            if i["tags"].get("phasec:worker") == "1":
                workers_per_az[i["az"]] = workers_per_az.get(i["az"], 0) + 1
        last_exc = None
        for region in self.cfg.regions:
            ec2 = self._client(region)
            price = od_price(region, itype)
            try:
                azs = [a["ZoneName"] for a in ec2.describe_availability_zones(
                    Filters=[{"Name": "state", "Values": ["available"]}])
                    ["AvailabilityZones"]]
            except Exception as exc:
                last_exc = exc
                continue
            azs.sort(key=lambda a: workers_per_az.get(a, 0))
            for az in azs:
                try:
                    subnet_id, az = pick_subnet(
                        ec2, az, self.cfg.subnet_id
                        if region == self.cfg.region else None)
                    ami_id = (self.cfg.ami_id
                              if region == self.cfg.region
                              else None) or latest_ami(ec2)
                    spec = build_worker_launch_spec(
                        self.cfg, worker_name, subnet_id, ami_id, itype,
                        price, market="od")
                    resp = ec2.run_instances(**spec)
                    inst = resp["Instances"][0]
                    return Handle(
                        instance_id=inst["InstanceId"], az=az,
                        price=price,
                        launch_dt=inst.get("LaunchTime")
                        or datetime.now(timezone.utc),
                        region=region, itype=itype, market="od")
                except Exception as exc:
                    code = (getattr(exc, "response", None) or {}).get(
                        "Error", {}).get("Code", "") \
                        if hasattr(exc, "response") else ""
                    if code in CAPACITY_ERRORS or \
                            any(e in str(exc) for e in CAPACITY_ERRORS) or \
                            any(s in str(exc) for s in
                                ("Failed to connect", "Connection",
                                 "timed out", "Timeout",
                                 "EndpointConnectionError",
                                 "Unsupported",
                                 "not supported in your requested")):
                        print(f"[fleet] OD launch {region} {itype} {az} "
                              f"blocked ({code or 'capacity/transient'}) "
                              f"— next AZ", flush=True)
                        last_exc = exc
                        continue
                    raise
        raise last_exc or RuntimeError("OD launch: no region available")


# On-demand list rates ($/h, Linux) for guard accounting. Verified
# 2026-12-03 (ap-south-1 / us-east-1); od_price() refreshes from
# the Pricing API when reachable and falls back to this table.
OD_PRICES = {
    ("ap-south-1", "g5.xlarge"): 1.208,
    ("us-east-1", "g5.xlarge"): 1.006,
    ("ap-south-1", "g4dn.xlarge"): 0.579,
    ("us-east-1", "g4dn.xlarge"): 0.526,
    ("ap-south-1", "g6.xlarge"): 0.978,
    ("us-east-1", "g6.xlarge"): 0.805,
}

_OD_PRICE_CACHE = {}


def od_price(region, itype):
    """OD list rate for (region, itype): Pricing API, else table."""
    key = (region, itype)
    if key in _OD_PRICE_CACHE:
        return _OD_PRICE_CACHE[key]
    price = OD_PRICES.get(key)
    try:
        import boto3
        pricing = boto3.client("pricing", region_name="us-east-1")
        loc = {"ap-south-1": "Asia Pacific (Mumbai)",
               "us-east-1": "US East (N. Virginia)"}[region]
        resp = pricing.get_products(
            ServiceCode="AmazonEC2",
            Filters=[
                {"Type": "TERM_MATCH", "Field": "instanceType",
                 "Value": itype},
                {"Type": "TERM_MATCH", "Field": "location",
                 "Value": loc},
                {"Type": "TERM_MATCH", "Field": "operatingSystem",
                 "Value": "Linux"},
                {"Type": "TERM_MATCH", "Field": "tenancy",
                 "Value": "Shared"},
                {"Type": "TERM_MATCH", "Field": "preInstalledSw",
                 "Value": "NA"},
                {"Type": "TERM_MATCH", "Field": "capacitystatus",
                 "Value": "Used"},
            ], MaxResults=5)
        for item in resp.get("PriceList", []):
            doc = json.loads(item)
            terms = doc.get("terms", {}).get("OnDemand", {})
            for term in terms.values():
                for dim in term.get("priceDimensions", {}).values():
                    usd = float(dim["pricePerUnit"]["USD"])
                    if usd > 0:
                        price = usd
                        break
    except Exception:
        pass  # table fallback
    if price is None:
        raise RuntimeError(f"no OD price known for {region} {itype}")
    _OD_PRICE_CACHE[key] = price
    return price


class LocalBackend:
    """Filesystem mode: instances are shard_runner subprocesses."""

    def __init__(self, cfg):
        self.cfg = cfg
        self._procs = {}
        self._lock = threading.Lock()
        self._counter = 0

    def running_count(self, mode=None):
        with self._lock:
            return sum(1 for p in self._procs.values() if p.poll() is None)

    def running_vcpus(self, mode=None):
        return self.running_count() * guard.ITYPE_VCPU.get(
            self.cfg.itype, 0)

    def live_instances(self):
        return []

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
               "--batch-records", str(cfg.resolved_batch_records),
               "--group", str(cfg.group),
               "--reasoning-effort", cfg.reasoning_effort,
               "--embed-batch", str(cfg.embed_batch)]
        if cfg.trimmed:
            cmd.append("--trimmed")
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
# Bedrock Batch backend (fallback route)
# ---------------------------------------------------------------------------

BEDROCK_TERMINAL_OK = ("Completed", "PartiallyCompleted")
BEDROCK_TERMINAL_BAD = ("Failed", "Stopped")
BEDROCK_PAD_PREFIX = "pad-"
BEDROCK_MIN_RECORDS = 100  # Bedrock Batch account minimum per job


def _sanitize_record_id(raw):
    return "".join(c if (c.isascii() and (c.isalnum() or c in "-_"))
                   else "-" for c in str(raw))


def bedrock_input_line(record, group, max_tokens, reasoning_effort,
                       trimmed=False):
    """One Bedrock Batch input line, OpenAI chat shape (the gpt-oss
    batch deserializer rejects Converse content parts — pilot-proven
    2026-12-01). Temperature 0.0 matches the Spot vLLM measurement
    path so the re-gate quality ladder carries across routes."""
    return {
        "recordId": _sanitize_record_id(shard_runner.record_id_of(record)),
        "modelInput": {
            "messages": shard_runner.build_messages(record, group, trimmed),
            "max_tokens": int(max_tokens),
            "temperature": 0.0,
            "reasoning_effort": reasoning_effort,
        },
    }


def parse_bedrock_output_line(line):
    """Parse one Bedrock Batch output line -> (record_id, text,
    error, input_tokens, output_tokens, finish_reason) or None.
    Mirrors the pilot driver's parser (OpenAI shape first, Converse
    fallback)."""
    line = line.strip()
    if not line:
        return None
    try:
        v = json.loads(line)
    except ValueError:
        return None
    rid = v.get("recordId")
    if not rid:
        return None
    if v.get("error") is not None:
        return rid, None, json.dumps(v["error"])[:300], 0, 0, "error"
    out = v.get("modelOutput") or {}
    text = None
    finish = "stop"
    choices = out.get("choices") or []
    if choices:
        text = (choices[0].get("message") or {}).get("content")
        finish = choices[0].get("finish_reason") or "stop"
    if text is None:
        content = ((out.get("output") or {}).get("message") or {}) \
            .get("content") or []
        text = "".join(c.get("text", "") for c in content
                       if isinstance(c, dict)) or None
        finish = out.get("stopReason") or finish
    usage = out.get("usage") or {}
    in_tok = usage.get("prompt_tokens", usage.get("inputTokens", 0)) or 0
    out_tok = usage.get("completion_tokens",
                        usage.get("outputTokens", 0)) or 0
    return rid, text, None, int(in_tok), int(out_tok), finish


def chunk_bedrock_jobs(records, max_records, max_bytes, line_fn):
    """Split records into (records, jsonl_bytes) jobs honoring both
    Bedrock limits (<=100k records, <=1GB input per job; we cap
    bytes below the service limit). Pads the final job to the
    100-record account minimum with discardable filler."""
    jobs = []
    cur, cur_lines, cur_bytes = [], [], 0
    for rec in records:
        line = json.dumps(line_fn(rec)).encode() + b"\n"
        if cur and (len(cur) >= max_records
                    or cur_bytes + len(line) > max_bytes):
            jobs.append((cur, b"".join(cur_lines)))
            cur, cur_lines, cur_bytes = [], [], 0
        cur.append(rec)
        cur_lines.append(line)
        cur_bytes += len(line)
    if cur:
        jobs.append((cur, b"".join(cur_lines)))
    padded = []
    for recs, blob in jobs:
        if len(recs) < BEDROCK_MIN_RECORDS:
            pads = []
            for i in range(len(recs), BEDROCK_MIN_RECORDS):
                pads.append(json.dumps({
                    "recordId": f"{BEDROCK_PAD_PREFIX}{i}",
                    "modelInput": {
                        "messages": [{"role": "user", "content": "OK"}],
                        "max_tokens": 8, "temperature": 0.0,
                        "reasoning_effort": "low"},
                }).encode() + b"\n")
            blob = blob + b"".join(pads)
        padded.append((recs, blob))
    return padded


class BedrockBackend:
    """Phase C extract via Bedrock Batch Inference (fallback route).

    Same shard contracts as the Spot path: records.jsonl in,
    outputs/part-*.jsonl + DONE/FAILED/INTERRUPTED/progress/
    heartbeat markers out, resume skips records already in part
    files. A collector thread per shard submits Batch jobs
    (<=100k records / <=1GB input each), polls to terminal, writes
    one part file per completed job (checkpoint), and writes DONE
    only when every pending record is accounted (output row or
    explicit error row). A job that completes with zero successful
    records fails the shard (pilot-hardened collect rule).
    """

    def __init__(self, cfg, bedrock, s3):
        if cfg.mode != "extract":
            raise ValueError("bedrock backend serves mode=extract only "
                             "(embed/OCR stay on GPU shards)")
        if not cfg.bedrock_role_arn:
            raise ValueError("bedrock backend needs --bedrock-role-arn "
                             "(LEGAL_RAG_BATCH_ROLE_ARN)")
        self.cfg = cfg
        self.bedrock = bedrock
        self.s3 = s3
        self._handles = {}
        self._lock = threading.Lock()
        self._counter = 0

    # -- guard hook ----------------------------------------------------------

    def _pending_records(self, shard):
        records = shard_runner.read_jsonl(shard.store, "records.jsonl")
        if records is None:
            raise shard_runner.FatalEngineError(
                "records.jsonl not found in shard prefix")
        done = shard_runner.load_done_ids(shard.store, "outputs",
                                          "record_id")
        pending = [r for r in records
                   if shard_runner.record_id_of(r) not in done]
        return records, pending

    def estimate_shard_cost(self, shard):
        _, pending = self._pending_records(shard)
        # Unrounded per-record cost: bedrock_cost() rounds to cents,
        # which would zero a sub-cent per-record projection.
        per_record = (
            self.cfg.bedrock_mean_in_tokens
            * guard.BEDROCK_BATCH_INPUT_USD_PER_MTOK
            + self.cfg.bedrock_mean_out_tokens
            * guard.BEDROCK_BATCH_OUTPUT_USD_PER_MTOK) / 1_000_000.0
        return round(per_record * len(pending), 2), len(pending)

    def guard_decision(self, ledger, shard):
        est, n_pending = self.estimate_shard_cost(shard)
        running = self.running_count()
        decision, reason = guard.may_launch_bedrock(
            ledger, shard.family, est, running,
            self.cfg.bedrock_max_jobs, cap=self.cfg.bedrock_cap_usd)
        return decision, f"{reason} (pending={n_pending})", \
            self.cfg.region, est

    # -- backend interface ---------------------------------------------------

    def running_count(self, mode=None):
        with self._lock:
            return sum(1 for h in self._handles.values()
                       if h.collector is not None
                       and h.collector.is_alive())

    def running_vcpus(self, mode=None):
        return 0

    def price_and_az(self):
        return self.cfg.region, 0.0, {}

    def launch(self, shard, az, price):
        cfg = self.cfg
        with self._lock:
            self._counter += 1
            n = self._counter
        handle = Handle(instance_id=f"bedrock-{shard.shard_id}-{n}",
                        az=cfg.region, price=price,
                        launch_dt=datetime.now(timezone.utc),
                        region=cfg.region)
        thread = threading.Thread(
            target=self._collect, args=(shard, handle), daemon=True,
            name=f"bedrock-collect-{shard.shard_id}-{n}")
        handle.collector = thread
        with self._lock:
            self._handles[handle.instance_id] = handle
        thread.start()
        return handle

    def state(self, handle):
        if handle.collector is not None and handle.collector.is_alive():
            return "running"
        return "terminated"

    def terminate(self, handle):
        handle.stop_requested = True
        if handle.job_arn:
            try:
                self.bedrock.stop_model_invocation_job(
                    jobIdentifier=handle.job_arn)
            except Exception as exc:
                print(f"bedrock stop {handle.job_arn} failed: {exc}",
                      flush=True)
        if handle.collector is not None:
            handle.collector.join(timeout=5)

    def realized_price(self, handle, end_dt):
        return None  # spend goes through record_attempt_cost

    def record_attempt_cost(self, ledger, shard, handle, outcome):
        event = {"DONE": "shard_complete", "FAILED": "shard_failed"}.get(
            outcome, "shard_interrupted")
        return guard.record_bedrock_spend(
            ledger, shard.family, shard.shard_id, event,
            handle.job_arn or handle.instance_id, handle.region,
            handle.attempt_input_tokens, handle.attempt_output_tokens,
            records_done=handle.attempt_records_done)

    # -- collector -----------------------------------------------------------

    def _write_heartbeat(self, shard, stats, job_idx):
        shard_runner.write_json(shard.store, "heartbeat.json", {
            "ts": time.time(),
            "ts_iso": datetime.now(timezone.utc).isoformat(),
            "mode": "extract",
            "records_done": stats["records_done"],
            "batch_idx": job_idx,
        })

    def _write_progress(self, shard, stats, started):
        wall = max(time.time() - started, 1e-9)
        payload = dict(stats)
        payload.update({
            "mode": "extract",
            "tok_s": round((stats["input_tokens"]
                            + stats["output_tokens"]) / wall, 1),
            "wall_s": round(wall, 1),
            "updated_at": datetime.now(timezone.utc).isoformat(),
            "route": "bedrock",
        })
        shard_runner.write_json(shard.store, "progress.json", payload)

    def _collect(self, shard, handle):
        cfg = self.cfg
        started = time.time()
        stats = {"records_done": 0, "records_total": 0,
                 "input_tokens": 0, "output_tokens": 0,
                 "truncated": 0, "errors": 0,
                 "batches_done": 0, "batches_total": 0}
        try:
            records, pending = self._pending_records(shard)
            stats["records_total"] = len(records)
            stats["records_done"] = len(records) - len(pending)
            handle.attempt_records_done = stats["records_done"]
            line_fn = lambda r: bedrock_input_line(  # noqa: E731
                r, cfg.group, cfg.max_tokens, cfg.reasoning_effort,
                cfg.trimmed)
            jobs = chunk_bedrock_jobs(
                pending, cfg.bedrock_max_records_per_job,
                cfg.bedrock_max_input_bytes, line_fn)
            stats["batches_total"] = len(jobs)
            part_idx = shard_runner.next_part_index(shard.store, "outputs")
            self._write_heartbeat(shard, stats, -1)
            self._write_progress(shard, stats, started)
            for job_idx, (job_records, blob) in enumerate(jobs):
                if handle.stop_requested:
                    self._write_interrupted(shard, stats)
                    return
                rows = self._run_one_job(shard, handle, stats, started,
                                         job_idx, job_records, blob)
                if rows is None:
                    return  # marker already written (FAILED/INTERRUPTED)
                shard_runner.write_jsonl(
                    shard.store,
                    shard_runner.part_name("outputs", part_idx), rows)
                part_idx += 1
                stats["batches_done"] += 1
                handle.attempt_records_done = stats["records_done"]
                self._write_heartbeat(shard, stats, job_idx)
                self._write_progress(shard, stats, started)
            wall = max(time.time() - started, 1e-9)
            shard_runner.write_json(shard.store, "DONE.json", {
                "mode": "extract",
                "records_done": stats["records_done"],
                "records_total": stats["records_total"],
                "input_tokens": stats["input_tokens"],
                "output_tokens": stats["output_tokens"],
                "truncated": stats["truncated"],
                "errors": stats["errors"],
                "wall_s": round(wall, 1),
                "tok_s": round((stats["input_tokens"]
                                + stats["output_tokens"]) / wall, 1),
                "finished_at": datetime.now(timezone.utc).isoformat(),
                "route": "bedrock",
            })
        except Exception as exc:  # noqa: BLE001 - marker, not a crash
            print(f"[{shard.label}] bedrock collector failed: {exc}",
                  flush=True)
            try:
                shard_runner.write_json(shard.store, "FAILED.json", {
                    "mode": "extract", "reason": str(exc)[:500],
                    "records_done": stats["records_done"],
                    "records_total": stats["records_total"],
                    "failed_at": datetime.now(timezone.utc).isoformat(),
                    "route": "bedrock",
                })
            except Exception:
                pass

    def _write_interrupted(self, shard, stats):
        shard_runner.write_json(shard.store, "INTERRUPTED.json", {
            "mode": "extract",
            "records_done": stats["records_done"],
            "records_total": stats["records_total"],
            "action": "stop_requested",
            "interrupted_at": datetime.now(timezone.utc).isoformat(),
            "route": "bedrock",
        })

    def _run_one_job(self, shard, handle, stats, started, job_idx,
                     job_records, blob):
        """Submit one Batch job, poll to terminal, return output rows
        in shard_runner shape. Returns None when a terminal marker
        (FAILED/INTERRUPTED) was written instead."""
        cfg = self.cfg
        ts = datetime.now(timezone.utc).strftime("%Y%m%d%H%M%S")
        job_name = (f"jv-phasec-{shard.family.lower()}-"
                    f"{_sanitize_record_id(shard.shard_id).lower()}-"
                    f"j{job_idx}-{ts}-{handle.instance_id.rsplit('-', 1)[-1]}")
        input_key = f"{guard.PHASEC_PREFIX}/bedrock/input/{job_name}.jsonl"
        output_prefix = f"{guard.PHASEC_PREFIX}/bedrock/output/{job_name}/"
        self.s3.put_object(Bucket=cfg.bucket, Key=input_key, Body=blob)
        resp = self.bedrock.create_model_invocation_job(
            jobName=job_name,
            modelId=cfg.bedrock_model_id,
            roleArn=cfg.bedrock_role_arn,
            inputDataConfig={"s3InputDataConfig": {
                "s3Uri": f"s3://{cfg.bucket}/{input_key}"}},
            outputDataConfig={"s3OutputDataConfig": {
                "s3Uri": f"s3://{cfg.bucket}/{output_prefix}"}},
        )
        handle.job_arn = resp["jobArn"]
        print(f"[{shard.label}] bedrock job {job_idx} submitted: "
              f"{job_name} records={len(job_records)}", flush=True)
        status, details = None, None
        while True:
            if handle.stop_requested:
                self._write_interrupted(shard, stats)
                return None
            got = self.bedrock.get_model_invocation_job(
                jobIdentifier=handle.job_arn)
            status = got.get("status")
            details = got.get("message") or got.get("statusDetails")
            self._write_heartbeat(shard, stats, job_idx)
            if status in BEDROCK_TERMINAL_OK + BEDROCK_TERMINAL_BAD:
                break
            time.sleep(cfg.bedrock_poll_s)
        if status in BEDROCK_TERMINAL_BAD:
            shard_runner.write_json(shard.store, "FAILED.json", {
                "mode": "extract",
                "reason": f"bedrock job {status}: {details}",
                "records_done": stats["records_done"],
                "records_total": stats["records_total"],
                "failed_at": datetime.now(timezone.utc).isoformat(),
                "route": "bedrock",
            })
            return None
        # Collect outputs (hardened: every submitted record must be
        # accounted; zero successes on a completed job = driver
        # failure, not a result).
        by_id = {}
        paginator = self.s3.get_paginator("list_objects_v2")
        for page in paginator.paginate(Bucket=cfg.bucket,
                                       Prefix=output_prefix):
            for obj in page.get("Contents", []):
                key = obj["Key"]
                if not (key.endswith(".jsonl")
                        or key.endswith(".jsonl.out")):
                    continue
                body = self.s3.get_object(
                    Bucket=cfg.bucket, Key=key)["Body"].read()
                for line in body.decode("utf-8", "replace").splitlines():
                    parsed = parse_bedrock_output_line(line)
                    if parsed is None:
                        continue
                    rid, text, error, in_tok, out_tok, finish = parsed
                    if rid.startswith(BEDROCK_PAD_PREFIX):
                        continue
                    by_id[rid] = (text, error, in_tok, out_tok, finish)
        rows = []
        successes = 0
        for rec in job_records:
            rid = _sanitize_record_id(shard_runner.record_id_of(rec))
            got_row = by_id.get(rid)
            if got_row is None:
                rows.append({
                    "record_id": shard_runner.record_id_of(rec),
                    "text": "", "error": "missing_from_batch_output",
                    "input_tokens": 0, "output_tokens": 0,
                    "finish_reason": "error"})
                stats["errors"] += 1
                continue
            text, error, in_tok, out_tok, finish = got_row
            if error is None and text is not None:
                successes += 1
            rows.append({
                "record_id": shard_runner.record_id_of(rec),
                "text": text or "", "error": error,
                "input_tokens": in_tok, "output_tokens": out_tok,
                "finish_reason": finish})
            stats["input_tokens"] += in_tok
            stats["output_tokens"] += out_tok
            handle.attempt_input_tokens += in_tok
            handle.attempt_output_tokens += out_tok
            if finish == "length":
                stats["truncated"] += 1
            if error:
                stats["errors"] += 1
        stats["records_done"] += len(rows)
        if successes == 0 and job_records:
            first_error = next((r["error"] for r in rows if r["error"]),
                               "no outputs")
            shard_runner.write_json(shard.store, "FAILED.json", {
                "mode": "extract",
                "reason": (f"bedrock job completed with 0 successful "
                           f"records; first error: {first_error}"),
                "records_done": stats["records_done"],
                "records_total": stats["records_total"],
                "failed_at": datetime.now(timezone.utc).isoformat(),
                "route": "bedrock",
            })
            return None
        return rows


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
        # Route hook: the Bedrock backend bills per token, not per
        # instance-hour; it records its own spend row from measured
        # usage tokens.
        record_cost = getattr(self.backend, "record_attempt_cost", None)
        if record_cost is not None:
            row = record_cost(self.ledger, shard, handle, outcome)
            print(f"[{shard.label}] spend {row['event']}: bedrock "
                  f"in={row['input_tokens']} out={row['output_tokens']} "
                  f"= ${row['cost_usd']:.2f}", flush=True)
            return row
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
            handle.instance_id, handle.itype or self.cfg.itype,
            handle.az, hours, price,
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
                # Route hook: backends with their own gate (Bedrock:
                # per-token projection vs its cap) decide here; the
                # Spot path keeps price_and_az + may_launch.
                gate = getattr(self.backend, "guard_decision", None)
                if gate is not None:
                    decision, reason, az, price = gate(
                        self.ledger, shard)
                    per_az = {}
                else:
                    az, price, per_az = self.backend.price_and_az()
                    running = self.backend.running_count(mode=cfg.mode)
                    running_vcpus = self.backend.running_vcpus(
                        mode=cfg.mode)
                    total_vcpus = self.backend.running_vcpus()
                    decision, reason = guard.may_launch(
                        self.ledger, cfg.itype, price, shard.family,
                        running, mode=cfg.mode,
                        running_vcpus=running_vcpus,
                        total_running_vcpus=total_vcpus,
                        max_concurrency=cfg.effective_concurrency)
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
# Fleet supervisor (chunk/embed-first): persistent workers claim
# shards from S3 (fleet_worker.py); the supervisor keeps the fleet
# at target size, reconciles spend for dead workers, reclaims
# their shard claims, and publishes fleet-status.json.
# ---------------------------------------------------------------------------

FLEET_FAMILIES = ["SC", "Acts", "Trib", "HC"]
QUEUES_COMPLETE_KEY = f"{guard.PHASEC_PREFIX}/queues-complete"
FLEET_STATUS_KEY = f"{guard.PHASEC_PREFIX}/fleet-status.json"
FLEET_ALERT_KEY = f"{guard.PHASEC_PREFIX}/fleet-alert.json"
OD_FALLBACK_PRICE = {"g4dn.xlarge": 0.579, "g4dn.2xlarge": 0.752}


class FleetSupervisor:
    def __init__(self, cfg, backend, ledger, s3):
        self.cfg = cfg
        self.backend = backend
        self.ledger = ledger
        self.s3 = s3
        self.known_workers = {}   # iid -> Handle
        self.worker_seq = 0
        self.dry_cycles = 0
        self.launch_hold = False
        self.ever_launched = False
        self._done_pages_cache = {}

    # -- S3 reads -------------------------------------------------------------

    def _get_json(self, key):
        store = S3Store(self.s3, self.cfg.bucket, "")
        return read_json(store, key)

    def _put_json(self, key, payload):
        store = S3Store(self.s3, self.cfg.bucket, "")
        write_json(store, key, payload)

    def _exists(self, key):
        store = S3Store(self.s3, self.cfg.bucket, "")
        return store.exists(key)

    def scan_queues(self):
        """Per-family stage counts + pending shard list (S3 truth).

        One paginated list per family yields shard ids + input
        presence; manifest GETs are per-shard but failure-tolerant
        (a proxy timeout on one shard counts it as pending-if-input
        rather than aborting the cycle — claim safety lives in the
        workers' ETag claims, supervisor counts only size the
        fleet).
        """
        queues = {}
        pending = {"ocr": [], "embed": []}
        for fam in FLEET_FAMILIES:
            keys = set()
            kwargs = {"Bucket": self.cfg.bucket,
                      "Prefix": f"{guard.PHASEC_PREFIX}/{fam}/"}
            while True:
                resp = self.s3.list_objects_v2(**kwargs)
                for obj in resp.get("Contents", []):
                    keys.add(obj["Key"])
                if not resp.get("IsTruncated"):
                    break
                kwargs["ContinuationToken"] = resp["NextContinuationToken"]
            ids = sorted({k.split("/")[3] for k in keys
                          if len(k.split("/")) > 3})
            fam_q = {"shards": len(ids)}
            manifests = {}
            for sid in ids:
                try:
                    manifests[sid] = self._get_json(
                        f"{guard.PHASEC_PREFIX}/{fam}/{sid}/manifest.json")
                except Exception as exc:
                    print(f"[fleet] manifest read {fam}/{sid} failed: "
                          f"{exc}", flush=True)
                    manifests[sid] = None
            for mode, input_name in (("ocr", "ocr_queue.jsonl"),
                                     ("embed", "texts.jsonl")):
                counts = {"pending": 0, "running": 0, "done": 0,
                          "failed": 0, "no_input": 0}
                for sid in ids:
                    state = get_stage_state(manifests.get(sid), mode)
                    has_input = (f"{guard.PHASEC_PREFIX}/{fam}/{sid}/"
                                 f"{input_name}") in keys
                    if state == "done":
                        counts["done"] += 1
                    elif state == "failed":
                        counts["failed"] += 1
                    elif state == "running":
                        counts["running"] += 1
                    elif has_input:
                        counts["pending"] += 1
                        pending[mode].append((fam, sid))
                    else:
                        counts["no_input"] += 1
                fam_q[mode] = counts
            queues[fam] = fam_q
        return queues, pending

    def worker_heartbeats(self):
        out = {}
        resp = self.s3.list_objects_v2(
            Bucket=self.cfg.bucket,
            Prefix=f"{guard.PHASEC_PREFIX}/fleet-workers/")
        for obj in resp.get("Contents", []):
            key = obj["Key"]
            if not key.endswith(".json") or key.endswith(".exit.json"):
                continue
            try:
                payload = self._get_json(key)
            except Exception:
                continue
            if payload and payload.get("instance_id"):
                out[payload["instance_id"]] = payload
        return out

    def worker_util(self, iid):
        store = S3Store(self.s3, self.cfg.bucket, "")
        text = store.read_text(f"{guard.PHASEC_PREFIX}/fleet-util/"
                               f"{iid}.jsonl")
        if not text:
            return None
        lines = [l for l in text.splitlines() if l.strip()]
        if not lines:
            return None
        try:
            return json.loads(lines[-1])
        except ValueError:
            return None

    def done_pages(self, queues):
        """Aggregate OCR pages from DONE.json files (cached)."""
        total_pages = 0
        rates = []
        for fam in FLEET_FAMILIES:
            resp = self.s3.list_objects_v2(
                Bucket=self.cfg.bucket,
                Prefix=f"{guard.PHASEC_PREFIX}/{fam}/", Delimiter="/")
            for cp in resp.get("CommonPrefixes", []):
                sid = cp["Prefix"].rstrip("/").rsplit("/", 1)[-1]
                key = (fam, sid)
                if key not in self._done_pages_cache:
                    try:
                        done = self._get_json(
                            f"{guard.PHASEC_PREFIX}/{fam}/{sid}/DONE.json")
                    except Exception:
                        continue
                    if done and done.get("mode") == "ocr":
                        self._done_pages_cache[key] = done
                    else:
                        continue
                done = self._done_pages_cache[key]
                total_pages += int(done.get("pages_total", 0) or 0)
                if done.get("pages_per_s"):
                    rates.append(float(done["pages_per_s"]))
        return total_pages, rates

    # -- OCR second pass -----------------------------------------------------

    def run_ocr_second_passes(self):
        """Fold finished OCR texts into shard chunks/records/texts.

        The chunk stage runs before OCR, so a shard whose OCR
        completes afterwards holds ocr_texts that no chunk,
        record or text row covers (SC-00007: 632 docs, found
        2026-12-05 when apply reported them ocr_pending). The
        second pass chunks the OCR text exactly like the first
        pass; embed (and apply, where it already ran) must then
        re-run for the added texts. One pass per cycle bounds
        the CPU this takes from the supervisor box.
        """
        if self.cfg.mode != "ocr":
            return
        for fam in FLEET_FAMILIES:
            resp = self.s3.list_objects_v2(
                Bucket=self.cfg.bucket,
                Prefix=f"{guard.PHASEC_PREFIX}/{fam}/", Delimiter="/")
            for cp in resp.get("CommonPrefixes", []):
                sid = cp["Prefix"].rstrip("/").rsplit("/", 1)[-1]
                prefix = f"{guard.PHASEC_PREFIX}/{fam}/{sid}"
                try:
                    manifest = self._get_json(f"{prefix}/manifest.json")
                except Exception:
                    continue
                if not ocr_second_pass_owed(manifest):
                    continue
                if not self._exists(f"{prefix}/ocr_texts.jsonl"):
                    continue
                self._run_one_second_pass(fam, sid, prefix, manifest)
                return

    def _run_one_second_pass(self, fam, sid, prefix, manifest):
        counts = dict(manifest.get("counts") or {})
        counts["ocr_second_pass_runs"] = \
            (counts.get("ocr_second_pass_runs") or 0) + 1
        manifest = dict(manifest)
        manifest["counts"] = counts
        # Record the attempt before running: a crash mid-pass
        # must not re-run the pass every cycle forever.
        self._put_json(f"{prefix}/manifest.json", manifest)
        binary = Path("/tmp/phasec")
        if not binary.exists():
            self.s3.download_file(
                self.cfg.bucket,
                f"{guard.PHASEC_PREFIX}/executor/phasec-bin",
                str(binary))
            binary.chmod(0o755)
        ocr_local = Path(f"/tmp/ocr-texts-{sid}.jsonl")
        self.s3.download_file(
            self.cfg.bucket, f"{prefix}/ocr_texts.jsonl", str(ocr_local))
        print(f"[fleet] OCR second pass {fam}/{sid}: "
              f"{counts.get('docs_ocr')} queued docs", flush=True)
        proc = subprocess.run(
            [str(binary), "build-records", "--shard", sid, "--s3",
             "--store-bucket", self.cfg.bucket,
             # The store bucket lives in ap-south-1 regardless of
             # the supervisor's launch region.
             "--region", "ap-south-1", "--family", fam,
             "--ocr-texts", str(ocr_local)],
            capture_output=True, text=True, timeout=3600)
        if proc.returncode != 0:
            print(f"[fleet] OCR second pass {fam}/{sid} failed "
                  f"rc={proc.returncode}: "
                  f"{(proc.stderr or proc.stdout)[-500:]}", flush=True)
            return
        print(f"[fleet] OCR second pass {fam}/{sid} done: "
              f"{proc.stdout.strip()[-300:]}", flush=True)
        # The pass rewrote the manifest counts; re-read before
        # resetting stages so its recomputation is preserved.
        manifest = self._get_json(f"{prefix}/manifest.json") or manifest
        manifest = set_stage_state(
            manifest, "embed", "pending", worker=None,
            reason="ocr_second_pass")
        if get_stage_state(manifest, "apply_chunk_first") == "done":
            manifest = set_stage_state(
                manifest, "apply_chunk_first", "pending", worker=None,
                reason="ocr_second_pass")
        if second_pass_requeue_ocr(manifest):
            # Docs remain queued with no usable OCR text; send
            # the shard back through OCR instead of stranding
            # them at chunk_count=0 (SC-00007, 2026-12-05).
            manifest = set_stage_state(
                manifest, "ocr", "pending", worker=None,
                attempt=0, failures=0,
                reason="ocr_second_pass_requeue")
            print(f"[fleet] {fam}/{sid} OCR re-queued: "
                  f"{(manifest.get('counts') or {}).get('docs_ocr')} "
                  f"docs still queued after second pass", flush=True)
        self._put_json(f"{prefix}/manifest.json", manifest)
        print(f"[fleet] {fam}/{sid} embed reset for OCR texts",
              flush=True)

    # -- dead-worker reconciliation --------------------------------------------

    def reconcile_dead_worker(self, handle):
        iid = handle.instance_id
        rows = [r for r in self.ledger.read_rows()
                if r.get("instance_id") == iid
                and r.get("event") in guard.SPEND_EVENTS]
        attributed_h = sum(float(r.get("hours") or 0) for r in rows)
        lifetime_h = max(
            (datetime.now(timezone.utc) - handle.launch_dt)
            .total_seconds() / 3600.0, 0.0)
        unattributed = lifetime_h - attributed_h
        # Reclaim shard claims left running by the dead worker.
        for fam in FLEET_FAMILIES:
            resp = self.s3.list_objects_v2(
                Bucket=self.cfg.bucket,
                Prefix=f"{guard.PHASEC_PREFIX}/{fam}/", Delimiter="/")
            for cp in resp.get("CommonPrefixes", []):
                sid = cp["Prefix"].rstrip("/").rsplit("/", 1)[-1]
                prefix = f"{guard.PHASEC_PREFIX}/{fam}/{sid}"
                manifest = self._get_json(f"{prefix}/manifest.json")
                for mode in ("ocr", "embed"):
                    stages = (manifest or {}).get("stages") or {}
                    stage = stages.get(mode)
                    if isinstance(stage, dict) \
                            and stage.get("state") == "running" \
                            and stage.get("worker") == iid:
                        manifest = set_stage_state(
                            manifest, mode, "pending", worker=None,
                            reason="worker_died_reclaimed")
                        self._put_json(f"{prefix}/manifest.json", manifest)
                        print(f"[fleet] reclaimed {fam}/{sid} {mode} "
                              f"from dead worker {iid}", flush=True)
        if unattributed > 0.02:
            price = self.backend.realized_price(
                handle, datetime.now(timezone.utc))
            price_source = "supervisor_reconcile_realized"
            if price is None:
                price = handle.price
                price_source = "supervisor_reconcile_launch"
            hb = self.worker_heartbeats().get(iid, {})
            family = (hb.get("session") or {}).get("last_family") or "SC"
            row = guard.record_spend(
                self.ledger, family, f"fleet-{iid}", "shard_interrupted",
                iid, handle.itype or self.cfg.itype, handle.az,
                unattributed, price, records_done=0,
                price_source=price_source, mode=self.cfg.mode,
                route=getattr(handle, "market", "spot"))
            print(f"[fleet] reconciled dead worker {iid}: "
                  f"{unattributed:.3f}h unattributed = "
                  f"${row['cost_usd']:.2f} ({price_source})", flush=True)

    # -- launch ------------------------------------------------------------------

    def _guard_and_launch(self, family):
        cfg = self.cfg
        try:
            az, price, per_az = self.backend.price_and_az()
        except Exception as exc:
            print(f"[fleet] price probe transient failure: {exc}",
                  flush=True)
            return "TRANSIENT"
        live = self.backend.live_instances()
        workers = [i for i in live
                   if i["tags"].get("phasec:worker") == "1"
                   and i["tags"].get("phasec:mode") == cfg.mode]
        decision, reason = guard.may_launch(
            self.ledger, cfg.itype, price, family, len(workers),
            mode=cfg.mode,
            running_vcpus=phasec_vcpus(live, mode=cfg.mode,
                                       market="spot"),
            total_running_vcpus=phasec_vcpus(live, market="spot"),
            max_concurrency=cfg.effective_concurrency)
        print(f"[fleet] guard {decision}: {reason} (az={az} "
              f"prices={per_az})", flush=True)
        if decision != guard.LAUNCH:
            return decision
        self.worker_seq += 1
        name = f"w{self.worker_seq:03d}"
        try:
            handle = self.backend.launch_worker(name)
        except Exception as exc:
            text = str(exc)
            if any(s in text for s in ("Failed to connect", "Connection",
                                       "timed out", "Timeout",
                                       "EndpointConnectionError")):
                # Egress/network transient: not Spot dryness.
                print(f"[fleet] worker launch transient network "
                      f"failure: {exc}", flush=True)
                return "TRANSIENT"
            print(f"[fleet] worker launch failed (capacity?): {exc}",
                  flush=True)
            return "CAPACITY"
        self.known_workers[handle.instance_id] = handle
        self.ever_launched = True
        print(f"[fleet] launched worker {name}: {handle.instance_id} "
              f"{handle.itype} {handle.az} @ ${handle.price:.4f}/h",
              flush=True)
        return guard.LAUNCH

    def _guard_and_launch_od(self, family):
        """Hybrid OD fill: guard (market=od) then OD launch."""
        cfg = self.cfg
        live = self.backend.live_instances()
        workers = [i for i in live
                   if i["tags"].get("phasec:worker") == "1"
                   and i["tags"].get("phasec:mode") == cfg.mode]
        od_live = [i for i in workers
                   if i["tags"].get("phasec:market") == "od"]
        if len(od_live) >= cfg.od_max_workers:
            return "OD_FULL"
        try:
            price = od_price(cfg.regions[0], cfg.od_itype)
        except Exception as exc:
            print(f"[fleet] OD price lookup failed: {exc}", flush=True)
            return "TRANSIENT"
        decision, reason = guard.may_launch(
            self.ledger, cfg.od_itype, price, family, len(workers),
            mode=cfg.mode,
            running_vcpus=phasec_vcpus(live, mode=cfg.mode, market="od"),
            total_running_vcpus=phasec_vcpus(live, market="od"),
            max_concurrency=cfg.effective_concurrency, market="od")
        print(f"[fleet] OD guard {decision}: {reason}", flush=True)
        if decision != guard.LAUNCH:
            return decision
        self.worker_seq += 1
        name = f"w{self.worker_seq:03d}"
        try:
            handle = self.backend.launch_worker_od(name)
        except Exception as exc:
            print(f"[fleet] OD worker launch failed: {exc}", flush=True)
            return "CAPACITY"
        self.known_workers[handle.instance_id] = handle
        self.ever_launched = True
        print(f"[fleet] launched OD worker {name}: "
              f"{handle.instance_id} {handle.itype} {handle.az} "
              f"@ ${handle.price:.4f}/h", flush=True)
        return guard.LAUNCH

    def _drain_od_workers(self, live_workers):
        """Spot swap-in: terminate idle OD workers.

        Called when a Spot launch succeeded this cycle (capacity
        is back). An OD worker mid-shard keeps its shard; one
        between shards (heartbeat idle/idle_wait) is terminated
        and its slot refills with Spot next cycle.
        """
        heartbeats = self.worker_heartbeats()
        for iid, inst in list(live_workers.items()):
            if inst["tags"].get("phasec:market") != "od":
                continue
            state = (heartbeats.get(iid) or {}).get("state")
            if state in ("idle", "idle_wait"):
                handle = self.known_workers.get(iid)
                if handle is not None:
                    print(f"[fleet] Spot swap-in: terminating idle "
                          f"OD worker {iid} ({state})", flush=True)
                    self.backend.terminate(handle)

    def _write_spot_dry_alert(self):
        cfg = self.cfg
        od = OD_FALLBACK_PRICE.get(cfg.itype, 0.579)
        n = cfg.effective_concurrency
        alert = {
            "ts": datetime.now(timezone.utc).isoformat(),
            "reason": "spot_dry_g4dn_class",
            "itype": cfg.itype,
            "fallback_itypes": list(cfg.fallback_itypes),
            "regions": list(cfg.regions),
            "od_fallback": {
                "itype": cfg.itype, "od_price_per_h": od,
                "fleet_workers": n, "fleet_cost_per_h": round(od * n, 2),
                "note": "OD NOT launched — JISHAN call required",
            },
        }
        self._put_json(FLEET_ALERT_KEY, alert)
        print(f"[fleet] ALERT spot dry: {json.dumps(alert)}", flush=True)

    # -- main loop -----------------------------------------------------------------

    def cycle(self):
        cfg = self.cfg
        live = self.backend.live_instances()
        live_workers = {i["instance_id"]: i for i in live
                        if i["tags"].get("phasec:worker") == "1"
                        and i["tags"].get("phasec:mode") == cfg.mode}
        # Adopt live workers this supervisor did not launch (e.g.
        # after a supervisor restart) so their spend/claims are
        # still reconciled when they die.
        for iid, inst in live_workers.items():
            if iid not in self.known_workers:
                market = inst["tags"].get("phasec:market", "spot")
                if market == "od":
                    price = od_price(inst["region"], inst["itype"])
                else:
                    _, _, per_az = cheapest_az_price(
                        self.backend._client(inst["region"]),
                        inst["itype"])
                    price = per_az.get(inst["az"], 0.0)
                self.known_workers[iid] = Handle(
                    instance_id=iid, az=inst["az"],
                    price=price,
                    launch_dt=inst["launch_dt"]
                    or datetime.now(timezone.utc),
                    region=inst["region"], itype=inst["itype"],
                    market=market)
                print(f"[fleet] adopted live worker {iid} "
                      f"{inst['itype']} {inst['az']}", flush=True)
        # Stale-heartbeat reap: a worker process can die while its
        # instance keeps billing (2026-12-04: 9 workers dead up to
        # 13h, fleet reporting 36/36 while 21-22 produced). A live
        # worker whose heartbeat is older than stuck_s, on an
        # instance older than the setup grace, is terminated; the
        # reconcile path above reclaims its claims next cycle.
        heartbeats = self.worker_heartbeats()
        now_ts = time.time()
        for iid, handle in list(self.known_workers.items()):
            if iid not in live_workers:
                continue
            hb = heartbeats.get(iid) or {}
            hb_ts = hb.get("ts")
            age_s = (datetime.now(timezone.utc) - handle.launch_dt).total_seconds()
            if hb_ts is None:
                stale = age_s > self.cfg.stuck_s + 900
                why = "no heartbeat"
            else:
                stale = (now_ts - float(hb_ts) > self.cfg.stuck_s
                         and age_s > self.cfg.stuck_s + 900)
                why = f"heartbeat {now_ts - float(hb_ts):.0f}s old"
            if stale:
                print(f"[fleet] stale worker {iid}: {why}, instance "
                      f"{age_s:.0f}s old — terminating", flush=True)
                try:
                    self.backend.terminate(handle)
                except Exception as exc:
                    print(f"[fleet] stale terminate {iid} failed: {exc}",
                          flush=True)
        for iid, handle in list(self.known_workers.items()):
            if iid not in live_workers:
                try:
                    self.reconcile_dead_worker(handle)
                except Exception as exc:
                    print(f"[fleet] reconcile {iid} failed: {exc}; "
                          f"retrying next cycle", flush=True)
                    continue
                del self.known_workers[iid]
        try:
            queues, pending = self.scan_queues()
        except Exception as exc:
            # Scan failure must not block launches: fall back to
            # prewarm sizing this cycle.
            print(f"[fleet] queue scan failed ({exc}); "
                  f"prewarm sizing this cycle", flush=True)
            queues, pending = {}, {"ocr": [], "embed": []}
        try:
            self.run_ocr_second_passes()
        except Exception as exc:
            print(f"[fleet] OCR second pass step failed: {exc}; "
                  f"retrying next cycle", flush=True)
        pending_ocr = len(pending["ocr"])
        running_ocr = sum(q["ocr"]["running"] for q in queues.values())
        pending_embed = len(pending["embed"])
        running_embed = sum(q["embed"]["running"] for q in queues.values())
        try:
            campaign_complete = self._exists(QUEUES_COMPLETE_KEY)
        except Exception:
            campaign_complete = False
        work = pending_ocr + running_ocr
        if work == 0 and (pending_embed + running_embed) > 0:
            work = pending_embed + running_embed  # co-pack
        if work > 0:
            desired = min(cfg.effective_concurrency, work)
        else:
            desired = 0 if campaign_complete else cfg.prewarm_workers
        family = (pending["ocr"][0][0] if pending["ocr"]
                  else pending["embed"][0][0] if pending["embed"] else "SC")
        launched = 0
        spot_launched = 0
        while len(live_workers) + launched < desired:
            if self.launch_hold and self.dry_cycles % 5 != 0:
                # Spot hunt is throttled, but hybrid OD fill is
                # not: keep the fleet at strength while Spot is dry.
                if cfg.od_enabled:
                    od_outcome = self._guard_and_launch_od(family)
                    if od_outcome == guard.LAUNCH:
                        launched += 1
                        continue
                break
            outcome = self._guard_and_launch(family)
            if outcome == guard.LAUNCH:
                launched += 1
                spot_launched += 1
                self.dry_cycles = 0
                self.launch_hold = False
            elif outcome == "CAPACITY":
                self.dry_cycles += 1
                if self.dry_cycles >= 3 and not self.launch_hold:
                    self.launch_hold = True
                    self._write_spot_dry_alert()
                # Hybrid OD: Spot is dry this cycle — fill with
                # OD up to od_max_workers while the Spot hunt
                # continues on its 5-cycle retry.
                if cfg.od_enabled:
                    while len(live_workers) + launched < desired:
                        od_outcome = self._guard_and_launch_od(family)
                        if od_outcome == guard.LAUNCH:
                            launched += 1
                            continue
                        break
                break
            elif outcome == "TRANSIENT":
                break  # retry next cycle; not Spot dryness
            else:  # PAUSE/HALT from guard
                break
        if spot_launched:
            # Spot capacity is back: swap idle OD workers out.
            self._drain_od_workers(live_workers)
        if launched == 0 and len(live_workers) >= desired:
            self.dry_cycles = 0
        # Refresh liveness after launches so the status snapshot
        # reflects this cycle's fleet, not the previous one.
        live = self.backend.live_instances()
        live_workers = {i["instance_id"]: i for i in live
                        if i["tags"].get("phasec:worker") == "1"
                        and i["tags"].get("phasec:mode") == cfg.mode}
        # Status snapshot (best-effort: launches already happened).
        try:
            return self._status_snapshot(cfg, live, live_workers, queues,
                                         pending_ocr, pending_embed,
                                         running_ocr, running_embed,
                                         desired, campaign_complete)
        except Exception as exc:
            print(f"[fleet] status snapshot failed: {exc}", flush=True)
            return False

    def _status_snapshot(self, cfg, live, live_workers, queues,
                         pending_ocr, pending_embed, running_ocr,
                         running_embed, desired, campaign_complete):
        heartbeats = self.worker_heartbeats()
        workers_status = []
        for iid, inst in sorted(live_workers.items()):
            hb = heartbeats.get(iid, {})
            util = self.worker_util(iid) or {}
            workers_status.append({
                "instance_id": iid, "itype": inst["itype"],
                "az": inst["az"], "state": inst["state"],
                "worker_state": hb.get("state"),
                "shard": hb.get("shard"), "mode": hb.get("mode"),
                "gpu_util_pct": util.get("gpu_util_pct"),
                "mem_used_mib": util.get("mem_used_mib"),
                "session": hb.get("session"),
            })
        pages_total, rates = self.done_pages(queues)
        ocr_spend = (guard.spend(self.ledger, mode="ocr", route="spot")
                     + guard.spend(self.ledger, mode="ocr", route="od"))
        embed_spend = (guard.spend(self.ledger, mode="embed",
                                   route="spot")
                       + guard.spend(self.ledger, mode="embed",
                                     route="od"))
        status = {
            "ts": datetime.now(timezone.utc).isoformat(),
            "mode": cfg.mode, "itype": cfg.itype,
            "workers": workers_status,
            "workers_live": len(live_workers),
            "workers_desired": desired,
            "vcpus": {"mode": phasec_vcpus(live, mode=cfg.mode),
                      "total": phasec_vcpus(live),
                      "mode_cap": guard.MODE_VCPU_CAPS.get(cfg.mode),
                      "total_cap": guard.TOTAL_SPOT_G_VCPU_CAP},
            "queues": queues,
            "pending": {"ocr": pending_ocr, "embed": pending_embed},
            "spend": {"ocr_usd": ocr_spend,
                      "ocr_line_usd": guard.MODE_LINE_CAPS.get("ocr"),
                      "embed_usd": embed_spend,
                      "embed_line_usd": guard.MODE_LINE_CAPS.get("embed")},
            "ocr_pages_done": pages_total,
            "ocr_pages_per_s_recent": rates[-5:],
            "campaign_complete": campaign_complete,
            "dry_cycles": self.dry_cycles,
            "launch_hold": self.launch_hold,
        }
        self._put_json(FLEET_STATUS_KEY, status)
        print(f"[fleet] workers {len(live_workers)}/{desired} "
              f"pending ocr={pending_ocr} embed={pending_embed} "
              f"running ocr={running_ocr} vcpus "
              f"{status['vcpus']['mode']}/{status['vcpus']['total']} "
              f"ocr_spend=${ocr_spend:,.2f} pages={pages_total}",
              flush=True)
        done = (campaign_complete and pending_ocr == 0
                and running_ocr == 0 and pending_embed == 0
                and running_embed == 0 and not live_workers)
        return done

    def run(self):
        print(f"[fleet] supervisor start: mode={self.cfg.mode} "
              f"itype={self.cfg.itype} target="
              f"{self.cfg.effective_concurrency} prewarm="
              f"{self.cfg.prewarm_workers} regions={self.cfg.regions}",
              flush=True)
        while True:
            try:
                done = self.cycle()
            except Exception as exc:
                print(f"[fleet] cycle error: {exc}", flush=True)
                done = False
            if done:
                print("[fleet] campaign complete — supervisor exit",
                      flush=True)
                return EXIT_OK
            # Spot-dry never exits the supervisor: capacity returns
            # in waves and the fleet must grab it the minute it
            # does. The alert file + operator report carry the
            # OD-fallback decision; launches retry every 5 cycles
            # while on hold.
            time.sleep(self.cfg.fleet_poll_s)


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
    if cfg.backend == "bedrock":
        per_record = (
            cfg.bedrock_mean_in_tokens
            * guard.BEDROCK_BATCH_INPUT_USD_PER_MTOK
            + cfg.bedrock_mean_out_tokens
            * guard.BEDROCK_BATCH_OUTPUT_USD_PER_MTOK) / 1_000_000.0
        print("=== Phase C orchestrator DRY RUN — BEDROCK route "
              "(no AWS calls) ===")
        print(f"family={cfg.family} mode={cfg.mode} "
              f"model={cfg.bedrock_model_id} region={cfg.region} "
              f"group={cfg.group} trimmed={cfg.trimmed}")
        print(f"ledger: {ledger.describe()}")
        print(f"bedrock cap ${cfg.bedrock_cap_usd:,.0f} (halt at "
              f"${cfg.bedrock_cap_usd * guard.HALT_AT:,.2f}); "
              f"rates ${guard.BEDROCK_BATCH_INPUT_USD_PER_MTOK}/"
              f"${guard.BEDROCK_BATCH_OUTPUT_USD_PER_MTOK} per 1M "
              f"in/out tokens; projected ${per_record:.5f}/record at "
              f"mean {cfg.bedrock_mean_in_tokens:.0f} in / "
              f"{cfg.bedrock_mean_out_tokens:.0f} out tokens")
        worst = EXIT_OK
        for shard in shards:
            print(f"\n--- shard {shard.label} ---")
            if cfg.local_root:
                state = get_stage_state(read_manifest(shard.store),
                                        cfg.mode)
                print(f"manifest stage {cfg.mode}: {state}")
                if state == "done":
                    print("WOULD refuse: stage already done")
                    worst = EXIT_REFUSED
                    continue
                records = shard_runner.read_jsonl(shard.store,
                                                  "records.jsonl") or []
                done = shard_runner.load_done_ids(shard.store, "outputs",
                                                  "record_id")
                pending = [r for r in records
                           if shard_runner.record_id_of(r) not in done]
                est = round(per_record * len(pending), 2)
                decision, reason = guard.may_launch_bedrock(
                    ledger, shard.family, est, 0, cfg.bedrock_max_jobs,
                    cap=cfg.bedrock_cap_usd)
                print(f"pending={len(pending)} est=${est:,.2f}")
                print(f"guard: {decision} — {reason}")
                if decision != guard.LAUNCH:
                    worst = EXIT_REFUSED
                    continue
            print(f"WOULD s3.put_object s3://{cfg.bucket}/"
                  f"{guard.PHASEC_PREFIX}/bedrock/input/"
                  f"jv-phasec-{shard.family.lower()}-"
                  f"{shard.shard_id.lower()}-j0-<ts>.jsonl "
                  f"(<=100k records, <=1GB per job)")
            print(f"WOULD bedrock.create_model_invocation_job "
                  f"modelId={cfg.bedrock_model_id} "
                  f"roleArn={cfg.bedrock_role_arn}")
            print("WOULD poll get_model_invocation_job; on Completed "
                  "download outputs -> outputs/part-*.jsonl + DONE.json; "
                  "spend row from measured usage tokens")
        return worst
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
        decision, reason = guard.may_launch(
            ledger, cfg.itype, price, shard.family, 0, mode=cfg.mode,
            max_concurrency=cfg.effective_concurrency)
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
    regions_arg = getattr(args, "regions", None)
    if regions_arg:
        regions = tuple(r.strip() for r in regions_arg.split(",")
                        if r.strip()) or (args.region,)
    else:
        # Mumbai-only default for every mode (standing order);
        # another region only via explicit --regions above.
        regions = ("ap-south-1",)
    itype = args.itype
    max_concurrency = args.max_concurrency
    tp = args.tp
    fallback_itypes = tuple(
        t.strip() for t in getattr(args, "fallback_itypes", "").split(",")
        if t.strip())
    if args.mode == "ocr":
        # Chunk/embed-first OCR fleet defaults (2026-12-03): small
        # T4 boxes in ap-south-1 only (S3 locality), 12 workers =
        # the 48 vCPU OCR share, g4dn.2xlarge capacity fallback.
        # Explicit CLI values (anything but the extract defaults)
        # win over these.
        if itype == "g5.12xlarge":
            itype = "g4dn.xlarge"
        if max_concurrency == 8:
            max_concurrency = guard.MODE_MAX_CONCURRENCY["ocr"]
        if tp == 4:
            tp = 1
        if not fallback_itypes:
            # g4dn.2xlarge first (task fallback); g6/g5 xlarge are
            # same-4-vCPU Spot GPU types hunted only when the whole
            # g4dn class is capacity-dry (2026-12-03 19:3x UTC:
            # InsufficientInstanceCapacity in all ap-south-1 AZs).
            fallback_itypes = ("g4dn.2xlarge", "g6.xlarge", "g5.xlarge",
                               "g6.2xlarge", "g5.2xlarge", "g6e.xlarge")
    return Config(
        family=fam, mode=args.mode, itype=itype, region=args.region,
        regions=regions,
        max_concurrency=max_concurrency, dry_run=args.dry_run,
        surya_only=getattr(args, "surya_only", True),
        fallback_itypes=fallback_itypes,
        fleet=getattr(args, "fleet", False),
        prewarm_workers=getattr(args, "prewarm_workers", 2),
        fleet_poll_s=getattr(args, "fleet_poll_s", 60.0),
        worker_empty_timeout_s=getattr(args, "worker_empty_timeout_s",
                                       7200.0),
        od_enabled=getattr(args, "od_enabled", False),
        od_max_workers=getattr(args, "od_max_workers", 0),
        od_itype=getattr(args, "od_itype", "g5.xlarge"),
        local_root=args.local, ledger_file=args.ledger_file,
        bucket=args.bucket, iam_profile=args.iam_profile,
        model_snapshot=args.model_snapshot, ami_id=args.ami_id,
        subnet_id=args.subnet_id, security_group_id=args.security_group_id,
        key_name=args.key_name, max_relaunches=args.max_relaunches,
        poll_s=args.poll_s, stuck_s=args.stuck_min * 60.0,
        reasoning_effort=args.reasoning_effort, group=args.group,
        trimmed=getattr(args, "trimmed", False),
        batch_records=args.batch_records, max_tokens=args.max_tokens,
        tp=tp, model_dir=args.model_dir, embed_batch=args.embed_batch,
        executor_prefix=args.executor_prefix,
        price_override=args.price_override,
        simulated_hours=args.simulated_hours,
        stub_interrupt_first=args.stub_interrupt_first,
        stub_hang_always=args.stub_hang_always, no_stub=args.no_stub,
        force=args.force, retry_failed=args.retry_failed,
        backend=getattr(args, "backend", "spot"),
        bedrock_model_id=getattr(args, "bedrock_model_id",
                                 "openai.gpt-oss-120b-1:0"),
        bedrock_role_arn=getattr(args, "bedrock_role_arn", None),
        bedrock_cap_usd=getattr(args, "bedrock_cap_usd",
                                guard.BEDROCK_INFERENCE_CAP),
        bedrock_max_jobs=getattr(args, "bedrock_max_jobs", 20),
        bedrock_mean_in_tokens=getattr(args, "bedrock_mean_in_tokens",
                                       1893.7),
        bedrock_mean_out_tokens=getattr(args, "bedrock_mean_out_tokens",
                                        994.7),
        bedrock_poll_s=getattr(args, "bedrock_poll_s", 60.0))


def main(argv=None):
    ap = argparse.ArgumentParser(description="Phase C Spot orchestrator")
    ap.add_argument("--family", required=True)
    ap.add_argument("--shard-id", default=None)
    ap.add_argument("--all-pending", action="store_true")
    ap.add_argument("--mode", required=True, choices=["extract", "embed", "ocr"])
    ap.add_argument("--itype", default="g5.12xlarge")
    ap.add_argument("--region", default="ap-south-1")
    ap.add_argument("--regions", default=None,
                    help="Spot launch order; capacity fallback across "
                         "regions (default: ap-south-1 only, "
                         "Mumbai-only standing order)")
    ap.add_argument("--max-concurrency", type=int, default=8)
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--local", default=None,
                    help="local root DIR with {family}/{shard_id}/ shards")
    ap.add_argument("--ledger-file", default=None)
    ap.add_argument("--bucket", default=guard.BUCKET)
    ap.add_argument("--iam-profile", default="hc-copy-profile",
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
    ap.add_argument("--group", type=int, default=5,
                    help="chunks per record (re-gate arms: 5/3/2)")
    ap.add_argument("--trimmed", action="store_true",
                    help="append token-budget rules (re-gate arm 2)")
    ap.add_argument("--batch-records", type=int, default=None,
                    help="checkpoint batch size (default: per-mode — "
                         "embed 8192, ocr 20, extract 1000)")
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
    ap.add_argument("--backend", default="spot",
                    choices=["spot", "bedrock"],
                    help="execution route (bedrock = Batch fallback)")
    ap.add_argument("--bedrock-model-id",
                    default="openai.gpt-oss-120b-1:0")
    ap.add_argument("--bedrock-role-arn", default=None,
                    help="IAM role Bedrock assumes (LEGAL_RAG_BATCH_ROLE_ARN)")
    ap.add_argument("--bedrock-cap-usd", type=float,
                    default=guard.BEDROCK_INFERENCE_CAP)
    ap.add_argument("--bedrock-max-jobs", type=int, default=100)
    ap.add_argument("--bedrock-mean-in-tokens", type=float, default=1893.7,
                    help="gate-measured mean input tokens/record")
    ap.add_argument("--bedrock-mean-out-tokens", type=float, default=994.7,
                    help="gate-measured mean output tokens/record")
    ap.add_argument("--bedrock-poll-s", type=float, default=60.0)
    ap.add_argument("--surya-only", action=argparse.BooleanOptionalAction,
                    default=True,
                    help="ocr: Surya-only, no Tesseract triage "
                         "(default ON; JISHAN standing decision)")
    ap.add_argument("--fallback-itypes", default="",
                    help="comma itypes tried when the primary is "
                         "capacity-dry (ocr default: g4dn.2xlarge)")
    ap.add_argument("--fleet", action="store_true",
                    help="run the fleet supervisor (persistent workers "
                         "claim shards from S3) instead of per-shard "
                         "instances")
    ap.add_argument("--prewarm-workers", type=int, default=2,
                    help="fleet: workers kept warm while queues land")
    ap.add_argument("--fleet-poll-s", type=float, default=60.0)
    ap.add_argument("--worker-empty-timeout-s", type=float, default=7200.0,
                    help="fleet: worker self-terminates after this "
                         "long with an empty queue")
    ap.add_argument("--od-enabled", action="store_true",
                    help="fleet: hybrid OD fill when Spot is dry")
    ap.add_argument("--od-max-workers", type=int, default=0,
                    help="fleet: cap on concurrent OD workers")
    ap.add_argument("--od-itype", default="g5.xlarge",
                    help="fleet: on-demand instance type")
    args = ap.parse_args(argv)

    if not args.fleet and not args.shard_id and not args.all_pending:
        print("pass --shard-id or --all-pending (or --fleet)",
              file=sys.stderr)
        return EXIT_USAGE
    try:
        cfg = build_config(args)
    except ValueError as exc:
        print(f"config error: {exc}", file=sys.stderr)
        return EXIT_USAGE
    if cfg.backend == "bedrock":
        if cfg.mode != "extract":
            print("config error: bedrock backend serves --mode extract "
                  "only", file=sys.stderr)
            return EXIT_USAGE
        if not cfg.bedrock_role_arn:
            print("config error: --bedrock-role-arn required for the "
                  "bedrock backend", file=sys.stderr)
            return EXIT_USAGE
    elif cfg.itype not in guard.PRICE_CEILINGS:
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

        # Tight timeouts: a flaky egress proxy must not stall a
        # supervisor cycle for minutes (observed 2026-12-03).
        try:
            from botocore.config import Config as BotoConfig

            aws_cfg = BotoConfig(connect_timeout=5, read_timeout=30,
                                 retries={"max_attempts": 2,
                                          "mode": "standard"})
        except Exception:
            aws_cfg = None
        s3 = boto3.client("s3", region_name=cfg.region, config=aws_cfg)
        ledger = guard.default_ledger(cfg.ledger_file, s3_client=s3,
                                      bucket=cfg.bucket, region=cfg.region)
        if cfg.backend == "bedrock":
            bedrock = boto3.client("bedrock", region_name=cfg.region)
            backend = BedrockBackend(cfg, bedrock, s3)
        else:
            ec2_cfg = aws_cfg
            ec2 = boto3.client("ec2", region_name=cfg.region,
                               config=ec2_cfg)
            ec2_by_region = {r: boto3.client("ec2", region_name=r,
                                             config=ec2_cfg)
                             for r in cfg.regions}
            backend = AwsBackend(cfg, ec2, ec2_by_region=ec2_by_region)
        if cfg.fleet:
            # Fleet mode needs no shard discovery (workers claim
            # from S3); skip it so a flaky S3 list cannot crash
            # the supervisor before its first cycle.
            supervisor = FleetSupervisor(cfg, backend, ledger, s3)
            rc = supervisor.run()
            try:
                print(guard.report(ledger))
            except Exception as exc:
                print(f"ledger report unavailable: {exc}", flush=True)
            return rc
        shards = discover_shards(cfg, s3=s3, shard_ids=shard_ids)

    if cfg.fleet:
        print("config error: --fleet needs the AWS Spot backend",
              file=sys.stderr)
        return EXIT_USAGE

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
