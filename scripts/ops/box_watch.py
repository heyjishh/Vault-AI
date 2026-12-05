#!/usr/bin/env python3
"""Box Watch from the backend box: SSM the fleet pull box and
report utilization + NCLT leg B plateau evidence.

Runs on the backend instance (its IAM role launches the GPU
fleet; the GitHub OIDC role cannot SSM the fleet box). Read-only.
"""
import sys
import time

import boto3

FLEET = "i-00e3e7e7ca31107d8"
WALK = "i-0b6f31051f7cf2a0d"
REGION = "ap-south-1"

FLEET_CMD = r"""
echo '--- identity ---'
TOKEN=$(curl -s -m 3 -X PUT http://169.254.169.254/latest/api/token -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
curl -s -m 3 -H "X-aws-ec2-metadata-token: $TOKEN" http://169.254.169.254/latest/meta-data/instance-type; echo
echo "nproc=$(nproc)"
echo '--- uptime ---'; uptime
echo '--- mem ---'; free -m | head -2
echo '--- disk ---'; df -h / | tail -1
echo '--- top procs ---'; ps -eo pid,pcpu,rss,etime,args --sort=-pcpu | head -14
echo '--- nclt procs ---'; ps -eo pid,pcpu,etime,args | grep -i nclt | grep -v grep | head -8
echo '--- nclt metadata files ---'
find /opt/daily-sweep /home/hatch -maxdepth 5 \( -iname '*nclt*metadata*' -o -iname '*metadata*nclt*' \) 2>/dev/null | head -10
echo '--- nclt state dirs ---'
ls -dt /opt/daily-sweep/*nclt* /home/hatch/*nclt* 2>/dev/null | head -8
echo '--- recent sweep logs ---'
ls -t /opt/daily-sweep/*.log 2>/dev/null | head -5
"""


def main() -> int:
    ec2 = boto3.client("ec2", region_name=REGION)
    ssm = boto3.client("ssm", region_name=REGION)

    print("===== INSTANCE STATES =====")
    try:
        resp = ec2.describe_instances(InstanceIds=[FLEET, WALK])
        for res in resp["Reservations"]:
            for inst in res["Instances"]:
                print(
                    f"{inst['InstanceId']} type={inst['InstanceType']} "
                    f"state={inst['State']['Name']} az={inst['Placement']['AvailabilityZone']}"
                )
    except Exception as exc:  # noqa: BLE001 - report, continue
        print(f"describe-instances failed: {exc}")

    print("===== FLEET BOX =====")
    try:
        cmd_id = ssm.send_command(
            InstanceIds=[FLEET],
            DocumentName="AWS-RunShellScript",
            Parameters={"commands": FLEET_CMD.splitlines(), "executionTimeout": ["600"]},
            Comment="jv box watch",
        )["Command"]["CommandId"]
    except Exception as exc:  # noqa: BLE001
        print(f"SSM send to fleet box failed: {exc}")
        return 1
    print(f"SSM {cmd_id} on {FLEET}")
    status = "Pending"
    for _ in range(60):
        try:
            inv = ssm.get_command_invocation(CommandId=cmd_id, InstanceId=FLEET)
            status = inv["Status"]
            if status in ("Success", "Failed", "Cancelled", "TimedOut"):
                print(inv.get("StandardOutputContent", ""))
                err = inv.get("StandardErrorContent", "")
                if err.strip():
                    print("--- stderr ---")
                    print(err)
                break
        except ssm.exceptions.InvocationDoesNotExist:
            pass
        time.sleep(10)
    print(f"SSM status: {status}")
    return 0 if status == "Success" else 1


if __name__ == "__main__":
    sys.exit(main())
