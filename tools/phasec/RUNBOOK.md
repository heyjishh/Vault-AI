# Phase C runbook — corpus-scale Batch inference (Spot vLLM route)

Programme: 100% gpt-oss-120b, one merged record per 5 sequential chunks
(Appendix A prompt), 33.83M records over 22.87M docs. Hard caps:
**inference ≤ $6,700 · all-in ≤ $8,500**, enforced mechanically by the
budget guard (see "Guard behavior"). Sequence: **SC → Acts →
Tribunals → HC**, each family reconciled before the next launches.

State lives in S3 `indian-tribunal-judgments-lex-149` under
`_bootstrap/jv-phasec/` (plans, shard manifests, records, outputs,
embeddings, spend ledger, burn-down). Every stage is resumable:
re-running a stage skips completed work and never re-pays for it.

## Prerequisites (once)

1. **Phase B gates passed** with measured numbers written to
   `gate_measurements.json` (input/output token means + p95, F1 vs
   baseline, fallback rate, truncation count). Launch bars: F1 within
   2 points of baseline, fallback ≤3%, zero truncation at 4096.
   `phasec plan` refuses (exit 2) if the projection breaches caps —
   with the placeholder measurements it prints a loud warning; never
   launch on placeholder numbers.
2. **Spot G/VT quota** in ap-south-1 approved for 8× g5.12xlarge
   (request 0055516dd3844d6994c34cd4a90d8ac1eTP9pmck). If quota
   blocks, the orchestrator reports it — never silently switch
   region/account.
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
#    per-family guard verdicts; exit 2 = REFUSED, stop and report)
phasec plan --queue-dir <dir-with-jv_ingest_queue_*.json> --s3 \
  --gate-measurements gate_measurements.json --price 2.03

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

Group-8 lever (only if gate-measured output tokens run hot):
re-plan + rebuild records with `--group 8` **before** extract; the
prompt widens mechanically and the scorer hook re-validates F1 on a
sampled shard.

## Guard behavior (plan §8, mechanical)

- **Launch gate**: `phasec plan` projects family + total + all-in
  cost from gate-measured tokens; projection over envelope/cap →
  REFUSE (exit 2), no shards launch.
- **90% halt**: cumulative inference spend ≥ $6,030 (90% of $6,700)
  or all-in spend ≥ $7,650 → no new shard launches, report issued.
  Never spends past 100%.
- **Price ceiling**: g5.12xlarge ≤ $2.50/h (MaxPrice on the Spot
  request + pre-launch check). Above ceiling the fleet pauses and
  reports — it never chases price.
- **Envelopes**: SC $75 · Acts $303 · Trib $1,480 · HC $4,844
  (extract spend only; embed/OCR spend counts against all-in lines
  $116/$915). Envelope breach halts the programme for JISHAN's call;
  envelopes never auto-transfer.
- **No idle burn**: instances auto-terminate on shard completion
  (shutdown-behavior + orchestrator terminate); max 8 concurrent.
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
