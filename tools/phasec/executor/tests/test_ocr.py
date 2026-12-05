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

    def test_ocr_resume_reocrs_empty_part_rows(self):
        # Regression (SC-00007, 2026-12-05): a part row with
        # empty text counted as done on resume, stranding the
        # doc at zero chunks. Empty rows must re-OCR, and the
        # merged file must carry the real text.
        with tempfile.TemporaryDirectory() as tmp:
            store = self._shard(tmp, n_docs=3)
            sr.write_jsonl(store, "ocr_texts/part-00000.jsonl", [
                {"doc_id": "doc-000000000000", "text": "",
                 "pages": 3, "engine": "surya"},
                {"doc_id": "doc-000000000001", "text": "real text",
                 "pages": 1, "engine": "surya"},
            ])
            runner = ShardRunner(store, "ocr", ocr_engine=StubOcrEngine(),
                                 batch_records=10, watcher=SpotWatcher())
            self.assertEqual(runner.run(), sr.EXIT_DONE)
            merged = {r["doc_id"]: r
                      for r in sr.read_jsonl(store, "ocr_texts.jsonl")}
            self.assertEqual(len(merged), 3)
            self.assertTrue(merged["doc-000000000000"]["text"].strip(),
                            "empty-row doc re-OCRed to real text")
            self.assertEqual(merged["doc-000000000001"]["text"],
                             "real text",
                             "non-empty row not overwritten by resume")


class TestSuryaOnly(unittest.TestCase):
    """JISHAN standing decision: Surya-only OCR, triage disabled."""

    def _engine(self, surya_only):
        engine = sr.SuryaOcrEngine(lambda uri: b"fake", surya_only=surya_only)
        engine._render_pages = lambda uri, data, td: ["p0.png", "p1.png"]
        engine._surya_pages = lambda paths, td: {p: f"surya {p}"
                                                 for p in paths}
        return engine

    def test_surya_only_skips_tesseract(self):
        engine = self._engine(surya_only=True)

        def boom(path):
            raise AssertionError("tesseract must not run in surya-only")

        engine._tesseract_page = boom
        res = engine.ocr_doc("s3://b/doc.pdf")
        self.assertEqual(res["engine"], "surya")
        self.assertEqual(res["pages_tesseract"], 0)
        self.assertEqual(res["pages_surya"], 2)
        self.assertIn("surya p0.png", res["text"])

    def test_triage_path_when_not_surya_only(self):
        engine = self._engine(surya_only=False)
        engine._tesseract_page = lambda p: (True, f"tess {p}", 95.0, 300)
        res = engine.ocr_doc("s3://b/doc.pdf")
        self.assertEqual(res["engine"], "tesseract")
        self.assertEqual(res["pages_tesseract"], 2)
        self.assertEqual(res["pages_surya"], 0)

    def test_render_pages_accepts_all_image_formats(self):
        engine = sr.SuryaOcrEngine(lambda uri: b"fake")
        with tempfile.TemporaryDirectory() as td:
            for ext in (".png", ".jpg", ".jpeg", ".webp", ".bmp",
                        ".tif", ".tiff", ".gif"):
                paths = engine._render_pages(f"s3://b/doc{ext}", b"img", td)
                self.assertEqual(len(paths), 1, ext)
                with open(paths[0], "rb") as f:
                    self.assertEqual(f.read(), b"img")
            # HTML is not an OCR source: it must keep raising
            # OcrSkip here (the parser extracts its text before
            # queueing; a legacy queued .html doc is resolved by
            # the html_text pass, never by Surya).
            with self.assertRaises(sr.OcrSkip):
                engine._render_pages("s3://b/doc.html", b"<p>x</p>", td)

    def test_stub_surya_only_stats(self):
        res = StubOcrEngine(surya_only=True).ocr_doc("s3://b/doc-1.pdf")
        self.assertEqual(res["pages_tesseract"], 0)
        self.assertEqual(res["pages_surya"], 2)

    def test_runner_done_records_surya_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = LocalStore(tmp)
            sr.write_jsonl(store, "ocr_queue.jsonl", [
                {"doc_id": "doc-000000000001",
                 "source_uri": "s3://b/doc-000000000001.pdf",
                 "reason": "no_extractable_text"}])
            runner = ShardRunner(store, "ocr",
                                 ocr_engine=StubOcrEngine(surya_only=True),
                                 batch_records=10, watcher=SpotWatcher())
            self.assertEqual(runner.run(), sr.EXIT_DONE)
            done = sr.read_json(store, "DONE.json")
            self.assertTrue(done["surya_only"])
            self.assertEqual(done["pages_tesseract"], 0)
            self.assertEqual(done["pages_surya"], 2)
            self.assertGreater(done["pages_per_s"], 0)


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
                               "i-1", "g5.12xlarge", "ap-south-1a", 5000.0, 2.0,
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


class FakePooledEngine:
    pooled = True
    surya_only = True

    def __init__(self, pages_per_doc):
        self.pages_per_doc = pages_per_doc
        self.calls = []

    def prepare(self, source_uri):
        n = self.pages_per_doc[source_uri]
        return {"source_uri": source_uri,
                "pages": [f"{source_uri}#p{i}" for i in range(n)],
                "td": None}

    def surya_pages_pooled(self, paths, workdir):
        self.calls.append(len(paths))
        return {p: f"text of {p}" for p in paths}

    @staticmethod
    def release(prep):
        pass


class TestPooledBatch(unittest.TestCase):
    def test_pool_fills_calls_and_completes_docs(self):
        runner = sr.ShardRunner.__new__(sr.ShardRunner)
        runner.stats = {"pages_total": 0, "pages_surya": 0,
                        "pages_tesseract": 0, "docs_skipped": 0}
        runner._ocr_skipped = []
        eng = FakePooledEngine({"a": 3, "b": 1, "c": 200, "d": 0})
        batch = [{"doc_id": f"doc-{k}", "source_uri": k}
                 for k in ["a", "b", "c", "d"]]
        rows, failures = runner._ocr_batch_pooled(eng, batch)
        self.assertEqual(failures, 0)
        self.assertEqual(len(rows), 4)
        by_id = {r["doc_id"]: r for r in rows}
        self.assertEqual(by_id["doc-c"]["pages"], 200)
        self.assertIn("text of c#p199", by_id["doc-c"]["text"])
        self.assertEqual(by_id["doc-d"]["pages"], 0)
        # pool drains from DRAIN_AT=128 (split varies with render
        # completion order): every page OCR'd exactly once, no call
        # above POOL_PAGES=384
        self.assertEqual(sum(eng.calls), 204)
        self.assertTrue(all(c <= 384 for c in eng.calls))

    def test_all_empty_doc_stays_pending(self):
        runner = sr.ShardRunner.__new__(sr.ShardRunner)
        runner.stats = {"pages_total": 0, "pages_surya": 0,
                        "pages_tesseract": 0, "docs_skipped": 0}
        runner._ocr_skipped = []

        class EmptyForB(FakePooledEngine):
            def surya_pages_pooled(self, paths, workdir):
                return {p: ("" if p.startswith("b#")
                            else f"text of {p}") for p in paths}

        eng = EmptyForB({"a": 2, "b": 3})
        batch = [{"doc_id": f"doc-{k}", "source_uri": k}
                 for k in ["a", "b"]]
        rows, failures = runner._ocr_batch_pooled(eng, batch)
        self.assertEqual([r["doc_id"] for r in rows], ["doc-a"])
        self.assertEqual(failures, 1)

    def test_whole_drain_empty_is_fatal(self):
        runner = sr.ShardRunner.__new__(sr.ShardRunner)
        runner.stats = {"pages_total": 0, "pages_surya": 0,
                        "pages_tesseract": 0, "docs_skipped": 0}
        runner._ocr_skipped = []

        class AllEmpty(FakePooledEngine):
            def surya_pages_pooled(self, paths, workdir):
                return {p: "" for p in paths}

        eng = AllEmpty({"a": 40})
        batch = [{"doc_id": "doc-a", "source_uri": "a"}]
        with self.assertRaises(sr.FatalEngineError):
            runner._ocr_batch_pooled(eng, batch)

    def test_poison_page_bisected_not_fatal(self):
        # SC-00007 2026-12-05: pooled call returns all-empty
        # when the poison page rides a >=32-page call; smaller
        # calls work. Bisection must isolate it: other docs
        # complete, poison doc stays pending.
        runner = sr.ShardRunner.__new__(sr.ShardRunner)
        runner.stats = {"pages_total": 0, "pages_surya": 0,
                        "pages_tesseract": 0, "docs_skipped": 0}
        runner._ocr_skipped = []

        class Poison(FakePooledEngine):
            def surya_pages_pooled(self, paths, workdir):
                self.calls.append(len(paths))
                if len(paths) >= 32 and "b#p0" in paths:
                    return {p: "" for p in paths}
                return {p: ("" if p == "b#p0"
                            else f"text of {p}") for p in paths}

        eng = Poison({"a": 40, "b": 1, "c": 40})
        batch = [{"doc_id": f"doc-{k}", "source_uri": k}
                 for k in ["a", "b", "c"]]
        rows, failures = runner._ocr_batch_pooled(eng, batch)
        self.assertEqual(sorted(r["doc_id"] for r in rows),
                         ["doc-a", "doc-c"])
        self.assertEqual(failures, 1)
        self.assertTrue(any(c < 32 for c in eng.calls))
