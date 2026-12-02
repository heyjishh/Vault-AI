//! Shard manifest load/save, stage transitions, and the resume
//! query. Piece A owns the manifest format (contracts::ShardManifest).
//!
//! Stage order for resume: records -> extract -> embed -> apply
//! -> reconcile. Piece B additionally tracks an auxiliary
//! "fallback" stage inside apply (set_stage("fallback", ...));
//! it is recorded in the stages map but does not gate resume —
//! apply's own stage_done checks sequence fallback rounds.

use anyhow::{Context, Result};

use crate::contracts::{
    manifest_key, now_rfc3339, phasec_root, Family, Reconciliation, ShardManifest, ShardPlan,
    StageState,
};
use crate::store::PhasecStore;

/// Pipeline stages in resume order.
pub const STAGES: [&str; 5] = ["records", "extract", "embed", "apply", "reconcile"];

pub fn is_stage(stage: &str) -> bool {
    STAGES.contains(&stage)
}

pub async fn load_manifest(store: &dyn PhasecStore, shard_id: &str) -> Result<ShardManifest> {
    let key = manifest_key(shard_id);
    let bytes = store
        .get(&key)
        .await?
        .with_context(|| format!("no manifest at {key}"))?;
    let manifest: ShardManifest =
        serde_json::from_slice(&bytes).with_context(|| format!("manifest {key} does not parse"))?;
    Ok(manifest)
}

pub async fn load_manifest_opt(
    store: &dyn PhasecStore,
    shard_id: &str,
) -> Result<Option<ShardManifest>> {
    match store.get(&manifest_key(shard_id)).await? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        None => Ok(None),
    }
}

pub async fn save_manifest(store: &dyn PhasecStore, manifest: &ShardManifest) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(manifest)?;
    store.put(&manifest_key(&manifest.shard_id), bytes).await
}

/// Build the initial manifest for a planned shard: every stage
/// pending, projections carried from the plan. `scope` mirrors
/// the first planned scope for single-scope consumers; the
/// records stage expands all of `scopes`.
pub fn new_manifest(plan: &ShardPlan) -> ShardManifest {
    let now = now_rfc3339();
    let mut stages = std::collections::BTreeMap::new();
    for stage in STAGES {
        stages.insert(stage.to_string(), StageState::pending());
    }
    let mut manifest = ShardManifest {
        shard_id: plan.shard_id.clone(),
        family: plan.family,
        bucket: plan.bucket.clone(),
        scopes: plan.scopes.clone(),
        scope: plan.scopes.first().cloned().unwrap_or_default(),
        est_docs: plan.est_docs,
        est_records: plan.est_records,
        projected_cost_usd: plan.projected_cost_usd,
        stages,
        counts: std::collections::BTreeMap::new(),
        cost_usd: 0.0,
        model: String::new(),
        prompt_version: crate::contracts::PROMPT_VERSION.to_string(),
        chunker_version: String::new(),
        chunker_git_hash: String::new(),
        records_schema_version: 0,
        record_group: crate::contracts::GROUP_DEFAULT,
        embed_model: String::new(),
        embed_model_revision: String::new(),
        embed_pooling: String::new(),
        embed_max_length: 0,
        embed_dim: 0,
        reconciliation: None,
        created_at: now.clone(),
        updated_at: now,
    };
    manifest.apply_freeze_pins();
    manifest
}

fn set_stage_state(
    manifest: &mut ShardManifest,
    stage: &str,
    state: &str,
    counts: Option<serde_json::Value>,
    note: Option<String>,
) {
    let now = now_rfc3339();
    let entry = manifest
        .stages
        .entry(stage.to_string())
        .or_insert_with(StageState::pending);
    entry.state = state.to_string();
    if let Some(counts) = counts {
        // Mirror numeric counts into the flat counters map that
        // reconciliation cross-checks (piece-B claims).
        if let Some(obj) = counts.as_object() {
            for (k, v) in obj {
                if let Some(n) = v.as_u64() {
                    manifest.counts.insert(k.clone(), n);
                }
            }
        }
        entry.counts = counts;
    }
    entry.note = note;
    entry.updated_at = now.clone();
    manifest.updated_at = now;
}

/// Mark a stage running (counts/note preserved).
pub fn mark_running(manifest: &mut ShardManifest, stage: &str) {
    set_stage_state(manifest, stage, "running", None, None);
}

/// Mark a stage done with its outcome counts (JSON object;
/// numeric fields also mirror into manifest.counts).
pub fn mark_done(manifest: &mut ShardManifest, stage: &str, counts: serde_json::Value) {
    set_stage_state(manifest, stage, "done", Some(counts), None);
}

/// Mark a stage failed with counts-so-far and a reason note.
/// A failed stage is returned by next_stage (retry on resume).
pub fn mark_failed(
    manifest: &mut ShardManifest,
    stage: &str,
    counts: serde_json::Value,
    note: &str,
) {
    set_stage_state(manifest, stage, "failed", Some(counts), Some(note.to_string()));
}

/// Resume query: the first stage (in STAGES order) not marked
/// done. Missing stage entries count as not done. None when the
/// shard is complete.
pub fn next_stage(manifest: &ShardManifest) -> Option<&'static str> {
    STAGES.iter().copied().find(|stage| !manifest.stage_done(stage))
}

pub fn is_complete(manifest: &ShardManifest) -> bool {
    next_stage(manifest).is_none()
}

/// Load every manifest in the store (optionally one family),
/// sorted by shard id. Scans the Phase C root plus the legacy
/// `shards/` fallback prefix; a manifest that does not parse is
/// an error, never silently skipped.
pub async fn list_manifests(
    store: &dyn PhasecStore,
    family: Option<Family>,
) -> Result<Vec<ShardManifest>> {
    let mut keys = store.list(&phasec_root()).await?;
    keys.extend(store.list("shards/").await?);
    keys.retain(|k| k.ends_with("/manifest.json"));
    keys.sort();
    keys.dedup();
    let mut out = Vec::new();
    for key in keys {
        let bytes = store
            .get(&key)
            .await?
            .with_context(|| format!("manifest {key} vanished during list"))?;
        let manifest: ShardManifest = serde_json::from_slice(&bytes)
            .with_context(|| format!("manifest {key} does not parse"))?;
        if family.map(|f| f == manifest.family).unwrap_or(true) {
            out.push(manifest);
        }
    }
    out.sort_by(|a, b| a.shard_id.cmp(&b.shard_id));
    Ok(out)
}

/// Convert the recomputed reconciliation report
/// (reconcile::Reconciliation) into the manifest contract shape.
/// records_built is the canonical record total (terminal +
/// still-pending-fallback); records_executed is the terminal
/// count the identity partitions.
pub fn contracts_reconciliation(r: &crate::reconcile::Reconciliation) -> Reconciliation {
    Reconciliation {
        records_built: r.records_executed + r.records_pending_fallback,
        records_executed: r.records_executed,
        dup_copies: r.dedupe_copies,
        stored: r.records_stored,
        fallback_resolved: r.records_fallback_resolved,
        failed: r.records_failed,
        docs_in: r.docs_in,
        docs_stored: r.docs_stored,
        docs_failed: r.docs_failed,
        docs_ocr_pending: r.docs_ocr_pending,
        cost_actual_usd: r.cost_usd,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{GateMeasurements, Scope};
    use crate::planner::plan_family;
    use crate::store::LocalStore;

    fn temp_store(tag: &str) -> (LocalStore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "phasec-manifest-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        (LocalStore::new(&dir), dir)
    }

    fn sample_plan() -> ShardPlan {
        let json = r#"{"bucket":"supreme-court-order-lex","queue":[{"prefix":"SC/2020/","docs":10,"bytes":5}]}"#;
        let gm = GateMeasurements::placeholder();
        plan_family(Family::SC, json, &gm, 2.03, 50_000.0).into_iter().next().unwrap()
    }

    #[test]
    fn stage_transitions_and_resume() {
        let plan = sample_plan();
        let mut m = new_manifest(&plan);
        assert_eq!(m.shard_id, "SC-00001");
        assert_eq!(m.scope.prefix, "SC/2020/");
        assert_eq!(next_stage(&m), Some("records"));
        assert!(!is_complete(&m));

        mark_running(&mut m, "records");
        assert_eq!(next_stage(&m), Some("records"));
        mark_done(&mut m, "records", serde_json::json!({"records_built": 87, "docs_in": 10}));
        assert_eq!(next_stage(&m), Some("extract"));
        // Numeric counts mirrored into the flat counters.
        assert_eq!(m.count("records_built"), 87);
        assert_eq!(m.count("docs_in"), 10);

        mark_failed(&mut m, "extract", serde_json::json!({}), "executor lost");
        // Failed stage is the resume point (retry).
        assert_eq!(next_stage(&m), Some("extract"));
        assert_eq!(m.stages["extract"].note.as_deref(), Some("executor lost"));

        for stage in ["extract", "embed", "apply", "reconcile"] {
            mark_done(&mut m, stage, serde_json::json!({}));
        }
        assert_eq!(next_stage(&m), None);
        assert!(is_complete(&m));
    }

    #[test]
    fn missing_stage_entry_counts_as_pending() {
        // Piece-B style manifest: stages map starts empty.
        let m = ShardManifest::new(
            "HC-00001",
            "HC",
            Scope { bucket: "b".into(), prefix: "HC/".into(), ..Default::default() },
        );
        assert_eq!(next_stage(&m), Some("records"));
    }

    #[tokio::test]
    async fn save_load_list_round_trip() {
        let (store, dir) = temp_store("roundtrip");
        let plan = sample_plan();
        let mut m = new_manifest(&plan);
        mark_done(&mut m, "records", serde_json::json!({"records_built": 87}));
        save_manifest(&store, &m).await.unwrap();

        let back = load_manifest(&store, "SC-00001").await.unwrap();
        assert_eq!(back, m);
        assert_eq!(next_stage(&back), Some("extract"));

        let all = list_manifests(&store, None).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(list_manifests(&store, Some(Family::HC)).await.unwrap().len(), 0);
        assert_eq!(list_manifests(&store, Some(Family::SC)).await.unwrap().len(), 1);
        assert!(load_manifest_opt(&store, "SC-99999").await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
