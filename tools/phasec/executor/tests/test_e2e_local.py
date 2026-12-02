"""Local end-to-end: orchestrator --local drives stub runner subprocesses
over a 20-record fixture shard. No AWS, no GPU, no network."""
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
sys.path.insert(0, str(Path(__file__).resolve().parent))

import guard
import orchestrator as orch
import shard_runner as sr
from fakes import write_shard_dir


class E2EBase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.shard_dir = write_shard_dir(self.root, n=20)

    def tearDown(self):
        self.tmp.cleanup()

    def make_cfg(self, **kw):
        base = dict(family="HC", mode="extract", local_root=str(self.root),
                    poll_s=0.1, stuck_s=60.0, batch_records=5,
                    price_override=2.50, simulated_hours=1.5)
        base.update(kw)
        return orch.Config(**base)

    def run_orch(self, cfg):
        ledger = guard.LocalLedger(self.root / "spend_ledger.jsonl")
        o = orch.Orchestrator(cfg, orch.LocalBackend(cfg), ledger)
        shards = orch.discover_shards(cfg, shard_ids=["shard-0001"])
        return o.run_shard(shards[0]), ledger, shards[0]

    def merged_outputs(self, shard):
        return sr.merge_parts(shard.store, "outputs")


class TestExtractE2E(E2EBase):
    def test_happy_path(self):
        result, ledger, shard = self.run_orch(self.make_cfg())
        self.assertEqual(result["status"], "done")
        self.assertEqual(result["attempts"], 1)
        # DONE marker + 20 unique outputs, no dupes.
        self.assertTrue(shard.store.exists("DONE.json"))
        merged, dupes = self.merged_outputs(shard)
        self.assertEqual(len(merged), 20)
        self.assertEqual(dupes, 0)
        self.assertEqual(len(sr.part_names(shard.store, "outputs")), 4)
        # Spend row: 1.5h x $2.50 = $3.75.
        rows = ledger.read_rows()
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["event"], "shard_complete")
        self.assertEqual(rows[0]["cost_usd"], 3.75)
        self.assertEqual(rows[0]["records_done"], 20)
        # Manifest stage done; embed untouched.
        manifest = orch.read_manifest(shard.store)
        self.assertEqual(orch.get_stage_state(manifest, "extract"), "done")
        self.assertEqual(orch.get_stage_state(manifest, "embed"), "pending")

    def test_interruption_relaunch_completes_without_dupes(self):
        cfg = self.make_cfg(stub_interrupt_first=True)
        result, ledger, shard = self.run_orch(cfg)
        self.assertEqual(result["status"], "done")
        self.assertEqual(result["attempts"], 2)
        merged, dupes = self.merged_outputs(shard)
        self.assertEqual(len(merged), 20)
        self.assertEqual(dupes, 0)
        rows = ledger.read_rows()
        self.assertEqual([r["event"] for r in rows],
                         ["shard_interrupted", "shard_complete"])
        self.assertEqual(rows[0]["records_done"], 5)  # first batch only
        manifest = orch.read_manifest(shard.store)
        self.assertEqual(orch.get_stage_state(manifest, "extract"), "done")

    def test_rerun_after_done_refused(self):
        result, ledger, shard = self.run_orch(self.make_cfg())
        self.assertEqual(result["status"], "done")
        result2, _, _ = self.run_orch(self.make_cfg())
        self.assertEqual(result2["status"], "refused_done")
        self.assertEqual(len(ledger.read_rows()), 1)  # no extra spend


class TestEmbedE2E(E2EBase):
    def test_embed_happy_path(self):
        # Embed fleet runs small T4 boxes inside its 16 vCPU share.
        result, ledger, shard = self.run_orch(self.make_cfg(
            mode="embed", itype="g4dn.xlarge", price_override=0.31))
        self.assertEqual(result["status"], "done")
        merged, dupes = sr.merge_parts(shard.store, "embeddings")
        self.assertEqual(len(merged), 20)
        self.assertEqual(dupes, 0)
        self.assertTrue(all(len(r["embedding"]) == 1024
                            for r in merged.values()))
        manifest = orch.read_manifest(shard.store)
        self.assertEqual(orch.get_stage_state(manifest, "embed"), "done")
        self.assertEqual(orch.get_stage_state(manifest, "extract"), "pending")


class TestCliE2E(E2EBase):
    def test_cli_local_run(self):
        out = io.StringIO()
        with redirect_stdout(out):
            rc = orch.main([
                "--family", "HC", "--shard-id", "shard-0001",
                "--mode", "extract", "--local", str(self.root),
                "--poll-s", "0.1", "--batch-records", "5",
                "--simulated-hours", "2.0", "--price-override", "2.50"])
        self.assertEqual(rc, orch.EXIT_OK)
        text = out.getvalue()
        self.assertIn('"status": "done"', text)
        self.assertIn("Inference spend: $5.00", text)
        manifest = json.loads(
            (self.shard_dir / "manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["stages"]["extract"]["state"], "done")

    def test_cli_all_pending_discovers_shards(self):
        write_shard_dir(self.root, shard_id="shard-0002", n=5)
        with redirect_stdout(io.StringIO()):
            rc = orch.main([
                "--family", "HC", "--all-pending", "--mode", "extract",
                "--local", str(self.root), "--poll-s", "0.1",
                "--batch-records", "5", "--max-concurrency", "2",
                "--simulated-hours", "1.0"])
        self.assertEqual(rc, orch.EXIT_OK)
        for sid in ("shard-0001", "shard-0002"):
            manifest = json.loads(
                (self.root / "HC" / sid / "manifest.json").read_text(
                    encoding="utf-8"))
            self.assertEqual(manifest["stages"]["extract"]["state"], "done")


if __name__ == "__main__":
    unittest.main()
