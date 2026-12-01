//! One-document Bedrock Batch Inference smoke test (verification harness only).
//!
//! Builds the augment + graph jobs for a single small document, submits
//! them as one `CreateModelInvocationJob`, polls to completion, prints the
//! parsed outputs, and applies them to an in-memory graph through the same
//! mapping the live path uses. Exits non-zero unless the job completes and
//! at least the augment output applies.
//!
//! Env: LEGAL_RAG_S3_BUCKET / LEGAL_RAG_S3_REGION (corpus bucket, also the
//! batch in/out bucket by default), LEGAL_RAG_BATCH_ROLE_ARN (required),
//! LEGAL_RAG_AWS_REGION (default ap-south-1). Credentials come from the
//! default AWS chain (instance role on the backend box).
use legal_rag_common::Config;
use legal_rag_ingest::s3::S3Source;
use legal_rag_rag::bedrock_batch::{apply_batch_results, build_batch_jobs, BatchClient};
use legal_rag_rag::graph::InMemoryGraphStore;
use legal_rag_rag::vector_store::ChunkRecord;

#[tokio::main]
async fn main() {
    let cfg_all = Config::from_env().expect("config from env");
    let s3cfg = cfg_all.s3.clone().expect("S3 configured in env");
    let bucket = s3cfg.bucket.clone();
    let region = s3cfg.region.clone();
    let cfg = cfg_all.batch.clone();
    println!("model={} region={} role={:?}", cfg.model_id, cfg.region, cfg.role_arn);
    println!(
        "input s3://{}/{} output s3://{}/{}",
        cfg.input_bucket, cfg.input_prefix, cfg.output_bucket, cfg.output_prefix
    );
    let s3 = S3Source::connect(&bucket, &region)
        .await
        .expect("S3 connect");
    let client = BatchClient::new(&cfg, s3).expect("BatchClient::new");

    // One small document, two chunks of real legal text (SAT appeal order).
    let chunks = vec![
        ChunkRecord {
            id: "smoke-c0".into(),
            doc_id: "smoke-1".into(),
            ordinal: 0,
            text: "T.J. Stock Broking Services Pvt. Ltd. filed Appeal No. 34 of 2002 \
                before the Securities Appellate Tribunal, Mumbai, against an order \
                of the Securities and Exchange Board of India imposing a penalty of \
                Rs. 16,00,002 for failure to maintain the required net worth."
                .into(),
            embedding: vec![],
            metadata: Default::default(),
        },
        ChunkRecord {
            id: "smoke-c1".into(),
            doc_id: "smoke-1".into(),
            ordinal: 1,
            text: "The Tribunal held that the penalty was disproportionate to the \
                violation. The appeal was allowed in part and the penalty was reduced \
                to Rs. 5,00,000. Costs were ordered to follow the event."
                .into(),
            embedding: vec![],
            metadata: Default::default(),
        },
    ];
    let mut records = chunks.clone();
    let jobs = build_batch_jobs("smoke-1", Some("SAT appeal order (smoke test)"), &chunks);
    println!("jobs built: {}", jobs.len());
    let suffix = format!("smoke-{}", chrono_lite_now());
    let report = client
        .run_batch(&jobs, &suffix)
        .await
        .expect("run_batch");
    println!("job_arn={}", report.job_arn);
    println!("status={} submitted={} succeeded={} failed={}", report.status, report.submitted, report.succeeded, report.failed);
    println!("input_tokens={} output_tokens={}", report.input_tokens, report.output_tokens);
    for o in &report.outputs {
        let txt = o.text.as_deref().unwrap_or("<no text>");
        let head: String = txt.chars().take(200).collect();
        println!("output record={} error={:?} text-head={}", o.record_id, o.error, head);
    }
    let graph = InMemoryGraphStore::new();
    let apply = apply_batch_results(&graph, &mut records, &jobs, &report.outputs)
        .await
        .expect("apply_batch_results");
    println!(
        "apply: augment_applied={} augment_failed={} graph_applied_chunks={} graph_failed_chunks={} entities={} relations={} aux_texts={:?}",
        apply.augment_applied,
        apply.augment_failed,
        apply.graph_applied_chunks,
        apply.graph_failed_chunks,
        apply.entities,
        apply.relations,
        apply.aux_texts,
    );
    println!("apply report: entities={} relations={}", apply.entities, apply.relations);
    if report.failed > 0 || apply.augment_applied == 0 {
        eprintln!("SMOKE-FAIL: batch had failures or nothing applied");
        std::process::exit(2);
    }
    println!("SMOKE-OK");
}

/// Seconds since epoch, no extra dependency.
fn chrono_lite_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
