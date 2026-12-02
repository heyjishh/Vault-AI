//! Budget guard: mechanical enforcement of the plan §8 caps.
//!
//! Ported from `~/workspace/tools/g8_spot_vllm/budget_guard.py`
//! and extended with the launch gate (gate-measured projection
//! vs caps) and a markdown burn-down. Pure decision logic lives
//! in [`check_family_launch`] / [`may_launch_shard`]; ledger IO
//! goes through the PhasecStore (JSONL at contracts::ledger_key).
//!
//! Caps (JISHAN 2026-12-02, plan §8): inference $6,700 · all-in
//! $8,500 · new shard launches halt at 90% of the inference cap ·
//! per-family envelopes (contracts::Family::envelope_usd) · Spot
//! price ceilings per instance type · max 8 concurrent shards.

use anyhow::{Context, Result};

use crate::contracts::{
    corpus_est_records, corpus_est_records_group, ledger_key, now_rfc3339, price_ceiling, Family, GateMeasurements,
    LedgerRow, Route, ShardManifest, ALL_IN_CAP_USD, BUFFER_USD, DEFAULT_ITYPE, EMBED_USD,
    HALT_FRACTION, INFERENCE_CAP_USD, MAX_CONCURRENCY, OCR_USD,
};
use crate::store::PhasecStore;

/// Launch decision. `Pause` = transient (price/concurrency; retry
/// later). `Halt` = a cap boundary was reached; stop launching
/// and report. `Refuse` = the programme does not fit the caps at
/// the measured projection; do not launch at all (options return
/// to JISHAN: scope cut, route switch, or cap raise).
#[derive(Debug, Clone, PartialEq)]
pub enum LaunchDecision {
    Allow,
    Pause(String),
    Halt(String),
    Refuse(String),
}

impl LaunchDecision {
    pub fn is_allow(&self) -> bool {
        matches!(self, LaunchDecision::Allow)
    }

    pub fn describe(&self) -> String {
        match self {
            LaunchDecision::Allow => "ALLOW".to_string(),
            LaunchDecision::Pause(r) => format!("PAUSE: {r}"),
            LaunchDecision::Halt(r) => format!("HALT: {r}"),
            LaunchDecision::Refuse(r) => format!("REFUSE: {r}"),
        }
    }
}

/// Projected inference cost for one family's whole corpus at the
/// gate-measured token anatomy and a Spot price ($/hour).
pub fn family_projection(family: Family, gm: &GateMeasurements, price: f64) -> f64 {
    family_projection_route(family, gm, Route::Spot, price)
}

/// Route-aware family projection: record counts at the measured
/// group, per-record cost by route (Bedrock ignores `price`).
pub fn family_projection_route(
    family: Family,
    gm: &GateMeasurements,
    route: Route,
    price: f64,
) -> f64 {
    corpus_est_records_group(family, gm.group) * gm.usd_per_record_route(route, price)
}

/// Projected inference cost across all families.
pub fn total_projection(gm: &GateMeasurements, price: f64) -> f64 {
    total_projection_route(gm, Route::Spot, price)
}

pub fn total_projection_route(gm: &GateMeasurements, route: Route, price: f64) -> f64 {
    Family::all()
        .iter()
        .map(|f| family_projection_route(*f, gm, route, price))
        .sum()
}

/// Projected all-in programme cost: inference projection + the
/// fixed non-inference lines (OCR $915 + embed $116 + buffer
/// $786) + `all_in_committed_usd` (already-committed spend
/// outside those lines, e.g. gate spend beyond the buffer).
pub fn all_in_projection(gm: &GateMeasurements, price: f64, all_in_committed_usd: f64) -> f64 {
    all_in_projection_route(gm, Route::Spot, price, all_in_committed_usd)
}

pub fn all_in_projection_route(
    gm: &GateMeasurements,
    route: Route,
    price: f64,
    all_in_committed_usd: f64,
) -> f64 {
    total_projection_route(gm, route, price) + OCR_USD + EMBED_USD + BUFFER_USD + all_in_committed_usd
}

/// Launch gate for a family (plan §8: "Phase C launches only if
/// the gate-measured projection fits under the caps").
///
/// Refuses when the family projection exceeds its envelope, when
/// the total inference projection exceeds the inference cap, or
/// when the all-in projection exceeds the all-in cap. Halts when
/// ledger spend already reached the 90% halt line. Pauses when
/// the price is above the default instance type's ceiling (the
/// projection is priced at a launchable price only at/below it).
pub fn check_family_launch(
    family: Family,
    gm: &GateMeasurements,
    price: f64,
    ledger: &[LedgerRow],
    all_in_committed_usd: f64,
) -> LaunchDecision {
    check_family_launch_route(family, gm, Route::Spot, price, ledger, all_in_committed_usd)
}

/// Route-aware launch gate. Bedrock: token-priced projections
/// against the $12,600/$14,400 caps and Bedrock envelopes; no
/// price ceiling (token rates are fixed). Spend is filtered to
/// the route's ledger rows.
pub fn check_family_launch_route(
    family: Family,
    gm: &GateMeasurements,
    route: Route,
    price: f64,
    ledger: &[LedgerRow],
    all_in_committed_usd: f64,
) -> LaunchDecision {
    let fam_proj = family_projection_route(family, gm, route, price);
    let envelope = family.envelope_for(route);
    if fam_proj > envelope {
        return LaunchDecision::Refuse(format!(
            "{} projection ${fam_proj:.2} exceeds envelope ${envelope:.0} on {} route ({} records x ${:.6}/record, gate source {})",
            family.name(),
            route.name(),
            corpus_est_records_group(family, gm.group) as u64,
            gm.usd_per_record_route(route, price),
            gm.source,
        ));
    }
    let total = total_projection_route(gm, route, price);
    let inf_cap = route.inference_cap_usd();
    if total > inf_cap {
        return LaunchDecision::Refuse(format!(
            "inference projection ${total:.2} exceeds cap ${inf_cap:.0} on {} route (gate source {})",
            route.name(),
            gm.source,
        ));
    }
    let all_in = all_in_projection_route(gm, route, price, all_in_committed_usd);
    let all_cap = route.all_in_cap_usd();
    if all_in > all_cap {
        return LaunchDecision::Refuse(format!(
            "all-in projection ${all_in:.2} exceeds cap ${all_cap:.0} (inference ${total:.2} + OCR ${OCR_USD:.0} + embed ${EMBED_USD:.0} + buffer ${BUFFER_USD:.0} + committed ${all_in_committed_usd:.2})",
        ));
    }
    let spent = spend_route(ledger, route);
    if spent >= inf_cap * HALT_FRACTION {
        return LaunchDecision::Halt(format!(
            "cumulative {} spend ${spent:.2} >= {:.0}% of inference cap ${inf_cap:.0}",
            route.name(),
            HALT_FRACTION * 100.0,
        ));
    }
    if route == Route::Spot {
        if let Some(ceiling) = price_ceiling(DEFAULT_ITYPE) {
            if price > ceiling {
                return LaunchDecision::Pause(format!(
                    "{DEFAULT_ITYPE} at ${price:.2}/h above ceiling ${ceiling:.2}/h — pause and report, never chase price"
                ));
            }
        }
    }
    LaunchDecision::Allow
}

/// Route-filtered ledger spend (extract mode): Bedrock rows carry
/// itype "bedrock-gpt-oss-120b"; Spot rows carry a g* type.
pub fn spend_route(ledger: &[LedgerRow], route: Route) -> f64 {
    ledger
        .iter()
        .filter(|r| r.mode == "extract")
        .filter(|r| {
            let bedrock = r
                .itype
                .as_deref()
                .map(|t| t.starts_with("bedrock"))
                .unwrap_or(false);
            match route {
                Route::Bedrock => bedrock,
                Route::Spot => !bedrock,
            }
        })
        .map(|r| r.cost_usd)
        .sum()
}

/// Per-shard launch check, called before every shard launch.
/// Order: price ceiling -> concurrency -> cumulative 90% halt ->
/// family envelope halt.
pub fn may_launch_shard(
    itype: &str,
    price: f64,
    family: Family,
    running_shards: usize,
    ledger: &[LedgerRow],
) -> LaunchDecision {
    let Some(ceiling) = price_ceiling(itype) else {
        return LaunchDecision::Pause(format!(
            "no price ceiling defined for {itype} — define before launch"
        ));
    };
    if price > ceiling {
        return LaunchDecision::Pause(format!(
            "{itype} at ${price:.2}/h above ceiling ${ceiling:.2}/h"
        ));
    }
    if running_shards >= MAX_CONCURRENCY {
        return LaunchDecision::Pause(format!(
            "{running_shards} shards running = max concurrency {MAX_CONCURRENCY}"
        ));
    }
    let total = spend(ledger, None);
    if total >= INFERENCE_CAP_USD * HALT_FRACTION {
        return LaunchDecision::Halt(format!(
            "cumulative spend ${total:.2} >= {:.0}% of inference cap ${INFERENCE_CAP_USD:.0}",
            HALT_FRACTION * 100.0,
        ));
    }
    let all_in = all_in_spend(ledger);
    if all_in >= ALL_IN_CAP_USD * HALT_FRACTION {
        return LaunchDecision::Halt(format!(
            "all-in spend ${all_in:.2} >= {:.0}% of all-in cap ${ALL_IN_CAP_USD:.0}",
            HALT_FRACTION * 100.0,
        ));
    }
    let envelope = family.envelope_usd();
    let fam_spent = spend(ledger, Some(family));
    if fam_spent >= envelope {
        return LaunchDecision::Halt(format!(
            "{} spend ${fam_spent:.2} >= envelope ${envelope:.0}",
            family.name(),
        ));
    }
    LaunchDecision::Allow
}

/// Cumulative INFERENCE spend from ledger rows: extract-mode rows
/// with cost_usd > 0 except "projection" rows (projections are
/// forecasts, not spend). Embed/OCR spend lives on the all-in cap
/// lines ($116 / $915), never against the $6,700 inference cap or
/// family envelopes. `family: None` sums all families.
pub fn spend(ledger: &[LedgerRow], family: Option<Family>) -> f64 {
    spend_mode(ledger, family, Some("extract"))
}

/// Spend for one executor mode ("extract" | "embed" | "ocr"), or
/// all modes when `mode` is None.
pub fn spend_mode(ledger: &[LedgerRow], family: Option<Family>, mode: Option<&str>) -> f64 {
    let total: f64 = ledger
        .iter()
        .filter(|r| r.cost_usd > 0.0 && r.event != "projection")
        .filter(|r| mode.map(|m| r.mode == m).unwrap_or(true))
        .filter(|r| match family {
            None => true,
            Some(f) => Family::from_name(&r.family) == Some(f),
        })
        .map(|r| r.cost_usd)
        .sum();
    // Normalize -0.0 (f64 sum identity) so reports never print -0.0%.
    if total == 0.0 { 0.0 } else { total }
}

/// All-in spend: inference + embed + OCR actuals from the ledger
/// (buffer/gate spend are tracked by the caller via
/// all_in_committed_usd at launch checks).
pub fn all_in_spend(ledger: &[LedgerRow]) -> f64 {
    spend_mode(ledger, None, None)
}

/// Records completed per the ledger (shard_complete rows carry
/// records_done; summed across spend events).
pub fn records_done(ledger: &[LedgerRow], family: Option<Family>) -> u64 {
    ledger
        .iter()
        .filter(|r| r.event != "projection")
        .filter(|r| match family {
            None => true,
            Some(f) => Family::from_name(&r.family) == Some(f),
        })
        .map(|r| r.records_done)
        .sum()
}

/// USD with thousands grouping, 2 decimals (e.g. $6,700.00 body).
fn fmt_usd(x: f64) -> String {
    let neg = x < 0.0;
    let s = format!("{:.2}", x.abs());
    let (int, frac) = s.split_once('.').unwrap_or((&s, "00"));
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{}{grouped}.{frac}", if neg { "-" } else { "" })
}

/// USD with thousands grouping, 0 decimals.
fn fmt_usd0(x: f64) -> String {
    let neg = x < 0.0;
    let s = format!("{:.0}", x.abs());
    let mut grouped = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{}{grouped}", if neg { "-" } else { "" })
}

/// Markdown burn-down: per-family spent vs envelope, records done
/// vs estimated total, cap headroom, halt status. Estimated
/// records come from the manifests when present, else the corpus
/// estimate (footnoted).
pub fn burn_down(ledger: &[LedgerRow], manifests: &[ShardManifest]) -> String {
    let total_spent = spend(ledger, None);
    let halt_line = INFERENCE_CAP_USD * HALT_FRACTION;
    // All-in actuals: ledger embed/OCR spend replaces the planning
    // lines once real spend exists; buffer stays reserved.
    let embed_spent = spend_mode(ledger, None, Some("embed"));
    let ocr_spent = spend_mode(ledger, None, Some("ocr"));
    let fixed = OCR_USD.max(ocr_spent) + EMBED_USD.max(embed_spent) + BUFFER_USD;
    let all_in_spent = total_spent + fixed;
    let mut halt_reasons: Vec<String> = Vec::new();
    if total_spent >= halt_line {
        halt_reasons.push(format!(
            "cumulative inference spend ${total_spent:.2} >= {:.0}% of cap ${INFERENCE_CAP_USD:.0}",
            HALT_FRACTION * 100.0
        ));
    }
    for fam in Family::all() {
        let s = spend(ledger, Some(fam));
        if s >= fam.envelope_usd() {
            halt_reasons.push(format!(
                "{} spend ${s:.2} >= envelope ${:.0}",
                fam.name(),
                fam.envelope_usd()
            ));
        }
    }

    let mut out = String::new();
    out.push_str("# Phase C burn-down\n\n");
    out.push_str(&format!("Generated: {}\n\n", now_rfc3339()));
    out.push_str("## Caps\n\n");
    out.push_str(&format!(
        "- Inference spend: ${} / cap ${} ({:.1}%, halt at {:.0}% = ${})\n",
        fmt_usd(total_spent),
        fmt_usd0(INFERENCE_CAP_USD),
        total_spent / INFERENCE_CAP_USD * 100.0,
        HALT_FRACTION * 100.0,
        fmt_usd0(halt_line),
    ));
    out.push_str(&format!(
        "- All-in: ${} / cap ${} (inference spent + OCR ${} + embed ${} + buffer ${}); headroom ${}\n",
        fmt_usd(all_in_spent),
        fmt_usd0(ALL_IN_CAP_USD),
        fmt_usd(OCR_USD.max(ocr_spent)),
        fmt_usd(EMBED_USD.max(embed_spent)),
        fmt_usd0(BUFFER_USD),
        fmt_usd(ALL_IN_CAP_USD - all_in_spent),
    ));
    out.push_str(&format!(
        "- Embed spend (actual): ${} · OCR spend (actual): ${}\n",
        fmt_usd(embed_spent),
        fmt_usd(ocr_spent),
    ));
    if halt_reasons.is_empty() {
        out.push_str("- Status: OK — launches permitted subject to price ceiling + concurrency\n");
    } else {
        out.push_str(&format!("- Status: HALTED — {}\n", halt_reasons.join("; ")));
    }
    out.push_str("\n## Per family\n\n");
    out.push_str("| Family | Spent | Envelope | Spent % | Records done | Est records | Records % | Shards done |\n");
    out.push_str("|---|---|---|---|---|---|---|---|\n");
    let mut used_corpus_estimate = false;
    for fam in Family::all() {
        let fam_spent = spend(ledger, Some(fam));
        let envelope = fam.envelope_usd();
        let done_records = records_done(ledger, Some(fam));
        let fam_manifests: Vec<&ShardManifest> =
            manifests.iter().filter(|m| m.family == fam).collect();
        let est_records = if fam_manifests.is_empty() {
            used_corpus_estimate = true;
            corpus_est_records(fam)
        } else {
            fam_manifests.iter().map(|m| m.est_records).sum()
        };
        let shards_done = fam_manifests
            .iter()
            .filter(|m| crate::manifest::is_complete(m))
            .count();
        out.push_str(&format!(
            "| {} | ${} | ${} | {:.1}% | {done_records} | {} | {:.1}% | {}/{} |\n",
            fam.name(),
            fmt_usd(fam_spent),
            fmt_usd0(envelope),
            fam_spent / envelope * 100.0,
            fmt_usd0(est_records),
            if est_records > 0.0 { done_records as f64 / est_records * 100.0 } else { 0.0 },
            shards_done,
            fam_manifests.len(),
        ));
    }
    if used_corpus_estimate {
        out.push_str("\nEst records for families without manifests use the corpus estimate (contracts::corpus_est_records).\n");
    }
    out.push_str(&format!("\nLedger rows: {}\n", ledger.len()));
    out
}

// ---------------------------------------------------------------------------
// Ledger IO (JSONL via store)
// ---------------------------------------------------------------------------

/// Read the spend ledger. A missing ledger reads as empty; a
/// malformed line is an error (spend rows are never silently
/// dropped — budget integrity).
pub async fn read_ledger(store: &dyn PhasecStore) -> Result<Vec<LedgerRow>> {
    let Some(bytes) = store.get(&ledger_key()).await? else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8(bytes).context("ledger is not UTF-8")?;
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let row: LedgerRow = serde_json::from_str(line)
            .with_context(|| format!("ledger line {} does not parse", i + 1))?;
        out.push(row);
    }
    Ok(out)
}

/// Append one row to the ledger (read-modify-write; the runner
/// is the single ledger writer).
pub async fn append_ledger(store: &dyn PhasecStore, row: &LedgerRow) -> Result<()> {
    let mut buf = store.get(&ledger_key()).await?.unwrap_or_default();
    buf.extend_from_slice(serde_json::to_string(row)?.as_bytes());
    buf.push(b'\n');
    store.put(&ledger_key(), buf).await
}

/// Build a shard_complete ledger row: cost = hours x realized
/// Spot price (cents-rounded, as budget_guard.py).
#[allow(clippy::too_many_arguments)]
pub fn shard_complete_row(
    family: Family,
    shard_id: &str,
    instance_id: Option<String>,
    itype: &str,
    az: Option<String>,
    hours: f64,
    price: f64,
    records_done_count: u64,
) -> LedgerRow {
    LedgerRow {
        ts: now_rfc3339(),
        family: family.name().to_string(),
        shard_id: shard_id.to_string(),
        event: "shard_complete".to_string(),
        mode: "extract".to_string(),
        instance_id,
        itype: Some(itype.to_string()),
        az,
        hours: (hours * 1000.0).round() / 1000.0,
        price,
        cost_usd: (hours * price * 100.0).round() / 100.0,
        records_done: records_done_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::Scope;
    use crate::store::LocalStore;

    fn row(family: &str, event: &str, cost: f64, records: u64) -> LedgerRow {
        LedgerRow {
            ts: "2026-12-02T00:00:00Z".into(),
            family: family.into(),
            shard_id: "X-00001".into(),
            event: event.into(),
            mode: "extract".into(),
            instance_id: None,
            itype: None,
            az: None,
            hours: 0.0,
            price: 0.0,
            cost_usd: cost,
            records_done: records,
        }
    }

    fn temp_store(tag: &str) -> (LocalStore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "phasec-guard-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        (LocalStore::new(&dir), dir)
    }

    #[test]
    fn spend_sums_spend_events_only() {
        let ledger = vec![
            row("HC", "shard_complete", 100.0, 10),
            row("HC", "embed_complete", 5.0, 0),
            row("HC", "projection", 999.0, 0),
            row("Trib", "shard_complete", 50.0, 7),
            row("SC", "shard_complete", 0.0, 3),
        ];
        assert_eq!(spend(&ledger, None), 155.0);
        assert_eq!(spend(&ledger, Some(Family::HC)), 105.0);
        assert_eq!(spend(&ledger, Some(Family::Trib)), 50.0);
        assert_eq!(records_done(&ledger, Some(Family::HC)), 10);
        assert_eq!(records_done(&ledger, None), 20);
    }

    #[test]
    fn ceiling_and_concurrency_pause() {
        assert!(matches!(
            may_launch_shard("g5.12xlarge", 3.00, Family::HC, 0, &[]),
            LaunchDecision::Pause(_)
        ));
        assert!(matches!(
            may_launch_shard("g6e.12xlarge", 5.01, Family::HC, 0, &[]),
            LaunchDecision::Pause(_)
        ));
        assert!(matches!(
            may_launch_shard("unknown.type", 1.0, Family::HC, 0, &[]),
            LaunchDecision::Pause(_)
        ));
        assert!(matches!(
            may_launch_shard("g5.12xlarge", 2.03, Family::HC, MAX_CONCURRENCY, &[]),
            LaunchDecision::Pause(_)
        ));
        assert_eq!(
            may_launch_shard("g5.12xlarge", 2.03, Family::HC, 0, &[]),
            LaunchDecision::Allow
        );
    }

    #[test]
    fn ninety_percent_halt() {
        // HC 6500 + Trib 1700 = 8200 >= 8100 (90% of 9000): even an
        // untouched family (SC) halts on the cumulative line.
        let ledger = vec![
            row("HC", "shard_complete", 6500.0, 0),
            row("Trib", "shard_complete", 1700.0, 0),
        ];
        assert!(matches!(
            may_launch_shard("g5.12xlarge", 2.03, Family::SC, 0, &ledger),
            LaunchDecision::Halt(_)
        ));
        // Just under the line: 8000 < 8100 -> Allow.
        let ledger = vec![
            row("HC", "shard_complete", 6400.0, 0),
            row("Trib", "shard_complete", 1600.0, 0),
        ];
        assert_eq!(
            may_launch_shard("g5.12xlarge", 2.03, Family::SC, 0, &ledger),
            LaunchDecision::Allow
        );
    }

    #[test]
    fn envelope_halt() {
        // HC at its envelope (6507) halts HC while the cumulative
        // line (8100) is not yet reached.
        let ledger = vec![row("HC", "shard_complete", 6507.0, 0)];
        assert!(matches!(
            may_launch_shard("g5.12xlarge", 2.03, Family::HC, 0, &ledger),
            LaunchDecision::Halt(_)
        ));
        assert_eq!(
            may_launch_shard("g5.12xlarge", 2.03, Family::Trib, 0, &ledger),
            LaunchDecision::Allow
        );
    }

    #[test]
    fn projection_refuses_at_1250_output_tokens() {
        let mut gm = GateMeasurements::placeholder();
        gm.output_tokens_mean = 1250.0;
        gm.source = "test-1250".into();
        // Plan §3: 1,250 out-tokens -> Spot ~$9,410, over caps.
        for fam in Family::all() {
            assert!(
                matches!(
                    check_family_launch(fam, &gm, 4.25, &[], 0.0),
                    LaunchDecision::Refuse(_)
                ),
                "{fam} should refuse at 1250 out-tokens"
            );
        }
        assert!(total_projection(&gm, 4.25) > INFERENCE_CAP_USD);
        assert!(all_in_projection(&gm, 4.25, 0.0) > ALL_IN_CAP_USD);
    }

    #[test]
    fn projection_allows_at_700_output_tokens() {
        let gm = GateMeasurements::placeholder(); // 700 out mean
        // At the default planning price every family allows.
        for fam in Family::all() {
            assert_eq!(
                check_family_launch(fam, &gm, 2.03, &[], 0.0),
                LaunchDecision::Allow,
                "{fam} at $2.03 should allow"
            );
        }
        // At $4.25/h the projections still fit the caps (plan §3:
        // ~$6,290 inference), but the price is above the default
        // g5.12xlarge ceiling, so the launch gate pauses rather
        // than allows — launching at $4.25 means a different
        // instance type, decided by may_launch_shard's ceiling.
        assert!(total_projection(&gm, 4.25) < INFERENCE_CAP_USD);
        assert!(all_in_projection(&gm, 4.25, 0.0) < ALL_IN_CAP_USD);
        for fam in Family::all() {
            assert!(family_projection(fam, &gm, 4.25) <= fam.envelope_usd());
            assert!(
                matches!(
                    check_family_launch(fam, &gm, 4.25, &[], 0.0),
                    LaunchDecision::Pause(_)
                ),
                "{fam} at $4.25 should pause on the default ceiling"
            );
        }
    }

    #[test]
    fn launch_pauses_above_default_ceiling() {
        // $3.00/h: projections still fit, but g5.12xlarge ceiling
        // is $2.50 -> Pause, not Allow.
        let gm = GateMeasurements::placeholder();
        assert!(matches!(
            check_family_launch(Family::HC, &gm, 3.00, &[], 0.0),
            LaunchDecision::Pause(_)
        ));
    }

    #[test]
    fn burn_down_reports_halt_and_families() {
        let ledger = vec![
            row("HC", "shard_complete", 6500.0, 1_000_000),
            row("Trib", "shard_complete", 1700.0, 500_000),
        ];
        let mut m = ShardManifest::new(
            "HC-00001",
            "HC",
            Scope { bucket: "b".into(), prefix: "HC/".into(), ..Default::default() },
        );
        m.est_records = 2_000_000.0;
        let md = burn_down(&ledger, &[m]);
        assert!(md.contains("HALTED"), "{md}");
        assert!(md.contains("| HC |"), "{md}");
        assert!(md.contains("1000000"), "{md}");
        let ok = burn_down(&[], &[]);
        assert!(ok.contains("Status: OK"), "{ok}");
        assert!(ok.contains("corpus estimate"), "{ok}");
    }

    #[tokio::test]
    async fn ledger_round_trip_via_store() {
        let (store, dir) = temp_store("ledger");
        assert!(read_ledger(&store).await.unwrap().is_empty());
        let r1 = shard_complete_row(
            Family::Trib,
            "Trib-00001",
            Some("i-123".into()),
            "g5.12xlarge",
            Some("ap-south-1a".into()),
            2.5,
            2.04,
            50000,
        );
        assert_eq!(r1.cost_usd, 5.10); // 2.5h x $2.04
        append_ledger(&store, &r1).await.unwrap();
        append_ledger(&store, &row("Trib", "embed_complete", 1.0, 0)).await.unwrap();
        let back = read_ledger(&store).await.unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(spend(&back, Some(Family::Trib)), 6.10);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
