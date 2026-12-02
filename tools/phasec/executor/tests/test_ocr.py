"""OCR mode tests: triage rule, Surya parsing, runner loop, guard modes."""

import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import guard
import shard_runner as sr
from shard_runner import LocalStore, ShardRunner, SpotWatcher, StubOcrEngine


def tsv(words_confs):
    lines = ["level\tpage_num\tblock_num\tpar_num\tline_num\tword_num"
             "\tleft\ttop\twidth\theight\tconf\ttext"]
    for i, (w, c) in enumerate(words_confs):
        lines.append(f"5\t1\t1\t1\t1\t{i}\t0\t0\t10\t10\t{c}\t{w}")
    return "\n".join(lines)


class TestTriage(unittest.TestCase):
    def test_pass_high_conf_long_text(self):
        words = [("word%d" % i, 95) for i in range(60)]
        passes, text, conf, chars = sr.tesseract_triage(tsv(words))
        self.assertTrue(passes)
        self.assertGreaterEqual(chars, 200)
        self.assertAlmostEqual(conf, 95.0)

    def test_fail_low_conf(self):
        words = [("word%d" % i, 40) for i in range(60)]
        passes, _, _, _ = sr.tesseract_triage(tsv(words))
        self.assertFalse(passes)

    def test_fail_short_text(self):
        words = [("hi", 99), ("there", 99)]
        passes, _, _, chars = sr.tesseract_triage(tsv(words))
        self.assertFalse(passes)
        self.assertLess(chars, 200)

    def test_negative_conf_ignored(self):
        words = [("word%d" % i, 95) for i in range(60)] + [("junk", -1)]
        passes, text, _, _ = sr.tesseract_triage(tsv(words))
        self.assertTrue(passes)
        self.assertNotIn("junk", text)

    def test_garbage_tsv(self):
        self.assertEqual(sr.tesseract_triage("nonsense"), (False, "", 0.0, 0))


class TestSuryaParse(unittest.TestCase):
    def test_blocks_schema(self):
        data = {"p000.png": [{"page": 1, "blocks": [
            {"label": "Text", "html": "<p>Hello <b>court</b></p>"},
            {"label": "Text", "html": "Second block"},
        ]}]}
        self.assertEqual(sr.surya_extract_text(data), "Hello court\nSecond block")

    def test_text_lines_schema(self):
        data = {"p000.png": {"text_lines": [{"text": "line one"},
                                            {"text": "line two"}]}}
        self.assertEqual(sr.surya_extract_text(data), "line one\nline two")


class TestOcrRunner(unittest.TestCase):
    def _shard(self, tmp, n_docs=5):
        store = LocalStore(tmp)
        queue = [{"doc_id": f"doc-000000000{i:03x}",
                  "source_uri": f"s3://bucket/golden/doc-000000000{i:03x}.pdf",
                  "reason": "no_extractable_text"} for i in range(n_docs)]
        sr.write_jsonl(store, "ocr_queue.jsonl", queue)
        return store

    def test_ocr_loop_and_merge(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = self._shard(tmp)
            runner = ShardRunner(store, "ocr", ocr_engine=StubOcrEngine(),
                                 batch_records=2, watcher=SpotWatcher())
            self.assertEqual(runner.run(), sr.EXIT_DONE)
            merged = sr.read_jsonl(store, "ocr_texts.jsonl")
            self.assertEqual(len(merged), 5)
            self.assertTrue(all(r["engine"] == "stub" for r in merged))
            done = sr.read_json(store, "DONE.json")
            self.assertEqual(done["pages_total"], 10)
            self.assertEqual(done["docs_skipped"], 0)

    def test_ocr_resume_skips_done(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = self._shard(tmp)
            r1 = ShardRunner(store, "ocr", ocr_engine=StubOcrEngine(),
                             batch_records=2, watcher=SpotWatcher(),
                             stub_interrupt_after_batches=1)
            self.assertEqual(r1.run(), sr.EXIT_INTERRUPTED)
            r2 = ShardRunner(store, "ocr", ocr_engine=StubOcrEngine(),
                             batch_records=2, watcher=SpotWatcher())
            self.assertEqual(r2.run(), sr.EXIT_DONE)
            merged = sr.read_jsonl(store, "ocr_texts.jsonl")
            ids = [r["doc_id"] for r in merged]
            self.assertEqual(len(ids), 5)
            self.assertEqual(len(set(ids)), 5, "no duplicate OCR outputs")

    def test_ocr_skip_stays_queued(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = self._shard(tmp, n_docs=3)
            engine = StubOcrEngine(skip_doc_ids={"doc-000000000001"})
            runner = ShardRunner(store, "ocr", ocr_engine=engine,
                                 batch_records=10, watcher=SpotWatcher())
            self.assertEqual(runner.run(), sr.EXIT_DONE)
            merged = sr.read_jsonl(store, "ocr_texts.jsonl")
            self.assertEqual(len(merged), 2)
            done = sr.read_json(store, "DONE.json")
            self.assertEqual(done["docs_skipped"], 1)


class TestGuardModes(unittest.TestCase):
    def _ledger(self, tmp):
        return guard.LocalLedger(os.path.join(tmp, "ledger.jsonl"))

    def test_embed_spend_not_against_inference_cap(self):
        with tempfile.TemporaryDirectory() as tmp:
            led = self._ledger(tmp)
            guard.record_spend(led, "HC", "HC-00001", "shard_complete",
                               "i-1", "g5.xlarge", "ap-south-1a", 100.0, 0.69,
                               mode="embed")
            self.assertEqual(guard.spend(led), 0.0)
            self.assertEqual(guard.spend(led, mode="embed"), 69.0)
            self.assertEqual(guard.all_in_spend(led), 69.0)

    def test_ocr_spend_not_against_envelope(self):
        with tempfile.TemporaryDirectory() as tmp:
            led = self._ledger(tmp)
            guard.record_spend(led, "SC", "SC-00001", "shard_complete",
                               "i-1", "g5.12xlarge", "ap-south-1a", 100.0, 2.0,
                               mode="ocr")
            decision, _ = guard.may_launch(led, "g5.12xlarge", 2.03, "SC", 0)
            self.assertEqual(decision, guard.LAUNCH)

    def test_all_in_halt(self):
        with tempfile.TemporaryDirectory() as tmp:
            led = self._ledger(tmp)
            guard.record_spend(led, "HC", "HC-00001", "shard_complete",
                               "i-1", "g5.12xlarge", "ap-south-1a", 4000.0, 2.0,
                               mode="ocr")
            decision, reason = guard.may_launch(led, "g5.12xlarge", 2.03,
                                                "SC", 0)
            self.assertEqual(decision, guard.HALT)
            self.assertIn("all-in", reason)

    def test_unknown_mode_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            led = self._ledger(tmp)
            with self.assertRaises(ValueError):
                guard.record_spend(led, "HC", "HC-1", "shard_complete",
                                   "i-1", "g5.12xlarge", "az", 1.0, 2.0,
                                   mode="bogus")


if __name__ == "__main__":
    unittest.main()
