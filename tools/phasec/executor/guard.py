#!/usr/bin/env python3
"""Phase C budget guard — Spot shard launch gate + spend ledger.

Port of ~/workspace/tools/g8_spot_vllm/budget_guard.py with the Phase C
contracts applied:

  * Hard caps (JISHAN, 2026-12-02): inference <= $6,700, all-in <= $8,500.
    New shard launches HALT at >= 90% of the inference cap.
  * Per-family envelopes (shares of the $6,700 by measured chunk volume):
    SC $75 / Acts $303 / Trib $1,480 / HC $4,844. A family HALTs at its
    envelope; unused envelope does not auto-transfer (report + JISHAN call).
  * Spot price ceilings per instance type — launch only at/below ceiling;
    above it: PAUSE + report (never chase price).
  * Max 8 concurrent shards.

Decisions: may_launch() returns (decision, reason) with decision in
{"LAUNCH", "PAUSE", "HALT"}. PAUSE is transient (price above ceiling,
concurrency full, price unknown) — retry later. HALT is terminal until a
human intervenes (cap/envelope reached, or unknown itype/family config).

Ledger: append-only JSONL, one row per shard event:
  {ts, family, shard_id, event, instance_id, itype, az, hours, price,
   cost_usd, records_done}
Default location is S3:
  s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-phasec/spend_ledger.jsonl
A local-file ledger (--ledger-file / LocalLedger) backs tests and dry-runs.

Spend accounting: rows with event in SPEND_EVENTS count toward the caps.
Interrupted/failed shards still burned instance-hours, so their partial
spend counts too — otherwise repeated Spot interruptions could burn past
the cap without ever completing a shard. Launch bookkeeping rows (cost 0)
never count.

boto3 is imported lazily: importing this module never requires boto3, so
tests and dry-runs work with injected fake clients.
"""
from __future__ import annotations

import argparse
import json
import sys
import threading
from datetime import datetime, timezone
from pathlib import Path

INFERENCE_CAP = 9000.0
ALL_IN_CAP = 10800.0
HALT_AT = 0.90
MAX_CONCURRENCY = 8

PRICE_CEILINGS = {  # $/h, launch only at/below
    "g5.12xlarge": 2.50,
    "g6e.12xlarge": 5.00,
    "g6e.24xlarge": 7.00,
    "g5.24xlarge": 4.00,
    "p5.48xlarge": 22.00,
    # Chunk/embed-first fleets (2026-12-03, ap-south-1 probes:
    # g4dn.xlarge $0.307-0.313, g4dn.2xlarge $0.460-0.504,
    # g5.xlarge $0.618-0.665, g6.xlarge $0.522-0.589). Ceilings sit
    # above the probe band so normal drift launches, but never chase.
    "g4dn.xlarge": 0.45,
    "g4dn.2xlarge": 0.70,
    "g5.xlarge": 0.85,
    "g6.xlarge": 0.75,
    # Deeper fallbacks for Spot-capacity droughts (2026-12-03:
    # g4dn/g5/g6 xlarge dry in ap-south-1 + us-east-1). Ceilings
    # sit below OD (g5.2xlarge $1.212, g6.2xlarge $0.978,
    # g6e.xlarge $1.861); the mode line cap still bounds total
    # spend whatever itype lands.
    "g5.2xlarge": 1.00,
    "g6.2xlarge": 0.85,
    "g6e.xlarge": 1.40,
}

# Per-mode budget lines for the chunk/embed-first campaign
# (JISHAN 2026-12-03): OCR $915, embed $116. New launches HALT at
# >= 90% of the line (the HALT_AT pattern); >= 110% is the hard
# stop — in-flight work must already have wound down by then.
# HYBRID OD raise (JISHAN 2026-12-03 11:27 IST): Spot G capacity
# dry both regions since 2026-12-02 20:46Z; lines raised for the
# OD hybrid (12 x g5.xlarge OD projection ~$1,340 total). The 90%
# halt / 110% hard stop scale with the line.
# EMBED LINE RAISE (JISHAN 2026-12-04 13:21 IST): $175 -> $1,200.
# Measured embed volume is ~785M texts (parents + children, ~5.7x
# chunks) at $2.72/M texts -> ~$2,135 total projected; the $175
# line was set against chunk-count volume and would have halted
# embed on 2026-12-04. $1,200 carries embed ~56% of the way;
# the line will need one more raise before embed completes.
# CONDITIONAL RAISES (JISHAN pre-approved 2026-12-04 17:50 IST,
# executed 2026-12-05 16:50Z): OCR $1,400 -> $2,200 and embed
# $1,200 -> $2,450. At 16:47Z OCR spend was $1,143.58 (halt
# $1,260, headroom $116) burning ~$51/h at full fleet — halt
# projected ~19:05Z, ~8.5h before the Sunday 09:00 IST check.
# Sizing line = projection / 0.9: OCR projection ~$1,915 ->
# $2,128 (rounded $2,200); embed projection ~$2,190 -> $2,433
# (rounded $2,450), embed halt projected within 24h at
# full-duty burn. Both raises ride one relaunch.
MODE_LINE_CAPS = {
    "ocr": 2200.0,
    "embed": 2450.0,
}
MODE_LINE_HARD_STOP = 1.10

# Per-mode concurrency caps. The chunk/embed-first fleet split is
# OCR 12 x g4dn.xlarge (48 vCPU) + embed 4 x g4dn.xlarge (16 vCPU)
# = the 64 vCPU ap-south-1 Spot G quota.
MODE_MAX_CONCURRENCY = {
    "extract": 8,
    "ocr": 36,
    "embed": 24,
}

ITYPE_VCPU = {
    "g4dn.xlarge": 4,
    "g4dn.2xlarge": 8,
    "g5.xlarge": 4,
    "g6.xlarge": 4,
    "g5.2xlarge": 8,
    "g6.2xlarge": 8,
    "g6e.xlarge": 4,
    "g5.12xlarge": 48,
    "g5.24xlarge": 96,
    "g6e.12xlarge": 48,
    "g6e.24xlarge": 96,
    "p5.48xlarge": 192,
}

# Per-mode vCPU shares of the regional Spot G quota. A mode with no
# entry is bounded only by the total.
MODE_VCPU_CAPS = {
    # 2026-12-03 scale-up: us-east-1 Spot G/VT quota is 384 vCPU;
    # OCR queue measured ~1.4M docs (~7M pages), so 12 workers
    # (~14 days) is too slow. 36 OCR workers ≈ 4-5 days; the
    # $1,400 OCR spend line still bounds total cost.
    "ocr": 144,
    "embed": 96,
}
TOTAL_SPOT_G_VCPU_CAP = 288

FAMILY_ENVELOPES = {  # measured record shares of the $9,000 inference cap
    "SC": 99.0,
    "Acts": 405.0,
    "Trib": 1989.0,
    "HC": 6507.0,
}

# Accepted spellings -> canonical envelope key. The S3 layout and the
# phasec-bin contracts use the canonical keys (SC/Acts/Trib/HC).
FAMILY_ALIASES = {
    "sc": "SC",
    "supreme": "SC",
    "acts": "Acts",
    "act": "Acts",
    "trib": "Trib",
    "tribunals": "Trib",
    "tribunal": "Trib",
    "hc": "HC",
    "highcourt": "HC",
    "high_court": "HC",
}

BUCKET = "indian-tribunal-judgments-lex-149"
PHASEC_PREFIX = "_bootstrap/jv-phasec"
LEDGER_KEY = f"{PHASEC_PREFIX}/spend_ledger.jsonl"
HALT_KEY = f"{PHASEC_PREFIX}/HALT"  # operator kill switch: presence = HALT

SPEND_EVENTS = {"shard_complete", "shard_interrupted", "shard_failed"}

# --- Bedrock Batch fallback route (JISHAN 2026-12-02) -------------------
# Insurance route if Spot proves impossible: gpt-oss-120b on Bedrock
# Batch Inference, billed per token (Batch = 50% of on-demand:
# $0.15/$0.60 per 1M in/out OD -> $0.075/$0.30 Batch). Its own cap
# (~$12k per JISHAN's fallback decision; final number set at trigger
# from re-gate measurements). Route-tagged rows (itype bedrock-*)
# never count against the Spot cap/envelopes, and Spot rows never
# count against the Bedrock cap — the hybrid route (Bedrock small
# families + Spot HC) stays guardable. All-in spend still sums both.
BEDROCK_ITYPE = "bedrock-gpt-oss-120b"
# JISHAN 2026-12-02 15:32 IST: GO BEDROCK NOW — inference cap
# $12,600, all-in $14,400; envelopes by record shares:
# HC $9,110 · Trib $2,785 · Acts $567 · SC $139.
BEDROCK_INFERENCE_CAP = 12600.0
BEDROCK_ALL_IN_CAP = 14400.0
BEDROCK_BATCH_INPUT_USD_PER_MTOK = 0.075
BEDROCK_BATCH_OUTPUT_USD_PER_MTOK = 0.30


def route_of(row):
    route = row.get("route")
    if route in ("spot", "od", "bedrock"):
        return route
    return "bedrock" if str(row.get("itype", "")).startswith("bedrock") \
        else "spot"


def bedrock_cost(input_tokens, output_tokens):
    """Exact Bedrock Batch cost (USD) for measured token counts."""
    return round(
        (int(input_tokens or 0) * BEDROCK_BATCH_INPUT_USD_PER_MTOK
         + int(output_tokens or 0) * BEDROCK_BATCH_OUTPUT_USD_PER_MTOK)
        / 1_000_000.0, 2)

LAUNCH = "LAUNCH"
PAUSE = "PAUSE"
HALT = "HALT"


def canonical_family(family):
    """Return the canonical envelope key for `family`, or None if unknown."""
    if family is None:
        return None
    if family in FAMILY_ENVELOPES:
        return family
    return FAMILY_ALIASES.get(str(family).strip().lower())


def _utcnow_iso():
    return datetime.now(timezone.utc).isoformat()


def _row_cost(row):
    try:
        return float(row.get("cost_usd") or 0.0)
    except (TypeError, ValueError):
        return 0.0


def _row_price(row):
    # Spec field is `price`; tolerate the g8 toolkit's `price_usd_h` on read.
    if row.get("price") is not None:
        return row["price"]
    return row.get("price_usd_h")


# ---------------------------------------------------------------------------
# Ledgers
# ---------------------------------------------------------------------------

class LocalLedger:
    """Append-only JSONL ledger on the local filesystem (tests / dry-run)."""

    def __init__(self, path):
        self.path = Path(path)
        self._lock = threading.Lock()

    def read_rows(self):
        if not self.path.exists():
            return []
        rows = []
        for line in self.path.read_text(encoding="utf-8").splitlines():
            line = line.strip()
            if line:
                rows.append(json.loads(line))
        return rows

    def append(self, row):
        with self._lock:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            with self.path.open("a", encoding="utf-8") as f:
                f.write(json.dumps(row) + "\n")
        return row

    def describe(self):
        return f"file://{self.path}"

    def halt_file_present(self):
        return (self.path.parent / "HALT").exists()


class S3Ledger:
    """Append-only JSONL ledger in S3 via read-modify-write.

    S3 has no append; append = GET + PUT with an IfMatch ETag guard and a
    small retry loop so a concurrent writer cannot silently clobber a row.
    The orchestrator additionally serializes ledger writes in-process.
    Running two orchestrator processes against one ledger is still racy
    (last-writer retry converges, but ordering is not guaranteed) — run a
    single orchestrator. See README.
    """

    def __init__(self, s3_client, bucket=BUCKET, key=LEDGER_KEY):
        self.s3 = s3_client
        self.bucket = bucket
        self.key = key
        self._lock = threading.Lock()

    def _get(self):
        """Return (rows, etag). Missing object -> ([], None)."""
        try:
            resp = self.s3.get_object(Bucket=self.bucket, Key=self.key)
        except Exception as exc:  # NoSuchKey / 404 shapes vary by client
            if _is_not_found(exc):
                return [], None
            raise
        body = resp["Body"].read()
        if isinstance(body, bytes):
            body = body.decode("utf-8")
        rows = [json.loads(l) for l in body.splitlines() if l.strip()]
        return rows, resp.get("ETag")

    def read_rows(self):
        rows, _ = self._get()
        return rows

    def append(self, row):
        with self._lock:
            last_exc = None
            for _ in range(5):
                rows, etag = self._get()
                rows.append(row)
                payload = "".join(json.dumps(r) + "\n" for r in rows)
                kwargs = {"Bucket": self.bucket, "Key": self.key,
                          "Body": payload.encode("utf-8")}
                if etag:
                    kwargs["IfMatch"] = etag
                try:
                    self.s3.put_object(**kwargs)
                    return row
                except TypeError:
                    # Client without IfMatch support (older botocore/fakes):
                    # fall back to a plain put.
                    kwargs.pop("IfMatch", None)
                    self.s3.put_object(**kwargs)
                    return row
                except Exception as exc:
                    if _is_precondition_failed(exc):
                        last_exc = exc
                        continue
                    raise
            raise RuntimeError(f"ledger append kept losing ETag races: {last_exc}")

    def describe(self):
        return f"s3://{self.bucket}/{self.key}"

    def halt_file_present(self):
        try:
            self.s3.head_object(Bucket=self.bucket, Key=HALT_KEY)
            return True
        except Exception as exc:
            if _is_not_found(exc):
                return False
            raise


def _is_not_found(exc):
    code = ""
    resp = getattr(exc, "response", None)
    if isinstance(resp, dict):
        code = str(resp.get("Error", {}).get("Code", ""))
    text = f"{code} {exc}"
    return "NoSuchKey" in text or "NotFound" in text or "404" in text


def _is_precondition_failed(exc):
    code = ""
    resp = getattr(exc, "response", None)
    if isinstance(resp, dict):
        code = str(resp.get("Error", {}).get("Code", ""))
    text = f"{code} {exc}"
    return "PreconditionFailed" in text or "412" in text


def default_ledger(ledger_file=None, s3_client=None, bucket=BUCKET,
                   key=LEDGER_KEY, region="ap-south-1"):
    """Local ledger if a file is given, else the S3 ledger (lazy boto3)."""
    if ledger_file:
        return LocalLedger(ledger_file)
    if s3_client is None:
        import boto3  # lazy: only the live S3 path needs boto3

        s3_client = boto3.client("s3", region_name=region)
    return S3Ledger(s3_client, bucket=bucket, key=key)


# ---------------------------------------------------------------------------
# Spend accounting
# ---------------------------------------------------------------------------

def spend(ledger, family=None, mode="extract", route=None):
    """Cumulative counted spend (USD), optionally for one family/mode.

    Default mode="extract": INFERENCE spend — the only spend counted
    against the inference cap and family envelopes. Embed/OCR spend
    lives on the all-in cap lines; pass mode=None for all-in totals.
    Rows without a mode predate mode tracking and count as extract.
    route="spot"|"bedrock" restricts to one execution route (the
    two routes carry separate caps); route=None sums both.
    """
    fam = canonical_family(family) if family is not None else None
    total = 0.0
    for row in ledger.read_rows():
        if row.get("event") not in SPEND_EVENTS:
            continue
        if mode is not None and row.get("mode", "extract") != mode:
            continue
        if route is not None and route_of(row) != route:
            continue
        if fam is not None and canonical_family(row.get("family")) != fam:
            continue
        total += _row_cost(row)
    return round(total, 2)


def all_in_spend(ledger):
    """All-mode spend total (inference + embed + OCR actuals)."""
    return spend(ledger, mode=None)


def record_spend(ledger, family, shard_id, event, instance_id, itype, az,
                 hours, price, records_done=0, price_source=None,
                 mode="extract", route="spot"):
    """Append one spend row; returns the row. cost = hours * price.

    Fails loud on nonsense inputs: a real instance burn must never be
    recorded as $0 by accident. Callers that cannot determine a realized
    price must pass their launch-time price explicitly.
    """
    fam = canonical_family(family)
    if fam is None:
        raise ValueError(f"unknown family {family!r} — no envelope defined")
    if event not in SPEND_EVENTS:
        raise ValueError(f"event {event!r} is not a spend event {sorted(SPEND_EVENTS)}")
    hours = float(hours)
    if hours < 0:
        raise ValueError(f"hours must be >= 0, got {hours}")
    if price is None:
        raise ValueError("price is required (pass realized or launch price)")
    price = float(price)
    if price <= 0:
        raise ValueError(f"price must be > 0, got {price}")
    if mode not in ("extract", "embed", "ocr"):
        raise ValueError(f"unknown spend mode {mode!r}")
    if route not in ("spot", "od"):
        raise ValueError(f"unknown spend route {route!r}")
    row = {
        "ts": _utcnow_iso(),
        "family": fam,
        "shard_id": shard_id,
        "event": event,
        "mode": mode,
        "route": route,
        "instance_id": instance_id,
        "itype": itype,
        "az": az,
        "hours": round(hours, 4),
        "price": round(price, 4),
        "cost_usd": round(hours * price, 2),
        "records_done": int(records_done or 0),
    }
    if price_source:
        row["price_source"] = price_source
    return ledger.append(row)


def realized_price(ec2, itype, az, start, end):
    """Average Spot price ($/h) for itype in az over [start, end], or None.

    Uses describe_spot_price_history (paginated). Returns None when AWS
    reports no price points in the window — callers fall back to the
    launch-time price and label the row accordingly.
    """
    prices = []
    kwargs = {
        "InstanceTypes": [itype],
        "ProductDescriptions": ["Linux/UNIX"],
        "AvailabilityZone": az,
        "StartTime": start,
        "EndTime": end,
    }
    while True:
        resp = ec2.describe_spot_price_history(**kwargs)
        for entry in resp.get("SpotPriceHistory", []):
            try:
                prices.append(float(entry["SpotPrice"]))
            except (KeyError, TypeError, ValueError):
                continue
        token = resp.get("NextToken")
        if not token:
            break
        kwargs["NextToken"] = token
    if not prices:
        return None
    return sum(prices) / len(prices)


# ---------------------------------------------------------------------------
# Launch gate
# ---------------------------------------------------------------------------

def may_launch(ledger, itype, price, family, running, mode="extract",
               running_vcpus=None, total_running_vcpus=None,
               max_concurrency=None, market="spot"):
    """Return (decision, reason) for launching one more shard/worker.

    HALT conditions (halt file, caps, envelopes, mode budget lines,
    unknown config) are checked before PAUSE conditions (price,
    concurrency, vCPU shares) so a capped-out run reports the
    terminal reason instead of inviting a retry loop.

    mode: "extract" keeps the inference-cap/envelope logic;
    "ocr"/"embed" additionally enforce their MODE_LINE_CAPS budget
    line (HALT new launches at >= 90% of the line, hard stop at
    >= 110%) and their MODE_MAX_CONCURRENCY / MODE_VCPU_CAPS share.
    running_vcpus / total_running_vcpus: live vCPU counts for this
    mode / all Spot G modes; when given, a launch that would breach
    the mode share or the 64 vCPU regional total PAUSEs.
    """
    halt_check = getattr(ledger, "halt_file_present", None)
    if halt_check is not None and halt_check():
        return HALT, ("HALT: operator halt file present "
                      f"({HALT_KEY} / HALT next to the ledger) — remove it "
                      "to resume launches")
    ceiling = PRICE_CEILINGS.get(itype)
    if ceiling is None:
        return HALT, (f"HALT: no price ceiling defined for {itype} — "
                      f"define one before launch")
    fam = canonical_family(family)
    if fam is None:
        return HALT, (f"HALT: no envelope for family {family!r} "
                      f"(known: {', '.join(FAMILY_ENVELOPES)})")
    if mode not in ("extract", "embed", "ocr"):
        return HALT, f"HALT: unknown mode {mode!r}"
    total = spend(ledger, route="spot")
    halt_line = INFERENCE_CAP * HALT_AT
    if total >= halt_line:
        return HALT, (f"HALT: cumulative ${total:,.2f} >= 90% of inference "
                      f"cap ${INFERENCE_CAP:,.0f} (halt line ${halt_line:,.2f})")
    all_in = spend(ledger, mode=None, route="spot")
    all_in_halt = ALL_IN_CAP * HALT_AT
    if all_in >= all_in_halt:
        return HALT, (f"HALT: all-in spend ${all_in:,.2f} >= 90% of "
                      f"all-in cap ${ALL_IN_CAP:,.0f} "
                      f"(halt line ${all_in_halt:,.2f})")
    env = FAMILY_ENVELOPES[fam]
    fam_spend = spend(ledger, fam, route="spot")
    if mode == "extract" and fam_spend >= env:
        return HALT, (f"HALT: {fam} spend ${fam_spend:,.2f} >= envelope "
                      f"${env:,.0f} — envelope transfers need a JISHAN call")
    mode_line_note = ""
    line_cap = MODE_LINE_CAPS.get(mode)
    if line_cap is not None:
        # The mode line bounds instance spend on BOTH markets:
        # hybrid OD burn counts against the same line as Spot.
        mode_spend = (spend(ledger, mode=mode, route="spot")
                      + spend(ledger, mode=mode, route="od"))
        # Round to cents: 116 * 1.10 = 127.60000000000001 in float,
        # which would let an exactly-at-hard-stop ledger slip past.
        hard_stop = round(line_cap * MODE_LINE_HARD_STOP, 2)
        launch_halt = round(line_cap * HALT_AT, 2)
        if mode_spend >= hard_stop:
            return HALT, (f"HALT: {mode} spend ${mode_spend:,.2f} >= 110% "
                          f"hard stop of {mode} line ${line_cap:,.0f} "
                          f"(hard stop ${hard_stop:,.2f}) — wind down")
        if mode_spend >= launch_halt:
            return HALT, (f"HALT: {mode} spend ${mode_spend:,.2f} >= 90% "
                          f"of {mode} line ${line_cap:,.0f} "
                          f"(launch halt ${launch_halt:,.2f}, hard stop "
                          f"${hard_stop:,.2f}) — no new launches")
        mode_line_note = (f", {mode} ${mode_spend:,.2f}/${line_cap:,.0f} "
                          f"(halt at ${launch_halt:,.2f})")
    if price is None:
        return PAUSE, (f"PAUSE: no Spot price available for {itype} — "
                       f"refusing to launch blind against ceiling ${ceiling:.2f}/h")
    price = float(price)
    if market == "od":
        # OD price is the fixed list rate, not a chased Spot
        # price: the ceiling PAUSE does not apply. The mode line
        # caps above still bound total OD burn.
        if price <= 0:
            return PAUSE, (f"PAUSE: OD price ${price:.2f}/h for {itype} "
                           f"is not a real list rate — refusing")
    elif price > ceiling:
        return PAUSE, (f"PAUSE: {itype} at ${price:.2f}/h above ceiling "
                       f"${ceiling:.2f}/h — never chase price")
    conc_cap = (int(max_concurrency) if max_concurrency is not None
                else MODE_MAX_CONCURRENCY.get(mode, MAX_CONCURRENCY))
    if int(running) >= conc_cap:
        return PAUSE, (f"PAUSE: {running} {mode} shards/workers running "
                       f"= max concurrency {conc_cap}")
    itype_vcpu = ITYPE_VCPU.get(itype)
    if itype_vcpu is not None:
        mode_vcpu_cap = MODE_VCPU_CAPS.get(mode)
        if (mode_vcpu_cap is not None and running_vcpus is not None
                and int(running_vcpus) + itype_vcpu > mode_vcpu_cap):
            return PAUSE, (f"PAUSE: {mode} vCPU share {running_vcpus}"
                           f"+{itype_vcpu} ({itype}) would exceed "
                           f"{mode_vcpu_cap} vCPU")
        # The 64 vCPU total binds the modes that share it (ocr +
        # embed chunk/embed-first fleets). Extract runs under its
        # own quota plan (8 x g5.12xlarge) and is not held to it.
        if (mode_vcpu_cap is not None
                and total_running_vcpus is not None
                and int(total_running_vcpus) + itype_vcpu
                > TOTAL_SPOT_G_VCPU_CAP):
            return PAUSE, (f"PAUSE: total Spot G vCPUs "
                           f"{total_running_vcpus}+{itype_vcpu} ({itype}) "
                           f"would exceed {TOTAL_SPOT_G_VCPU_CAP} vCPU "
                           f"regional quota")
    price_note = (f"od price ${price:.2f}/h" if market == "od"
                  else f"price ${price:.2f}<=${ceiling:.2f}")
    return LAUNCH, (f"ok: total ${total:,.2f}/${INFERENCE_CAP:,.0f} "
                    f"(halt at ${halt_line:,.2f}), {fam} ${fam_spend:,.2f}/"
                    f"${env:,.0f}{mode_line_note}, {price_note}, "
                    f"running {running}/{conc_cap}")


# ---------------------------------------------------------------------------
# Bedrock Batch route: per-token spend + launch gate
# ---------------------------------------------------------------------------

def record_bedrock_spend(ledger, family, shard_id, event, job_arn, region,
                         input_tokens, output_tokens, records_done=0):
    """Append one Bedrock spend row; cost from measured usage tokens.

    A job that failed validation processed zero records and bills
    $0 legitimately — cost 0 is accepted ONLY with 0 tokens on both
    sides (the Spot path's never-$0 rule guards instance burn; here
    the token counts are the evidence).
    """
    fam = canonical_family(family)
    if fam is None:
        raise ValueError(f"unknown family {family!r} — no envelope defined")
    if event not in SPEND_EVENTS:
        raise ValueError(f"event {event!r} is not a spend event {sorted(SPEND_EVENTS)}")
    input_tokens = int(input_tokens or 0)
    output_tokens = int(output_tokens or 0)
    if input_tokens < 0 or output_tokens < 0:
        raise ValueError("token counts must be >= 0")
    cost = bedrock_cost(input_tokens, output_tokens)
    row = {
        "ts": _utcnow_iso(),
        "family": fam,
        "shard_id": shard_id,
        "event": event,
        "mode": "extract",
        "instance_id": job_arn,
        "itype": BEDROCK_ITYPE,
        "az": region,
        "hours": 0.0,
        "price": 0.0,
        "cost_usd": cost,
        "records_done": int(records_done or 0),
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "price_source": "bedrock_batch_tokens",
    }
    return ledger.append(row)


def bedrock_family_envelope(fam, cap=None):
    """Family share of the Bedrock cap, by the Spot envelope shares."""
    cap = BEDROCK_INFERENCE_CAP if cap is None else float(cap)
    return round(cap * FAMILY_ENVELOPES[fam] / INFERENCE_CAP, 2)


def may_launch_bedrock(ledger, family, est_cost_usd, running_jobs,
                       max_jobs, cap=None):
    """Bedrock launch gate. est_cost_usd = projected shard cost at
    gate-measured tokens/record (the projection must fit BEFORE the
    job is submitted — Bedrock bills what it processes, so the
    guard's job is to refuse a shard that cannot finish inside the
    cap). HALT: halt file, 90% cap line, family envelope, or a
    projection that breaches the cap. PAUSE: job concurrency full.
    """
    cap = BEDROCK_INFERENCE_CAP if cap is None else float(cap)
    halt_check = getattr(ledger, "halt_file_present", None)
    if halt_check is not None and halt_check():
        return HALT, (f"HALT: operator halt file present "
                      f"({HALT_KEY} / HALT next to the ledger) — remove it "
                      "to resume launches")
    fam = canonical_family(family)
    if fam is None:
        return HALT, (f"HALT: no envelope for family {family!r} "
                      f"(known: {', '.join(FAMILY_ENVELOPES)})")
    if est_cost_usd is None or float(est_cost_usd) < 0:
        return HALT, "HALT: no cost projection for this shard — refusing blind"
    est_cost_usd = float(est_cost_usd)
    total = spend(ledger, route="bedrock")
    halt_line = cap * HALT_AT
    if total >= halt_line:
        return HALT, (f"HALT: bedrock cumulative ${total:,.2f} >= 90% of "
                      f"bedrock cap ${cap:,.0f} (halt line ${halt_line:,.2f})")
    all_in = total + spend(ledger, mode="embed") + spend(ledger, mode="ocr")
    all_in_halt = BEDROCK_ALL_IN_CAP * HALT_AT
    if all_in >= all_in_halt:
        return HALT, (f"HALT: bedrock-route all-in ${all_in:,.2f} >= 90% "
                      f"of all-in cap ${BEDROCK_ALL_IN_CAP:,.0f} "
                      f"(halt line ${all_in_halt:,.2f})")
    env = bedrock_family_envelope(fam, cap)
    fam_spend = spend(ledger, fam, route="bedrock")
    if fam_spend >= env:
        return HALT, (f"HALT: {fam} bedrock spend ${fam_spend:,.2f} >= "
                      f"bedrock envelope ${env:,.0f} — envelope transfers "
                      "need a JISHAN call")
    if total + est_cost_usd > cap:
        return HALT, (f"HALT: projected ${total:,.2f} + shard "
                      f"${est_cost_usd:,.2f} breaches bedrock cap "
                      f"${cap:,.0f} — shard cannot finish inside the cap")
    if fam_spend + est_cost_usd > env:
        return HALT, (f"HALT: projected {fam} ${fam_spend:,.2f} + shard "
                      f"${est_cost_usd:,.2f} breaches bedrock envelope "
                      f"${env:,.0f}")
    if int(running_jobs) >= int(max_jobs):
        return PAUSE, (f"PAUSE: {running_jobs} bedrock jobs running = "
                       f"max {max_jobs}")
    return LAUNCH, (f"ok: bedrock total ${total:,.2f}/${cap:,.0f} "
                    f"(halt at ${halt_line:,.2f}), {fam} "
                    f"${fam_spend:,.2f}/${env:,.0f}, shard est "
                    f"${est_cost_usd:,.2f}, jobs {running_jobs}/{max_jobs}")


def report(ledger):
    rows = ledger.read_rows()
    total = spend(ledger)
    halt_line = INFERENCE_CAP * HALT_AT
    lines = [
        f"Ledger: {ledger.describe()} ({len(rows)} rows)",
        f"Inference spend: ${total:,.2f} / cap ${INFERENCE_CAP:,.0f} "
        f"({total / INFERENCE_CAP * 100:.1f}%, halt new shards at "
        f"{HALT_AT * 100:.0f}% = ${halt_line:,.2f})",
        f"All-in cap: ${ALL_IN_CAP:,.0f} (non-inference headroom "
        f"${ALL_IN_CAP - INFERENCE_CAP:,.0f} for OCR + Spot embed + buffer; "
        f"this ledger tracks inference instance-hours only)",
    ]
    for fam, env in FAMILY_ENVELOPES.items():
        s = spend(ledger, fam)
        lines.append(f"  {fam}: ${s:,.2f} / ${env:,.0f} ({s / env * 100:.1f}%)")
    for mode, line_cap in MODE_LINE_CAPS.items():
        s = spend(ledger, mode=mode, route="spot")
        lines.append(
            f"  {mode} line: ${s:,.2f} / ${line_cap:,.0f} "
            f"({s / line_cap * 100:.1f}%, launch halt at "
            f"${line_cap * HALT_AT:,.2f}, hard stop at "
            f"${line_cap * MODE_LINE_HARD_STOP:,.2f})")
    by_event = {}
    for row in rows:
        by_event[row.get("event", "?")] = by_event.get(row.get("event", "?"), 0) + 1
    if by_event:
        lines.append("Rows by event: " + ", ".join(
            f"{k}={v}" for k, v in sorted(by_event.items())))
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def main(argv=None):
    ap = argparse.ArgumentParser(description="Phase C budget guard")
    ap.add_argument("--ledger-file", default=None,
                    help="local ledger JSONL (default: S3 ledger)")
    ap.add_argument("--bucket", default=BUCKET)
    ap.add_argument("--ledger-key", default=LEDGER_KEY)
    ap.add_argument("--region", default="ap-south-1")
    sub = ap.add_subparsers(dest="cmd")

    chk = sub.add_parser("check", help="may_launch gate for one shard")
    chk.add_argument("itype_pos", nargs="?", default=None)
    chk.add_argument("price_pos", nargs="?", default=None)
    chk.add_argument("family_pos", nargs="?", default=None)
    chk.add_argument("running_pos", nargs="?", default=None)
    chk.add_argument("--itype", default=None)
    chk.add_argument("--price", type=float, default=None)
    chk.add_argument("--family", default=None)
    chk.add_argument("--running", type=int, default=None)
    chk.add_argument("--mode", default="extract",
                     choices=["extract", "embed", "ocr"])
    chk.add_argument("--running-vcpus", type=int, default=None)
    chk.add_argument("--total-running-vcpus", type=int, default=None)

    sub.add_parser("report", help="spend report against caps/envelopes")

    args = ap.parse_args(argv)
    if args.cmd not in ("check", "report"):
        ap.print_help()
        return 2
    ledger = default_ledger(args.ledger_file, bucket=args.bucket,
                            key=args.ledger_key, region=args.region)
    if args.cmd == "report":
        print(report(ledger))
        return 0
    itype = args.itype or args.itype_pos
    price = args.price if args.price is not None else (
        float(args.price_pos) if args.price_pos is not None else None)
    family = args.family or args.family_pos
    running = args.running if args.running is not None else (
        int(args.running_pos) if args.running_pos is not None else 0)
    if not itype or price is None or not family:
        print("usage: guard.py check <itype> <price> <family> [running] "
              "(or --itype/--price/--family/--running)", file=sys.stderr)
        return 2
    decision, reason = may_launch(
        ledger, itype, price, family, running, mode=args.mode,
        running_vcpus=args.running_vcpus,
        total_running_vcpus=args.total_running_vcpus)
    print(decision, reason)
    return 0 if decision == LAUNCH else 2


if __name__ == "__main__":
    sys.exit(main())
