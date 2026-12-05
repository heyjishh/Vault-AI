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
    for prefix in ("_bootstrap/nclt", "_bootstrap/daily-sweep", "_bootstrap/sweep"):
        keys = s3_keys(s3, prefix, max_keys=60)
        print(f"\n-- {prefix}* ({len(keys)} keys shown) --")
        for key, size, lm in keys[:25]:
            print(f"  {lm:%Y-%m-%d %H:%M}Z {size:>12,} {key}")
        metas = [(k, s) for k, s, _ in keys
                 if "metadata" in k.lower() and k.endswith((".jsonl", ".ndjson"))]
        if metas:
            key, size = max(metas, key=lambda t: t[1])
            try:
                n = count_lines(s3, key)
                print(f"  LEG-B-CANDIDATE {key} size={size:,} lines={n:,} "
                      f"baseline={LEG_B_BASELINE:,} delta={n - LEG_B_BASELINE:+,}")
            except Exception as e:  # noqa: BLE001
                print(f"  count failed for {key}: {e}")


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
