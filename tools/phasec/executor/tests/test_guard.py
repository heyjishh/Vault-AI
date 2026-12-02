import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
sys.path.insert(0, str(Path(__file__).resolve().parent))

import guard
from fakes import FakeEC2, FakeS3


class GuardTestBase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.ledger = guard.LocalLedger(Path(self.tmp.name) / "ledger.jsonl")

    def tearDown(self):
        self.tmp.cleanup()

    def seed_spend(self, family, cost, event="shard_complete"):
        self.ledger.append({
            "ts": "2026-12-02T00:00:00+00:00", "family": family,
            "shard_id": "seed", "event": event, "instance_id": "i-seed",
            "itype": "g5.12xlarge", "az": "ap-south-1a", "hours": 1.0,
            "price": cost, "cost_usd": cost, "records_done": 0})


class TestMayLaunch(GuardTestBase):
    def test_launch_ok(self):
        decision, reason = guard.may_launch(
            self.ledger, "g5.12xlarge", 2.10, "HC", 0)
        self.assertEqual(decision, guard.LAUNCH)
        self.assertIn("ok:", reason)

    def test_price_above_ceiling_pauses(self):
        decision, reason = guard.may_launch(
            self.ledger, "g5.12xlarge", 3.00, "HC", 0)
        self.assertEqual(decision, guard.PAUSE)
        self.assertIn("ceiling", reason)

    def test_price_at_ceiling_launches(self):
        decision, _ = guard.may_launch(self.ledger, "g5.12xlarge", 2.50, "SC", 0)
        self.assertEqual(decision, guard.LAUNCH)

    def test_g6e_ceiling_blocks_market_price(self):
        # The g8 defect: g6e.12xlarge market ~$7 vs $5 ceiling must PAUSE.
        decision, _ = guard.may_launch(self.ledger, "g6e.12xlarge", 7.00, "HC", 0)
        self.assertEqual(decision, guard.PAUSE)

    def test_halt_at_90_percent_of_inference_cap(self):
        self.seed_spend("HC", guard.INFERENCE_CAP * 0.90)
        decision, reason = guard.may_launch(
            self.ledger, "g5.12xlarge", 2.00, "SC", 0)
        self.assertEqual(decision, guard.HALT)
        self.assertIn("90%", reason)

    def test_just_below_halt_line_launches(self):
        self.seed_spend("HC", guard.INFERENCE_CAP * 0.90 - 0.01)
        decision, _ = guard.may_launch(self.ledger, "g5.12xlarge", 2.00, "SC", 0)
        self.assertEqual(decision, guard.LAUNCH)

    def test_family_envelope_halt(self):
        self.seed_spend("HC", 6507.0)
        decision, reason = guard.may_launch(
            self.ledger, "g5.12xlarge", 2.00, "HC", 0)
        self.assertEqual(decision, guard.HALT)
        self.assertIn("envelope", reason)
        # Another family still launches (envelopes do not auto-transfer,
        # but they also do not block each other below the global halt).
        decision, _ = guard.may_launch(self.ledger, "g5.12xlarge", 2.00, "SC", 0)
        self.assertEqual(decision, guard.LAUNCH)

    def test_envelope_values_match_spec(self):
        self.assertEqual(guard.FAMILY_ENVELOPES,
                         {"SC": 99.0, "Acts": 405.0, "Trib": 1989.0,
                          "HC": 6507.0})
        self.assertEqual(sum(guard.FAMILY_ENVELOPES.values()), 9000.0)

    def test_concurrency_pause(self):
        decision, reason = guard.may_launch(
            self.ledger, "g5.12xlarge", 2.00, "HC", guard.MAX_CONCURRENCY)
        self.assertEqual(decision, guard.PAUSE)
        self.assertIn("concurrency", reason)

    def test_unknown_itype_halts(self):
        decision, _ = guard.may_launch(self.ledger, "t3.micro", 0.01, "HC", 0)
        self.assertEqual(decision, guard.HALT)

    def test_unknown_family_halts(self):
        decision, _ = guard.may_launch(self.ledger, "g5.12xlarge", 2.00, "XX", 0)
        self.assertEqual(decision, guard.HALT)

    def test_missing_price_pauses(self):
        decision, reason = guard.may_launch(
            self.ledger, "g5.12xlarge", None, "HC", 0)
        self.assertEqual(decision, guard.PAUSE)
        self.assertIn("blind", reason)

    def test_halt_file_halts(self):
        (Path(self.tmp.name) / "HALT").write_text("stop", encoding="utf-8")
        decision, reason = guard.may_launch(
            self.ledger, "g5.12xlarge", 2.00, "HC", 0)
        self.assertEqual(decision, guard.HALT)
        self.assertIn("halt file", reason)

    def test_family_alias_tribunals(self):
        decision, _ = guard.may_launch(
            self.ledger, "g5.12xlarge", 2.00, "Tribunals", 0)
        self.assertEqual(decision, guard.LAUNCH)
        self.assertEqual(guard.canonical_family("Tribunals"), "Trib")


class TestSpendMath(GuardTestBase):
    def test_record_spend_cost(self):
        row = guard.record_spend(
            self.ledger, "HC", "shard-1", "shard_complete", "i-1",
            "g5.12xlarge", "ap-south-1a", hours=1.5, price=2.50,
            records_done=100)
        self.assertEqual(row["cost_usd"], 3.75)
        self.assertEqual(row["price"], 2.50)
        self.assertEqual(guard.spend(self.ledger), 3.75)
        self.assertEqual(guard.spend(self.ledger, "HC"), 3.75)
        self.assertEqual(guard.spend(self.ledger, "SC"), 0.0)

    def test_interrupted_spend_counts_toward_caps(self):
        guard.record_spend(self.ledger, "Trib", "s1", "shard_interrupted",
                           "i-1", "g5.12xlarge", "ap-south-1a", 2.0, 2.0)
        guard.record_spend(self.ledger, "Trib", "s1", "shard_failed",
                           "i-2", "g5.12xlarge", "ap-south-1a", 1.0, 2.0)
        self.assertEqual(guard.spend(self.ledger, "Trib"), 6.0)

    def test_non_spend_rows_do_not_count(self):
        self.ledger.append({"event": "launch", "family": "HC",
                            "cost_usd": 999.0})
        self.assertEqual(guard.spend(self.ledger), 0.0)

    def test_record_spend_rejects_bad_inputs(self):
        with self.assertRaises(ValueError):
            guard.record_spend(self.ledger, "HC", "s", "shard_complete",
                               "i", "g5.12xlarge", "az", 1.0, None)
        with self.assertRaises(ValueError):
            guard.record_spend(self.ledger, "HC", "s", "shard_complete",
                               "i", "g5.12xlarge", "az", 1.0, 0.0)
        with self.assertRaises(ValueError):
            guard.record_spend(self.ledger, "HC", "s", "shard_complete",
                               "i", "g5.12xlarge", "az", -1.0, 2.0)
        with self.assertRaises(ValueError):
            guard.record_spend(self.ledger, "XX", "s", "shard_complete",
                               "i", "g5.12xlarge", "az", 1.0, 2.0)
        with self.assertRaises(ValueError):
            guard.record_spend(self.ledger, "HC", "s", "launch",
                               "i", "g5.12xlarge", "az", 1.0, 2.0)

    def test_ledger_row_schema(self):
        row = guard.record_spend(
            self.ledger, "Acts", "shard-9", "shard_complete", "i-9",
            "g5.12xlarge", "ap-south-1b", 0.5, 2.10, records_done=42)
        for key in ("ts", "family", "shard_id", "event", "instance_id",
                    "itype", "az", "hours", "price", "cost_usd",
                    "records_done"):
            self.assertIn(key, row)

    def test_report_mentions_caps(self):
        self.seed_spend("SC", 10.0)
        text = guard.report(self.ledger)
        self.assertIn("$9,000", text)
        self.assertIn("$10,800", text)
        self.assertIn("SC:", text)


class TestRealizedPrice(unittest.TestCase):
    def test_average_over_window(self):
        now = datetime(2026, 12, 2, tzinfo=timezone.utc)
        ec2 = FakeEC2(prices=[("ap-south-1a", 2.00, now),
                              ("ap-south-1a", 2.40, now),
                              ("ap-south-1b", 9.99, now)])
        price = guard.realized_price(ec2, "g5.12xlarge", "ap-south-1a",
                                     now - timedelta(hours=1), now)
        self.assertAlmostEqual(price, 2.20)

    def test_no_history_returns_none(self):
        now = datetime(2026, 12, 2, tzinfo=timezone.utc)
        ec2 = FakeEC2(prices=[])
        self.assertIsNone(guard.realized_price(
            ec2, "g5.12xlarge", "ap-south-1a", now, now))

    def test_pagination(self):
        now = datetime(2026, 12, 2, tzinfo=timezone.utc)

        class PagingEC2:
            def __init__(self):
                self.calls = 0

            def describe_spot_price_history(self, **kw):
                self.calls += 1
                if self.calls == 1:
                    return {"SpotPriceHistory": [{"SpotPrice": "2.00"}],
                            "NextToken": "tok"}
                return {"SpotPriceHistory": [{"SpotPrice": "3.00"}]}

        price = guard.realized_price(PagingEC2(), "g5.12xlarge",
                                     "ap-south-1a", now, now)
        self.assertAlmostEqual(price, 2.50)


class TestS3Ledger(unittest.TestCase):
    def test_roundtrip_and_etag_guard(self):
        s3 = FakeS3()
        ledger = guard.S3Ledger(s3)
        self.assertEqual(ledger.read_rows(), [])
        guard.record_spend(ledger, "HC", "s1", "shard_complete", "i-1",
                           "g5.12xlarge", "ap-south-1a", 1.0, 2.50)
        guard.record_spend(ledger, "HC", "s2", "shard_interrupted", "i-2",
                           "g5.12xlarge", "ap-south-1a", 0.5, 2.50)
        self.assertEqual(len(ledger.read_rows()), 2)
        self.assertEqual(guard.spend(ledger), 3.75)
        self.assertIn("s3://indian-tribunal-judgments-lex-149/"
                      "_bootstrap/jv-phasec/spend_ledger.jsonl",
                      ledger.describe())


class TestCLI(GuardTestBase):
    def test_check_exit_codes(self):
        path = str(Path(self.tmp.name) / "ledger.jsonl")
        self.assertEqual(guard.main(
            ["--ledger-file", path, "check", "g5.12xlarge", "2.10", "HC", "0"]), 0)
        self.assertEqual(guard.main(
            ["--ledger-file", path, "check", "g5.12xlarge", "9.99", "HC", "0"]), 2)
        self.assertEqual(guard.main(["--ledger-file", path, "report"]), 0)


if __name__ == "__main__":
    unittest.main()
