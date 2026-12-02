# Phase C runbook — corpus-scale Batch inference (Spot vLLM route)

Programme: 100% gpt-oss-120b, one merged record per N sequential chunks
(Appendix A prompt) over 22.87M docs. Group size N is set by the
re-gate arm that launches (group-2 / group-3 / trimmed group-5; the
group-5 basis is 33.83M records). Hard caps (JISHAN, 2026-12-02
13:43 IST — quality-first on Spot): **inference ≤ $9,000 · all-in
≤ $10,800**, enforced mechanically by the budget guard (see "Guard
behavior"). Sequence: **SC → Acts → Tribunals → HC**, each family
reconciled before the next launches.

State lives in S3 `indian-tribunal-judgments-lex-149` under
`_bootstrap/jv-phasec/` (plans, shard manifests, records, outputs,
embeddings, spend ledger, burn-down). Every stage is resumable:
re-running a stage skips completed work and never re-pays for it.

## Prerequisites (once)

1. **Re-gate arm selected** with measured numbers written to
   `gate_measurements.json` (input/output token means + p95, F1 vs
   baseline, fallback rate, truncation count). G8 (group-5) missed:
   entity recall 0.216, fallback 5.4% pre-repair (1.4% post-repair),
   mean output 994.7 tokens, zero truncation. Selection rule
   (JISHAN, 2026-12-02): launch the arm with the best F1/recall
   whose measured projection fits the $9,000 cap, with fallback
   ≤3% post-repair and zero truncation at 4096. `phasec plan`
   refuses (exit 2) if the projection breaches caps — with the
   placeholder measurements it prints a loud warning; never launch
   on placeholder numbers.
2. **Spot G/VT quota**: ap-south-1 effective 64 vCPUs (1×
   g5.12xlarge) with the 384-vCPU request `866d96b7…` CASE_OPENED;
   us-east-1 effective 0 with the 384-vCPU request `b57689d6…`
   PENDING (both checked 2026-12-02). Cross-region Spot is approved
   (JISHAN, 2026-12-02): ap-south-1 first, us-east-1 fallback, each
   region gated by its own $2.50/h g5.12xlarge ceiling. The fleet
   fills quota in both regions (8× g5.12xlarge target, more if
   quota allows); SC can start on the single ap-south-1 seat while
   the 384 requests are pending. (The old request `0055516dd…`
   closed 2026-11-24 without moving quota — do not cite it.)
3. **IAM**: instance profile `hc-copy-role` (SSM + S3 RW on the
   corpus buckets) — confirm, or pass `--iam-profile`.
4. **Server apply endpoint enabled**: `LEGAL_RAG_PHASEC_APPLY=1` on
   the backend + admin token for the apply driver. Verify with a
   one-doc smoke before the SC family.
5. **Executor upload**: `shard_runner.py` + `setup.sh` in
   `s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-phasec/executor/`
   (commands in `tools/phasec/executor/README.md`).
6. Optional: model EBS snapshot (`--model-snapshot`) to skip the
   ~20 min HF download per instance.

## Launch sequence (per family, in order)

All commands run from the repo root on an operator box with AWS
credentials for account 149471546115. `$FAM` ∈ SC, Acts, Trib, HC.

```bash
# 0. Plan (once for all families; writes plans + manifests, prints
#    per-family guard verdicts; exit 2 = REFUSED, stop and report).
#    --price is the launch region's current Spot price — re-pull at
#    launch (2026-12-02 check: ap-south-1b $2.13/h, us-east-1f
#    $1.43/h; ceiling $2.50/h):
phasec plan --queue-dir <dir-with-jv_ingest_queue_*.json> --s3 \
  --gate-measurements gate_measurements.json --price 2.13

# 1. Build records for every shard of the family (chunk/strip/
#    dedupe/group; OCR-needed docs queue per shard). Shard ids come
#    from the plan JSON written by `phasec plan`
#    (_bootstrap/jv-phasec/plan/{family}.json):
SHARDS=$(aws s3 cp s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-phasec/plan/$FAM.json - \
  | python3 -c "import json,sys; print(' '.join(s['shard_id'] for s in json.load(sys.stdin)))")
for shard in $SHARDS; do
  phasec build-records --shard $shard --s3 --store-bucket indian-tribunal-judgments-lex-149
done

# 2. OCR stage for shards with queued docs, then fold texts back in
python3 tools/phasec/executor/orchestrator.py --family $FAM --mode ocr --all-pending
for shard in <shards-with-ocr>; do
  phasec build-records --shard $shard --s3 ... --ocr-texts <ocr_texts.jsonl>
done

# 3. Extract (Spot vLLM fleet; guard-checked per launch)
python3 tools/phasec/executor/orchestrator.py --family $FAM --mode extract --all-pending

# 4. Embed (chunk + child texts; aux #kw texts after first apply pass)
python3 tools/phasec/executor/orchestrator.py --family $FAM --mode embed --all-pending

# 5. Apply per shard (loops internally: fallback rounds + aux embed)
for shard in $SHARDS; do
  phasec apply --shard $shard --s3 ... --server-url https://jurisvault.ai --admin-token $TOKEN
done
#    If apply reports NeedsFallback: run orchestrator --mode extract
#    on fallback_records (executor picks them up), then re-apply.
#    If NeedsAuxEmbed: orchestrator --mode embed, then re-apply.

# 6. Reconcile the family (must pass before the next family launches)
for shard in $SHARDS; do phasec reconcile --shard $shard --s3 ...; done
phasec guard-report --s3   # burn-down vs caps + envelopes
```

Group ladder: smaller groups buy recall at more records (decode
volume per chunk is roughly flat, so Spot cost rises only modestly
from group-5 to group-3). Re-plan + rebuild records with
`--group <launch arm>` **before** extract; the prompt narrows
mechanically and the scorer hook re-validates F1 on a sampled
shard. Group-8 (fewer, wider records) is the cost lever only if a
future gate shows output tokens running hot — it is not the
quality direction and needs its own gate numbers before use.

## Guard behavior (plan §8, mechanical)

- **Launch gate**: `phasec plan` projects family + total + all-in
  cost from gate-measured tokens; projection over envelope/cap →
  REFUSE (exit 2), no shards launch.
- **90% halt**: cumulative inference spend ≥ $8,100 (90% of $9,000)
  or all-in spend ≥ $9,720 → no new shard launches, report issued.
  Never spends past 100%.
- **Price ceiling**: g5.12xlarge ≤ $2.50/h per region (MaxPrice on
  the Spot request + pre-launch check). Above ceiling that region
  pauses and the orchestrator falls to the next region — it never
  chases price.
- **Envelopes**: SC $99 · Acts $405 · Trib $1,989 · HC $6,507
  (extract spend only; embed/OCR spend counts against all-in lines
  $116/$915). Envelope breach halts the programme for JISHAN's call;
  envelopes never auto-transfer.
- **No idle burn**: instances auto-terminate on shard completion
  (shutdown-behavior + orchestrator terminate); fleet width fills
  available Spot quota in both regions (8× g5.12xlarge target).
- **Daily burn-down**: `phasec guard-report` (markdown; cron it
  daily during the programme) — spent vs caps, per-family records
  done vs estimated, halt status.

## How to stop

- **Pause launches**: write the halt file
  (`s3://…/_bootstrap/jv-phasec/HALT`) — guard returns HALT for every
  new launch; running shards finish their current batch and stop.
- **Stop everything now**: terminate instances tagged
  `phasec:*` (orchestrator does this on SIGINT; or
  `aws ec2 terminate-instances` by tag). Partial outputs are
  checkpointed in S3 part files; relaunching resumes without
  re-paying.
- **Abort a family**: halt file + terminate; shard manifests keep
  exact per-record accounting, so a later restart reconciles from
  the same state.

## Failure handling

- **Spot interruption**: runner flushes current part file, writes
  INTERRUPTED; orchestrator records partial spend and relaunches
  (guard re-check), resuming from part files. Max 5 relaunches.
- **Malformed outputs**: local JSON repair + truncation salvage
  first; unresolved chunks go to single-chunk fallback records
  (≤2 rounds); still failing → failed ledger with reason, doc not
  stored (never partial-store).
- **Reconciliation mismatch**: `phasec reconcile` exits non-zero
  with the diff; the family does not advance until identities hold:
  records executed = stored + fallback-resolved + failed;
  docs in = stored + failed + OCR-pending.
- **Server apply errors**: per-doc failure ledgered, shard
  continues; re-running apply skips applied docs (idempotent).

## Data-integrity guarantees

- No dummy data: Spot route has no padding; the Bedrock slot-in
  (future) reuses the production pad guards (pads discarded before
  apply, proven by test).
- Every stored chunk traces chunk → doc → `source_uri`
  (s3://bucket/key); shard manifests carry bucket+key+doc_id per
  record; DocMeta records shard/model/prompt-version.
- Corpus docs are system-owned (`s3://` source) and never appear
  in any Vault; per-document cascading delete removes chunks,
  vectors, graph provenance, and manifest rows.

## Dry run (no spend)

```bash
phasec-bin/target/debug/phasec dry-run --local-dir /tmp/phasec-dryrun
```

Golden-set rehearsal: stub extract/embed/OCR through the real
apply/reconcile code; proves resume, guard halt, reconciliation
identities, and the F1 scorer hook. Report lands in
`/tmp/phasec-dryrun/dry_run_report.md`.

## Bedrock Batch fallback route (JISHAN 2026-12-02 15:31 IST)

Insurance if Spot proves impossible. Trigger: Spot G/VT quota denied in
both regions, OR no Spot capacity in either region after 24h of widened
hunt from 2026-12-02 15:31 IST (check scheduled 2026-12-03 15:30 IST,
cron `bedrock-fallback-trigger-check`; report immediately on a quota
denial). At trigger: JISHAN re-enables Bedrock model access (console,
~2 min), then gates phase=all + Bedrock launch.

Backend: `orchestrator.py --backend bedrock --bedrock-role-arn <LEGAL_RAG_BATCH_ROLE_ARN>`
(same shard contracts: records.jsonl -> outputs/part-*.jsonl + markers;
jobs <=100k records / <=1GB input; per-job checkpoint part files;
zero-success job fails the shard). Guard: per-token accounting
(Batch $0.075/$0.30 per 1M in/out), bedrock cap $12,000 default
(--bedrock-cap-usd, set from re-gate numbers at trigger), family
envelopes = cap x Spot shares, projection must fit before submit.
Cost framing: group-5 trimmed <=700 tok $12,580; group-5 @994.7
~$15.5k; group-3 ~$16.8k; hybrid Bedrock SC+Acts+Trib ~$4,650 +
Spot HC ~$5,100 = ~$9,750. Grouping/trimmed decided by re-gate arms
(--group N --trimmed work on both routes).

### Bedrock launch sequence (per family)

`~/workspace/tools/g8_spot_vllm/launch_bedrock.sh <group> <trimmed> <gm.json> <FAM>`
runs: `phasec plan --route bedrock` (token-priced gate vs
$12,600/$14,400) -> build-records --group -> orchestrator
`--backend bedrock --bedrock-max-jobs 100` -> embed -> apply ->
reconcile -> guard-report --route bedrock. Prerequisites: ladder
arm selected (gm.json from ladder metrics), backend apply endpoint
enabled (LEGAL_RAG_PHASEC_APPLY=1 + admin token; rides the launch
push window with fff5702). Embed/OCR stages still run on GPU
(Spot embed shards under the $116 line, or backend sidecar);
extract is Bedrock-only. Hybrid grouping per family is allowed
(re-plan + rebuild records per family group; gm.json per arm).
