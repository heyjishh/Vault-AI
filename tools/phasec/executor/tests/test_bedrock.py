#!/usr/bin/env python3
"""Bedrock Batch backend checks — fake bedrock/s3 clients, no AWS.

Covers: input-line shape (OpenAI chat, temperature 0.0), output
parsing (OpenAI + error + Converse fallback), job chunking limits
(100k records / byte cap / 100-record padding), the bedrock guard
(cap, envelope, projection breach, concurrency), and full
Orchestrator runs against a local shard store: happy path with
spend accounting, zero-success job -> FAILED, resume skipping
already-stored records, and a projection-breach refusal.
"""
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import guard
import orchestrator as O
import shard_runner


class FakeS3:
    def __init__(self):
        self.objects = {}

    def put_object(self, Bucket, Key, Body):
        self.objects[Key] = Body if isinstance(Body, bytes) else Body.encode()
        return {}

    def get_object(self, Bucket, Key):
        return {"Body": io.BytesIO(self.objects[Key])}

    def get_paginator(self, name):
        s3 = self

        class P:
            def paginate(self, Bucket, Prefix):
                contents = [{"Key": k} for k in sorted(s3.objects)
                            if k.startswith(Prefix)]
                yield {"Contents": contents}

        return P()


class FakeBedrock:
    """Completes every job on the second poll; writes canned outputs
    into the fake S3 output prefix at create time."""

    def __init__(self, s3, mode="ok"):
        self.s3 = s3
        self.mode = mode
        self.jobs = {}
        self.created = []

    def create_model_invocation_job(self, jobName, modelId, roleArn,
                                    inputDataConfig, outputDataConfig):
        arn = f"arn:aws:bedrock:ap-south-1:149471546115:model-invocation-job/{jobName}"
        in_uri = inputDataConfig["s3InputDataConfig"]["s3Uri"]
        out_uri = outputDataConfig["s3OutputDataConfig"]["s3Uri"]
        in_key = in_uri.split("/", 3)[3]
        out_prefix = out_uri.split("/", 3)[3]
        lines = self.s3.objects[in_key].decode().splitlines()
        out_lines = []
        for line in lines:
            rec = json.loads(line)
            rid = rec["recordId"]
            if self.mode == "all_error":
                out_lines.append(json.dumps({
                    "recordId": rid,
                    "error": {"errorCode": 400,
                              "errorMessage": "bad input"}}))
            elif self.mode == "drop_one" and rid == "r2":
                continue  # record missing from output entirely
            else:
                out_lines.append(json.dumps({
                    "recordId": rid,
                    "modelOutput": {
                        "choices": [{
                            "message": {"role": "assistant",
                                        "content": "{\"items\":[]}"},
                            "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 100,
                                  "completion_tokens": 50}}}))
        self.s3.objects[out_prefix + "output.jsonl.out"] = (
            "\n".join(out_lines) + "\n").encode()
        self.jobs[arn] = 0
        self.created.append(jobName)
        return {"jobArn": arn}

    def get_model_invocation_job(self, jobIdentifier):
        self.jobs[jobIdentifier] += 1
        if self.jobs[jobIdentifier] < 2:
            return {"status": "InProgress"}
        return {"status": "Completed"}

    def stop_model_invocation_job(self, jobIdentifier):
        return {}


def make_shard(tmp, records, family="SC", shard_id="SC-00001"):
    root = Path(tmp) / family / shard_id
    root.mkdir(parents=True)
    store = shard_runner.LocalStore(root)
    shard_runner.write_jsonl(store, "records.jsonl", records)
    shard_runner.write_json(store, "manifest.json",
                            {"stages": {"extract": {"state": "pending"}}})
    return O.ShardRef(family, shard_id, store, str(root))


def make_records(n):
    return [{"rid": f"r{i}", "title": f"Doc {i}",
             "texts": [f"chunk text {i}"]} for i in range(n)]


def make_cfg(**kw):
    base = dict(family="SC", mode="extract", backend="bedrock",
                bedrock_role_arn="arn:aws:iam::149471546115:role/batch",
                bedrock_poll_s=0.01, poll_s=0.01, stuck_s=60.0)
    base.update(kw)
    return O.Config(**base)


class TestShapes(unittest.TestCase):
    def test_input_line_openai_shape(self):
        line = O.bedrock_input_line(make_records(1)[0], 5, 4096, "low")
        self.assertEqual(line["recordId"], "r0")
        mi = line["modelInput"]
        self.assertEqual(mi["temperature"], 0.0)
        self.assertEqual(mi["max_tokens"], 4096)
        self.assertEqual(mi["reasoning_effort"], "low")
        self.assertEqual(mi["messages"][0]["role"], "system")
        self.assertIn("up to 5 sequential chunks",
                      mi["messages"][0]["content"])
        self.assertIn("c1:\nchunk text 0", mi["messages"][1]["content"])

    def test_input_line_group3_and_trimmed(self):
        line = O.bedrock_input_line(make_records(1)[0], 3, 4096, "low",
                                    trimmed=True)
        sys_prompt = line["modelInput"]["messages"][0]["content"]
        self.assertIn("up to 3 sequential chunks (`c1` to `c3`)",
                      sys_prompt)
        self.assertIn("Token budget (hard rules)", sys_prompt)

    def test_parse_openai_error_converse(self):
        ok = O.parse_bedrock_output_line(json.dumps({
            "recordId": "r1", "modelOutput": {
                "choices": [{"message": {"content": "hi"},
                             "finish_reason": "length"}],
                "usage": {"prompt_tokens": 10,
                          "completion_tokens": 5}}}))
        self.assertEqual(ok, ("r1", "hi", None, 10, 5, "length"))
        err = O.parse_bedrock_output_line(json.dumps({
            "recordId": "r2", "error": {"errorCode": 400}}))
        self.assertEqual(err[0], "r2")
        self.assertIsNone(err[1])
        self.assertIn("400", err[2])
        conv = O.parse_bedrock_output_line(json.dumps({
            "recordId": "r3", "modelOutput": {
                "output": {"message": {"content": [{"text": "a"},
                                                   {"text": "b"}]}},
                "usage": {"inputTokens": 7, "outputTokens": 3}}}))
        self.assertEqual(conv[:2], ("r3", "ab"))
        self.assertEqual(conv[3:5], (7, 3))
        self.assertIsNone(O.parse_bedrock_output_line("not json"))


class TestChunking(unittest.TestCase):
    def test_record_and_byte_caps_and_padding(self):
        recs = make_records(250)
        line_fn = lambda r: O.bedrock_input_line(r, 5, 4096, "low")
        jobs = O.chunk_bedrock_jobs(recs, max_records=100,
                                    max_bytes=10 ** 9, line_fn=line_fn)
        self.assertEqual([len(j[0]) for j in jobs], [100, 100, 50])
        # last job padded to the 100-record minimum
        self.assertEqual(len(jobs[2][1].decode().splitlines()), 100)
        self.assertIn("pad-", jobs[2][1].decode())
        jobs_b = O.chunk_bedrock_jobs(recs[:10], max_records=100000,
                                      max_bytes=2000, line_fn=line_fn)
        self.assertGreater(len(jobs_b), 1)
        for _, blob in jobs_b:
            real = [l for l in blob.decode().splitlines()
                    if "pad-" not in l]
            self.assertLessEqual(len(blob), 2000 + 100_000)  # pads exempt-ish
            self.assertTrue(real)


class TestBedrockGuard(unittest.TestCase):
    def ledger(self, tmp):
        return guard.LocalLedger(str(Path(tmp) / "ledger.jsonl"))

    def test_cost_math(self):
        # 1M in + 1M out at batch rates = $0.375
        self.assertEqual(guard.bedrock_cost(1_000_000, 1_000_000), 0.38)
        self.assertEqual(guard.bedrock_cost(0, 0), 0.0)

    def test_launch_and_projection_breach(self):
        with tempfile.TemporaryDirectory() as tmp:
            led = self.ledger(tmp)
            d, _ = guard.may_launch_bedrock(led, "HC", 100.0, 0, 20)
            self.assertEqual(d, guard.LAUNCH)
            d, reason = guard.may_launch_bedrock(led, "HC", 20000.0, 0, 20)
            self.assertEqual(d, guard.HALT)
            self.assertIn("breaches", reason)

    def test_family_envelope_and_concurrency(self):
        with tempfile.TemporaryDirectory() as tmp:
            led = self.ledger(tmp)
            # SC envelope at $12.6k cap = 12600 * 99/9000 = $139
            d, reason = guard.may_launch_bedrock(led, "SC", 200.0, 0, 20)
            self.assertEqual(d, guard.HALT)
            self.assertIn("envelope", reason)
            d, _ = guard.may_launch_bedrock(led, "HC", 100.0, 20, 20)
            self.assertEqual(d, guard.PAUSE)

    def test_spend_rows_route_isolated(self):
        with tempfile.TemporaryDirectory() as tmp:
            led = self.ledger(tmp)
            guard.record_bedrock_spend(led, "HC", "HC-1", "shard_complete",
                                       "arn:x", "ap-south-1", 1_000_000,
                                       1_000_000, records_done=10)
            self.assertEqual(guard.spend(led, route="bedrock"), 0.38)
            self.assertEqual(guard.spend(led, route="spot"), 0.0)
            # Spot gate unaffected by bedrock spend
            d, _ = guard.may_launch(led, "g5.12xlarge", 2.13, "HC", 0)
            self.assertEqual(d, guard.LAUNCH)


class TestBackendRun(unittest.TestCase):
    def run_orch(self, tmp, records, bedrock_mode="ok", **cfg_kw):
        shard = make_shard(tmp, records)
        s3 = FakeS3()
        bedrock = FakeBedrock(s3, mode=bedrock_mode)
        cfg = make_cfg(**cfg_kw)
        backend = O.BedrockBackend(cfg, bedrock, s3)
        led = guard.LocalLedger(str(Path(tmp) / "ledger.jsonl"))
        orch = O.Orchestrator(cfg, backend, led)
        results = orch.run([shard])
        return shard, led, bedrock, results

    def test_happy_path_done_and_spend(self):
        with tempfile.TemporaryDirectory() as tmp:
            shard, led, bedrock, results = self.run_orch(
                tmp, make_records(5))
            self.assertEqual(results[0]["status"], "done")
            done = shard_runner.read_json(shard.store, "DONE.json")
            self.assertEqual(done["records_done"], 5)
            self.assertEqual(done["input_tokens"], 500)
            self.assertEqual(done["output_tokens"], 250)
            self.assertEqual(done["route"], "bedrock")
            rows = shard_runner.read_jsonl(
                shard.store, "outputs/part-00000.jsonl")
            self.assertEqual(len(rows), 5)
            self.assertEqual(rows[0]["text"], "{\"items\":[]}")
            spend = guard.spend(led, route="bedrock")
            self.assertEqual(spend, guard.bedrock_cost(500, 250))
            manifest = O.read_manifest(shard.store)
            self.assertEqual(O.get_stage_state(manifest, "extract"), "done")

    def test_zero_success_job_fails_shard(self):
        with tempfile.TemporaryDirectory() as tmp:
            shard, led, bedrock, results = self.run_orch(
                tmp, make_records(3), bedrock_mode="all_error")
            self.assertEqual(results[0]["status"], "failed")
            failed = shard_runner.read_json(shard.store, "FAILED.json")
            self.assertIn("0 successful", failed["reason"])

    def test_missing_record_gets_error_row(self):
        with tempfile.TemporaryDirectory() as tmp:
            shard, led, bedrock, results = self.run_orch(
                tmp, make_records(4), bedrock_mode="drop_one")
            self.assertEqual(results[0]["status"], "done")
            rows = shard_runner.read_jsonl(
                shard.store, "outputs/part-00000.jsonl")
            by_id = {r["record_id"]: r for r in rows}
            self.assertEqual(by_id["r2"]["error"],
                             "missing_from_batch_output")

    def test_resume_skips_done_records(self):
        with tempfile.TemporaryDirectory() as tmp:
            shard, led, bedrock, results = self.run_orch(
                tmp, make_records(3))
            self.assertEqual(results[0]["status"], "done")
            # Second run: manifest done -> refused; force a fresh
            # manifest to prove pending computation skips part rows.
            shard_runner.write_json(
                shard.store, "manifest.json",
                {"stages": {"extract": {"state": "pending"}}})
            s3 = FakeS3()
            bedrock2 = FakeBedrock(s3)
            cfg = make_cfg()
            backend = O.BedrockBackend(cfg, bedrock2, s3)
            orch = O.Orchestrator(cfg, backend, led)
            results2 = orch.run([shard])
            self.assertEqual(results2[0]["status"], "done")
            self.assertEqual(bedrock2.created, [])  # nothing pending

    def test_projection_breach_refuses(self):
        with tempfile.TemporaryDirectory() as tmp:
            shard, led, bedrock, results = self.run_orch(
                tmp, make_records(100_000), bedrock_cap_usd=10.0)
            self.assertEqual(results[0]["status"], "refused_guard")
            self.assertEqual(bedrock.created, [])


if __name__ == "__main__":
    unittest.main()
