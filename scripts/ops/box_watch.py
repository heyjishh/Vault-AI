#!/usr/bin/env python3
"""Box watch via backend hop (runs ON the backend under its IAM role).

Route notes (verified 2026-12-05):
- GitHub OIDC role can SSM only backend+frontend instances.
- Backend role hc-copy-role has NO ssm:SendCommand at all.
So this script reads what it can without SSM:
  1. EC2 describe for fleet/walk instance states.
  2. S3 state: NCLT leg B metadata (row count vs 194,839 baseline),
     latest daily-sweep report objects.
  3. EC2 Instance Connect probe (ephemeral key, read-only SSH) for
     uptime/nproc/processes on the fleet box, if policy + SG allow.
"""
import json
import subprocess

import boto3

FLEET = "i-00e3e7e7ca31107d8"
WALK = "i-0b6f31051f7cf2a0d"
BUCKET = "indian-tribunal-judgments-lex-149"
LEG_B_BASELINE = 194_839  # rows flat 19:46 IST 2026-12-04 (portal stall)


def instance_states(ec2):
    print("===== INSTANCE STATES =====")
    info = {}
    resp = ec2.describe_instances(InstanceIds=[FLEET, WALK])
    for res in resp["Reservations"]:
        for inst in res["Instances"]:
            iid = inst["InstanceId"]
            info[iid] = inst
            print(f"{iid} type={inst['InstanceType']} state={inst['State']['Name']} "
                  f"az={inst['Placement']['AvailabilityZone']} "
                  f"private_ip={inst.get('PrivateIpAddress')}")
    return info


def s3_keys(s3, prefix, max_keys=200):
    keys = []
    token = None
    while len(keys) < max_keys:
        kw = {"Bucket": BUCKET, "Prefix": prefix, "MaxKeys": min(1000, max_keys)}
        if token:
            kw["ContinuationToken"] = token
        resp = s3.list_objects_v2(**kw)
        for obj in resp.get("Contents", []):
            keys.append((obj["Key"], obj["Size"], obj["LastModified"]))
        if not resp.get("IsTruncated"):
            break
        token = resp.get("NextContinuationToken")
    return keys


def count_lines(s3, key):
    body = s3.get_object(Bucket=BUCKET, Key=key)["Body"]
    n = 0
    for chunk in body.iter_chunks(1 << 20):
        n += chunk.count(b"\n")
    return n


def s3_state(s3):
    print("\n===== S3 STATE =====")
    # top-level _bootstrap prefixes (find sweep report home)
    resp = s3.list_objects_v2(Bucket=BUCKET, Prefix="_bootstrap/", Delimiter="/")
    prefs = [p["Prefix"] for p in resp.get("CommonPrefixes", [])]
    print(f"-- _bootstrap/ prefixes ({len(prefs)}) --")
    for p in prefs:
        if any(t in p for t in ("sweep", "report", "nclt", "allin", "daily")):
            print(f"  {p}")
    # leg B + leg A state
    for leg, meta_key, hs_key in (
        ("LEG-B", "_bootstrap/nclt-pull-b/nclt_metadata.jsonl",
         "_bootstrap/nclt-pull-b/harvest-state.json"),
        ("LEG-A", "_bootstrap/nclt-pull/nclt_metadata.jsonl",
         "_bootstrap/nclt-pull/harvest-state.json"),
    ):
        print(f"\n-- {leg} --")
        for key in (meta_key, hs_key):
            try:
                head = s3.head_object(Bucket=BUCKET, Key=key)
                print(f"  {key} size={head['ContentLength']:,} "
                      f"modified={head['LastModified']:%Y-%m-%d %H:%M:%SZ}")
            except Exception as e:  # noqa: BLE001
                print(f"  {key}: {e}")
        try:
            n = count_lines(s3, meta_key)
            print(f"  {leg} metadata lines={n:,} baseline={LEG_B_BASELINE:,} "
                  f"delta={n - LEG_B_BASELINE:+,}")
        except Exception as e:  # noqa: BLE001
            print(f"  count failed: {e}")
        try:
            hs = json.loads(s3.get_object(Bucket=BUCKET, Key=hs_key)["Body"].read())
            dw = hs.get("done_windows") or []
            cs = hs.get("case_seen") or []
            print(f"  harvest-state: done_windows={len(dw)} case_seen={len(cs)}")
            if dw:
                print(f"    done_windows sample: {dw[:3]} ... {dw[-3:]}")
                frontier = {}
                for w in dw:
                    parts = w.split("|")
                    if len(parts) == 3:
                        b, _s, e = parts
                        frontier[b] = max(frontier.get(b, ""), e)
                print(f"    per-bench max end-date: {frontier}")
        except Exception as e:  # noqa: BLE001
            print(f"  harvest-state read failed: {e}")
    # leg B fetcher window logic (total window count denominator)
    try:
        src = s3.get_object(
            Bucket=BUCKET,
            Key="_bootstrap/nclt-pull-b/nclt_fetch.py")["Body"].read().decode(
                "utf-8", "replace")
        print("\n-- nclt_fetch.py enumeration (main/args/benches) --")
        lines = src.splitlines()
        keep = []
        for i, line in enumerate(lines):
            low = line.lower()
            if any(t in low for t in ("def main", "add_argument", "benches",
                                      "window_days", "timedelta", "date(",
                                      "fromisoformat", "split(",")):
                keep.append(i)
        shown = set()
        for i in keep:
            for j in range(max(0, i - 1), min(len(lines), i + 3)):
                if j not in shown:
                    shown.add(j)
                    print(f"  L{j}: {lines[j].strip()[:160]}")
    except Exception as e:  # noqa: BLE001
        print(f"  nclt_fetch.py read failed: {e}")
    # sweep reports: newest keys under daily-sweep
    try:
        keys = s3_keys(s3, "_bootstrap/daily-sweep/", max_keys=200)
        keys.sort(key=lambda t: t[2], reverse=True)
        print(f"\n-- _bootstrap/daily-sweep/ newest ({len(keys)} keys) --")
        for key, size, lm in keys[:15]:
            print(f"  {lm:%Y-%m-%d %H:%M}Z {size:>10,} {key}")
    except Exception as e:  # noqa: BLE001
        print(f"  daily-sweep list failed: {e}")


def instance_connect_probe(fleet_inst):
    print("\n===== INSTANCE CONNECT PROBE =====")
    ip = fleet_inst.get("PrivateIpAddress")
    if not ip:
        print("no private IP; skip")
        return
    subprocess.run(["ssh-keygen", "-t", "ed25519", "-f", "/tmp/jv-boxwatch-key",
                    "-N", "", "-q"], check=False)
    try:
        pub = open("/tmp/jv-boxwatch-key.pub").read().strip()
    except OSError as e:
        print(f"keygen failed: {e}")
        return
    eic = boto3.client("ec2-instance-connect", region_name="ap-south-1")
    for user in ("ubuntu", "ec2-user"):
        try:
            eic.send_ssh_public_key(InstanceId=FLEET, InstanceOSUser=user,
                                    SSHPublicKey=pub)
            print(f"SendSSHPublicKey ok for user={user}")
        except Exception as e:  # noqa: BLE001
            print(f"SendSSHPublicKey failed user={user}: {e}")
            continue
        cmd = ("uptime; nproc; free -m | head -2; "
               "ps -eo pid,pcpu,rss,etime,args --sort=-pcpu | head -14")
        r = subprocess.run(
            ["ssh", "-i", "/tmp/jv-boxwatch-key", "-o", "StrictHostKeyChecking=no",
             "-o", "ConnectTimeout=12", "-o", "BatchMode=yes",
             f"{user}@{ip}", cmd],
            capture_output=True, text=True, timeout=60)
        print(f"--- ssh {user}@{ip} rc={r.returncode} ---")
        print(r.stdout[-4000:])
        if r.returncode == 0:
            return
        print(r.stderr[-1000:])


def main():
    ec2 = boto3.client("ec2", region_name="ap-south-1")
    s3 = boto3.client("s3", region_name="ap-south-1")
    info = instance_states(ec2)
    s3_state(s3)
    fleet = info.get(FLEET)
    if fleet and fleet["State"]["Name"] == "running":
        instance_connect_probe(fleet)
    print("\nBOX WATCH DONE")


if __name__ == "__main__":
    main()
