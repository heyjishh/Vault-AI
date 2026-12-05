import json
import math
import sys
import tempfile
import unittest
import urllib.error
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
sys.path.insert(0, str(Path(__file__).resolve().parent))

import shard_runner as sr
from fakes import make_records, make_texts

# Expected prompt, copied from tools/batch_gates/gates-bin/src/main.rs
# (MERGED_SYSTEM). If this test fails, the runner prompt drifted from the
# gates — Phase C outputs would no longer be gate-comparable.
EXPECTED_SYSTEM = """You are an expert Indian legal knowledge-graph and search-augmentation extractor.
You will receive up to 5 sequential chunks (`c1` to `c5`) from a single legal document.

TASK:
For EACH chunk independently, extract:
1. `e`: Legal entities (Parties, Judges, Courts, Statutes, Sections, Articles, Precedents, Legal Doctrines).
2. `r`: Directed legal relationships `[subject, predicate, object]` grounded strictly in that chunk (e.g., `CITES`, `OVERRULES`, `INTERPRETS`, `APPLIES_SECTION`, `HELD_AGAINST`, `AMENDS`).
3. `kw`: 5–8 high-signal search keywords/phrases (`#kw`) capturing legal issues, statutory provisions, and ratio decidendi for hybrid retrieval.

STRICT RULES:
- Use surrounding chunks (`c1`–`c5`) ONLY to resolve pronouns/abbreviations (e.g., "the Appellant", "the said Act"), but attribute every entity, relation, and `#kw` strictly to the `id` where it appears.
- Return ONLY valid JSON matching the exact schema below. No markdown, no explanations.
- Omit empty arrays (`e`, `r`, `kw`) if a chunk has no substantive legal content.
- Keep reasoning brief and direct; do not restate chunk text in reasoning.

OUTPUT JSON SCHEMA:
{"items":[{"id":"c1","e":[["Name","TYPE"]],"r":[["Subj","PRED","Obj"]],"kw":["term1","term2"]}]}"""


class TestPromptFormat(unittest.TestCase):
    def test_system_prompt_byte_for_byte(self):
        self.assertEqual(sr.MERGED_SYSTEM, EXPECTED_SYSTEM)
        self.assertEqual(sr.system_prompt(5), EXPECTED_SYSTEM)

    def test_record_user_byte_for_byte(self):
        # gates record_user(): "Document: {title}\n\n" + "c{i}:\n{t}\n\n"
        user = sr.record_user("A v. B", ["first chunk", "second chunk"])
        self.assertEqual(
            user,
            "Document: A v. B\n\nc1:\nfirst chunk\n\nc2:\nsecond chunk\n\n")

    def test_record_user_single_chunk_trailing_blank_line(self):
        self.assertEqual(sr.record_user("T", ["only"]),
                         "Document: T\n\nc1:\nonly\n\n")

    def test_group8_widening_matches_gates(self):
        s8 = sr.system_prompt(8)
        expected = (EXPECTED_SYSTEM
                    .replace("up to 5 sequential chunks (`c1` to `c5`)",
                             "up to 8 sequential chunks (`c1` to `c8`)")
                    .replace("surrounding chunks (`c1`–`c5`)",
                             "surrounding chunks (`c1`–`c8`)"))
        self.assertEqual(s8, expected)
        self.assertIn("`c1` to `c8`", s8)
        self.assertNotIn("`c1`–`c5`", s8)

    def test_group_other_rejected(self):
        # Groups generalize (re-gate arms 5/3/2): any int >= 1 is a
        # valid chunk count; nonsense still raises.
        self.assertIn("up to 3 sequential chunks (`c1` to `c3`)",
                      sr.system_prompt(3))
        self.assertIn("Token budget (hard rules)",
                      sr.system_prompt(5, trimmed=True))
        with self.assertRaises(ValueError):
            sr.system_prompt(0)
        with self.assertRaises(ValueError):
            sr.system_prompt("six")

    def test_build_messages(self):
        rec = {"title": "X v. Y", "texts": ["a", "b", "c"]}
        msgs = sr.build_messages(rec, 5)
        self.assertEqual(msgs[0], {"role": "system", "content": EXPECTED_SYSTEM})
        self.assertEqual(msgs[1]["content"],
                         "Document: X v. Y\n\nc1:\na\n\nc2:\nb\n\nc3:\nc\n\n")


class RunnerTestBase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.store = sr.LocalStore(Path(self.tmp.name) / "shard")

    def tearDown(self):
        self.tmp.cleanup()

    def write_records(self, n=6):
        sr.write_jsonl(self.store, "records.jsonl", make_records(n))

    def make_runner(self, **kw):
        gen = kw.pop("generator", sr.StubGenerator())
        return sr.ShardRunner(self.store, "extract", generator=gen,
                              batch_records=kw.pop("batch_records", 2), **kw)

    def output_rows(self):
        rows = []
        for name in sr.part_names(self.store, "outputs"):
            rows.extend(sr.read_jsonl(self.store, name))
        return rows


class TestExtractRun(RunnerTestBase):
    def test_full_run_done_and_schema(self):
        self.write_records(6)
        rc = self.make_runner().run()
        self.assertEqual(rc, sr.EXIT_DONE)
        rows = self.output_rows()
        self.assertEqual(len(rows), 6)
        for row in rows:
            self.assertEqual(
                set(row), {"record_id", "text", "error", "input_tokens",
                           "output_tokens", "finish_reason"})
            self.assertIsNone(row["error"])
            json.loads(row["text"])  # stub emits valid merged JSON
        done = sr.read_json(self.store, "DONE.json")
        for key in ("mode", "records_done", "input_tokens", "output_tokens",
                    "truncated", "wall_s", "tok_s"):
            self.assertIn(key, done)
        self.assertEqual(done["records_done"], 6)
        self.assertTrue(self.store.exists("heartbeat.json"))
        self.assertTrue(self.store.exists("progress.json"))
        # 6 records / batch 2 = 3 parts
        self.assertEqual(len(sr.part_names(self.store, "outputs")), 3)

    def test_resume_skips_finished_and_never_overwrites_parts(self):
        self.write_records(6)
        # Simulate a previous run that finished records 0..2 in part-00000.
        prior = [{"record_id": f"r-{i:03d}", "text": "{}", "error": None,
                  "input_tokens": 1, "output_tokens": 1,
                  "finish_reason": "stop"} for i in range(3)]
        sr.write_jsonl(self.store, "outputs/part-00000.jsonl", prior)
        rc = self.make_runner().run()
        self.assertEqual(rc, sr.EXIT_DONE)
        # Prior part untouched; new parts continue numbering.
        self.assertEqual(sr.read_jsonl(self.store, "outputs/part-00000.jsonl"),
                         prior)
        names = sr.part_names(self.store, "outputs")
        self.assertEqual(names[0], "outputs/part-00000.jsonl")
        self.assertIn("outputs/part-00001.jsonl", names)
        merged, dupes = sr.merge_parts(self.store, "outputs")
        self.assertEqual(len(merged), 6)
        self.assertEqual(dupes, 0)
        done = sr.read_json(self.store, "DONE.json")
        self.assertEqual(done["records_done"], 6)

    def test_second_run_is_noop(self):
        self.write_records(4)
        self.assertEqual(self.make_runner().run(), sr.EXIT_DONE)
        parts_before = sr.part_names(self.store, "outputs")
        self.assertEqual(self.make_runner().run(), sr.EXIT_DONE)
        self.assertEqual(sr.part_names(self.store, "outputs"), parts_before)

    def test_batch_failure_falls_back_per_record(self):
        self.write_records(3)
        gen = sr.StubGenerator(fail_batches={0})
        rc = self.make_runner(generator=gen, batch_records=3).run()
        self.assertEqual(rc, sr.EXIT_DONE)
        rows = self.output_rows()
        self.assertEqual(len(rows), 3)
        self.assertTrue(all(r["error"] is None for r in rows))

    def test_record_failure_writes_error_row(self):
        self.write_records(3)
        gen = sr.StubGenerator(fail_batches={0}, fail_records={"r-001"})
        rc = self.make_runner(generator=gen, batch_records=3).run()
        self.assertEqual(rc, sr.EXIT_DONE)
        rows = {r["record_id"]: r for r in self.output_rows()}
        self.assertIsNotNone(rows["r-001"]["error"])
        self.assertEqual(rows["r-001"]["finish_reason"], "error")
        self.assertIsNone(rows["r-000"]["error"])
        done = sr.read_json(self.store, "DONE.json")
        self.assertEqual(done["errors"], 1)
        self.assertEqual(done["records_done"], 3)

    def test_all_records_fail_is_fatal_and_writes_no_part(self):
        self.write_records(3)
        gen = sr.StubGenerator(fail_all=True)
        with self.assertRaises(sr.FatalEngineError):
            self.make_runner(generator=gen, batch_records=3).run()
        self.assertEqual(sr.part_names(self.store, "outputs"), [])
        self.assertFalse(self.store.exists("DONE.json"))

    def test_missing_records_is_fatal(self):
        with self.assertRaises(sr.FatalEngineError):
            self.make_runner().run()

    def test_interruption_then_resume_completes_without_dupes(self):
        self.write_records(6)
        rc = self.make_runner(stub_interrupt_after_batches=1).run()
        self.assertEqual(rc, sr.EXIT_INTERRUPTED)
        self.assertTrue(self.store.exists("INTERRUPTED.json"))
        self.assertFalse(self.store.exists("DONE.json"))
        self.assertEqual(len(self.output_rows()), 2)  # first batch only
        marker = sr.read_json(self.store, "INTERRUPTED.json")
        self.assertEqual(marker["records_done"], 2)
        # Relaunch (fresh runner, as the orchestrator would): resume.
        rc = self.make_runner().run()
        self.assertEqual(rc, sr.EXIT_DONE)
        merged, dupes = sr.merge_parts(self.store, "outputs")
        self.assertEqual(len(merged), 6)
        self.assertEqual(dupes, 0)


class TestMergeHelpers(unittest.TestCase):
    def test_merge_dedupe_last_wins(self):
        rows = [{"record_id": "a", "text": "old"},
                {"record_id": "b", "text": "b"},
                {"record_id": "a", "text": "new"}]
        merged, dupes = sr.merge_part_rows(rows)
        self.assertEqual(merged["a"]["text"], "new")
        self.assertEqual(dupes, 1)
        self.assertEqual(len(merged), 2)

    def test_next_part_index(self):
        with tempfile.TemporaryDirectory() as td:
            store = sr.LocalStore(td)
            self.assertEqual(sr.next_part_index(store, "outputs"), 0)
            sr.write_jsonl(store, "outputs/part-00007.jsonl", [])
            self.assertEqual(sr.next_part_index(store, "outputs"), 8)

    def test_load_done_ids_fast_path(self):
        # Ids project without parsing vectors; an id-looking
        # string inside a text field must not count as done.
        with tempfile.TemporaryDirectory() as td:
            store = sr.LocalStore(td)
            sr.write_jsonl(store, "embeddings/part-00000.jsonl", [
                {"id": "a#1", "embedding": [0.1, 0.2]},
                {"id": "a#2", "embedding": [0.3]},
            ])
            sr.write_jsonl(store, "outputs/part-00000.jsonl", [
                {"record_id": "r1",
                 "text": 'mentions {"record_id": "ghost"} inline'},
                {"record_id": "r2", "text": "plain"},
            ])
            self.assertEqual(
                sr.load_done_ids(store, "embeddings", "id"),
                {"a#1", "a#2"})
            self.assertEqual(
                sr.load_done_ids(store, "outputs", "record_id"),
                {"r1", "r2"})

    def test_load_done_ids_row_ok_path(self):
        with tempfile.TemporaryDirectory() as td:
            store = sr.LocalStore(td)
            sr.write_jsonl(store, "ocr_texts/part-00000.jsonl", [
                {"record_id": "d1", "text": "real text"},
                {"record_id": "d2", "text": ""},
            ])
            done = sr.load_done_ids(
                store, "ocr_texts", "record_id",
                row_ok=lambda r: bool((r.get("text") or "").strip()))
            self.assertEqual(done, {"d1"})


class TestEmbedRun(RunnerTestBase):
    def write_texts(self, n=5, aux=2):
        sr.write_jsonl(self.store, "texts.jsonl", make_texts(n))
        if aux:
            sr.write_jsonl(self.store, "aux_texts.jsonl",
                           [{"id": f"aux-{i}", "text": f"aux text {i}"}
                            for i in range(aux)])

    def make_embed_runner(self, **kw):
        return sr.ShardRunner(self.store, "embed",
                              encoder=sr.StubEncoder(),
                              batch_records=kw.pop("batch_records", 3), **kw)

    def test_embed_run(self):
        self.write_texts(5, aux=2)
        rc = self.make_embed_runner().run()
        self.assertEqual(rc, sr.EXIT_DONE)
        merged, dupes = sr.merge_parts(self.store, "embeddings")
        self.assertEqual(len(merged), 7)  # texts + aux
        self.assertEqual(dupes, 0)
        for row in merged.values():
            self.assertEqual(len(row["embedding"]), 1024)
            norm = math.sqrt(sum(x * x for x in row["embedding"]))
            self.assertAlmostEqual(norm, 1.0, places=5)
        done = sr.read_json(self.store, "DONE.json")
        self.assertEqual(done["mode"], "embed")
        self.assertEqual(done["records_done"], 7)

    def test_embed_resume(self):
        self.write_texts(4, aux=0)
        self.assertEqual(self.make_embed_runner().run(), sr.EXIT_DONE)
        parts = sr.part_names(self.store, "embeddings")
        self.assertEqual(self.make_embed_runner().run(), sr.EXIT_DONE)
        self.assertEqual(sr.part_names(self.store, "embeddings"), parts)

    def test_stub_encoder_deterministic(self):
        enc = sr.StubEncoder()
        a = enc.encode(["hello"])[0]
        b = sr.StubEncoder().encode(["hello"])[0]
        self.assertEqual(a, b)

    def test_embed_done_carries_wiring_pins(self):
        self.write_texts(2, aux=0)
        self.assertEqual(self.make_embed_runner().run(), sr.EXIT_DONE)
        done = sr.read_json(self.store, "DONE.json")
        self.assertEqual(done["embed_model"], "BAAI/bge-m3")
        self.assertEqual(done["embed_revision"], sr.EMBED_REVISION)
        self.assertEqual(done["embed_max_length"], 1024)
        self.assertEqual(done["pack_max_texts"], 512)
        self.assertEqual(done["pack_max_chars"], 1_048_576)

    def test_embed_part_writes_overlap_encode(self):
        # Part serialization+PUT runs on writer threads: batch 2's
        # encode must start before batch 1's slow part write lands,
        # and every part must be on the store before DONE.
        import threading
        import time as _time

        events = []
        lock = threading.Lock()
        inner = self.store

        class SlowStore:
            def __getattr__(self, name):
                return getattr(inner, name)

            def write_text(self, name, text):
                if name.startswith("embeddings/part-"):
                    _time.sleep(0.4)
                    with lock:
                        events.append(("write_done", name))
                return inner.write_text(name, text)

        class RecordingEncoder(sr.StubEncoder):
            def encode(self, texts):
                with lock:
                    events.append(("encode", len(texts)))
                return super().encode(texts)

        self.write_texts(6, aux=0)
        runner = sr.ShardRunner(SlowStore(), "embed",
                                encoder=RecordingEncoder(),
                                batch_records=2)
        self.assertEqual(runner.run(), sr.EXIT_DONE)
        kinds = [k for k, _ in events]
        first_write = kinds.index("write_done")
        encodes_before_first_write = kinds[:first_write].count("encode")
        self.assertGreaterEqual(
            encodes_before_first_write, 2,
            f"encode did not overlap the slow part write: {events}")
        merged, dupes = sr.merge_parts(self.store, "embeddings")
        self.assertEqual(len(merged), 6)
        self.assertEqual(dupes, 0)

    def test_embed_part_write_failure_is_fatal(self):
        inner = self.store

        class FailingStore:
            def __getattr__(self, name):
                return getattr(inner, name)

            def write_text(self, name, text):
                if name == "embeddings/part-00001.jsonl":
                    raise OSError("simulated PUT failure")
                return inner.write_text(name, text)

        self.write_texts(6, aux=0)
        runner = sr.ShardRunner(FailingStore(), "embed",
                                encoder=sr.StubEncoder(),
                                batch_records=2)
        with self.assertRaises(sr.FatalEngineError):
            runner.run()
        self.assertFalse(self.store.exists("DONE.json"))


class TestMakePacks(unittest.TestCase):
    """Pack-budget batching: length-sorted groups, <=512 texts and
    <=1,048,576 chars per pack, every index covered exactly once.
    (Fleet pack ceilings raised 2026-12-05 for GPU saturation;
    vector interchangeability rests on the model/pooling/
    normalization pins, not pack shape.)"""

    def test_budgets_and_coverage(self):
        texts = ["x" * n for n in (10, 5000, 100, 200_000, 50, 70_000)]
        packs = sr.make_packs(texts)
        flat = [i for pack in packs for i in pack]
        self.assertEqual(sorted(flat), list(range(len(texts))))
        for pack in packs:
            self.assertLessEqual(len(pack), sr.PACK_MAX_TEXTS)
            total = sum(len(texts[i]) for i in pack)
            # A lone oversize text may exceed the char budget; a
            # multi-text pack never does.
            if len(pack) > 1:
                self.assertLessEqual(total, sr.PACK_MAX_CHARS)

    def test_length_sorted(self):
        texts = ["aaa", "b", "ccccc", "dd"]
        packs = sr.make_packs(texts)
        self.assertEqual(packs, [[1, 3, 0, 2]])  # 1,2,3,5 chars

    def test_text_ceiling_splits(self):
        texts = ["x"] * 600
        packs = sr.make_packs(texts)
        self.assertEqual([len(p) for p in packs], [512, 88])

    def test_char_budget_splits(self):
        texts = ["x" * 100_000] * 12
        packs = sr.make_packs(texts)
        self.assertEqual([len(p) for p in packs], [10, 2])

    def test_empty(self):
        self.assertEqual(sr.make_packs([]), [])


class TestSTEncoderPinning(unittest.TestCase):
    """STEncoder must construct SentenceTransformer with the pinned
    revision + fp16 and cap max_seq_length at 1024, and encode via
    pack-budget forwards restoring input order."""

    def _fake_st_module(self, calls):
        import types

        class FakeModel:
            def __init__(self, name, revision=None, model_kwargs=None):
                calls["name"] = name
                calls["revision"] = revision
                calls["model_kwargs"] = model_kwargs
                self.max_seq_length = 8192  # model default; encoder caps it

            def get_sentence_embedding_dimension(self):
                return 1024

            def encode(self, texts, normalize_embeddings=False,
                       batch_size=None, show_progress_bar=True):
                calls.setdefault("forwards", []).append(
                    (list(texts), normalize_embeddings, batch_size))
                # Vector = [len(text)] * 1024 marker for order checks.
                return [[float(len(t))] * 1024 for t in texts]

        mod = types.ModuleType("sentence_transformers")
        mod.SentenceTransformer = FakeModel
        return mod

    def test_pinned_construction_and_pack_encode(self):
        import sys
        from unittest import mock

        calls = {}
        with mock.patch.dict(sys.modules,
                             {"sentence_transformers":
                              self._fake_st_module(calls)}):
            enc = sr.STEncoder()
        self.assertEqual(calls["name"], "BAAI/bge-m3")
        self.assertEqual(calls["revision"],
                         "5617a9f61b028005a4858fdac845db406aefb181")
        self.assertEqual(calls["model_kwargs"], {"torch_dtype": "float16"})
        self.assertEqual(enc.model.max_seq_length, 1024)
        texts = ["aaaa", "b", "ccc"]
        vecs = enc.encode(texts)
        # Order restored: vec[i][0] == len(texts[i]).
        self.assertEqual([v[0] for v in vecs], [4.0, 1.0, 3.0])
        # One pack, length-sorted forward, normalized, batch=len(pack).
        self.assertEqual(len(calls["forwards"]), 1)
        fwd_texts, normalized, batch_size = calls["forwards"][0]
        self.assertEqual(fwd_texts, ["b", "ccc", "aaaa"])
        self.assertTrue(normalized)
        self.assertEqual(batch_size, 3)


class FakeIMDSResponse:
    def __init__(self, status, body=b""):
        self.status = status
        self._body = body

    def read(self):
        return self._body

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False


class TestSpotWatcher(unittest.TestCase):
    def test_fetch_action_404_means_none(self):
        def opener(req, timeout=None):
            if req.method == "PUT":
                return FakeIMDSResponse(200, b"token123")
            raise urllib.error.HTTPError(req.full_url, 404, "nf", {}, None)

        self.assertIsNone(sr.fetch_spot_action(opener=opener))

    def test_fetch_action_200_returns_action_with_token(self):
        seen = {}

        def opener(req, timeout=None):
            if req.method == "PUT":
                seen["ttl"] = req.headers.get("X-aws-ec2-metadata-token-ttl-seconds")
                return FakeIMDSResponse(200, b"token123")
            seen["token"] = req.headers.get("X-aws-ec2-metadata-token")
            return FakeIMDSResponse(
                200, b'{"action": "terminate", "time": "2026-12-02T00:00:00Z"}')

        action = sr.fetch_spot_action(opener=opener)
        self.assertEqual(action["action"], "terminate")
        self.assertEqual(seen["token"], "token123")
        self.assertEqual(seen["ttl"], "21600")

    def test_watcher_sets_event(self):
        watcher = sr.SpotWatcher(
            fetch=lambda token=None: {"action": "terminate"})
        self.assertTrue(watcher.poll_once())
        self.assertTrue(watcher.event.is_set())
        self.assertEqual(watcher.action["action"], "terminate")

    def test_watcher_no_action(self):
        watcher = sr.SpotWatcher(fetch=lambda token=None: None)
        self.assertFalse(watcher.poll_once())
        self.assertFalse(watcher.event.is_set())

    def test_watcher_refreshes_token_on_401(self):
        calls = []

        def fetch(token=None):
            calls.append(token)
            if len(calls) == 1:
                raise urllib.error.HTTPError("url", 401, "unauth", {}, None)
            return {"action": "terminate"}

        watcher = sr.SpotWatcher(fetch=fetch)
        watcher._token = "stale"
        self.assertTrue(watcher.poll_once())
        self.assertEqual(calls, ["stale", None])


class TestRunnerCLI(RunnerTestBase):
    def test_cli_stub_done_and_fatal_exit_codes(self):
        self.write_records(4)
        rc = sr.main(["--local", str(self.store.root), "--mode", "extract",
                      "--stub", "--batch-records", "2"])
        self.assertEqual(rc, sr.EXIT_DONE)
        # Fresh shard, engine dead: exit 4 + FAILED marker.
        store2 = sr.LocalStore(Path(self.tmp.name) / "shard2")
        sr.write_jsonl(store2, "records.jsonl", make_records(3))
        rc = sr.main(["--local", str(store2.root), "--mode", "extract",
                      "--stub", "--stub-fail-all", "--batch-records", "3"])
        self.assertEqual(rc, sr.EXIT_FATAL)
        self.assertTrue(store2.exists("FAILED.json"))

    def test_cli_stub_interrupt_exit_3(self):
        self.write_records(6)
        rc = sr.main(["--local", str(self.store.root), "--mode", "extract",
                      "--stub", "--batch-records", "2",
                      "--stub-interrupt-after-batches", "1"])
        self.assertEqual(rc, sr.EXIT_INTERRUPTED)
        self.assertTrue(self.store.exists("INTERRUPTED.json"))


if __name__ == "__main__":
    unittest.main()
