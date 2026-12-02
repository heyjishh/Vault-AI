# Phase C Spot shard executor

Runs the corpus-scale extraction/embedding pass: **gpt-oss-120b MXFP4
(~63GB) via vLLM offline batch** on Spot **g5.12xlarge** (4×A10G, TP=4,
ap-south-1, ceiling $2.50/h), plus **BAAI/bge-m3** embedding shards.
Piece D of the Phase C runner; shard production and apply live in
`phasec-bin` (pieces A/B).

Hard caps (JISHAN, 2026-12-02): inference ≤ **$6,700**, all-in ≤ **$8,500**,
new shards halt at **90%** of the inference cap, max **8** concurrent
shards, per-family envelopes **SC $75 / Acts $303 / Trib $1,480 / HC $4,844**.

## Layout

```
guard.py          budget gate + spend ledger (LAUNCH/PAUSE/HALT)
shard_runner.py   on-instance worker (extract | embed), checkpointed
orchestrator.py   operator-box driver: launch, poll, relaunch, account
setup.sh          on-instance install + model fetch (idempotent)
tests/            unittest suite (pytest-compatible), fakes, no network
```

S3 contracts (bucket `indian-tribunal-judgments-lex-149`):

```
_bootstrap/jv-phasec/
  spend_ledger.jsonl                  {ts, family, shard_id, event, instance_id,
                                       itype, az, hours, price, cost_usd, records_done}
  HALT                                operator kill switch (presence = no launches)
  executor/{shard_runner.py,setup.sh} uploaded by operator; user-data pulls these
  {family}/{shard_id}/
    records.jsonl   {rid, family, doc_id, source_uri, title, chunk_ids[], texts[], ordinals[]}
    texts.jsonl     {id, text}        (+ aux_texts.jsonl, optional)
    chunks.jsonl                      (phasec-bin; executor does not read it)
    outputs/part-*.jsonl    {record_id, text, error, input_tokens, output_tokens, finish_reason}
    embeddings/part-*.jsonl {id, embedding[1024]}
    manifest.json   stages extract/embed: pending|running|done|failed
    progress.json / heartbeat.json / DONE.json / INTERRUPTED.json / FAILED.json
```

## How a shard runs

1. **Guard first.** The orchestrator fetches the live Spot price per AZ
   (`describe_spot_price_history`), picks the cheapest AZ, and calls
   `guard.may_launch`. PAUSE/HALT → no launch, reason printed, exit 2.
2. **Launch.** One-time Spot with `MaxPrice` = the itype ceiling (AWS can
   never bill above it), IAM instance profile (default `hc-copy-role`),
   300GB gp3 root (delete-on-termination), tags
   `phasec:shard/family/mode`, IMDSv2 required,
   `InstanceInitiatedShutdownBehavior=terminate`. User-data pulls
   `shard_runner.py` + `setup.sh` from `_bootstrap/jv-phasec/executor/`,
   runs setup, runs the runner, writes `runner_exit.json`, and shuts down
   — so a finished instance self-terminates even if the orchestrator dies.
3. **On-instance.** `setup.sh` builds the venv (vllm, sentence-transformers,
   boto3), restores the model from the snapshot volume if attached, else
   downloads `openai/gpt-oss-120b` (~20min). The runner then works in
   batches of `--batch-records` (default 1000): each batch becomes
   `outputs/part-NNNNN.jsonl` (or `embeddings/part-*.jsonl`), uploaded
   before the next batch starts, with `progress.json` + `heartbeat.json`
   refreshed per batch.
4. **Interruption.** The runner polls IMDS `spot/instance-action` every 5s
   (IMDSv2). On notice it finishes the current batch upload, writes
   `INTERRUPTED.json`, exits 3. The orchestrator records the partial
   spend, relaunches, and the new runner **resumes**: ids already in part
   files are skipped, part numbering continues — an interruption loses at
   most the batch in flight. Up to `--max-relaunches` (default 5).
5. **Completion.** Runner writes `DONE.json` (records/tokens/truncations/
   tok-s). Orchestrator computes hours × realized Spot price
   (`describe_spot_price_history` average over the instance lifetime;
   falls back to launch price, labelled `price_source`), appends the
   ledger row, terminates the instance, flips the manifest stage to done.
6. **Stuck.** No heartbeat for `--stuck-min` (default 30) → terminate +
   relaunch **once**; a second stuck marks the shard failed. Setup writes
   heartbeats at milestones so a healthy ~25min setup never trips this.

Prompt fidelity: the system prompt and user format are the Phase B gates'
`MERGED_SYSTEM` / `record_user()` **byte-for-byte**
(`Document: {title}\n\nc1:\n{text}\n\n…`), `max_tokens=4096`,
temperature 0, `reasoning_effort=low` (medium only for SC, enforced by
the orchestrator). `--group 8` applies the gates' `merged_system_group8`
widening. Do not edit the prompt without re-running the gates.

## Guard behavior

| Condition | Decision |
|---|---|
| Halt file present (`_bootstrap/jv-phasec/HALT`) | HALT |
| Cumulative spend ≥ 90% of $6,700 ($6,030) | HALT |
| Family spend ≥ its envelope | HALT |
| Unknown itype / family | HALT (config error) |
| Price > itype ceiling | PAUSE (never chase price) |
| No price data | PAUSE (never launch blind) |
| 8 shards already running | PAUSE |
| Otherwise | LAUNCH |

Spend counts `shard_complete` + `shard_interrupted` + `shard_failed` rows:
interrupted shards burned real hours, so they count against the caps.
Envelopes sum to $6,702 (rounding in the source shares); the global 90%
halt binds first. Envelope transfers are a JISHAN call — the guard never
moves money between families.

```bash
python3 guard.py report                                   # S3 ledger
python3 guard.py --ledger-file spend_ledger.jsonl report  # local ledger
python3 guard.py check g5.12xlarge 2.10 HC 3              # exit 0=LAUNCH, 2=no
```

## Running it

Pre-launch checklist (once per campaign):

```bash
# 1. Upload the on-instance files where user-data expects them:
aws s3 cp shard_runner.py s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-phasec/executor/
aws s3 cp setup.sh        s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-phasec/executor/
# 2. Verify the IAM profile exists and can read/write the bucket + SSM:
aws iam get-instance-profile --instance-profile-name hc-copy-role
# 3. Confirm Spot G/VT quota in ap-south-1 covers 8x g5.12xlarge (48 vCPU each).
# 4. Dry-run the plan (no AWS calls):
python3 orchestrator.py --family HC --shard-id shard-0001 --mode extract --dry-run
```

Then:

```bash
# One shard:
python3 orchestrator.py --family HC --shard-id shard-0001 --mode extract
# Everything pending in a family (8-way parallel):
python3 orchestrator.py --family HC --all-pending --mode extract
python3 orchestrator.py --family SC --all-pending --mode extract --reasoning-effort medium
python3 orchestrator.py --family HC --all-pending --mode embed
```

Exit codes: `0` all done · `2` guard/manifest refusal · `3` shard failures ·
`4` usage/config error. A shard whose stage is already `done` is refused;
`running` is refused without `--force` (another orchestrator may own it).
`--retry-failed` lets `--all-pending` pick up failed shards.

## How to stop

- **Stop new launches, let running shards finish:** create the halt file —
  `aws s3 cp - s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-phasec/HALT <<< halt`
  (local mode: a `HALT` file next to the ledger). Remove it to resume.
- **Stop everything now:** terminate by tag —
  `aws ec2 describe-instances --filters Name=tag-key,Values=phasec:shard Name=instance-state-name,Values=pending,running`
  then `aws ec2 terminate-instances --instance-ids …`. Finished part files
  survive in S3; a later orchestrator run resumes from them.
- **Orchestrator crash mid-shard:** instances finish their shard and
  self-terminate (user-data shutdown), but that attempt's spend/manifest
  update is missing. Reconcile: check the shard's `DONE.json`, get the
  instance's launch/terminate times from the EC2 console, append the row
  with `guard.record_spend(...)`, flip the manifest stage. Then rerun.

## Cost model

Per attempt: `cost = instance_hours × realized_price`. Hours run from
launch to outcome detection and **include setup** (~5min pip + ~20min
model download without a snapshot). At the g5.12xlarge ceiling the
$6,700 cap buys ≈2,680 instance-hours ($2.50/h); at a typical $2.10/h,
≈3,190. With `--model-snapshot`, setup drops to ~5min, saving roughly
$0.55–0.65 per launch at ceiling prices — worth it beyond a handful of
shards. Throughput (records/hour) comes from the G8 gate measurements;
projected family cost = `records / records_per_hour × price + launches ×
setup_hours × price`. The ledger is the ground truth: `guard.py report`
shows burn against caps and envelopes at any moment.

## Dry-run / offline development

No AWS, GPU, or network needed:

```bash
# Plan only (prints every would-be AWS call; imports no boto3):
python3 orchestrator.py --family HC --shard-id shard-0001 --mode extract \
    --dry-run --price-override 2.10

# Full local loop: shards under DIR/{family}/{shard_id}/, runner = stub
# subprocess. --simulated-hours makes spend math visible in seconds.
python3 orchestrator.py --family HC --shard-id shard-0001 --mode extract \
    --local ./phasec-local --poll-s 1 --simulated-hours 1.5
python3 orchestrator.py --family HC --shard-id shard-0001 --mode extract \
    --local ./phasec-local --poll-s 1 --stub-interrupt-first   # relaunch demo

# Runner alone, local + stub:
python3 shard_runner.py --local ./phasec-local/HC/shard-0001 \
    --mode extract --stub --batch-records 100

# Tests (CI: pip install boto3 pytest && python -m pytest -q):
python3 -m unittest discover -s tests -v
```

## Known assumptions — confirm before first live launch

1. **IAM profile `hc-copy-role`** (default of `--iam-profile`) exists with
   S3 read/write on `indian-tribunal-judgments-lex-149` + SSM. The g8
   toolkit shipped an empty profile; this executor always sets one, but
   the name is inherited from repo convention — verify with
   `aws iam get-instance-profile` and override if a dedicated
   `phasec-runner-role` is preferred. The role needs **no** EC2 terminate
   permission (shutdown-behavior handles self-termination).
2. **Subnet:** default VPC with a default (public) subnet per AZ;
   `--subnet-id` overrides (and pins the AZ + its price). Public IP is
   associated so HF/S3 egress works without NAT.
3. **AMI:** latest Amazon Deep Learning OSS Nvidia Driver AMI (PyTorch,
   Ubuntu 22.04) unless `--ami-id`. User-data assumes the AWS CLI v2 that
   ships on that AMI.
4. **Model snapshot:** `--model-snapshot snap-…` attaches the volume as
   `/dev/sdf`; setup mounts it read-only and bind-mounts the model dir.
   The snapshot's filesystem must hold `config.json` at its root or under
   `gpt-oss-120b/`. Create it once from a warmed instance's model volume.
   Default (no snapshot) downloads ~63GB per launch.
5. **Manifest shape:** executor reads/writes
   `{"stages": {"extract": {"state": …}}}` and tolerates bare-string
   stages / top-level stage keys, preserving the existing shape on write.
   Confirm against phasec-bin's final schema.
6. **Family key `Trib`** (not `Tribunals`) in S3 paths and envelopes, per
   the shared contracts; `Tribunals` is accepted as a CLI alias.
7. **Single orchestrator** per campaign: ledger appends are ETag-guarded
   in S3 and serialized in-process, but two orchestrators racing one
   ledger/manifest set is not a supported topology.
8. **Batch heartbeat cadence:** heartbeats land per batch. With
   `--batch-records 1000` a batch should take minutes; if a future model
   config makes batches approach `--stuck-min`, lower `--batch-records`
   or raise `--stuck-min`.
9. **Embed failures:** a text that fails to encode individually is counted
   in `DONE.json.errors` and left out of the parts (no error-row shape
   exists for embeddings). The apply driver must reconcile
   `texts.jsonl` ids vs merged embeddings and requeue the gap. Extract
   error rows *do* exist and count as done for resume (poison-record
   protection); requeue them via the apply driver if desired.

## g8 toolkit defects fixed here

| g8 defect | Fix |
|---|---|
| Empty `IamInstanceProfile` (SSM would fail) | Always set (`--iam-profile`, default `hc-copy-role`); launch-spec test asserts non-empty |
| `g6e.12xlarge` hardcoded, $5 ceiling blocks at ~$7 market | Default `g5.12xlarge` @ $2.50; ceilings per itype; cheapest-AZ selection |
| No `MaxPrice` on the Spot request | `MaxPrice` = ceiling on every launch |
| No output checkpointing (interruption = total loss) | Per-batch part files + resume skip-set; interruption loses ≤1 batch |
| No auto-terminate | Orchestrator terminates on every outcome + user-data `shutdown -h now` with shutdown-behavior=terminate |
| `--model` default = HF id | `--model-dir /opt/phasec/gpt-oss-120b` (local dir; runner refuses a missing dir) |
| `max_tokens` default 2048 in an early draft | 4096 everywhere (gates `MAX_TOKENS`); runner warns on deviation |
| User format `[cN]\n<text>` | Gates format `Document: {title}\n\ncN:\n<text>\n\n`, byte-for-byte tested |
