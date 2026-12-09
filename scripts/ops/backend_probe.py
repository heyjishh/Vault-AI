#!/usr/bin/env python3
"""Backend probe: fleet_relaunch processes, executor staging
timestamps, supervisor states, and SSM invocation statuses for
command ids passed as argv. Runs on the backend."""
import subprocess
import sys

BUCKET = "indian-tribunal-judgments-lex-149"
INSTANCE = "i-0f00732467aa95b9c"


def sh(cmd):
    r = subprocess.run(cmd, shell=True, capture_output=True, text=True)
    return (r.stdout + r.stderr).strip()


def main():
    print("== git ==", flush=True)
    print(sh("cd /home/hatch/workspace/legal-rag && git log --oneline -3 "
             "&& git status --porcelain | head -20"), flush=True)
    print("== processes ==", flush=True)
    print(sh("ps -eo pid,etime,pcpu,rss,args --sort=-pcpu | "
             "grep -E 'fleet_relaunch|stranded|phasec|supervisor|orchestrator' | "
             "grep -v grep | head -12") or "(none)")
    print("== supervisors ==")
    print(sh("systemctl is-active jv-fleet-supervisor.service "
             "jv-embed-supervisor.service 2>&1"))
    print(sh("systemctl show jv-fleet-supervisor.service "
             "jv-embed-supervisor.service -p Id -p ActiveEnterTimestamp 2>&1"))
    print("== headroom ==")
    print(sh("uptime; echo -n 'nproc: '; nproc; free -m | head -2; "
             "df -h / | tail -1"))
    print(sh("nvidia-smi --query-gpu=name,utilization.gpu,memory.used,"
             "memory.total,temperature.gpu --format=csv,noheader 2>&1"))
    print(sh("ps -eo pid,etime,pcpu,rss,args --sort=-rss | head -10"))
    print(sh("for p in 3000 3002; do echo -n \"port $p /health: \"; "
             "curl -s -m 5 http://127.0.0.1:$p/health || echo unreachable; "
             "echo; done"))
    import boto3
    s3 = boto3.client("s3", region_name="ap-south-1")
    print("== executor staging ==")
    resp = s3.list_objects_v2(
        Bucket=BUCKET, Prefix="_bootstrap/jv-phasec/executor/")
    for o in sorted(resp.get("Contents", []),
                    key=lambda x: x["LastModified"])[-8:]:
        print(f"  {o['Key']} {o['Size']} {o['LastModified'].isoformat()}")
    if len(sys.argv) > 1:
        ssm = boto3.client("ssm", region_name="ap-south-1")
        print("== ssm invocations ==")
        for cid in sys.argv[1:]:
            try:
                r = ssm.get_command_invocation(
                    CommandId=cid, InstanceId=INSTANCE)
                print(f"  {cid}: {r['Status']} "
                      f"exec_start={r.get('ExecutionStartDateTime')} "
                      f"exec_end={r.get('ExecutionEndDateTime')}")
                out = (r.get("StandardOutputContent") or "")[-1500:]
                if out.strip():
                    print("  stdout tail:\n" + out)
            except Exception as e:
                print(f"  {cid}: error {e}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
