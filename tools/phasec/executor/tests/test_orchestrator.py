import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
sys.path.insert(0, str(Path(__file__).resolve().parent))

import guard
import orchestrator as orch
import shard_runner as sr
from fakes import FakeBoto3, FakeEC2, FakeS3, seed_s3_shard, write_shard_dir


def make_cfg(**kw):
    base = dict(family="HC", mode="extract", poll_s=0.1, stuck_s=60.0,
                batch_records=5)
    base.update(kw)
    return orch.Config(**base)


def make_shard_ref():
    store = sr.LocalStore("/tmp/phasec-test-shard")
    return orch.ShardRef("HC", "shard-0001", store,
                         "_bootstrap/jv-phasec/HC/shard-0001")


class TestMumbaiOnlyDefault(unittest.TestCase):
    def test_default_regions_mumbai_only(self):
        # Standing order: fleet compute Mumbai-only; us-east-1 only
        # when explicitly passed via --regions.
        self.assertEqual(orch.Config().regions, ("ap-south-1",))
        cfg = orch.build_config(_args(mode="embed"))
        self.assertEqual(cfg.regions, ("ap-south-1",))


class TestResolvedBatchRecords(unittest.TestCase):
    def test_per_mode_defaults(self):
        self.assertEqual(orch.Config(mode="embed").resolved_batch_records, 8192)
        self.assertEqual(orch.Config(mode="ocr").resolved_batch_records, 20)
        self.assertEqual(orch.Config(mode="extract").resolved_batch_records, 1000)

    def test_explicit_value_wins(self):
        cfg = orch.Config(mode="embed", batch_records=500)
        self.assertEqual(cfg.resolved_batch_records, 500)

    def test_embed_user_data_carries_8192_and_util_sampler(self):
        cfg = orch.Config(family="SC", mode="embed", itype="g4dn.xlarge")
        spec = orch.build_launch_spec(cfg, make_shard_ref(), "ap-south-1a",
                                      "subnet-123", "ami-abc")
        self.assertIn("--batch-records 8192", spec["UserData"])
        self.assertIn('MODE="embed"', spec["UserData"])
        # GPU util sampler -> S3 fleet-util/{instance}.jsonl.
        self.assertIn("fleet-util/", spec["UserData"])
        spot = spec["InstanceMarketOptions"]["SpotOptions"]
        self.assertEqual(spot["MaxPrice"], "0.45")  # g4dn.xlarge ceiling


class TestLaunchSpec(unittest.TestCase):
    def test_spot_maxprice_iam_tags_ebs(self):
        cfg = make_cfg()
        spec = orch.build_launch_spec(cfg, make_shard_ref(), "ap-south-1a",
                                      "subnet-123", "ami-abc")
        spot = spec["InstanceMarketOptions"]["SpotOptions"]
        self.assertEqual(spot["MaxPrice"], "2.50")  # g5.12xlarge ceiling
        self.assertEqual(spot["SpotInstanceType"], "one-time")
        self.assertEqual(spot["InstanceInterruptionBehavior"], "terminate")
        self.assertEqual(spec["IamInstanceProfile"], {"Name": "hc-copy-profile"})
        self.assertNotEqual(spec["IamInstanceProfile"], {})  # g8 defect
        tags = {t["Key"]: t["Value"]
                for t in spec["TagSpecifications"][0]["Tags"]}
        self.assertEqual(tags["Name"], "phasec-HC-shard-0001-extract")
        self.assertEqual(tags["phasec:shard"], "shard-0001")
        self.assertEqual(tags["phasec:family"], "HC")
        self.assertEqual(tags["phasec:mode"], "extract")
        root = spec["BlockDeviceMappings"][0]["Ebs"]
        self.assertEqual(root["VolumeSize"], 300)
        self.assertEqual(root["VolumeType"], "gp3")
        self.assertTrue(root["DeleteOnTermination"])
        self.assertEqual(spec["MetadataOptions"]["HttpTokens"], "required")
        self.assertEqual(spec["InstanceInitiatedShutdownBehavior"],
                         "terminate")
        self.assertIn("shard_runner.py", spec["UserData"])
        self.assertIn("shutdown -h now", spec["UserData"])
        self.assertIn("--max-tokens 4096", spec["UserData"])

    def test_g6e_maxprice_uses_its_ceiling(self):
        cfg = make_cfg(itype="g6e.12xlarge")
        spec = orch.build_launch_spec(cfg, make_shard_ref(), "ap-south-1a",
                                      "subnet-123", "ami-abc")
        self.assertEqual(
            spec["InstanceMarketOptions"]["SpotOptions"]["MaxPrice"], "5.00")

    def test_model_snapshot_volume(self):
        cfg = make_cfg(model_snapshot="snap-0123")
        spec = orch.build_launch_spec(cfg, make_shard_ref(), "ap-south-1a",
                                      "subnet-123", "ami-abc",
                                      snapshot_size=150)
        self.assertEqual(len(spec["BlockDeviceMappings"]), 2)
        snap = spec["BlockDeviceMappings"][1]["Ebs"]
        self.assertEqual(snap["SnapshotId"], "snap-0123")
        self.assertEqual(snap["VolumeSize"], 150)
        self.assertTrue(snap["DeleteOnTermination"])
        self.assertIn('MODEL_SNAPSHOT="1"', spec["UserData"])

    def test_iam_profile_override(self):
        cfg = make_cfg(iam_profile="phasec-runner-role")
        spec = orch.build_launch_spec(cfg, make_shard_ref(), "ap-south-1a",
                                      "subnet-123", "ami-abc")
        self.assertEqual(spec["IamInstanceProfile"]["Name"],
                         "phasec-runner-role")


class TestAwsDiscovery(unittest.TestCase):
    def test_cheapest_az_uses_latest_price_per_az(self):
        t0 = datetime(2026, 12, 2, tzinfo=timezone.utc)
        ec2 = FakeEC2(prices=[
            ("ap-south-1a", 2.40, t0),
            ("ap-south-1a", 2.05, t0 + timedelta(hours=1)),  # latest in 1a
            ("ap-south-1b", 2.20, t0),
        ])
        az, price, per_az = orch.cheapest_az_price(ec2, "g5.12xlarge")
        self.assertEqual(az, "ap-south-1a")
        self.assertAlmostEqual(price, 2.05)
        self.assertEqual(per_az["ap-south-1b"], 2.20)

    def test_pick_subnet_default_vpc(self):
        ec2 = FakeEC2()
        subnet, az = orch.pick_subnet(ec2, "ap-south-1b")
        self.assertEqual(subnet, "subnet-ap-south-1b")
        self.assertEqual(az, "ap-south-1b")

    def test_pick_subnet_override_pins_az(self):
        ec2 = FakeEC2()
        subnet, az = orch.pick_subnet(ec2, "ap-south-1b",
                                      subnet_id_override="subnet-xyz")
        self.assertEqual((subnet, az), ("subnet-xyz", "ap-south-1a"))


class TestManifestHelpers(unittest.TestCase):
    def test_canonical_shape(self):
        m = {"stages": {"extract": {"state": "pending", "records": 10}}}
        self.assertEqual(orch.get_stage_state(m, "extract"), "pending")
        m2 = orch.set_stage_state(m, "extract", "done", cost_usd=3.75)
        self.assertEqual(m2["stages"]["extract"]["state"], "done")
        self.assertEqual(m2["stages"]["extract"]["records"], 10)
        self.assertEqual(m2["stages"]["extract"]["cost_usd"], 3.75)

    def test_string_stage_shape_preserved(self):
        m = {"stages": {"extract": "pending"}}
        m2 = orch.set_stage_state(m, "extract", "done", cost_usd=1.0)
        self.assertEqual(m2["stages"]["extract"], "done")
        self.assertEqual(m2["executor"]["extract"]["cost_usd"], 1.0)

    def test_missing_manifest_creates_stages(self):
        m2 = orch.set_stage_state({}, "embed", "running", instance_id="i-1")
        self.assertEqual(m2["stages"]["embed"]["state"], "running")
        self.assertEqual(orch.get_stage_state(m2, "embed"), "running")

    def test_top_level_stage_key(self):
        m = {"extract": {"state": "failed"}}
        self.assertEqual(orch.get_stage_state(m, "extract"), "failed")
        m2 = orch.set_stage_state(m, "extract", "pending")
        self.assertEqual(m2["extract"]["state"], "pending")


class TestDryRun(unittest.TestCase):
    def run_dry(self, extra):
        out = io.StringIO()
        with redirect_stdout(out):
            rc = orch.main(["--family", "HC", "--shard-id", "shard-0001",
                            "--mode", "extract", "--dry-run"] + extra)
        return rc, out.getvalue()

    def test_dry_run_prints_plan_without_boto3(self):
        # boto3=None in sys.modules makes `import boto3` fail: the dry-run
        # succeeding proves it never imports or calls AWS.
        with mock.patch.dict(sys.modules, {"boto3": None}):
            rc, text = self.run_dry(["--price-override", "2.10"])
        self.assertEqual(rc, orch.EXIT_OK)
        self.assertIn("WOULD ec2.run_instances", text)
        self.assertIn('"MaxPrice": "2.50"', text)
        self.assertIn('"Name": "hc-copy-profile"', text)
        self.assertIn("WOULD ec2.describe_spot_price_history", text)
        self.assertIn("guard: LAUNCH", text)

    def test_dry_run_price_above_ceiling_refuses(self):
        rc, text = self.run_dry(["--price-override", "3.50"])
        self.assertEqual(rc, orch.EXIT_REFUSED)
        self.assertIn("PAUSE", text)


class LocalOrchTestBase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def make_orch(self, cfg):
        ledger = guard.LocalLedger(self.root / "spend_ledger.jsonl")
        return orch.Orchestrator(cfg, orch.LocalBackend(cfg), ledger), ledger


class TestRefusals(LocalOrchTestBase):
    def test_manifest_done_refused(self):
        write_shard_dir(self.root, stages={
            "extract": {"state": "done"}, "embed": {"state": "pending"}})
        cfg = make_cfg(local_root=str(self.root))
        o, _ = self.make_orch(cfg)
        shards = orch.discover_shards(cfg, shard_ids=["shard-0001"])
        result = o.run_shard(shards[0])
        self.assertEqual(result["status"], "refused_done")
        self.assertEqual(orch.exit_code_for([result]), orch.EXIT_REFUSED)

    def test_manifest_running_refused_without_force(self):
        write_shard_dir(self.root, stages={
            "extract": {"state": "running"}, "embed": {"state": "pending"}})
        cfg = make_cfg(local_root=str(self.root))
        o, _ = self.make_orch(cfg)
        shards = orch.discover_shards(cfg, shard_ids=["shard-0001"])
        self.assertEqual(o.run_shard(shards[0])["status"], "refused_running")

    def test_guard_halt_refuses_launch(self):
        write_shard_dir(self.root)
        cfg = make_cfg(local_root=str(self.root))
        o, ledger = self.make_orch(cfg)
        ledger.append({"ts": "t", "family": "HC", "shard_id": "seed",
                       "event": "shard_complete", "instance_id": "i",
                       "itype": "g5.12xlarge", "az": "a", "hours": 1,
                       "price": 8100.0, "cost_usd": 8100.0,
                       "records_done": 0})
        shards = orch.discover_shards(cfg, shard_ids=["shard-0001"])
        result = o.run_shard(shards[0])
        self.assertEqual(result["status"], "refused_guard")
        self.assertEqual(result["decision"], guard.HALT)

    def test_medium_effort_non_sc_rejected(self):
        with self.assertRaises(ValueError):
            orch.build_config(_args(family="HC", reasoning_effort="medium"))
        cfg = orch.build_config(_args(family="SC", reasoning_effort="medium"))
        self.assertEqual(cfg.reasoning_effort, "medium")


def _args(**kw):
    class A:
        pass

    a = A()
    defaults = dict(family="HC", mode="extract", itype="g5.12xlarge",
                    region="ap-south-1", max_concurrency=8, dry_run=False,
                    local=None, ledger_file=None, bucket=guard.BUCKET,
                    iam_profile="hc-copy-profile", model_snapshot=None,
                    ami_id=None, subnet_id=None, security_group_id=None,
                    key_name=None, max_relaunches=5, poll_s=30.0,
                    stuck_min=30.0, reasoning_effort="low", group=5,
                    batch_records=1000, max_tokens=4096, tp=4,
                    model_dir="/opt/phasec/gpt-oss-120b", embed_batch=256,
                    executor_prefix="_bootstrap/jv-phasec/executor",
                    price_override=None, simulated_hours=None,
                    stub_interrupt_first=False, stub_hang_always=False,
                    no_stub=False, force=False, retry_failed=False)
    defaults.update(kw)
    for k, v in defaults.items():
        setattr(a, k, v)
    return a


class TestMockedAwsRun(unittest.TestCase):
    """Full AWS-mode loop against fake boto3 clients (mocked boto3)."""

    def test_aws_loop_done_spend_manifest(self):
        s3 = FakeS3()
        bucket = guard.BUCKET
        prefix = seed_s3_shard(s3, bucket)

        def on_launch(iid, kwargs):
            # Simulate the on-instance runner finishing the shard.
            s3.put_text(bucket, f"{prefix}/progress.json", json.dumps(
                {"mode": "extract", "records_done": 20}))
            s3.put_text(bucket, f"{prefix}/DONE.json", json.dumps(
                {"mode": "extract", "records_done": 20,
                 "input_tokens": 1000, "output_tokens": 500,
                 "truncated": 0, "wall_s": 60.0, "tok_s": 25.0}))

        ec2 = FakeEC2(on_launch=on_launch)
        fake_boto3 = FakeBoto3(ec2, s3)
        with tempfile.TemporaryDirectory() as td:
            ledger_path = str(Path(td) / "ledger.jsonl")
            with mock.patch.dict(sys.modules, {"boto3": fake_boto3}):
                with redirect_stdout(io.StringIO()):
                    rc = orch.main([
                        "--family", "HC", "--shard-id", "shard-0001",
                        "--mode", "extract", "--poll-s", "0.05",
                        "--ledger-file", ledger_path,
                        "--simulated-hours", "2.0"])
            self.assertEqual(rc, orch.EXIT_OK)
            # Launch kwargs asserted at the (mocked) boto3 boundary.
            self.assertEqual(len(ec2.run_instances_calls), 1)
            kwargs = ec2.run_instances_calls[0]
            self.assertEqual(
                kwargs["InstanceMarketOptions"]["SpotOptions"]["MaxPrice"],
                "2.50")
            self.assertEqual(kwargs["IamInstanceProfile"],
                             {"Name": "hc-copy-profile"})
            tags = {t["Key"]: t["Value"]
                    for t in kwargs["TagSpecifications"][0]["Tags"]}
            self.assertEqual(tags["phasec:shard"], "shard-0001")
            self.assertEqual(ec2.terminate_calls, ["i-fake0001"])
            # Ledger: 2.0h x realized $2.10 (cheapest AZ price) = $4.20.
            rows = guard.LocalLedger(ledger_path).read_rows()
            self.assertEqual(len(rows), 1)
            self.assertEqual(rows[0]["event"], "shard_complete")
            self.assertAlmostEqual(rows[0]["cost_usd"], 4.20)
            self.assertEqual(rows[0]["records_done"], 20)
            # Manifest stage flipped to done in S3.
            manifest = s3.get_json(bucket, f"{prefix}/manifest.json")
            self.assertEqual(manifest["stages"]["extract"]["state"], "done")
            self.assertEqual(manifest["stages"]["embed"]["state"], "pending")


class TestStuckDetection(LocalOrchTestBase):
    def test_stuck_relaunch_once_then_fail(self):
        write_shard_dir(self.root, n=10)
        cfg = make_cfg(local_root=str(self.root), stuck_s=1.0,
                       stub_hang_always=True, simulated_hours=0.5)
        o, ledger = self.make_orch(cfg)
        shards = orch.discover_shards(cfg, shard_ids=["shard-0001"])
        result = o.run_shard(shards[0])
        self.assertEqual(result["status"], "failed")
        self.assertEqual(result["reason"], "stuck_twice")
        self.assertEqual(result["attempts"], 2)
        rows = ledger.read_rows()
        self.assertEqual([r["event"] for r in rows],
                         ["shard_interrupted", "shard_interrupted"])
        manifest = orch.read_manifest(shards[0].store)
        self.assertEqual(orch.get_stage_state(manifest, "extract"), "failed")


class TestExitCodes(unittest.TestCase):
    def test_mapping(self):
        self.assertEqual(orch.exit_code_for(
            [{"status": "done"}]), orch.EXIT_OK)
        self.assertEqual(orch.exit_code_for(
            [{"status": "refused_guard"}]), orch.EXIT_REFUSED)
        self.assertEqual(orch.exit_code_for(
            [{"status": "done"}, {"status": "failed"}]), orch.EXIT_FAILED)


if __name__ == "__main__":
    unittest.main()


class TestRegionFallback(unittest.TestCase):
    def test_pick_region_az_primary_wins(self):
        region, az, price, _ = orch.pick_region_az(
            [("ap-south-1", {"ap-south-1b": 2.13}),
             ("us-east-1", {"us-east-1f": 1.43})], 2.50)
        self.assertEqual((region, az, price), ("ap-south-1", "ap-south-1b", 2.13))

    def test_pick_region_az_skips_over_ceiling(self):
        region, az, price, _ = orch.pick_region_az(
            [("ap-south-1", {"ap-south-1a": 6.81}),
             ("us-east-1", {"us-east-1f": 1.43})], 2.50)
        self.assertEqual((region, az), ("us-east-1", "us-east-1f"))

    def test_pick_region_az_none_under_ceiling(self):
        region, az, price, _ = orch.pick_region_az(
            [("ap-south-1", {"ap-south-1a": 6.81})], 2.50)
        self.assertIsNone(region)
        self.assertEqual(price, 6.81)

    def test_launch_falls_back_on_capacity(self):
        ts = datetime(2026, 12, 2, tzinfo=timezone.utc)
        primary = FakeEC2(prices=[("ap-south-1b", 2.13, ts)])
        fallback = FakeEC2(prices=[("us-east-1f", 1.43, ts)])

        class CapacityError(Exception):
            response = {"Error": {"Code": "InsufficientInstanceCapacity"}}

        def boom(**kwargs):
            raise CapacityError("InsufficientInstanceCapacity")
        primary.run_instances = boom
        # Cross-region fallback only on explicit opt-in now
        # (Mumbai-only default); mechanism still covered here.
        cfg = make_cfg(regions=("ap-south-1", "us-east-1"))
        backend = orch.AwsBackend(
            cfg, primary,
            ec2_by_region={"ap-south-1": primary, "us-east-1": fallback})
        az, price, _ = backend.price_and_az()
        handle = backend.launch(make_shard_ref(), az, price)
        self.assertEqual(handle.region, "us-east-1")
        self.assertEqual(handle.az, "us-east-1f")
        self.assertEqual(len(fallback.run_instances_calls), 1)
        # state/terminate route to the handle's region
        self.assertEqual(backend.state(handle), "running")
        backend.terminate(handle)
        self.assertEqual(fallback.terminate_calls, [handle.instance_id])
