# Bedrock gpt-oss-120b as the Juris Vault AI LLM

Branch `bedrock-gpt-oss-120b`. The pipeline LLM (document augment +
graph extraction, and prod question-answering) moves from Cloudflare
Workers AI Llama 3.3 70B to **gpt-oss-120b on AWS Bedrock** in
`ap-south-1` (Mumbai), model id `openai.gpt-oss-120b-1:0`. Embeddings
stay on the local bge-m3 sidecar; chunking is unchanged.

## Why this shape

- **OpenAI-compatible endpoint + SigV4, not `aws-sdk-bedrock-runtime`.**
  The Bedrock service crates are not fetchable from this build
  environment (crates.io index returns 403 / crate not found), while
  `aws-config`, `aws-sigv4`, `aws-sdk-s3` and `aws-credential-types`
  are already cached. The Bedrock OpenAI-compatible endpoint
  (`https://bedrock-runtime.ap-south-1.amazonaws.com/openai/v1`)
  speaks the exact chat-completions shape the pipeline already uses,
  so the client is a thin signed HTTP client instead of a new SDK
  surface.
- **Structured output** comes from `response_format: {"type":
  "json_object"}` on the same endpoint (`complete_json()` in the
  `LlmClient` trait), used by graph extraction and the augment call.
- **Batch Inference for the bulk ingest**, not the live per-call
  path: the same prompts are submitted as a
  `CreateModelInvocationJob` with S3 JSONL input/output, polled to a
  terminal status, and applied back through the same parsing + store
  mapping as the live path. Batch is 50% off on-demand.
- **Reasoning effort**: gpt-oss bills reasoning as output tokens, so
  ingest batch calls default to **low** reasoning effort; prod QA
  defaults to medium and can be raised.

## Configuration (env vars)

| Variable | Default | Meaning |
| --- | --- | --- |
| `LEGAL_RAG_LLM_PROVIDER` | `openai` | `openai` (Cloudflare-compatible endpoint, unchanged) or `bedrock` |
| `LEGAL_RAG_LLM_MODEL` | `openai.gpt-oss-120b-1:0` | Bedrock model id (`openai.gpt-oss-120b-1:0`); for the OpenAI path, the model name the endpoint serves |
| `LEGAL_RAG_AWS_REGION` | `ap-south-1` | Bedrock region for both the live client and batch |
| `LEGAL_RAG_LLM_REASONING_EFFORT` | `medium` | `low` / `medium` / `high`; batch ingest overrides to `low` via `BedrockBatchConfig` |
| `LEGAL_RAG_LLM_URL` | (Cloudflare URL) | OpenAI-compatible endpoint URL — used only when the provider is `openai` |
| `LEGAL_RAG_LLM_API_KEY` | — | Key for the OpenAI-compatible endpoint — used only when the provider is `openai` |

Batch config (`BedrockBatchConfig`, built from `Config::from_env`
via the fields above plus the S3 settings below):

| Field / env | Default | Meaning |
| --- | --- | --- |
| `batch_input_bucket` / `batch_output_bucket` | same bucket as the corpus (`LEGAL_RAG_S3_BUCKET`, `indian-tribunal-judgments-lex-149`) | S3 buckets for batch JSONL in/out. A dedicated bucket is recommended so a batch run can never collide with corpus keys |
| `batch_input_prefix` | `bedrock-batch/in/` | Input objects land at `{prefix}{job-name}.jsonl` |
| `batch_output_prefix` | `bedrock-batch/out/` | Outputs land under `{prefix}{job-name}/` |
| `batch_role_arn` | — | IAM role Bedrock assumes to read input / write output |
| `batch_job_name_prefix` | `jv-ingest` | Job names are `{prefix}-{run-suffix}` |
| `batch_max_tokens` | `2000` | `maxTokens` per record |
| `batch_temperature` | `0.1` | Per-record temperature |
| `batch_reasoning_effort` | `low` | Reasoning effort for ingest batch calls |

The live client reads credentials from the default AWS chain
(environment variables, `~/.aws/credentials`, or the EC2 instance
role). No credential is stored in the repo or in `.env` beyond the
standard AWS variables.

## IAM permissions needed (backend instance role)

Attach to the role the backend box runs with (or the role named in
`batch_role_arn` for batch). Minimum:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "bedrock:InvokeModel"
      ],
      "Resource": "arn:aws:bedrock:ap-south-1::foundation-model/openai.gpt-oss-120b-1:0"
    },
    {
      "Effect": "Allow",
      "Action": [
        "bedrock:CreateModelInvocationJob",
        "bedrock:GetModelInvocationJob",
        "bedrock:ListModelInvocationJobs",
        "bedrock:StopModelInvocationJob"
      ],
      "Resource": "*"
    },
    {
      "Effect": "Allow",
      "Action": ["iam:PassRole"],
      "Resource": "<batch role ARN>"
    },
    {
      "Effect": "Allow",
      "Action": ["s3:GetObject", "s3:PutObject", "s3:ListBucket"],
      "Resource": [
        "arn:aws:s3:::<batch-input-bucket>",
        "arn:aws:s3:::<batch-input-bucket>/bedrock-batch/*",
        "arn:aws:s3:::<batch-output-bucket>",
        "arn:aws:s3:::<batch-output-bucket>/bedrock-batch/*"
      ]
    }
  ]
}
```

The **batch execution role** (the role Bedrock assumes, `batch_role_arn`)
needs the same S3 read/write on the two batch prefixes plus a trust
policy allowing `bedrock.amazonaws.com` to assume it:

```json
{
  "Version": "2012-10-17",
  "Statement": [{
    "Effect": "Allow",
    "Principal": { "Service": "bedrock.amazonaws.com" },
    "Action": "sts:AssumeRole"
  }]
}
```

Notes:

- `bedrock:InvokeModel` on the foundation-model ARN covers the live
  path (OpenAI-compatible endpoint). Batch jobs do not need a
  separate `InvokeModel` grant on the job ARN — the batch role's
  access is through `CreateModelInvocationJob` + `iam:PassRole`.
- If the same bucket holds the corpus, scope the S3 statements to
  the `bedrock-batch/*` prefixes so a batch bug can never touch
  corpus keys.
- Model access for `openai.gpt-oss-120b-1:0` must be enabled in the
  Bedrock console (Model access) for the account/region, or both the
  live and batch calls fail with an access error.

## Batch flow (bulk ingest)

1. **Build jobs** — `build_batch_jobs(doc_id, chunks)` produces one
   `BatchLlmJob` per document (augment) and one per chunk (graph
   extraction), using the exact prompt builders the live path uses
   (`build_augment_prompt`, `build_extraction_prompt`).
2. **Serialize** — `build_input_jsonl(jobs)` emits one JSON line per
   job: `{"recordId": "<doc-id>-augment" | "<doc-id>-chunk-<n>-graph",
   "modelInput": {Converse-shaped request}}`. The `modelInput` is the
   Bedrock Converse request (`modelId`, `messages`, `system`,
   `inferenceConfig`, `additionalModelRequestFields: {reasoning_effort:
   "low"}`).
3. **Submit** — `BatchClient::run_batch(jobs, job_suffix)` uploads
   the JSONL to `s3://{input_bucket}/{input_prefix}{job_name}.jsonl`,
   calls `CreateModelInvocationJob` (role ARN, input/output S3 URIs,
   model id), then polls `GetModelInvocationJob` every 30 s (up to
   24 h) until a terminal status.
4. **Apply** — on `Completed`, the output JSONL is downloaded from
   `s3://{output_bucket}/{output_prefix}{job_name}/` and parsed by
   `parse_output_jsonl` (Converse-shaped `modelOutput`; per-record
   errors are kept, not dropped). `apply_batch_results` then:
   - graph results → `extraction_to_elements` → `GraphStore::upsert`
     (same mapping as the live path);
   - augment results → `parse_llm_json` → `AugmentItem`s upserted as
     metadata on each chunk's `VectorStore`, and the question texts
     returned so the caller can embed them (the caller does the
     embedding, because a question needs a vector before it is
     searchable).
5. **Report** — `BatchRunReport` counts jobs, completed, failed,
   applied augment/graph jobs, new entities/relations, and augment
   items applied.

Status handling: `InProgress` / `Submitted` / `Validating` poll on;
`Completed` applies; `Failed` / `Expired` / `Stopped` / `PartiallyCompleted`
return an error with the status message (partial outputs are not
silently applied — re-run the job). Unknown statuses are treated as
still running (Bedrock may add new intermediate states).

## Code map

| File | What it adds |
| --- | --- |
| `crates/common/src/config.rs` | `LlmProvider` (`openai` / `bedrock`), `LlmConfig` gains `provider`, `region`, `reasoning_effort`; `BedrockBatchConfig` |
| `crates/rag/src/llm.rs` | Shared `ChatRequest`/`ChatResponse`, `LlmClient::complete_json()` (default delegates to `complete()`); SSE drain + response handling factored out; provider-aware `DynamicLlm` (`new_with_provider`, `set_model` rebuilds a `BedrockLlm` for the bedrock provider) |
| `crates/rag/src/bedrock.rs` | `BedrockLlm`: OpenAI-compatible endpoint + SigV4 (lazy credential chain, expiry-aware refresh), `complete_json()` with `response_format: json_object`, streaming via SSE |
| `crates/rag/src/bedrock_batch.rs` | `build_batch_jobs`, `build_input_jsonl`, `BatchClient` (create/poll/run), `parse_output_jsonl`, `apply_batch_results` |
| `crates/rag/src/graph.rs` | Prompt builders + `parse_extraction` factored out (`pub(crate)`) for batch reuse; `extract_graph_elements` uses `complete_json()` |
| `crates/rag/src/pipeline.rs` | `build_augment_prompt` factored out (`pub(crate)`) for batch reuse |
| `crates/ingest/src/s3.rs` | `S3Source::put()` (batch input JSONL upload) |
| `crates/server/src/main.rs` | Provider switch: builds `BedrockLlm` when `config.llm.provider == Bedrock`; `DynamicLlm::new_with_provider` |

The confidential-vault LLM (`crates/server/src/routes/settings.rs`)
is deliberately untouched — it stays a plain OpenAI-compatible
endpoint and is not provider-switched.

## Live smoke test (run on the backend box `i-0f00732467aa95b9c`)

No live Bedrock call was made from this VM (no AWS credentials).
On the backend box, with the instance role carrying the IAM policy
above and model access enabled:

```bash
# 1. Live path — start the server with the Bedrock provider and ask
#    one question through the normal API (e.g. POST /api/ask or the
#    chat endpoint). It must answer; check the server log for the
#    Bedrock model id, not the Cloudflare URL.
LEGAL_RAG_LLM_PROVIDER=bedrock \
LEGAL_RAG_AWS_REGION=ap-south-1 \
LEGAL_RAG_LLM_MODEL=openai.gpt-oss-120b-1:0 \
LEGAL_RAG_LLM_REASONING_EFFORT=low \
  cargo run -p legal-rag-server

# 2. Structured output — the graph-extraction call must return JSON.
#    Ingest one small document and confirm entities/relations appear
#    in the graph (same check as the Cloudflare path).

# 3. Batch — submit a 1-document batch job and confirm it completes
#    and applies (job name jv-ingest-<suffix>, inputs under
#    bedrock-batch/in/, outputs under bedrock-batch/out/).

# 4. Admin swap — POST /api/settings/llm with a Bedrock model id and
#    confirm the server keeps answering (DynamicLlm rebuild path).
```

Expected failure modes and what they mean:

- `AccessDeniedException` / 403 on the live call → the instance
  role lacks `bedrock:InvokeModel` on the model ARN, or model access
  is not enabled in the Bedrock console.
- `ValidationException: ... model ... not found` → wrong model id or
  wrong region (the id is region-scoped; `openai.gpt-oss-120b-1:0`
  in `ap-south-1`).
- Batch job stuck in `Validating` then `Failed` → the batch role
  cannot read the input S3 URI (check the role ARN + S3 policy), or
  the input JSONL is malformed (check the uploaded object).
- `ExpiredCredential` / signing errors → the instance-role
  credential chain is not refreshing (check the metadata endpoint /
  `AWS_CONTAINER_CREDENTIALS_*` on the box).

## Rollback

Set `LEGAL_RAG_LLM_PROVIDER=openai` (or unset it) and restart the
server — the Cloudflare path is unchanged and needs no code change.
Batch jobs already submitted keep running on Bedrock; their outputs
are inert files under `bedrock-batch/out/` until `apply_batch_results`
is run.
