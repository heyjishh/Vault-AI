"""Fleet worker + supervisor tests (chunk/embed-first, fake S3/EC2)."""
import json
import sys
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
sys.path.insert(0, str(Path(__file__).resolve().parent))

import fleet_worker
import guard
import orchestrator as orch
import shard_runner as sr
from fakes import FakeEC2, FakeS3

BUCKET = guard.BUCKET
PREFIX = guard.PHASEC_PREFIX
TS = datetime(2026, 12, 3, tzinfo=timezone.utc)


def seed_ocr_shard(s3, family="SC", shard_id="SC-00001", n_docs=3,
                   ocr_state="pending", embed_state="pending"):
    prefix = f"{PREFIX}/{family}/{shard_id}"
    queue = [{"doc_id": f"doc-{i:03d}",
              "source_uri": f"s3://corpus/{family}/doc-{i:03d}.pdf",
              "reason": "no_extractable_text"} for i in range(n_docs)]
    s3.put_text(BUCKET, f"{prefix}/ocr_queue.jsonl",
                "".join(json.dumps(r) + "\n" for r in queue))
    s3.put_text(BUCKET, f"{prefix}/manifest.json", json.dumps({
        "family": family, "shard_id": shard_id,
        "stages": {"ocr": {"state": ocr_state},
                   "embed": {"state": embed_state}}}))
    return prefix


def fake_runner_done(s3):
    def run(family, shard_id, mode):
        prefix = f"{PREFIX}/{family}/{shard_id}"
        s3.put_text(BUCKET, f"{prefix}/DONE.json", json.dumps({
            "mode": mode, "records_done": 3, "records_total": 3,
            "pages_total": 30, "pages_surya": 30, "pages_tesseract": 0,
            "pages_per_s": 0.5, "surya_only": True}))
        return 0
    return run


def make_worker(s3, ledger, iid="i-worker1", runner_cmd=None, **kw):
    return fleet_worker.FleetWorker(
        fleet_worker.FleetS3(s3), ledger, iid, "g4dn.xlarge",
        "ap-south-1a", 0.31, runner_cmd=runner_cmd, **kw)


class TestFleetWorker(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.s3 = FakeS3()
        self.ledger = guard.LocalLedger(Path(self.tmp.name) / "l.jsonl")

    def tearDown(self):
        self.tmp.cleanup()

    def test_claim_run_done_spend(self):
        seed_ocr_shard(self.s3)
        w = make_worker(self.s3, self.ledger,
                        runner_cmd=fake_runner_done(self.s3))
        work = w.find_work()
        self.assertEqual(work, ("SC", "SC-00001", "ocr"))
        manifest = self.s3.get_json(BUCKET, f"{PREFIX}/SC/SC-00001/"
                                            "manifest.json")
        self.assertEqual(manifest["stages"]["ocr"]["state"], "running")
        self.assertEqual(manifest["stages"]["ocr"]["worker"], "i-worker1")
        outcome = w.run_shard(*work)
        self.assertEqual(outcome, "done")
        manifest = self.s3.get_json(BUCKET, f"{PREFIX}/SC/SC-00001/"
                                            "manifest.json")
        self.assertEqual(manifest["stages"]["ocr"]["state"], "done")
        rows = self.ledger.read_rows()
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["mode"], "ocr")
        self.assertEqual(rows[0]["event"], "shard_complete")
        self.assertEqual(rows[0]["price_source"], "fleet_launch")
        self.assertEqual(rows[0]["records_done"], 3)
        self.assertEqual(w.session["pages_total"], 30)
        # Done shard is not claimable again.
        self.assertIsNone(w.find_work())

    def test_second_worker_cannot_claim_live_shard(self):
        seed_ocr_shard(self.s3)
        w1 = make_worker(self.s3, self.ledger, iid="i-w1",
                         runner_cmd=fake_runner_done(self.s3))
        w2 = make_worker(self.s3, self.ledger, iid="i-w2",
                         runner_cmd=fake_runner_done(self.s3))
        self.assertIsNotNone(w1.find_work())
        self.assertIsNone(w2.find_work())

    def test_stale_claim_reclaimed(self):
        seed_ocr_shard(self.s3)
        w1 = make_worker(self.s3, self.ledger, iid="i-w1",
                         runner_cmd=fake_runner_done(self.s3))
        self.assertIsNotNone(w1.find_work())
        # Age the claim beyond the stale threshold.
        manifest = self.s3.get_json(BUCKET, f"{PREFIX}/SC/SC-00001/"
                                            "manifest.json")
        manifest["stages"]["ocr"]["claimed_at_ts"] -= 7200
        self.s3.put_text(BUCKET, f"{PREFIX}/SC/SC-00001/manifest.json",
                         json.dumps(manifest))
        w2 = make_worker(self.s3, self.ledger, iid="i-w2",
                         runner_cmd=fake_runner_done(self.s3),
                         stale_claim_s=1800)
        self.assertEqual(w2.find_work(), ("SC", "SC-00001", "ocr"))

    def test_ocr_before_embed_copack(self):
        seed_ocr_shard(self.s3, family="Acts", shard_id="Acts-00001")
        # Embed-only shard in HC (texts present, no ocr queue).
        prefix = f"{PREFIX}/HC/HC-00001"
        self.s3.put_text(BUCKET, f"{prefix}/texts.jsonl",
                         json.dumps({"id": "t1", "text": "x"}) + "\n")
        self.s3.put_text(BUCKET, f"{prefix}/manifest.json", json.dumps({
            "stages": {"ocr": {"state": "done"},
                       "embed": {"state": "pending"}}}))
        w = make_worker(self.s3, self.ledger,
                        runner_cmd=fake_runner_done(self.s3))
        self.assertEqual(w.find_work(), ("Acts", "Acts-00001", "ocr"))
        w.run_shard("Acts", "Acts-00001", "ocr")
        self.assertEqual(w.find_work(), ("HC", "HC-00001", "embed"))

    def test_interrupted_returns_to_pending(self):
        seed_ocr_shard(self.s3)

        def interrupted(family, shard_id, mode):
            prefix = f"{PREFIX}/{family}/{shard_id}"
            self.s3.put_text(BUCKET, f"{prefix}/INTERRUPTED.json",
                             json.dumps({"mode": mode,
                                         "records_done": 1}))
            return 3

        w = make_worker(self.s3, self.ledger, runner_cmd=interrupted)
        work = w.find_work()
        self.assertEqual(w.run_shard(*work), "interrupted")
        manifest = self.s3.get_json(BUCKET, f"{PREFIX}/SC/SC-00001/"
                                            "manifest.json")
        self.assertEqual(manifest["stages"]["ocr"]["state"], "pending")
        rows = self.ledger.read_rows()
        self.assertEqual(rows[0]["event"], "shard_interrupted")

    def test_idle_tail_attributed_at_shutdown(self):
        w = make_worker(self.s3, self.ledger, empty_timeout_s=0,
                        poll_s=0.01)
        w.last_attr = w.started - 3600  # 1h of unattributed burn
        self.assertEqual(w.run(), 0)
        rows = self.ledger.read_rows()
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["price_source"], "fleet_idle_tail")
        self.assertAlmostEqual(rows[0]["cost_usd"], 0.31, places=1)

    def test_mode_line_halt_stops_claiming(self):
        seed_ocr_shard(self.s3)
        guard.record_spend(self.ledger, "Acts", "seed", "shard_complete",
                           "i-x", "g4dn.xlarge", "ap-south-1a",
                           4200.0, 0.31, mode="ocr")  # $1302 > 90% of $1400
        w = make_worker(self.s3, self.ledger,
                        runner_cmd=fake_runner_done(self.s3))
        self.assertTrue(w.mode_halted("ocr"))
        self.assertIsNone(w.find_work())


    def test_claim_cap_counts_failures_not_claims(self):
        # Rolling-restart claim resets burn attempts without any
        # runner failure; the shard must stay claimable. Only
        # genuine failures exhaust it (SC-00007 livelock, 2026-12-04).
        seed_ocr_shard(self.s3)
        manifest = self.s3.get_json(BUCKET, f"{PREFIX}/SC/SC-00001/"
                                            "manifest.json")
        manifest["stages"]["ocr"] = {"state": "pending", "attempt": 9,
                                     "failures": 0}
        self.s3.put_text(BUCKET, f"{PREFIX}/SC/SC-00001/manifest.json",
                         json.dumps(manifest))
        w = make_worker(self.s3, self.ledger)
        self.assertIsNotNone(w._claimable("SC", "SC-00001", "ocr"))
        manifest["stages"]["ocr"]["failures"] = fleet_worker.MAX_ATTEMPTS
        self.s3.put_text(BUCKET, f"{PREFIX}/SC/SC-00001/manifest.json",
                         json.dumps(manifest))
        self.assertIsNone(w._claimable("SC", "SC-00001", "ocr"))


class TestSupervisor(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.s3 = FakeS3()
        self.ec2 = FakeEC2(prices=[("ap-south-1a", 0.31, TS),
                                   ("ap-south-1b", 0.32, TS),
                                   ("ap-south-1c", 0.33, TS)])
        self.ledger = guard.LocalLedger(Path(self.tmp.name) / "l.jsonl")
        self.cfg = orch.Config(
            family="SC", mode="ocr", itype="g4dn.xlarge",
            regions=("ap-south-1",), max_concurrency=12, fleet=True,
            prewarm_workers=2, fallback_itypes=("g4dn.2xlarge",),
            fleet_poll_s=0.01)
        backend = orch.AwsBackend(self.cfg, self.ec2,
                                  ec2_by_region={"ap-south-1": self.ec2})
        self.sup = orch.FleetSupervisor(self.cfg, backend, self.ledger,
                                        self.s3)

    def tearDown(self):
        self.tmp.cleanup()

    def test_prewarm_launches_two_workers(self):
        done = self.sup.cycle()
        self.assertFalse(done)
        self.assertEqual(len(self.sup.known_workers), 2)
        status = self.s3.get_json(BUCKET, orch.FLEET_STATUS_KEY)
        self.assertEqual(status["workers_live"], 2)
        self.assertEqual(status["workers_desired"], 2)
        self.assertEqual(status["vcpus"]["mode"], 8)
        self.assertEqual(status["vcpus"]["mode_cap"], 144)
        # Worker launch spec: ceiling MaxPrice + worker tags.
        kwargs = self.ec2.run_instances_calls[0]
        self.assertEqual(
            kwargs["InstanceMarketOptions"]["SpotOptions"]["MaxPrice"],
            "0.45")
        tags = {t["Key"]: t["Value"]
                for t in kwargs["TagSpecifications"][0]["Tags"]}
        self.assertEqual(tags["phasec:worker"], "1")
        self.assertIn("fleet_worker.py", kwargs["UserData"])

    def test_scales_to_queue_depth(self):
        for i in range(5):
            seed_ocr_shard(self.s3, shard_id=f"SC-{i:05d}")
        self.sup.cycle()
        self.assertEqual(len(self.sup.known_workers), 5)
        status = self.s3.get_json(BUCKET, orch.FLEET_STATUS_KEY)
        self.assertEqual(status["pending"]["ocr"], 5)
        self.assertEqual(status["queues"]["SC"]["ocr"]["pending"], 5)

    def test_dead_worker_reconciled_and_claim_reclaimed(self):
        seed_ocr_shard(self.s3)
        self.sup.cycle()
        iid = next(iter(self.sup.known_workers))
        # Worker claims the shard, then dies (terminated in fake EC2).
        manifest = self.s3.get_json(BUCKET, f"{PREFIX}/SC/SC-00001/"
                                            "manifest.json")
        manifest["stages"]["ocr"] = {"state": "running", "worker": iid,
                                     "attempt": 1}
        self.s3.put_text(BUCKET, f"{PREFIX}/SC/SC-00001/manifest.json",
                         json.dumps(manifest))
        handle = self.sup.known_workers[iid]
        handle.launch_dt = datetime.now(timezone.utc)
        from datetime import timedelta
        handle.launch_dt -= timedelta(hours=2)
        self.ec2.terminate_instances(InstanceIds=[iid])
        self.sup.cycle()
        manifest = self.s3.get_json(BUCKET, f"{PREFIX}/SC/SC-00001/"
                                            "manifest.json")
        self.assertEqual(manifest["stages"]["ocr"]["state"], "pending")
        rows = [r for r in self.ledger.read_rows()
                if r["instance_id"] == iid]
        self.assertEqual(len(rows), 1)
        self.assertIn("supervisor_reconcile", rows[0]["price_source"])
        self.assertAlmostEqual(rows[0]["cost_usd"], 0.62, places=1)


class TestOcrConfig(unittest.TestCase):
    def test_build_config_ocr_defaults(self):
        class A:
            pass

        a = A()
        defaults = dict(family="SC", mode="ocr", itype="g5.12xlarge",
                        region="ap-south-1", max_concurrency=8,
                        dry_run=False, local=None, ledger_file=None,
                        bucket=guard.BUCKET, iam_profile="hc-copy-profile",
                        model_snapshot=None, ami_id=None, subnet_id=None,
                        security_group_id=None, key_name=None,
                        max_relaunches=5, poll_s=30.0, stuck_min=30.0,
                        reasoning_effort="low", group=5, batch_records=1000,
                        max_tokens=4096, tp=4,
                        model_dir="/opt/phasec/gpt-oss-120b",
                        embed_batch=256,
                        executor_prefix="_bootstrap/jv-phasec/executor",
                        price_override=None, simulated_hours=None,
                        stub_interrupt_first=False, stub_hang_always=False,
                        no_stub=False, force=False, retry_failed=False)
        for k, v in defaults.items():
            setattr(a, k, v)
        cfg = orch.build_config(a)
        self.assertEqual(cfg.itype, "g4dn.xlarge")
        self.assertEqual(cfg.regions, ("ap-south-1",))
        self.assertEqual(cfg.effective_concurrency, 36)
        self.assertEqual(cfg.fallback_itypes,
                         ("g4dn.2xlarge", "g6.xlarge", "g5.xlarge",
                          "g6.2xlarge", "g5.2xlarge", "g6e.xlarge"))
        self.assertEqual(cfg.tp, 1)
        self.assertTrue(cfg.surya_only)

    def test_ocr_launch_spec_and_userdata(self):
        cfg = orch.Config(family="SC", mode="ocr", itype="g4dn.xlarge")
        store = sr.LocalStore("/tmp/phasec-test-shard")
        shard = orch.ShardRef("SC", "SC-00001", store,
                              f"{PREFIX}/SC/SC-00001")
        spec = orch.build_launch_spec(cfg, shard, "ap-south-1a",
                                      "subnet-123", "ami-abc")
        self.assertEqual(
            spec["InstanceMarketOptions"]["SpotOptions"]["MaxPrice"],
            "0.45")
        self.assertEqual(spec["BlockDeviceMappings"][0]["Ebs"]
                         ["VolumeSize"], 120)
        self.assertIn("--surya-only", spec["UserData"])
        self.assertIn("fleet-util", spec["UserData"])

    def test_worker_launch_spec(self):
        cfg = orch.Config(family="SC", mode="ocr", itype="g4dn.xlarge",
                          fleet=True)
        spec = orch.build_worker_launch_spec(cfg, "w001", "subnet-123",
                                             "ami-abc", "g4dn.xlarge",
                                             0.3071)
        self.assertEqual(
            spec["InstanceMarketOptions"]["SpotOptions"]["MaxPrice"],
            "0.45")
        tags = {t["Key"]: t["Value"]
                for t in spec["TagSpecifications"][0]["Tags"]}
        self.assertEqual(tags["phasec:worker"], "1")
        self.assertIn("fleet_worker.py", spec["UserData"])
        self.assertIn('LAUNCH_PRICE="0.3071"', spec["UserData"])
        self.assertIn('SURYA_ONLY="1"', spec["UserData"])
        self.assertEqual(tags["phasec:market"], "spot")

    def test_worker_launch_spec_od(self):
        cfg = orch.Config(family="SC", mode="ocr", itype="g4dn.xlarge",
                          fleet=True, od_enabled=True, od_max_workers=2)
        spec = orch.build_worker_launch_spec(cfg, "w002", "subnet-123",
                                             "ami-abc", "g5.xlarge",
                                             1.208, market="od")
        self.assertNotIn("InstanceMarketOptions", spec)
        tags = {t["Key"]: t["Value"]
                for t in spec["TagSpecifications"][0]["Tags"]}
        self.assertEqual(tags["phasec:market"], "od")
        self.assertIn('MARKET="od"', spec["UserData"])
        self.assertIn('LAUNCH_PRICE="1.2080"', spec["UserData"])


class TestCapacityHunt(unittest.TestCase):
    def test_az_then_itype_fallback(self):
        ec2 = FakeEC2(prices=[("ap-south-1a", 0.31, TS),
                              ("ap-south-1b", 0.32, TS)])
        real_run = ec2.run_instances

        def capacity_for_xlarge(**kwargs):
            if kwargs["InstanceType"] == "g4dn.xlarge":
                raise orch_cap_error()
            return real_run(**kwargs)

        def orch_cap_error():
            exc = Exception("InsufficientInstanceCapacity")
            exc.response = {"Error": {"Code":
                                      "InsufficientInstanceCapacity"}}
            return exc

        ec2.run_instances = capacity_for_xlarge
        cfg = orch.Config(family="SC", mode="ocr", itype="g4dn.xlarge",
                          regions=("ap-south-1",),
                          fallback_itypes=("g4dn.2xlarge",))
        backend = orch.AwsBackend(cfg, ec2,
                                  ec2_by_region={"ap-south-1": ec2})
        handle = backend.launch_worker("w001")
        self.assertEqual(handle.itype, "g4dn.2xlarge")
        self.assertEqual(handle.az, "ap-south-1a")


class TestOcrSecondPassOwed(unittest.TestCase):
    def _manifest(self, ocr="done", embed="done", docs_ocr=632,
                  runs=0):
        return {
            "stages": {
                "ocr": {"state": ocr},
                "embed": {"state": embed},
            },
            "counts": {"docs_ocr": docs_ocr,
                       "ocr_second_pass_runs": runs},
        }

    def test_owed_when_ocr_done_and_docs_queued(self):
        self.assertTrue(orch.ocr_second_pass_owed(self._manifest()))

    def test_not_owed_before_ocr_done(self):
        self.assertFalse(orch.ocr_second_pass_owed(
            self._manifest(ocr="running")))

    def test_not_owed_while_embed_running(self):
        self.assertFalse(orch.ocr_second_pass_owed(
            self._manifest(embed="running")))

    def test_not_owed_when_queue_drained(self):
        self.assertFalse(orch.ocr_second_pass_owed(
            self._manifest(docs_ocr=0)))

    def test_run_cap_stops_loop(self):
        self.assertFalse(orch.ocr_second_pass_owed(
            self._manifest(runs=3)))

    def test_garbage_manifest(self):
        self.assertFalse(orch.ocr_second_pass_owed(None))
        self.assertFalse(orch.ocr_second_pass_owed({}))

    def test_requeue_ocr_when_docs_still_queued(self):
        # A doc still queued after a pass has no usable OCR
        # text; OCR must run again or it strands at
        # chunk_count=0 (SC-00007, 2026-12-05).
        self.assertTrue(orch.second_pass_requeue_ocr(
            self._manifest(docs_ocr=216)))

    def test_no_requeue_when_queue_drained(self):
        self.assertFalse(orch.second_pass_requeue_ocr(
            self._manifest(docs_ocr=0)))
        self.assertFalse(orch.second_pass_requeue_ocr(None))
        self.assertFalse(orch.second_pass_requeue_ocr({}))


if __name__ == "__main__":
    unittest.main()
