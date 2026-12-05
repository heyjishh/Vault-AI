//! Phase C corpus runner CLI.
//!
//! Subcommands:
//!   plan          — shard planning + launch-gate verdicts (piece A)
//!   build-records — shard scope -> chunks/records/texts (piece B)
//!   apply         — parse outputs, fallback rounds, store docs (piece B)
//!   reconcile     — recompute shard accounting, assert identities (piece B)
//!   guard-report  — budget burn-down + launch verdicts (piece A)
//!   dry-run       — not yet implemented (piece B/integration);
//!                   `plan --local-dir <dir>` is the local planning dry run
//!
//! Exit codes: 0 ok · 1 error · 2 plan launch-gate REFUSED ·
//! 3 not implemented. All state goes through PhasecStore
//! (--local-dir for local runs, --s3 for the state bucket).

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use legal_rag_ingest::s3::S3Source;

use phasec::apply::{apply_shard, ApplyConfig, ApplyOutcome};
use phasec::contracts::{self, plan_key, Family, GateMeasurements, Scope, ShardManifest, ShardPlan};
use phasec::guard::{self, LaunchDecision};
use phasec::manifest::{
    contracts_reconciliation, list_manifests, load_manifest_opt, mark_done, new_manifest,
    save_manifest,
};
use phasec::planner;
use phasec::reconcile;
use phasec::records::{build_shard_records, BuildConfig, DocSource, LocalDocSource, S3DocSource};
use phasec::store::{LocalStore, PhasecStore, S3Store};

/// Default S3 bucket for Phase C state (plans/manifests/ledger)
/// when --s3 is given without --store-bucket. Matches the gates
/// REPORT_BUCKET precedent; state lives under _bootstrap/jv-phasec/.
const DEFAULT_STORE_BUCKET: &str = "indian-tribunal-judgments-lex-149";

struct Args {
    flags: HashMap<String, String>,
    switches: Vec<String>,
}

impl Args {
    fn parse(rest: &[String]) -> Args {
        let mut flags = HashMap::new();
        let mut switches = Vec::new();
        let mut i = 0;
        while i < rest.len() {
            let a = &rest[i];
            if let Some(name) = a.strip_prefix("--") {
                if i + 1 < rest.len() && !rest[i + 1].starts_with("--") {
                    flags.insert(name.to_string(), rest[i + 1].clone());
                    i += 2;
                } else {
                    switches.push(name.to_string());
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        Args { flags, switches }
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(|s| s.as_str())
    }

    fn require(&self, name: &str) -> Result<&str> {
        self.get(name).with_context(|| format!("--{name} is required"))
    }

    fn has(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name) || self.flags.contains_key(name)
    }

    fn usize_or(&self, name: &str, default: usize) -> usize {
        self.get(name).and_then(|v| v.parse().ok()).unwrap_or(default)
    }

    fn f64_or(&self, name: &str, default: f64) -> Result<f64> {
        match self.get(name) {
            None => Ok(default),
            Some(v) => v.parse().with_context(|| format!("--{name} must be a number, got {v}")),
        }
    }
}

/// Build the store + doc source for the requested mode (stage
/// subcommands).
async fn open_store_and_source(
    args: &Args,
) -> Result<(Box<dyn PhasecStore>, Box<dyn DocSource>)> {
    if args.has("s3") {
        let region = args.get("region").unwrap_or("ap-south-1");
        let store_bucket = args.require("store-bucket")?;
        let store_source = S3Source::connect(store_bucket, region).await?;
        let doc_source = S3Source::connect(store_bucket, region).await?;
        Ok((
            Box::new(S3Store::new(store_source)),
            Box::new(S3DocSource::new(doc_source)),
        ))
    } else {
        let local_dir = PathBuf::from(args.require("local-dir")?);
        let src_dir = args
            .get("src-dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| local_dir.join("src"));
        Ok((
            Box::new(LocalStore::new(local_dir)),
            Box::new(LocalDocSource { root: src_dir }),
        ))
    }
}

/// Build only the state store (plan / guard-report): --s3
/// [--store-bucket B] [--region R] or --local-dir DIR. Returns
/// the store plus a human-readable location.
async fn open_store(args: &Args) -> Result<(Box<dyn PhasecStore>, String)> {
    if args.has("s3") {
        let bucket = args.get("store-bucket").unwrap_or(DEFAULT_STORE_BUCKET);
        let region = args.get("region").unwrap_or("ap-south-1");
        let store = S3Store::connect(bucket, region).await?;
        Ok((Box::new(store), format!("s3://{bucket}")))
    } else if let Some(dir) = args.get("local-dir") {
        Ok((Box::new(LocalStore::new(dir)), format!("local dir {dir}")))
    } else {
        bail!("specify --local-dir DIR or --s3 [--store-bucket B] [--region R]")
    }
}

fn load_gate_measurements(args: &Args) -> Result<GateMeasurements> {
    match args.get("gate-measurements") {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("read gate measurements {path}"))?;
            serde_json::from_str(&text)
                .with_context(|| format!("gate measurements {path} do not parse"))
        }
        None => Ok(GateMeasurements::placeholder()),
    }
}

fn warn_if_placeholder(gm: &GateMeasurements) {
    if gm.is_placeholder() {
        let banner = "WARNING: using PLACEHOLDER gate measurements (plan-placeholder-2026-12-02: 1950 in / 700 out mean / 1400 p95). Projections are provisional until Phase B gate arms report; pass --gate-measurements <file> with measured values before any launch decision.";
        eprintln!("{banner}");
        println!("{banner}");
    }
}

fn fmt_int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn load_route(args: &Args) -> Result<contracts::Route> {
    match args.get("route") {
        None => Ok(contracts::Route::Spot),
        Some(s) => contracts::Route::from_name(s)
            .with_context(|| format!("--route must be spot|bedrock, got {s}")),
    }
}

async fn cmd_plan(args: &Args) -> Result<i32> {
    let queue_dir = PathBuf::from(args.require("queue-dir")?);
    let (store, store_desc) = open_store(args).await?;
    let price = args.f64_or("price", 2.03)?;
    let route = load_route(args)?;
    let target = args.f64_or("target-records", 50_000.0)?;
    let committed = args.f64_or("all-in-committed", 0.0)?;
    let gm = load_gate_measurements(args)?;
    warn_if_placeholder(&gm);

    let mapping: [(Family, &str); 4] = [
        (Family::Trib, "jv_ingest_queue_tribunals.json"),
        (Family::HC, "jv_ingest_queue_hc.json"),
        (Family::SC, "jv_ingest_queue_sc.json"),
        (Family::Acts, "jv_ingest_queue_lexagent.json"),
    ];
    let mut queues: Vec<(Family, String)> = Vec::new();
    for (family, file) in mapping {
        let path = queue_dir.join(file);
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("read queue {}", path.display()))?;
            queues.push((family, text));
        } else {
            eprintln!("warning: queue file {} not found; skipping {}", path.display(), family.name());
        }
    }
    if queues.is_empty() {
        bail!("no queue files found in {} (expected jv_ingest_queue_{{tribunals,hc,sc,lexagent}}.json)", queue_dir.display());
    }

    let shards = planner::plan_all_route(&queues, &gm, route, price, target)?;
    let ledger = guard::read_ledger(store.as_ref()).await?;

    println!(
        "Phase C plan (price ${price:.2}/h, target {} records/shard, gate source {})",
        fmt_int(target as u64),
        gm.source
    );
    let mut any_refuse = false;
    let (mut total_shards, mut total_records, mut total_cost) = (0usize, 0.0f64, 0.0f64);
    for family in Family::all() {
        let fam_shards: Vec<&ShardPlan> = shards.iter().filter(|s| s.family == family).collect();
        if fam_shards.is_empty() {
            continue;
        }
        let plan_json =
            serde_json::to_vec_pretty(&fam_shards.iter().map(|s| (*s).clone()).collect::<Vec<_>>())?;
        store.put(&plan_key(family), plan_json).await?;

        let (mut created, mut preserved) = (0usize, 0usize);
        for plan in &fam_shards {
            if load_manifest_opt(store.as_ref(), &plan.shard_id).await?.is_some() {
                preserved += 1;
            } else {
                save_manifest(store.as_ref(), &new_manifest(plan)).await?;
                created += 1;
            }
        }

        let est_docs: u64 = fam_shards.iter().map(|s| s.est_docs).sum();
        let est_records: f64 = fam_shards.iter().map(|s| s.est_records).sum();
        let projected: f64 = fam_shards.iter().map(|s| s.projected_cost_usd).sum();
        let scopes: usize = fam_shards.iter().map(|s| s.scopes.len()).sum();
        total_shards += fam_shards.len();
        total_records += est_records;
        total_cost += projected;

        let verdict = guard::check_family_launch_route(family, &gm, route, price, &ledger, committed);
        if matches!(verdict, LaunchDecision::Refuse(_)) {
            any_refuse = true;
        }
        println!(
            "{}: {} shards, {} scopes, {} docs, ~{} records, projected ${projected:.2} — guard: {}",
            family.name(),
            fam_shards.len(),
            scopes,
            fmt_int(est_docs),
            fmt_int(est_records.round() as u64),
            verdict.describe(),
        );
        println!("  manifests: {created} created, {preserved} preserved");
    }
    println!(
        "Totals: {total_shards} shards, ~{} records, projected ${total_cost:.2} at ${price:.2}/h",
        fmt_int(total_records.round() as u64)
    );
    println!("Plans + manifests written via {store_desc}");
    if any_refuse {
        println!("LAUNCH GATE: REFUSED for at least one family — plans written for inspection; do not launch (options return to JISHAN: scope cut, route switch, or cap raise).");
        Ok(2)
    } else {
        println!("LAUNCH GATE: no family refused at this price/projection (shard launches still pass may_launch_shard: ceiling + concurrency + 90% halt).");
        Ok(0)
    }
}

async fn cmd_guard_report(args: &Args) -> Result<i32> {
    let (store, store_desc) = open_store(args).await?;
    let price = args.f64_or("price", 2.03)?;
    let route = load_route(args)?;
    let committed = args.f64_or("all-in-committed", 0.0)?;
    let gm = load_gate_measurements(args)?;
    warn_if_placeholder(&gm);

    let ledger = guard::read_ledger(store.as_ref()).await?;
    let manifests = list_manifests(store.as_ref(), None).await?;
    println!("{}", guard::burn_down(&ledger, &manifests));
    println!("## Launch verdicts at ${price:.2}/h (gate source {}, store {store_desc})\n", gm.source);
    for family in Family::all() {
        let verdict = guard::check_family_launch_route(family, &gm, route, price, &ledger, committed);
        println!(
            "- {}: {} (projection ${:.2} vs envelope ${:.0})",
            family.name(),
            verdict.describe(),
            guard::family_projection_route(family, &gm, route, price),
            family.envelope_for(route),
        );
    }
    Ok(0)
}

async fn cmd_dry_run(args: &Args) -> Result<i32> {
    let local_dir = PathBuf::from(args.require("local-dir")?);
    let store = LocalStore::new(local_dir);
    let cfg = phasec::dryrun::DryRunConfig {
        golden_path: PathBuf::from(args.get("golden").unwrap_or("tools/batch_gates/golden_records.jsonl")),
        baseline_path: PathBuf::from(args.get("baseline").unwrap_or("tools/batch_gates/baseline_outputs.jsonl")),
        score_script: if args.has("no-score") {
            None
        } else {
            Some(PathBuf::from(args.get("score-script").unwrap_or("tools/batch_gates/score_outputs.py")))
        },
        price: args.f64_or("price", 2.03)?,
        seed: args.usize_or("seed", 42) as u64,
    };
    let report = phasec::dryrun::run_dry_run(&store, &cfg).await?;
    println!("{}", report.markdown);
    if report.failures.is_empty() {
        Ok(0)
    } else {
        Ok(1)
    }
}

async fn load_or_create_manifest(
    store: &dyn PhasecStore,
    args: &Args,
) -> Result<ShardManifest> {
    let shard_id = args.require("shard")?;
    if let Some(m) = load_manifest_opt(store, shard_id).await? {
        return Ok(m);
    }
    let family = args.require("family")?;
    let scope = Scope {
        bucket: args.get("bucket").unwrap_or("").to_string(),
        prefix: args.get("prefix").unwrap_or("").to_string(),
        ..Default::default()
    };
    let mut m = ShardManifest::new(shard_id, family, scope);
    m.model = args.get("model").unwrap_or("gpt-oss-120b").to_string();
    m.prompt_version = args.get("prompt-version").unwrap_or("appendix-a-v1").to_string();
    save_manifest(store, &m).await?;
    Ok(m)
}

async fn cmd_build_records(args: &Args) -> Result<()> {
    let (store, source) = open_store_and_source(args).await?;
    let mut manifest = load_or_create_manifest(store.as_ref(), args).await?;
    let cfg = BuildConfig {
        group: args.usize_or("group", contracts::GROUP_DEFAULT),
        chunk_size: args.usize_or("chunk-size", contracts::FROZEN_CHUNK_SIZE),
        chunk_overlap: args.usize_or("chunk-overlap", contracts::FROZEN_CHUNK_OVERLAP),
        max_docs_per_scope_list: args.usize_or("max-docs-per-scope-list", 10_000),
        fetch_concurrency: args.usize_or("fetch-concurrency", 8),
    };
    // Chunker freeze (2026-12-03): production builds must run the
    // frozen parameters so stored chunks are exactly what the LLM
    // stage later extracts over. Non-frozen builds need an
    // explicit opt-out and tag their output "unfrozen-…".
    if !cfg.is_frozen() && !args.has("allow-unfrozen-chunker") {
        bail!(
            "chunker freeze: chunk-size {} / chunk-overlap {} differ from frozen {}x{} ({}); pass --allow-unfrozen-chunker for a non-production build",
            cfg.chunk_size,
            cfg.chunk_overlap,
            contracts::FROZEN_CHUNK_SIZE,
            contracts::FROZEN_CHUNK_OVERLAP,
            contracts::CHUNKER_VERSION,
        );
    }
    if let Some(ocr_path) = args.get("ocr-texts") {
        // OCR second pass: consume executor OCR results for queued docs.
        let text = std::fs::read_to_string(ocr_path)
            .with_context(|| format!("read OCR texts {ocr_path}"))?;
        let rows: Vec<phasec::contracts::OcrTextRow> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).context("parse OCR text row"))
            .collect::<Result<_>>()?;
        let outcome =
            phasec::records::build_ocr_second_pass(store.as_ref(), &mut manifest, &cfg, &rows).await?;
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({
            "shard": manifest.shard_id,
            "ocr_docs_resolved": outcome.docs_resolved,
            "ocr_docs_still_queued": outcome.docs_still_queued,
            "ocr_docs_skipped_empty": outcome.docs_skipped_empty,
            "records_added": outcome.records_added,
            "dup_copies_added": outcome.dup_copies_added,
            "chunks_added": outcome.chunks_added,
        }))?);
        return Ok(());
    }
    let outcome = build_shard_records(store.as_ref(), &mut manifest, &cfg, source.as_ref()).await?;
    println!("{}", serde_json::to_string_pretty(&serde_json::json!({
        "shard": manifest.shard_id,
        "docs_in": outcome.docs_in,
        "docs_ocr": outcome.docs_ocr,
        "docs_parser_panic": outcome.docs_parser_panic,
        "chunks_total": outcome.chunks_total,
        "chunks_stripped": outcome.chunks_stripped,
        "records_built": outcome.records_built,
        "dup_copies": outcome.dup_copies,
        "children_total": outcome.children_total,
        "documents": outcome.documents,
        "chunker_version": manifest.chunker_version,
        "resumed": outcome.resumed,
    }))?);
    Ok(())
}

/// rebuild-records: regenerate records/dedupe/texts from stored
/// chunk sets (no source fetch) and hash-compare against the
/// stored artifacts. Exit 0 only when all three match.
async fn cmd_rebuild_records(args: &Args) -> Result<i32> {
    let (store, _source) = open_store_and_source(args).await?;
    let shard_id = args.require("shard")?.to_string();
    let manifest = load_manifest_opt(store.as_ref(), &shard_id)
        .await?
        .with_context(|| format!("no manifest for shard {shard_id}"))?;
    let group = args.usize_or("group", manifest.record_group);
    // Hash the stored artifacts BEFORE any in-place rewrite.
    let mut stored = serde_json::Map::new();
    for file in ["records.jsonl", "dedupe.jsonl", "texts.jsonl"] {
        let hash =
            phasec::records::stored_file_sha256(store.as_ref(), &contracts::shard_key(&shard_id, file))
                .await?;
        stored.insert(file.to_string(), serde_json::json!(hash));
    }
    let out_prefix = args.get("out-prefix");
    let outcome =
        phasec::records::rebuild_records(store.as_ref(), &shard_id, group, out_prefix).await?;
    let rebuilt = serde_json::json!({
        "records.jsonl": outcome.records_sha256,
        "dedupe.jsonl": outcome.dedupe_sha256,
        "texts.jsonl": outcome.texts_sha256,
    });
    let mut matches = serde_json::Map::new();
    let mut all_match = true;
    for file in ["records.jsonl", "dedupe.jsonl", "texts.jsonl"] {
        let m = stored.get(file) == rebuilt.get(file);
        all_match &= m;
        matches.insert(file.to_string(), serde_json::json!(m));
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "shard": shard_id,
            "group": group,
            "out_prefix": out_prefix,
            "records": outcome.records,
            "dedupe": outcome.dedupe,
            "texts": outcome.texts,
            "chunks_total": outcome.chunks_total,
            "stored_sha256": stored,
            "rebuilt_sha256": rebuilt,
            "match": matches,
            "identity": if all_match { "PASS" } else { "FAIL" },
        }))?
    );
    Ok(if all_match { 0 } else { 1 })
}

async fn cmd_apply(args: &Args) -> Result<()> {
    let (store, _source) = open_store_and_source(args).await?;
    let mut manifest = load_or_create_manifest(store.as_ref(), args).await?;
    let server_url = if args.has("file-mode") {
        None
    } else {
        args.get("server-url").map(|s| s.to_string())
    };
    let cfg = ApplyConfig {
        server_url,
        admin_token: args.get("admin-token").map(|s| s.to_string()),
        max_fallback_rounds: args.usize_or("max-fallback-rounds", 2),
        model: args.get("model").unwrap_or("gpt-oss-120b").to_string(),
        prompt_version: args.get("prompt-version").unwrap_or("appendix-a-v1").to_string(),
        chunk_first: args.has("chunk-first"),
    };
    let outcome = if cfg.chunk_first {
        phasec::apply::apply_shard_chunk_first(store.as_ref(), &mut manifest, &cfg).await?
    } else {
        apply_shard(store.as_ref(), &mut manifest, &cfg).await?
    };
    let status = match &outcome {
        ApplyOutcome::Applied(_) => "applied",
        ApplyOutcome::NeedsFallback { .. } => "needs_fallback",
        ApplyOutcome::NeedsAuxEmbed { .. } => "needs_aux_embed",
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "shard": manifest.shard_id,
            "status": status,
            "counts": outcome.counts(),
        }))?
    );
    Ok(())
}

async fn cmd_reconcile(args: &Args) -> Result<()> {
    let (store, _source) = open_store_and_source(args).await?;
    let max_rounds = args.usize_or("max-fallback-rounds", 2);
    if let Some(family) = args.get("family") {
        if args.get("shard").is_none() {
            let report = reconcile::family_report(store.as_ref(), family, max_rounds).await?;
            println!("{report}");
            return Ok(());
        }
    }
    let mut manifest = load_or_create_manifest(store.as_ref(), args).await?;
    if args.has("chunk-first") {
        let recon = reconcile::reconcile_chunk_first(store.as_ref(), &manifest).await?;
        mark_done(
            &mut manifest,
            "cf_reconcile",
            serde_json::json!({
                "documents": recon.documents,
                "chunk_sets": recon.chunk_sets,
                "docs_stored": recon.docs_stored,
                "docs_skipped": recon.docs_skipped,
                "docs_enriched": recon.docs_enriched,
                "docs_failed": recon.docs_failed,
                "docs_ocr_pending": recon.docs_ocr_pending,
                "docs_no_chunk_set_terminal": recon.docs_no_chunk_set_terminal,
                "docs_unaccounted": recon.docs_unaccounted,
            }),
        );
        save_manifest(store.as_ref(), &manifest).await?;
        println!("{}", serde_json::to_string_pretty(&recon)?);
        return Ok(());
    }
    let recon = reconcile::reconcile_shard(store.as_ref(), &manifest, max_rounds).await?;
    // Persist the contract reconciliation + stage state so resume
    // and burn-down see the shard as reconciled.
    manifest.reconciliation = Some(contracts_reconciliation(&recon));
    mark_done(
        &mut manifest,
        "reconcile",
        serde_json::json!({
            "records_executed": recon.records_executed,
            "records_stored": recon.records_stored,
            "records_fallback_resolved": recon.records_fallback_resolved,
            "records_failed": recon.records_failed,
            "docs_in": recon.docs_in,
            "docs_stored": recon.docs_stored,
            "docs_failed": recon.docs_failed,
            "docs_ocr_pending": recon.docs_ocr_pending,
        }),
    );
    save_manifest(store.as_ref(), &manifest).await?;
    println!("{}", serde_json::to_string_pretty(&recon)?);
    Ok(())
}

const USAGE: &str = "usage: phasec <plan|build-records|rebuild-records|apply|reconcile|guard-report|dry-run> [flags]\n  plan --queue-dir DIR (--local-dir DIR | --s3 [--store-bucket B] [--region R]) [--route spot|bedrock] [--price 2.03] [--target-records 50000] [--gate-measurements FILE] [--all-in-committed USD]\n  guard-report (--local-dir DIR | --s3) [--price 2.03] [--gate-measurements FILE]\n  build-records|apply|reconcile --shard ID (--local-dir DIR [--src-dir DIR] | --s3 --store-bucket B) [--family F --bucket B --prefix P] [--fetch-concurrency N]\n  rebuild-records --shard ID (--local-dir DIR | --s3 --store-bucket B) [--out-prefix P] [--group N]";

async fn run() -> Result<i32> {
    let argv: Vec<String> = std::env::args().collect();
    let Some(cmd) = argv.get(1) else {
        bail!("{USAGE}");
    };
    let args = Args::parse(&argv[2..]);
    match cmd.as_str() {
        "plan" => cmd_plan(&args).await,
        "build-records" => {
            cmd_build_records(&args).await?;
            Ok(0)
        }
        "rebuild-records" => cmd_rebuild_records(&args).await,
        "apply" => {
            cmd_apply(&args).await?;
            Ok(0)
        }
        "reconcile" => {
            cmd_reconcile(&args).await?;
            Ok(0)
        }
        "guard-report" => cmd_guard_report(&args).await,
        "dry-run" => cmd_dry_run(&args).await,
        other => bail!("unknown subcommand {other}\n{USAGE}"),
    }
}

#[tokio::main]
async fn main() {
    match run().await {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("Error: {e:#}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod e2e_tests {
    use super::*;
    use phasec::contracts::{
        shard_key, EmbeddingRow, ExtractOutput, Scope, TextRow,
    };
    use phasec::records::{fallback_records, InMemoryDocSource};
    use phasec::store::{read_jsonl, write_jsonl};

    fn temp_store(tag: &str) -> (LocalStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "phasec-e2e-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        (LocalStore::new(&dir), dir)
    }

    fn substantive_text(seed: &str) -> String {
        // Long enough to chunk into several parents at small chunk
        // sizes, dense with substantive markers so nothing strips.
        let para = format!(
            "The Court held that Section 86 of the {seed} Act applies to the dispute. \
             In view of the precedent, the appeal is allowed in part and the respondent \
             shall pay compensation as directed. The ratio of the earlier judgment was \
             followed, and the penalty imposed by the tribunal was set aside consequently. \
             Article 21 was interpreted to protect the appellant, and the direction issued \
             by the authority was held to be without liability under the statute. "
        );
        para.repeat(6)
    }

    /// Synthetic shard end-to-end: build -> stub extract outputs
    /// (1 truncated, 1 garbage) -> apply (needs fallback) -> stub
    /// fallback outputs -> apply (needs aux embed) -> stub aux
    /// embeddings -> apply (applied) -> reconcile identities hold.
    #[tokio::test]
    async fn apply_file_mode_end_to_end() {
        let (store, _dir) = temp_store("apply");
        let shard_id = "hc-shard-00001";
        let mut manifest = ShardManifest::new(
            shard_id,
            "HC",
            Scope { bucket: "corpus".into(), prefix: "hc/".into(), ..Default::default() },
        );
        save_manifest(&store, &manifest).await.unwrap();

        let mut src = InMemoryDocSource::default();
        src.add("corpus", "hc/doc-a.txt", substantive_text("Alpha").into_bytes());
        src.add("corpus", "hc/doc-b.txt", substantive_text("Beta").into_bytes());
        src.add("corpus", "hc/doc-c.txt", substantive_text("Gamma").into_bytes());
        // A no-text doc -> OCR queue.
        src.add("corpus", "hc/doc-scan.txt", b"   \n  ".to_vec());

        let cfg = BuildConfig { group: 2, chunk_size: 300, chunk_overlap: 50, ..Default::default() };
        let outcome = build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();
        assert_eq!(outcome.docs_in, 4);
        assert_eq!(outcome.docs_ocr, 1);
        assert!(outcome.records_built >= 3, "{outcome:?}");

        // Resume: second build is a no-op reuse.
        let resumed = build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();
        assert!(resumed.resumed);
        assert_eq!(resumed.records_built, outcome.records_built);

        let records = phasec::records::load_records(&store, shard_id).await.unwrap();
        // Stub embeddings for every text row (parents + children).
        let texts: Vec<TextRow> =
            read_jsonl(&store, &shard_key(shard_id, "texts.jsonl")).await.unwrap();
        let embeddings: Vec<EmbeddingRow> = texts
            .iter()
            .map(|t| EmbeddingRow { id: t.id.clone(), embedding: vec![0.1, 0.2, 0.3] })
            .collect();
        write_jsonl(&store, &shard_key(shard_id, "embeddings.jsonl"), &embeddings)
            .await
            .unwrap();

        // Stub extract outputs: record 0 truncated (c1 complete,
        // rest cut), record 1 garbage, the rest well-formed.
        let good = |n: usize| -> String {
            let items: Vec<String> = (1..=n)
                .map(|i| {
                    format!(
                        "{{\"id\":\"c{i}\",\"e\":[[\"Section 86\",\"SECTION\"],[\"Alpha Act\",\"STATUTE\"]],\"r\":[[\"Court\",\"APPLIES_SECTION\",\"Section 86\"]],\"kw\":[\"section 86\",\"compensation\"]}}"
                    )
                })
                .collect();
            format!("{{\"items\":[{}]}}", items.join(","))
        };
        let mut outputs: Vec<ExtractOutput> = Vec::new();
        for (i, rec) in records.iter().enumerate() {
            let text = match i {
                0 => "{\"items\":[{\"id\":\"c1\",\"e\":[[\"Section 86\",\"SECTION\"]],\"kw\":[\"section 86\"]},{\"id\":\"c2\",\"e\":[[\"Cut".to_string(),
                1 => "I cannot produce JSON for this.".to_string(),
                _ => good(rec.chunk_ids.len()),
            };
            outputs.push(ExtractOutput {
                record_id: rec.rid.clone(),
                text,
                error: None,
                input_tokens: 100,
                output_tokens: 50,
            finish_reason: None,
            });
        }
        // A duplicate output row (first wins; counted).
        outputs.push(outputs[2].clone());
        write_jsonl(&store, &shard_key(shard_id, "outputs.jsonl"), &outputs).await.unwrap();

        let apply_cfg = ApplyConfig::default(); // file mode
        let first = apply_shard(&store, &mut manifest, &apply_cfg).await.unwrap();
        match &first {
            ApplyOutcome::NeedsFallback { records: n, counts } => {
                assert!(*n >= 2, "fallback records for truncated+garbage: {n}");
                assert_eq!(counts.outputs_duplicates, 1);
                assert!(counts.records_pending_fallback >= 2);
            }
            other => panic!("expected NeedsFallback, got {other:?}"),
        }

        // Executor stub: run the fallback records.
        let fb_records: Vec<phasec::contracts::Record> =
            read_jsonl(&store, &shard_key(shard_id, "fallback_records.jsonl")).await.unwrap();
        assert!(!fb_records.is_empty());
        let fb_outputs: Vec<ExtractOutput> = fb_records
            .iter()
            .map(|r| ExtractOutput {
                record_id: r.rid.clone(),
                text: good(1),
                error: None,
                input_tokens: 40,
                output_tokens: 20,
            finish_reason: None,
            })
            .collect();
        write_jsonl(&store, &shard_key(shard_id, "fallback_outputs.jsonl"), &fb_outputs)
            .await
            .unwrap();

        // Second apply: fallback resolved; #kw aux embeddings missing.
        let second = apply_shard(&store, &mut manifest, &apply_cfg).await.unwrap();
        match &second {
            ApplyOutcome::NeedsAuxEmbed { aux_texts, counts } => {
                assert!(*aux_texts > 0);
                assert_eq!(counts.records_pending_fallback, 0);
                assert!(counts.records_fallback_resolved >= 2);
            }
            other => panic!("expected NeedsAuxEmbed, got {other:?}"),
        }

        // Embed stub: aux embeddings.
        let aux_texts: Vec<TextRow> =
            read_jsonl(&store, &shard_key(shard_id, "aux_texts.jsonl")).await.unwrap();
        let aux_embeddings: Vec<EmbeddingRow> = aux_texts
            .iter()
            .map(|t| EmbeddingRow { id: t.id.clone(), embedding: vec![0.4, 0.5, 0.6] })
            .collect();
        write_jsonl(&store, &shard_key(shard_id, "aux_embeddings.jsonl"), &aux_embeddings)
            .await
            .unwrap();

        // Third apply: completes. Idempotent fourth apply: no change.
        let third = apply_shard(&store, &mut manifest, &apply_cfg).await.unwrap();
        let counts = match &third {
            ApplyOutcome::Applied(c) => c.clone(),
            other => panic!("expected Applied, got {other:?}"),
        };
        assert_eq!(counts.docs_stored, 3);
        assert_eq!(counts.docs_failed, 0);
        assert_eq!(counts.docs_ocr_pending, 1);
        assert_eq!(
            counts.records_executed,
            counts.records_stored + counts.records_fallback_resolved + counts.records_failed
        );
        let fourth = apply_shard(&store, &mut manifest, &apply_cfg).await.unwrap();
        assert!(matches!(fourth, ApplyOutcome::Applied(_)));
        assert_eq!(fourth.counts().docs_stored, 3);

        // Payloads carry #kw aux chunks and aggregated entities.
        let payloads: Vec<phasec::apply::ApplyPayload> =
            read_jsonl(&store, &shard_key(shard_id, "payloads.jsonl")).await.unwrap();
        assert_eq!(payloads.len(), 3);
        let p = &payloads[0];
        assert_eq!(p.route, "spot-vllm");
        assert!(p.chunks.iter().any(|c| c.chunk_id.ends_with("#kw") && c.pc == "aug"));
        assert!(p.chunks.iter().any(|c| c.aug_keywords.is_some()));
        assert!(p.entities.iter().any(|e| e.name == "Section 86" && e.kind == "SECTION"));
        assert!(p.relations.iter().any(|r| r.predicate == "APPLIES_SECTION"));

        // Reconcile: identities hold.
        let recon = reconcile::reconcile_shard(&store, &manifest, 2).await.unwrap();
        assert!(recon.records_identity_holds());
        assert!(recon.docs_identity_holds());
        assert_eq!(recon.docs_in, 4);
        assert_eq!(recon.docs_stored, 3);
        assert_eq!(recon.docs_ocr_pending, 1);

        // Tampered manifest counts -> Err with the diff.
        let mut tampered = manifest.clone();
        tampered.set_count("records_stored", recon.records_stored + 5);
        let err = reconcile::reconcile_shard(&store, &tampered, 2).await.unwrap_err();
        assert!(err.to_string().contains("records_stored"), "{err}");

        // Family report renders.
        let report = reconcile::family_report(&store, "HC", 2).await.unwrap();
        assert!(report.contains("Shards reconciled: 1/1"), "{report}");
        assert!(report.contains("Fallback rate"));

        // Scorer sample hook (no baseline configured).
        let path = reconcile::emit_scorer_sample(&store, &manifest, 2).await.unwrap();
        assert!(path.ends_with("scorer_sample_outputs.jsonl"));
        let note = store.get(&shard_key(shard_id, "scorer_report.json")).await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&note).contains("hook only"));

        // fallback_records helper agrees with the rid scheme used.
        let fb = fallback_records(&records[0], 1);
        assert_eq!(fb[0].rid, phasec::apply::fallback_rid(&records[0].rid, 1, 0));
    }

    /// Chunk-first apply (file mode): payloads carry llm_pending +
    /// freeze provenance, no graph/aug; the chunk-first ledger does
    /// not block the later full apply, which then stores the same
    /// docs with graph. Missing embeddings fail docs whole into the
    /// chunk-first failed ledger and a re-run retries them.
    #[tokio::test]
    async fn chunk_first_apply_end_to_end() {
        let (store, _dir) = temp_store("chunk-first");
        let shard_id = "sc-shard-cf01";
        let mut manifest = ShardManifest::new(
            shard_id,
            "SC",
            Scope { bucket: "corpus".into(), prefix: "sc/".into(), ..Default::default() },
        );
        manifest.apply_freeze_pins();
        save_manifest(&store, &manifest).await.unwrap();
        let mut src = InMemoryDocSource::default();
        src.add("corpus", "sc/doc-a.txt", substantive_text("Alpha").into_bytes());
        src.add("corpus", "sc/doc-b.txt", substantive_text("Beta").into_bytes());
        src.add("corpus", "sc/doc-scan.txt", b"   \n  ".to_vec());
        let cfg = BuildConfig { group: 2, chunk_size: 300, chunk_overlap: 50, ..Default::default() };
        let outcome = build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();
        assert_eq!(outcome.docs_in, 3);
        assert_eq!(outcome.docs_ocr, 1);

        let texts: Vec<TextRow> =
            read_jsonl(&store, &shard_key(shard_id, "texts.jsonl")).await.unwrap();
        assert!(!texts.is_empty());
        // Embeddings for all but one text: one doc must fail whole.
        let chunk_sets = phasec::records::load_chunk_sets(&store, shard_id).await.unwrap();
        let victim_parent = chunk_sets[0].chunks[0].chunk_id.clone();
        let embeddings: Vec<EmbeddingRow> = texts
            .iter()
            .filter(|t| t.id != victim_parent)
            .map(|t| EmbeddingRow { id: t.id.clone(), embedding: vec![0.1; 1024] })
            .collect();
        write_jsonl(&store, &shard_key(shard_id, "embeddings.jsonl"), &embeddings)
            .await
            .unwrap();

        let cf_cfg = ApplyConfig { chunk_first: true, ..Default::default() };
        let first = phasec::apply::apply_shard_chunk_first(&store, &mut manifest, &cf_cfg)
            .await
            .unwrap();
        let counts = match &first {
            ApplyOutcome::Applied(c) => c.clone(),
            other => panic!("expected Applied, got {other:?}"),
        };
        assert_eq!(counts.docs_stored, 1, "{counts:?}");
        assert_eq!(counts.docs_failed, 1);
        assert_eq!(counts.docs_ocr_pending, 1);
        assert!(counts.chunks_applied > 0);
        assert!(manifest.stage_done("apply_chunk_first"));
        assert_eq!(manifest.count("cf_docs_stored"), 1);

        let payloads: Vec<phasec::apply::ApplyPayload> =
            read_jsonl(&store, &shard_key(shard_id, "payloads_chunk_first.jsonl")).await.unwrap();
        assert_eq!(payloads.len(), 1);
        let p = &payloads[0];
        assert!(p.llm_pending);
        assert_eq!(p.route, "chunk-first");
        assert_eq!(p.model, "BAAI/bge-m3");
        assert!(p.entities.is_empty() && p.relations.is_empty());
        assert!(p.chunks.iter().all(|c| c.pc != "aug" && c.aug_keywords.is_none()));
        assert!(p.chunks.iter().any(|c| c.pc == "parent"));
        // Full-apply ledger untouched by chunk-first.
        let full_applied: Vec<phasec::contracts::AppliedRow> =
            read_jsonl(&store, &shard_key(shard_id, "applied_docs.jsonl")).await.unwrap();
        assert!(full_applied.is_empty());

        // Embed stage completes: re-run stores the failed doc and
        // clears its failure row.
        let embeddings: Vec<EmbeddingRow> = texts
            .iter()
            .map(|t| EmbeddingRow { id: t.id.clone(), embedding: vec![0.1; 1024] })
            .collect();
        write_jsonl(&store, &shard_key(shard_id, "embeddings.jsonl"), &embeddings)
            .await
            .unwrap();
        let second = phasec::apply::apply_shard_chunk_first(&store, &mut manifest, &cf_cfg)
            .await
            .unwrap();
        let counts = second.counts().clone();
        assert_eq!(counts.docs_stored, 2, "{counts:?}");
        assert_eq!(counts.docs_failed, 0);
        // Idempotent third run: no new payloads.
        let third = phasec::apply::apply_shard_chunk_first(&store, &mut manifest, &cf_cfg)
            .await
            .unwrap();
        assert_eq!(third.counts().docs_stored, 2);
        let payloads: Vec<phasec::apply::ApplyPayload> =
            read_jsonl(&store, &shard_key(shard_id, "payloads_chunk_first.jsonl")).await.unwrap();
        assert_eq!(payloads.len(), 2);

        // Full apply now enriches the same docs (file mode): the
        // chunk-first ledger does not block it.
        let records = phasec::records::load_records(&store, shard_id).await.unwrap();
        let outputs: Vec<ExtractOutput> = records
            .iter()
            .map(|rec| {
                let items: Vec<String> = (1..=rec.chunk_ids.len())
                    .map(|i| format!("{{\"id\":\"c{i}\",\"e\":[[\"Section 86\",\"SECTION\"]],\"r\":[[\"Court\",\"APPLIES_SECTION\",\"Section 86\"]],\"kw\":[\"section 86\"]}}"))
                    .collect();
                ExtractOutput {
                    record_id: rec.rid.clone(),
                    text: format!("{{\"items\":[{}]}}", items.join(",")),
                    error: None,
                    input_tokens: 100,
                    output_tokens: 50,
                    finish_reason: Some("stop".into()),
                }
            })
            .collect();
        write_jsonl(&store, &shard_key(shard_id, "outputs.jsonl"), &outputs).await.unwrap();
        let mut aux_embeddings: Vec<EmbeddingRow> = Vec::new();
        for t in &texts {
            aux_embeddings.push(EmbeddingRow {
                id: format!("{}#kw", t.id),
                embedding: vec![0.2; 1024],
            });
        }
        write_jsonl(&store, &shard_key(shard_id, "aux_embeddings.jsonl"), &aux_embeddings)
            .await
            .unwrap();
        let full = apply_shard(&store, &mut manifest, &ApplyConfig::default()).await.unwrap();
        let counts = match &full {
            ApplyOutcome::Applied(c) => c.clone(),
            other => panic!("expected Applied, got {other:?}"),
        };
        assert_eq!(counts.docs_stored, 2, "{counts:?}");
        let payloads: Vec<phasec::apply::ApplyPayload> =
            read_jsonl(&store, &shard_key(shard_id, "payloads.jsonl")).await.unwrap();
        assert_eq!(payloads.len(), 2);
        assert!(payloads.iter().all(|p| !p.llm_pending));
        assert!(payloads.iter().all(|p| !p.entities.is_empty()));
    }

    /// Server-mode apply against a mock HTTP endpoint speaking the
    /// real server contract: request shape (path, bearer auth,
    /// pc/aug_keywords fields), skipped accounting from the
    /// {skipped: bool} response, and a 500 doc landing in the
    /// failed ledger without aborting the shard.
    #[tokio::test]
    async fn apply_server_mode_end_to_end() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (store, _dir) = temp_store("apply-server");
        let shard_id = "hc-shard-00002";
        let mut manifest = ShardManifest::new(
            shard_id,
            "HC",
            Scope { bucket: "corpus".into(), prefix: "hc/".into(), ..Default::default() },
        );
        save_manifest(&store, &manifest).await.unwrap();
        let mut src = InMemoryDocSource::default();
        src.add("corpus", "hc/doc-a.txt", substantive_text("Alpha").into_bytes());
        src.add("corpus", "hc/doc-b.txt", substantive_text("Beta").into_bytes());
        src.add("corpus", "hc/doc-c.txt", substantive_text("Gamma").into_bytes());
        let cfg = BuildConfig { group: 2, chunk_size: 300, chunk_overlap: 50, ..Default::default() };
        build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();

        let records = phasec::records::load_records(&store, shard_id).await.unwrap();
        let texts: Vec<TextRow> =
            read_jsonl(&store, &shard_key(shard_id, "texts.jsonl")).await.unwrap();
        let mut embeddings: Vec<EmbeddingRow> = texts
            .iter()
            .map(|t| EmbeddingRow { id: t.id.clone(), embedding: vec![0.1, 0.2, 0.3] })
            .collect();
        // Pre-write #kw aux embeddings so apply completes in one
        // pass. Every parent needs one, including deduped copies
        // (they inherit the canonical extraction, kw included).
        for t in &texts {
            embeddings.push(EmbeddingRow {
                id: format!("{}#kw", t.id),
                embedding: vec![0.4, 0.5, 0.6],
            });
        }
        write_jsonl(&store, &shard_key(shard_id, "embeddings.jsonl"), &embeddings)
            .await
            .unwrap();
        let outputs: Vec<ExtractOutput> = records
            .iter()
            .map(|rec| {
                let items: Vec<String> = (1..=rec.chunk_ids.len())
                    .map(|i| format!("{{\"id\":\"c{i}\",\"e\":[[\"Section 86\",\"SECTION\"]],\"r\":[[\"Court\",\"APPLIES_SECTION\",\"Section 86\"]],\"kw\":[\"section 86\"]}}"))
                    .collect();
                ExtractOutput {
                    record_id: rec.rid.clone(),
                    text: format!("{{\"items\":[{}]}}", items.join(",")),
                    error: None,
                    input_tokens: 100,
                    output_tokens: 50,
                    finish_reason: Some("stop".into()),
                }
            })
            .collect();
        write_jsonl(&store, &shard_key(shard_id, "outputs.jsonl"), &outputs).await.unwrap();

        // Mock server: doc order is payload order; respond stored,
        // skipped, then 500 for the third doc.
        let captured: Arc<Mutex<Vec<(String, String, serde_json::Value)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cap = captured.clone();
        let server = tokio::spawn(async move {
            for n in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                // Read headers, then the content-length body.
                let mut body_start = None;
                let mut content_len = 0usize;
                loop {
                    let read = sock.read(&mut tmp).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..read]);
                    if body_start.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            body_start = Some(pos + 4);
                            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                            for line in head.lines() {
                                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    if let Some(start) = body_start {
                        if buf.len() >= start + content_len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                let path = text.lines().next().unwrap_or("").to_string();
                let auth = text
                    .lines()
                    .find(|l| l.to_lowercase().starts_with("authorization:"))
                    .unwrap_or("")
                    .to_string();
                let body: serde_json::Value =
                    serde_json::from_slice(&buf[body_start.unwrap()..]).unwrap();
                let doc_id = body["doc_id"].as_str().unwrap_or("").to_string();
                cap.lock().unwrap().push((path, auth, body));
                let (status, resp) = match n {
                    0 => ("200 OK", serde_json::json!({"doc_id": doc_id, "skipped": false, "chunks_stored": 3, "entities": 1, "relations": 1})),
                    1 => ("200 OK", serde_json::json!({"doc_id": doc_id, "skipped": true, "chunks_stored": 0, "entities": 0, "relations": 0})),
                    _ => ("500 Internal Server Error", serde_json::json!({"error": "boom"})),
                };
                let resp = resp.to_string();
                let http = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                sock.write_all(http.as_bytes()).await.unwrap();
            }
        });

        let apply_cfg = ApplyConfig {
            server_url: Some(format!("http://{addr}")),
            admin_token: Some("test-admin-token".into()),
            ..Default::default()
        };
        let outcome = apply_shard(&store, &mut manifest, &apply_cfg).await.unwrap();
        server.await.unwrap();
        let counts = match &outcome {
            ApplyOutcome::Applied(c) => c.clone(),
            other => panic!("expected Applied, got {other:?}"),
        };
        assert_eq!(counts.docs_stored, 1, "{counts:?}");
        assert_eq!(counts.docs_skipped, 1, "{counts:?}");
        assert_eq!(counts.docs_failed, 1, "{counts:?}");

        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 3);
        for (path, auth, body) in captured.iter() {
            assert!(path.contains("POST /api/v1/admin/phasec/apply-doc"), "{path}");
            assert!(auth.contains("Bearer test-admin-token"), "{auth}");
            assert_eq!(body["route"], "spot-vllm");
            assert_eq!(body["prompt_version"], "appendix-a-v1");
            let chunks = body["chunks"].as_array().unwrap();
            assert!(chunks.iter().all(|c| c["pc"].is_string()), "pc always a string");
            assert!(chunks.iter().any(|c| c["pc"] == "parent" && c["aug_keywords"].is_string()));
            assert!(chunks.iter().any(|c| c["pc"] == "aug" && c["aug_kind"] == "keywords"));
            assert!(body.get("metadata").is_none(), "no legacy metadata field");
        }
        // Reconcile holds with a server-failed doc in the ledger.
        let recon = reconcile::reconcile_shard(&store, &manifest, 2).await.unwrap();
        assert!(recon.docs_identity_holds());
        assert_eq!(recon.docs_failed, 1);
    }

    /// A record that stays garbage through every fallback round
    /// fails its doc; identities still hold.
    #[tokio::test]
    async fn unresolvable_record_fails_doc() {
        let (store, _dir) = temp_store("fail");
        let shard_id = "sc-shard-00002";
        let mut manifest = ShardManifest::new(
            shard_id,
            "SC",
            Scope { bucket: "corpus".into(), prefix: "sc/".into(), ..Default::default() },
        );
        save_manifest(&store, &manifest).await.unwrap();
        let mut src = InMemoryDocSource::default();
        src.add("corpus", "sc/only.txt", substantive_text("Solo").into_bytes());
        let cfg = BuildConfig { group: 5, chunk_size: 300, chunk_overlap: 50, ..Default::default() };
        build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();
        let records = phasec::records::load_records(&store, shard_id).await.unwrap();
        let texts: Vec<TextRow> =
            read_jsonl(&store, &shard_key(shard_id, "texts.jsonl")).await.unwrap();
        write_jsonl(
            &store,
            &shard_key(shard_id, "embeddings.jsonl"),
            &texts
                .iter()
                .map(|t| EmbeddingRow { id: t.id.clone(), embedding: vec![0.0; 2] })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        write_jsonl(
            &store,
            &shard_key(shard_id, "outputs.jsonl"),
            &records
                .iter()
                .map(|r| ExtractOutput {
                    record_id: r.rid.clone(),
                    text: "garbage".into(),
                    error: None,
                    input_tokens: 0,
                    output_tokens: 0,
            finish_reason: None,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();

        let apply_cfg = ApplyConfig { max_fallback_rounds: 1, ..Default::default() };
        let first = apply_shard(&store, &mut manifest, &apply_cfg).await.unwrap();
        assert!(matches!(first, ApplyOutcome::NeedsFallback { .. }));
        // Fallback outputs also garbage.
        let fb: Vec<phasec::contracts::Record> =
            read_jsonl(&store, &shard_key(shard_id, "fallback_records.jsonl")).await.unwrap();
        write_jsonl(
            &store,
            &shard_key(shard_id, "fallback_outputs.jsonl"),
            &fb.iter()
                .map(|r| ExtractOutput {
                    record_id: r.rid.clone(),
                    text: "still garbage".into(),
                    error: None,
                    input_tokens: 0,
                    output_tokens: 0,
            finish_reason: None,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        let second = apply_shard(&store, &mut manifest, &apply_cfg).await.unwrap();
        let counts = match &second {
            ApplyOutcome::Applied(c) => c,
            other => panic!("expected Applied (all terminal), got {other:?}"),
        };
        assert_eq!(counts.docs_failed, 1);
        assert_eq!(counts.docs_stored, 0);
        assert!(counts.records_failed >= 1);
        let recon = reconcile::reconcile_shard(&store, &manifest, 1).await.unwrap();
        assert!(recon.records_identity_holds());
        assert!(recon.docs_identity_holds());
    }

    /// Missing embedding fails the doc whole (never partial-store).
    #[tokio::test]
    async fn missing_embedding_fails_doc() {
        let (store, _dir) = temp_store("emb");
        let shard_id = "acts-shard-00003";
        let mut manifest = ShardManifest::new(
            shard_id,
            "Acts",
            Scope { bucket: "corpus".into(), prefix: "acts/".into(), ..Default::default() },
        );
        save_manifest(&store, &manifest).await.unwrap();
        let mut src = InMemoryDocSource::default();
        src.add("corpus", "acts/a.txt", substantive_text("Act").into_bytes());
        let cfg = BuildConfig { group: 5, chunk_size: 300, chunk_overlap: 50, ..Default::default() };
        build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();
        let records = phasec::records::load_records(&store, shard_id).await.unwrap();
        write_jsonl(
            &store,
            &shard_key(shard_id, "outputs.jsonl"),
            &records
                .iter()
                .map(|r| ExtractOutput {
                    record_id: r.rid.clone(),
                    text: "{\"items\":[]}".into(),
                    error: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    finish_reason: None,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        // No embeddings.jsonl at all.
        let outcome = apply_shard(&store, &mut manifest, &ApplyConfig::default()).await.unwrap();
        let counts = match &outcome {
            ApplyOutcome::Applied(c) => c,
            other => panic!("expected Applied, got {other:?}"),
        };
        assert_eq!(counts.docs_failed, 1);
        assert_eq!(counts.docs_stored, 0);
        let failed: Vec<phasec::contracts::FailedRow> =
            read_jsonl(&store, &shard_key(shard_id, "failed.jsonl")).await.unwrap();
        assert!(failed[0].reason.starts_with("missing_embedding:"), "{failed:?}");
        // Records themselves resolved fine (empty extraction is Ok).
        assert_eq!(counts.records_stored, counts.records_executed);
        let recon = reconcile::reconcile_shard(&store, &manifest, 2).await.unwrap();
        assert!(recon.docs_identity_holds());
    }
}
